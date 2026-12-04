//! `WorkspaceStore` on PostgreSQL.
//!
//! The workspace tier is one of the largest writers in the journal (1.6M
//! events on this machine). The sequence allocator takes a row lock on the
//! workspace it is appending to, so two workspaces never contend.
//!
//! Canonicalisation and audience resolution are NOT reimplemented here: they
//! are shared with the `workspace` module, because a store that disagreed on
//! either would accept a message twice or deliver it to the wrong people.

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgListener, PgPool, PgPoolOptions};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::{OnceCell, broadcast};

use crate::workspace::{
    AgentInstance, Audience, DeliveryAttempt, DeliveryMode, DeliveryState, DirectoryInstance,
    Participant, ParticipantKind, PresenceLease, RecipientDelivery, Thread, WorkItem, WorkPatch,
    WorkPlanUpdate, WorkSnapshot, Workspace, WorkspaceEvent, WorkspaceEventKind,
    WorkspaceMembership, WorkspaceMessage, WorkspaceRole, WorkspaceRosterEntry, WorkspaceStore,
    canonical_event, resolve_recipients,
};

/// The durable workspace projection, backed by PostgreSQL.
#[derive(Debug, Clone)]
pub struct PostgresWorkspaceStore {
    pool: PgPool,
    work_changes: Arc<OnceCell<WorkChanges>>,
}

const WORK_COMMITTED_CHANNEL: &str = "borg_workspace_work_committed";
const MESSAGE_COMMITTED_CHANNEL: &str = "borg_workspace_outbox";

#[derive(Debug)]
struct WorkChanges {
    sender: broadcast::Sender<Uuid>,
    message_sender: broadcast::Sender<Uuid>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WorkChanges {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn work_listener(pool: &PgPool) -> Result<PgListener> {
    let mut listener = PgListener::connect_with(pool).await?;
    // Reconnect outside the cancellation-safe receive select, so a safety
    // tick cannot consume the reconnect invalidation before either bus sees it.
    listener.eager_reconnect(false);
    listener
        .listen_all([WORK_COMMITTED_CHANNEL, MESSAGE_COMMITTED_CHANNEL])
        .await?;
    Ok(listener)
}

type WorkFingerprint = (i64, String, String);

async fn work_fingerprint(pool: &PgPool) -> Result<WorkFingerprint> {
    Ok(sqlx::query_as("select count(*)::bigint, coalesce(sum(work_revision),0)::text, coalesce(sum(work_projection_version),0)::text from workspaces")
        .fetch_one(pool).await?)
}

async fn broadcast_work_changes(
    pool: PgPool,
    listener_pool: PgPool,
    mut listener: PgListener,
    sender: broadcast::Sender<Uuid>,
    message_sender: broadcast::Sender<Uuid>,
    mut fingerprint: WorkFingerprint,
) {
    // Older hosts update durable revisions without emitting the work channel.
    // One process-wide summary check repairs rolling upgrades without waking
    // any actor or reading item projections while the workspace is unchanged.
    let mut safety = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(60),
        Duration::from_secs(60),
    );
    safety.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let received = tokio::select! {
            _ = pool.close_event() => return,
            received = listener.try_recv() => received,
            _ = safety.tick() => {
                match work_fingerprint(&pool).await {
                    Ok(current) => {
                        if current != fingerprint {
                            fingerprint = current;
                            let _ = sender.send(Uuid::nil());
                        }
                    }
                    Err(error) => tracing::warn!(%error, "workspace work revision safety check failed"),
                }
                continue;
            }
        };
        match received {
            Ok(Some(notification)) => {
                if let Ok(workspace_id) = notification.payload().parse() {
                    let target = match notification.channel() {
                        WORK_COMMITTED_CHANNEL => &sender,
                        MESSAGE_COMMITTED_CHANNEL => &message_sender,
                        _ => continue,
                    };
                    let _ = target.send(workspace_id);
                }
            }
            result => {
                if pool.is_closed() {
                    return;
                }
                if let Err(error) = result {
                    tracing::warn!(%error, "workspace work listener disconnected");
                }
                drop(listener);
                let mut backoff = Duration::from_millis(100);
                loop {
                    tokio::select! {
                        _ = pool.close_event() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    let reconnect = tokio::select! {
                        _ = pool.close_event() => return,
                        result = work_listener(&listener_pool) => result,
                    };
                    match reconnect {
                        Ok(reconnected) => {
                            listener = reconnected;
                            let _ = sender.send(Uuid::nil());
                            let _ = message_sender.send(Uuid::nil());
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "workspace work listener reconnect failed");
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                        }
                    }
                }
            }
        }
    }
}

/// Provision or refresh the participant row an agent instance belongs to.
///
/// Both instance upserts need it, and both must not clobber a display name or
/// kind another path already recorded.
async fn upsert_participant_row(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    participant: &Participant,
) -> Result<()> {
    ensure!(
        participant.kind == ParticipantKind::Agent,
        "instance must be an agent"
    );
    sqlx::query(
        "insert into workspace_participants (id, display_name, kind, created_at) \
         values ($1, $2, $3, $4) on conflict (id) do update set \
         display_name = excluded.display_name, kind = excluded.kind",
    )
    .bind(participant.id.to_string())
    .bind(&participant.display_name)
    .bind(serde_json::to_string(&participant.kind)?)
    .bind(participant.created_at.to_rfc3339())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

impl PostgresWorkspaceStore {
    /// Adopt a pool that already has the satellite schema applied.
    ///
    /// The schema is owned by `PostgresSessionStore::ensure_schema`, so this
    /// never creates tables: one bootstrap path keeps concurrent cold starts
    /// serialised behind a single advisory lock.
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            work_changes: Arc::new(OnceCell::new()),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn changes(&self) -> Result<&WorkChanges> {
        self.work_changes
            .get_or_try_init(|| async {
                // Await LISTEN before returning any subscriber, then read snapshots.
                let listener_pool = PgPoolOptions::new()
                    .max_connections(1)
                    .min_connections(0)
                    .max_lifetime(None)
                    .idle_timeout(None)
                    .connect_lazy_with((*self.pool.connect_options()).clone());
                let listener = work_listener(&listener_pool).await?;
                let fingerprint = work_fingerprint(&self.pool).await?;
                let (sender, _) = broadcast::channel(256);
                let (message_sender, _) = broadcast::channel(256);
                let task = tokio::spawn(broadcast_work_changes(
                    self.pool.clone(),
                    listener_pool,
                    listener,
                    sender.clone(),
                    message_sender.clone(),
                    fingerprint,
                ));
                Ok::<_, anyhow::Error>(WorkChanges {
                    sender,
                    message_sender,
                    task,
                })
            })
            .await
    }

    async fn apply_work_event(
        transaction: &mut Transaction<'_, Postgres>,
        snapshot: &mut WorkSnapshot,
        event: &WorkspaceEvent,
    ) -> Result<()> {
        let assignees = snapshot.apply_with_plan_assignees(event)?;
        for assignee in assignees {
            sqlx::query("insert into workspace_work_plan_revisions(workspace_id,assignee_id,revision) values($1,$2,$3) on conflict(workspace_id,assignee_id) do update set revision=greatest(workspace_work_plan_revisions.revision,excluded.revision)")
                .bind(event.workspace_id.to_string()).bind(assignee.to_string()).bind(i64::try_from(event.sequence)?).execute(&mut **transaction).await?;
        }
        Ok(())
    }
    async fn plan_revision(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
        assignee_id: Uuid,
    ) -> Result<u64> {
        let revision: Option<i64> = sqlx::query_scalar("select revision from workspace_work_plan_revisions where workspace_id=$1 and assignee_id=$2")
            .bind(workspace_id.to_string()).bind(assignee_id.to_string()).fetch_optional(&mut **transaction).await?;
        Ok(u64::try_from(revision.unwrap_or(0))?)
    }
    async fn work_snapshot(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
        persist_backfill: bool,
        assignee_id: Option<Uuid>,
    ) -> Result<WorkSnapshot> {
        let row = sqlx::query(
            "select work_projection_version, work_revision from workspaces where id=$1",
        )
        .bind(workspace_id.to_string())
        .fetch_one(&mut **transaction)
        .await?;
        let mut snapshot = WorkSnapshot::default();
        if row.try_get::<i32, _>("work_projection_version")? < 2 {
            let rows = sqlx::query("select event_json from workspace_events where workspace_id=$1 and event_json::jsonb #>> '{kind,type}' in ('work_created','work_claimed','work_assigned','work_updated','work_plan_updated','work_plan_migrated','dependency_declared','review_requested','review_recorded') order by sequence")
                .bind(workspace_id.to_string()).fetch_all(&mut **transaction).await?;
            for row in rows {
                let event: WorkspaceEvent = serde_json::from_str(row.try_get("event_json")?)?;
                if persist_backfill {
                    Self::apply_work_event(transaction, &mut snapshot, &event).await?;
                } else {
                    snapshot.apply_with_plan_assignees(&event)?;
                }
                if persist_backfill
                    && let WorkspaceEventKind::WorkPlanMigrated {
                        source_session_id, ..
                    } = &event.kind
                {
                    sqlx::query("insert into workspace_plan_migrations(workspace_id,source_session_id,event_id) values($1,$2,$3) on conflict(workspace_id,source_session_id) do nothing")
                        .bind(workspace_id.to_string()).bind(source_session_id.to_string()).bind(event.id.to_string()).execute(&mut **transaction).await?;
                }
            }
            if persist_backfill {
                Self::persist_work_snapshot(transaction, workspace_id, &snapshot, 0).await?;
                sqlx::query("update workspaces set work_projection_version=2 where id=$1")
                    .bind(workspace_id.to_string())
                    .execute(&mut **transaction)
                    .await?;
            }
        } else {
            snapshot.revision = u64::try_from(row.try_get::<i64, _>("work_revision")?)?;
            let rows = if let Some(assignee) = assignee_id {
                sqlx::query("select item_json from workspace_work_items where workspace_id=$1 and item_json::jsonb #>> '{work,assignee_id}'=$2 order by created_sequence, work_id")
                    .bind(workspace_id.to_string()).bind(assignee.to_string())
                    .fetch_all(&mut **transaction).await?
            } else {
                sqlx::query("select item_json from workspace_work_items where workspace_id=$1 and item_json is not null order by created_sequence, work_id")
                    .bind(workspace_id.to_string()).fetch_all(&mut **transaction).await?
            };
            for row in rows {
                snapshot
                    .items
                    .push(serde_json::from_str(row.try_get("item_json")?)?);
            }
        }
        snapshot
            .items
            .sort_by_key(|item| (item.work.position, item.created_sequence, item.work.id));
        Ok(snapshot)
    }

    async fn persist_work_snapshot(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
        snapshot: &WorkSnapshot,
        after: u64,
    ) -> Result<()> {
        for item in snapshot
            .items
            .iter()
            .filter(|item| item.updated_sequence > after)
        {
            sqlx::query("insert into workspace_work_items(workspace_id,work_id,created_sequence,item_json,updated_sequence) values($1,$2,$3,$4,$5) on conflict(workspace_id,work_id) do update set item_json=excluded.item_json, updated_sequence=excluded.updated_sequence")
                .bind(workspace_id.to_string()).bind(item.work.id.to_string()).bind(i64::try_from(item.created_sequence)?)
                .bind(serde_json::to_string(item)?).bind(i64::try_from(item.updated_sequence)?)
                .execute(&mut **transaction).await?;
            if let (Some(assignee), Some(assignment)) = (item.work.assignee_id, item.assignment_id)
            {
                sqlx::query("insert into workspace_work_claims(workspace_id,work_id,claim_id,claimant_id,sequence) values($1,$2,$3,$4,$5) on conflict(workspace_id,work_id) do update set claim_id=excluded.claim_id,claimant_id=excluded.claimant_id,sequence=excluded.sequence")
                    .bind(workspace_id.to_string()).bind(item.work.id.to_string()).bind(assignment.to_string()).bind(assignee.to_string()).bind(i64::try_from(item.updated_sequence)?)
                    .execute(&mut **transaction).await?;
            } else {
                sqlx::query(
                    "delete from workspace_work_claims where workspace_id=$1 and work_id=$2",
                )
                .bind(workspace_id.to_string())
                .bind(item.work.id.to_string())
                .execute(&mut **transaction)
                .await?;
            }
        }
        sqlx::query("update workspaces set work_revision=$2 where id=$1")
            .bind(workspace_id.to_string())
            .bind(i64::try_from(snapshot.revision)?)
            .execute(&mut **transaction)
            .await?;
        Ok(())
    }

    async fn members(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
    ) -> Result<Vec<(Uuid, WorkspaceRole)>> {
        let rows = sqlx::query(
            "select participant_id, role from workspace_members where workspace_id = $1",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&mut **transaction)
        .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    Uuid::parse_str(row.try_get("participant_id")?)?,
                    serde_json::from_str(row.try_get("role")?)?,
                ))
            })
            .collect()
    }

    async fn work_exists(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
        work_id: Uuid,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "select exists(select 1 from workspace_work_items \
             where workspace_id = $1 and work_id = $2)",
        )
        .bind(workspace_id.to_string())
        .bind(work_id.to_string())
        .fetch_one(&mut **transaction)
        .await?)
    }

    async fn require_member(&self, workspace_id: Uuid, participant_id: Uuid) -> Result<()> {
        let found: bool = sqlx::query_scalar(
            "select exists(select 1 from workspace_members \
             where workspace_id = $1 and participant_id = $2)",
        )
        .bind(workspace_id.to_string())
        .bind(participant_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        ensure!(found, "viewer is not a workspace member");
        Ok(())
    }

    /// Claim the next sequence for one workspace.
    ///
    /// `update ... returning` takes a row lock on that workspace only, which is
    /// the workspace-tier equivalent of the journal's per-session allocator.
    async fn next_sequence(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
    ) -> Result<i64> {
        sqlx::query_scalar(
            "update workspaces set next_sequence = next_sequence + 1 \
             where id = $1 returning next_sequence - 1",
        )
        .bind(workspace_id.to_string())
        .fetch_optional(&mut **transaction)
        .await?
        .with_context(|| format!("workspace {workspace_id} does not exist"))
    }

    /// Look up an already-admitted event for this idempotency key.
    async fn existing_event(
        transaction: &mut Transaction<'_, Postgres>,
        event: &WorkspaceEvent,
        canonical: &str,
    ) -> Result<Option<WorkspaceEvent>> {
        let row = sqlx::query(
            "select canonical_json, event_json from workspace_events \
             where workspace_id = $1 and author_id = $2 and idempotency_key = $3",
        )
        .bind(event.workspace_id.to_string())
        .bind(event.author_id.to_string())
        .bind(&event.idempotency_key)
        .fetch_optional(&mut **transaction)
        .await?;
        let Some(row) = row else { return Ok(None) };
        // Same key, different payload is a bug in the caller, not a retry.
        ensure!(
            row.try_get::<String, _>("canonical_json")? == canonical,
            "idempotency conflict: key was used with a different payload"
        );
        Ok(Some(serde_json::from_str(row.try_get("event_json")?)?))
    }

    async fn insert_event(
        transaction: &mut Transaction<'_, Postgres>,
        event: &WorkspaceEvent,
        canonical: &str,
    ) -> Result<()> {
        // Columns are named rather than positional: `is_message` is generated
        // and cannot be written.
        sqlx::query(
            "insert into workspace_events \
             (workspace_id, sequence, id, author_id, idempotency_key, canonical_json, \
              event_json, created_at) values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(event.workspace_id.to_string())
        .bind(i64::try_from(event.sequence)?)
        .bind(event.id.to_string())
        .bind(event.author_id.to_string())
        .bind(&event.idempotency_key)
        .bind(canonical)
        .bind(serde_json::to_string(event)?)
        .bind(event.created_at.to_rfc3339())
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    async fn fan_out(
        transaction: &mut Transaction<'_, Postgres>,
        workspace_id: Uuid,
        sequence: i64,
        recipients: &[Uuid],
        mode: &DeliveryMode,
    ) -> Result<()> {
        if recipients.is_empty() {
            return Ok(());
        }
        let mode_json = serde_json::to_string(mode)?;
        let pending = serde_json::to_string(&DeliveryState::Pending)?;
        let recipient_ids: Vec<String> = recipients.iter().map(Uuid::to_string).collect();
        // One statement, not one round trip per member: this runs under the
        // workspace row lock on a pool connection shared with the session
        // journal, so a team-sized loop here starves every other writer.
        sqlx::query(
            "insert into workspace_deliveries \
             (workspace_id, sequence, recipient_id, mode, state, is_message) \
             select $1::text, $2::bigint, recipient, $4::text, $5::text, true from unnest($3::text[]) as recipient",
        )
        .bind(workspace_id.to_string())
        .bind(sequence)
        .bind(&recipient_ids)
        .bind(&mode_json)
        .bind(&pending)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    /// Append one event, optionally skipping local reference validation.
    ///
    /// `validate_references` is false only for relay imports: a cloud thread or
    /// reply id need not exist on this machine, and refusing the message for
    /// that would drop mail the relay already accepted.
    pub(crate) async fn append_event(
        &self,
        event: WorkspaceEvent,
        validate_references: bool,
    ) -> Result<WorkspaceEvent> {
        ensure!(
            !event.idempotency_key.is_empty(),
            "idempotency key must not be empty"
        );
        let canonical = canonical_event(event.clone())?;
        let (event, inserted) = crate::session_store::postgres::retry_idempotent_write(|| {
            self.append_event_once(event.clone(), &canonical, validate_references)
        })
        .await?;
        if !inserted {
            return Ok(event);
        }
        let is_message = matches!(&event.kind, WorkspaceEventKind::Message { .. });
        // Wakeups follow the commit. A NOTIFY inside the transaction holds the
        // server's single notify lock until the WAL flush, which serialised
        // every journal commit on the host behind each team message.
        let channels = [
            event.kind.is_work().then_some(WORK_COMMITTED_CHANNEL),
            // Hosts upload undelivered messages when one commits, from
            // whichever process authored it.
            is_message.then_some(MESSAGE_COMMITTED_CHANNEL),
        ];
        for channel in channels.into_iter().flatten() {
            if let Err(error) = sqlx::query("select pg_notify($1,$2)")
                .bind(channel)
                .bind(event.workspace_id.to_string())
                .execute(&self.pool)
                .await
            {
                tracing::warn!(%error, channel, "workspace commit wakeup failed");
            }
        }
        Ok(event)
    }

    async fn append_event_once(
        &self,
        mut event: WorkspaceEvent,
        canonical: &str,
        validate_references: bool,
    ) -> Result<(WorkspaceEvent, bool)> {
        let mut transaction = self.pool.begin().await?;
        // Serialize before reading the current claim or idempotency record, not
        // only when allocating a sequence after those decisions have been made.
        sqlx::query("select id from workspaces where id = $1 for no key update")
            .bind(event.workspace_id.to_string())
            .fetch_one(&mut *transaction)
            .await?;
        let members = self.members(&mut transaction, event.workspace_id).await?;
        ensure!(
            members.iter().any(|(id, _)| *id == event.author_id),
            "author is not a workspace member"
        );
        if let WorkspaceEventKind::WorkPlanMigrated {
            source_session_id,
            assignee_id,
            ..
        } = &event.kind
        {
            let role = members
                .iter()
                .find(|(id, _)| *id == event.author_id)
                .map(|(_, role)| *role)
                .context("author is not a workspace member")?;
            ensure!(
                matches!(
                    role,
                    WorkspaceRole::Owner | WorkspaceRole::Admin | WorkspaceRole::Editor
                ) || (role == WorkspaceRole::Contributor && *assignee_id == event.author_id),
                "only assignee or director may migrate plan"
            );
            ensure!(
                members.iter().any(|(id, _)| id == assignee_id),
                "assignee is not a workspace member"
            );
            Self::work_snapshot(&mut transaction, event.workspace_id, true, None).await?;
            let existing: Option<String> = sqlx::query_scalar("select e.event_json from workspace_plan_migrations m join workspace_events e on e.id=m.event_id and e.workspace_id=m.workspace_id where m.workspace_id=$1 and m.source_session_id=$2")
                .bind(event.workspace_id.to_string()).bind(source_session_id.to_string()).fetch_optional(&mut *transaction).await?;
            if let Some(existing) = existing {
                let existing: WorkspaceEvent = serde_json::from_str(&existing)?;
                ensure!(
                    matches!(&existing.kind, WorkspaceEventKind::WorkPlanMigrated { assignee_id: target, .. } if target == assignee_id),
                    "legacy plan belongs to another assignee"
                );
                transaction.commit().await?;
                return Ok((existing, false));
            }
        }
        if let Some(existing) = Self::existing_event(&mut transaction, &event, canonical).await? {
            transaction.commit().await?;
            return Ok((existing, false));
        }
        Self::validate(&mut transaction, &event, &members, validate_references).await?;

        // The mode is what a delivery records; the audience only decides who
        // receives it. Only a message carries its own audience.
        let (mode, audience) = match &event.kind {
            WorkspaceEventKind::Message { message, mode } => (*mode, message.audience.clone()),
            WorkspaceEventKind::SessionEvent { mode, .. }
            | WorkspaceEventKind::WorkCreated { mode, .. }
            | WorkspaceEventKind::WorkAssigned { mode, .. }
            | WorkspaceEventKind::WorkUpdated { mode, .. }
            | WorkspaceEventKind::WorkPlanUpdated { mode, .. }
            | WorkspaceEventKind::WorkPlanMigrated { mode, .. }
            | WorkspaceEventKind::ArtifactPublished { mode, .. }
            | WorkspaceEventKind::DecisionRecorded { mode, .. }
            | WorkspaceEventKind::WorkClaimed { mode, .. }
            | WorkspaceEventKind::DependencyDeclared { mode, .. }
            | WorkspaceEventKind::ReviewRequested { mode, .. }
            | WorkspaceEventKind::ReviewRecorded { mode, .. }
            | WorkspaceEventKind::ReferenceAdded { mode, .. }
            | WorkspaceEventKind::ProvenanceRecorded { mode, .. } => (*mode, Audience::Workspace),
        };
        let recipients = resolve_recipients(&audience, &members)?;

        let sequence = Self::next_sequence(&mut transaction, event.workspace_id).await?;
        event.sequence = u64::try_from(sequence)?;
        Self::insert_event(&mut transaction, &event, canonical).await?;
        Self::apply_side_effects(&mut transaction, &event, sequence).await?;
        if event.kind.is_work() {
            let mut snapshot =
                Self::work_snapshot(&mut transaction, event.workspace_id, true, None).await?;
            let previous = snapshot.revision;
            Self::apply_work_event(&mut transaction, &mut snapshot, &event).await?;
            Self::persist_work_snapshot(&mut transaction, event.workspace_id, &snapshot, previous)
                .await?;
            if let WorkspaceEventKind::WorkPlanMigrated {
                source_session_id, ..
            } = &event.kind
            {
                sqlx::query("insert into workspace_plan_migrations(workspace_id,source_session_id,event_id) values($1,$2,$3)")
                    .bind(event.workspace_id.to_string()).bind(source_session_id.to_string()).bind(event.id.to_string()).execute(&mut *transaction).await?;
            }
        }
        let is_message = matches!(&event.kind, WorkspaceEventKind::Message { .. });
        if is_message {
            // Only messages carry per-recipient delivery state. Every other
            // event goes to the whole workspace, and replay derives that
            // audience from `workspace_members.joined_sequence`; a row per
            // member per event grew without bound and was never updated.
            // The author is a member but not a recipient of their own event.
            let recipients: Vec<Uuid> = recipients
                .into_iter()
                .filter(|id| *id != event.author_id)
                .collect();
            Self::fan_out(
                &mut transaction,
                event.workspace_id,
                sequence,
                &recipients,
                &mode,
            )
            .await?;
        }
        transaction.commit().await?;
        Ok((event, true))
    }

    async fn validate_work(
        transaction: &mut Transaction<'_, Postgres>,
        event: &WorkspaceEvent,
        members: &[(Uuid, WorkspaceRole)],
    ) -> Result<()> {
        if !event.kind.is_work() {
            return Ok(());
        }
        let snapshot = Self::work_snapshot(transaction, event.workspace_id, true, None).await?;
        let plan_revision = match &event.kind {
            WorkspaceEventKind::WorkPlanUpdated { assignee_id, .. } => {
                Self::plan_revision(transaction, event.workspace_id, *assignee_id).await?
            }
            _ => 0,
        };
        snapshot.validate(event, members, plan_revision)?;
        if let WorkspaceEventKind::DependencyDeclared { dependency, .. } = &event.kind {
            let cyclic: bool = sqlx::query_scalar("with recursive edges(id) as (select depends_on_work_id from workspace_work_dependencies where workspace_id=$1 and work_id=$2 union select d.depends_on_work_id from workspace_work_dependencies d join edges e on d.work_id=e.id where d.workspace_id=$1) select exists(select 1 from edges where id=$3)")
                .bind(event.workspace_id.to_string()).bind(dependency.depends_on_work_id.to_string()).bind(dependency.work_id.to_string()).fetch_one(&mut **transaction).await?;
            ensure!(!cyclic, "work dependency cycle");
        }
        Ok(())
    }

    /// Validate an event against the workspace's current state.
    ///
    /// The workspace conformance suite asserts these checks; anywhere this
    /// drifts from the shared rules, that suite fails.
    async fn validate(
        transaction: &mut Transaction<'_, Postgres>,
        event: &WorkspaceEvent,
        members: &[(Uuid, WorkspaceRole)],
        validate_references: bool,
    ) -> Result<()> {
        let workspace_id = event.workspace_id;
        Self::validate_work(transaction, event, members).await?;
        match &event.kind {
            WorkspaceEventKind::WorkCreated { work, .. } => {
                ensure!(
                    !work.title.trim().is_empty(),
                    "work title must not be empty"
                );
                ensure!(
                    !Self::work_exists(transaction, workspace_id, work.id).await?,
                    "work already exists in workspace"
                );
            }
            WorkspaceEventKind::ArtifactPublished { artifact, .. } => {
                ensure!(
                    !artifact.name.trim().is_empty() && !artifact.uri.trim().is_empty(),
                    "artifact name and URI must not be empty"
                );
                if let Some(work_id) = artifact.work_id {
                    ensure!(
                        Self::work_exists(transaction, workspace_id, work_id).await?,
                        "artifact work item is not in workspace"
                    );
                }
            }
            WorkspaceEventKind::Message { message, .. } => {
                ensure!(
                    message.workspace_id == workspace_id && message.author_id == event.author_id,
                    "message workspace/author mismatch"
                );
                // A thread or reply target from another workspace would let a
                // message graft itself onto a conversation it is not part of.
                if let Some(thread) = message.thread_id.filter(|_| validate_references) {
                    let found: bool = sqlx::query_scalar(
                        "select exists(select 1 from workspace_threads \
                         where id = $1 and workspace_id = $2)",
                    )
                    .bind(thread.to_string())
                    .bind(workspace_id.to_string())
                    .fetch_one(&mut **transaction)
                    .await?;
                    ensure!(found, "thread is not in workspace");
                }
                if let Some(reply_to) = message.reply_to_message_id.filter(|_| validate_references)
                {
                    let found: bool = sqlx::query_scalar(
                        "select exists(select 1 from workspace_events \
                         where workspace_id = $1 \
                           and (event_json::jsonb #>> '{kind,message,id}') = $2)",
                    )
                    .bind(workspace_id.to_string())
                    .bind(reply_to.to_string())
                    .fetch_one(&mut **transaction)
                    .await?;
                    ensure!(found, "reply target is not in workspace");
                }
            }
            WorkspaceEventKind::DecisionRecorded { decision, .. } => {
                ensure!(
                    !decision.subject.trim().is_empty() && !decision.outcome.trim().is_empty(),
                    "decision subject and outcome must not be empty"
                );
            }
            WorkspaceEventKind::WorkClaimed { claim, .. } => {
                ensure!(
                    Self::work_exists(transaction, workspace_id, claim.work_id).await?,
                    "claimed work item is not in workspace"
                );
                ensure!(
                    members.iter().any(|(id, _)| *id == claim.claimant_id),
                    "claimant is not a workspace member"
                );
            }
            WorkspaceEventKind::DependencyDeclared { dependency, .. } => {
                ensure!(
                    dependency.work_id != dependency.depends_on_work_id,
                    "work cannot depend on itself"
                );
                ensure!(
                    Self::work_exists(transaction, workspace_id, dependency.work_id).await?
                        && Self::work_exists(
                            transaction,
                            workspace_id,
                            dependency.depends_on_work_id
                        )
                        .await?,
                    "dependency work item is not in workspace"
                );
            }
            WorkspaceEventKind::ReviewRequested { request, .. } => {
                ensure!(
                    Self::work_exists(transaction, workspace_id, request.work_id).await?,
                    "reviewed work item is not in workspace"
                );
                if let Some(reviewer_id) = request.requested_reviewer_id {
                    ensure!(
                        members.iter().any(|(id, _)| *id == reviewer_id),
                        "requested reviewer is not a workspace member"
                    );
                }
            }
            WorkspaceEventKind::ReviewRecorded { review, .. } => {
                ensure!(
                    Self::work_exists(transaction, workspace_id, review.work_id).await?,
                    "reviewed work item is not in workspace"
                );
                ensure!(
                    members.iter().any(|(id, _)| *id == review.reviewer_id),
                    "reviewer is not a workspace member"
                );
                ensure!(
                    !review.verdict.trim().is_empty(),
                    "review verdict must not be empty"
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// Record the side tables an event implies: work items, claims, edges.
    async fn apply_side_effects(
        transaction: &mut Transaction<'_, Postgres>,
        event: &WorkspaceEvent,
        sequence: i64,
    ) -> Result<()> {
        let workspace_id = event.workspace_id.to_string();
        match &event.kind {
            WorkspaceEventKind::WorkCreated { work, .. } => {
                sqlx::query(
                    "insert into workspace_work_items \
                     (workspace_id, work_id, created_sequence) values ($1, $2, $3)",
                )
                .bind(&workspace_id)
                .bind(work.id.to_string())
                .bind(sequence)
                .execute(&mut **transaction)
                .await?;
            }
            WorkspaceEventKind::WorkClaimed { claim, .. } => {
                sqlx::query(
                    "insert into workspace_work_claims \
                     (workspace_id, work_id, claim_id, claimant_id, sequence) \
                     values ($1, $2, $3, $4, $5) \
                     on conflict (workspace_id, work_id) do update set \
                     claim_id = excluded.claim_id, claimant_id = excluded.claimant_id, \
                     sequence = excluded.sequence",
                )
                .bind(&workspace_id)
                .bind(claim.work_id.to_string())
                .bind(event.id.to_string())
                .bind(claim.claimant_id.to_string())
                .bind(sequence)
                .execute(&mut **transaction)
                .await?;
            }
            WorkspaceEventKind::DependencyDeclared { dependency, .. } => {
                sqlx::query(
                    "insert into workspace_work_dependencies \
                     (workspace_id, work_id, depends_on_work_id, sequence) \
                     values ($1, $2, $3, $4) \
                     on conflict (workspace_id, work_id, depends_on_work_id) do nothing",
                )
                .bind(&workspace_id)
                .bind(dependency.work_id.to_string())
                .bind(dependency.depends_on_work_id.to_string())
                .bind(sequence)
                .execute(&mut **transaction)
                .await?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl WorkspaceStore for PostgresWorkspaceStore {
    async fn work_revision(&self, workspace_id: Uuid, viewer_id: Uuid) -> Result<u64> {
        let row = sqlx::query("select w.work_projection_version, w.work_revision from workspaces w join workspace_members m on m.workspace_id=w.id where w.id=$1 and m.participant_id=$2")
            .bind(workspace_id.to_string()).bind(viewer_id.to_string())
            .fetch_optional(&self.pool).await?
            .context("viewer is not a workspace member")?;
        if row.try_get::<i32, _>("work_projection_version")? < 2 {
            return Ok(self
                .work_items(workspace_id, viewer_id, None)
                .await?
                .revision);
        }
        Ok(u64::try_from(row.try_get::<i64, _>("work_revision")?)?)
    }

    async fn subscribe_work_changes(&self) -> Result<Option<broadcast::Receiver<Uuid>>> {
        let changes = self.changes().await?;
        Ok(Some(changes.sender.subscribe()))
    }

    async fn subscribe_message_changes(&self) -> Result<Option<broadcast::Receiver<Uuid>>> {
        let changes = self.changes().await?;
        Ok(Some(changes.message_sender.subscribe()))
    }

    async fn work_items(
        &self,
        workspace_id: Uuid,
        viewer_id: Uuid,
        assignee_id: Option<Uuid>,
    ) -> Result<WorkSnapshot> {
        // A consistent snapshot, not the workspace write lock: plan reads run
        // for every agent on every refresh, and queueing them behind writers
        // held pool connections until whole sessions stalled.
        let mut tx = self.pool.begin().await?;
        sqlx::query("set transaction isolation level repeatable read, read only")
            .execute(&mut *tx)
            .await?;
        sqlx::query("select id from workspaces where id=$1")
            .bind(workspace_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let members = self.members(&mut tx, workspace_id).await?;
        ensure!(
            members.iter().any(|(id, _)| *id == viewer_id),
            "viewer is not a workspace member"
        );
        let mut snapshot = Self::work_snapshot(&mut tx, workspace_id, false, assignee_id).await?;
        if let Some(assignee) = assignee_id {
            let version: i32 =
                sqlx::query_scalar("select work_projection_version from workspaces where id=$1")
                    .bind(workspace_id.to_string())
                    .fetch_one(&mut *tx)
                    .await?;
            snapshot.revision = if version >= 2 {
                Self::plan_revision(&mut tx, workspace_id, assignee).await?
            } else {
                let rows: Vec<String> = sqlx::query_scalar("select event_json from workspace_events where workspace_id=$1 order by sequence")
                    .bind(workspace_id.to_string()).fetch_all(&mut *tx).await?;
                let mut replay = WorkSnapshot::default();
                let mut revision = 0;
                for raw in rows {
                    let event: WorkspaceEvent = serde_json::from_str(&raw)?;
                    if replay
                        .apply_with_plan_assignees(&event)?
                        .contains(&assignee)
                    {
                        revision = event.sequence;
                    }
                }
                revision
            };
        }
        tx.commit().await?;
        if let Some(assignee) = assignee_id {
            snapshot
                .items
                .retain(|item| item.work.assignee_id == Some(assignee));
        }
        Ok(snapshot)
    }
    async fn update_work_plan(
        &self,
        workspace_id: Uuid,
        actor_id: Uuid,
        assignee_id: Uuid,
        idempotency_key: String,
        expected_revision: u64,
        items: Vec<WorkPlanUpdate>,
    ) -> Result<WorkSnapshot> {
        self.append(work_event(
            workspace_id,
            actor_id,
            idempotency_key,
            WorkspaceEventKind::WorkPlanUpdated {
                assignee_id,
                expected_revision,
                items,
                mode: DeliveryMode::Notify,
            },
        ))
        .await?;
        self.work_items(workspace_id, actor_id, Some(assignee_id))
            .await
    }
    async fn assign_work(
        &self,
        workspace_id: Uuid,
        actor_id: Uuid,
        work_id: Uuid,
        assignee_id: Option<Uuid>,
        expected_assignment_id: Option<Uuid>,
        idempotency_key: String,
    ) -> Result<WorkItem> {
        self.append(work_event(
            workspace_id,
            actor_id,
            idempotency_key,
            WorkspaceEventKind::WorkAssigned {
                work_id,
                assignee_id,
                expected_assignment_id,
                mode: DeliveryMode::Notify,
            },
        ))
        .await?;
        self.work_items(workspace_id, actor_id, None)
            .await?
            .items
            .into_iter()
            .find(|item| item.work.id == work_id)
            .context("assigned work missing")
    }
    async fn update_work(
        &self,
        workspace_id: Uuid,
        actor_id: Uuid,
        work_id: Uuid,
        expected_revision: Uuid,
        patch: WorkPatch,
        idempotency_key: String,
    ) -> Result<WorkItem> {
        self.append(work_event(
            workspace_id,
            actor_id,
            idempotency_key,
            WorkspaceEventKind::WorkUpdated {
                work_id,
                expected_revision,
                patch,
                mode: DeliveryMode::Notify,
            },
        ))
        .await?;
        self.work_items(workspace_id, actor_id, None)
            .await?
            .items
            .into_iter()
            .find(|item| item.work.id == work_id)
            .context("updated work missing")
    }
    async fn legacy_plan_migrated(
        &self,
        workspace_id: Uuid,
        viewer_id: Uuid,
        source_session_id: Uuid,
    ) -> Result<bool> {
        let migrated: Option<bool> = sqlx::query_scalar("select exists(select 1 from workspace_plan_migrations where workspace_id=$1 and source_session_id=$3) from workspace_members where workspace_id=$1 and participant_id=$2")
            .bind(workspace_id.to_string()).bind(viewer_id.to_string()).bind(source_session_id.to_string()).fetch_optional(&self.pool).await?;
        migrated.context("viewer is not a workspace member")
    }
    async fn ensure_legacy_plan_migrated(
        &self,
        workspace_id: Uuid,
        actor_id: Uuid,
        assignee_id: Uuid,
        source_session_id: Uuid,
        items: Vec<crate::PlanItem>,
    ) -> Result<WorkSnapshot> {
        let items = items
            .into_iter()
            .map(|item| WorkPlanUpdate {
                id: Some(item.id),
                content: item.content,
                status: item.status,
            })
            .collect();
        self.append(work_event(
            workspace_id,
            actor_id,
            format!("legacy-plan:{source_session_id}"),
            WorkspaceEventKind::WorkPlanMigrated {
                source_session_id,
                assignee_id,
                items,
                mode: DeliveryMode::Notify,
            },
        ))
        .await?;
        self.work_items(workspace_id, actor_id, Some(assignee_id))
            .await
    }
    async fn create_participant(&self, participant: Participant) -> Result<()> {
        sqlx::query(
            "insert into workspace_participants (id, display_name, kind, created_at) \
             values ($1, $2, $3, $4)",
        )
        .bind(participant.id.to_string())
        .bind(participant.display_name)
        .bind(serde_json::to_string(&participant.kind)?)
        .bind(participant.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn create_workspace(&self, workspace: Workspace) -> Result<()> {
        sqlx::query("insert into workspaces (id, name, created_at) values ($1, $2, $3)")
            .bind(workspace.id.to_string())
            .bind(workspace.name)
            .bind(workspace.created_at.to_rfc3339())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn add_member(&self, membership: WorkspaceMembership) -> Result<()> {
        // `joined_sequence` is where this member's view of workspace-wide
        // events begins. `for share` waits for an in-flight append, which holds
        // the workspace row `for update`, so the member never sees an event
        // whose audience was resolved before they joined.
        sqlx::query(
            "insert into workspace_members \
             (workspace_id, participant_id, role, joined_at, joined_sequence) \
             values ($1, $2, $3, $4, (select next_sequence from workspaces where id = $1 for share))",
        )
        .bind(membership.workspace_id.to_string())
        .bind(membership.participant_id.to_string())
        .bind(serde_json::to_string(&membership.role)?)
        .bind(membership.joined_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn create_thread(&self, thread: Thread) -> Result<()> {
        sqlx::query(
            "insert into workspace_threads (id, workspace_id, title, created_at) \
             values ($1, $2, $3, $4)",
        )
        .bind(thread.id.to_string())
        .bind(thread.workspace_id.to_string())
        .bind(thread.title)
        .bind(thread.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn append(&self, event: WorkspaceEvent) -> Result<WorkspaceEvent> {
        self.append_event(event, true).await
    }

    async fn append_session_event_batch(&self, events: &[WorkspaceEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let workspace_id = events[0].workspace_id;
        ensure!(
            events.iter().all(|event| {
                event.workspace_id == workspace_id
                    && matches!(&event.kind, WorkspaceEventKind::SessionEvent { .. })
            }),
            "session projection batch contains an incompatible workspace event"
        );
        // One transaction for the whole batch: these rows are a projection of
        // events the session journal already accepted, so a partial batch would
        // leave the projection describing a history that never happened.
        crate::session_store::postgres::retry_idempotent_write(|| async {
            let mut transaction = self.pool.begin().await?;
            sqlx::query("select id from workspaces where id = $1 for no key update")
                .bind(workspace_id.to_string())
                .fetch_one(&mut *transaction)
                .await?;
            let members = self.members(&mut transaction, workspace_id).await?;
            let member_ids: Vec<Uuid> = members.into_iter().map(|(id, _)| id).collect();

            // Session projections go to the whole workspace, so they write no
            // delivery rows: replay derives the audience from membership.
            for source in events {
                ensure!(
                    member_ids.contains(&source.author_id),
                    "author is not a workspace member"
                );
                let canonical = canonical_event(source.clone())?;
                if Self::existing_event(&mut transaction, source, &canonical)
                    .await?
                    .is_some()
                {
                    continue;
                }
                let sequence = Self::next_sequence(&mut transaction, workspace_id).await?;
                let mut event = source.clone();
                event.sequence = u64::try_from(sequence)?;
                Self::insert_event(&mut transaction, &event, &canonical).await?;
            }
            transaction.commit().await?;
            Ok(())
        })
        .await
    }

    async fn replay(
        &self,
        workspace_id: Uuid,
        viewer_id: Uuid,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEvent>> {
        self.require_member(workspace_id, viewer_id).await?;
        // A viewer sees what they authored, every workspace-wide event since
        // they joined, and the messages delivered to them -- never another
        // participant's private audience. Only messages have an audience
        // narrower than the workspace, so only they are checked per recipient.
        let rows = sqlx::query(
            "select e.event_json from workspace_events e \
             where e.workspace_id = $1 and e.sequence > $2 \
               and (e.author_id = $3 \
                 or (not e.is_message and e.sequence >= ( \
                      select m.joined_sequence from workspace_members m \
                      where m.workspace_id = $1 and m.participant_id = $3)) \
                 or (e.is_message and exists( \
                      select 1 from workspace_deliveries d \
                      where d.workspace_id = e.workspace_id and d.sequence = e.sequence \
                        and d.recipient_id = $3))) \
             order by e.sequence limit $4",
        )
        .bind(workspace_id.to_string())
        .bind(i64::try_from(after_sequence)?)
        .bind(viewer_id.to_string())
        .bind(i64::try_from(limit)?)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| Ok(serde_json::from_str(row.try_get("event_json")?)?))
            .collect()
    }

    async fn deliveries_after(
        &self,
        workspace_id: Uuid,
        recipient_id: Uuid,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<RecipientDelivery>> {
        let rows = sqlx::query(
            "select sequence, recipient_id, mode, state, attempts, last_attempt_json \
             from workspace_deliveries \
             where workspace_id = $1 and recipient_id = $2 and sequence > $3 \
             order by sequence limit $4",
        )
        .bind(workspace_id.to_string())
        .bind(recipient_id.to_string())
        .bind(i64::try_from(after_sequence)?)
        .bind(i64::try_from(limit)?)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(RecipientDelivery {
                    workspace_id,
                    sequence: u64::try_from(row.try_get::<i64, _>("sequence")?)?,
                    recipient_id: Uuid::parse_str(row.try_get("recipient_id")?)?,
                    mode: serde_json::from_str(row.try_get("mode")?)?,
                    state: serde_json::from_str(row.try_get("state")?)?,
                    attempts: u32::try_from(row.try_get::<i64, _>("attempts")?)?,
                    last_attempt: row
                        .try_get::<Option<String>, _>("last_attempt_json")?
                        .map(|value| serde_json::from_str(&value))
                        .transpose()?,
                })
            })
            .collect()
    }

    async fn transition_delivery(
        &self,
        workspace_id: Uuid,
        sequence: u64,
        recipient_id: Uuid,
        next: DeliveryState,
        attempt: Option<DeliveryAttempt>,
    ) -> Result<RecipientDelivery> {
        let mut transaction = self.pool.begin().await?;
        // `for update` is required here, not optional: two relays transitioning
        // the same delivery would otherwise both read `pending` and one update
        // would be lost.
        let row = sqlx::query(
            "select mode, state, attempts, last_attempt_json from workspace_deliveries \
             where workspace_id = $1 and sequence = $2 and recipient_id = $3 for update",
        )
        .bind(workspace_id.to_string())
        .bind(i64::try_from(sequence)?)
        .bind(recipient_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?
        .context("recipient has no delivery")?;

        let current: DeliveryState = serde_json::from_str(row.try_get("state")?)?;
        let attempts: i64 = row.try_get("attempts")?;
        if current == next {
            transaction.commit().await?;
            return Ok(RecipientDelivery {
                workspace_id,
                sequence,
                recipient_id,
                mode: serde_json::from_str(row.try_get("mode")?)?,
                state: current,
                attempts: u32::try_from(attempts)?,
                last_attempt: row
                    .try_get::<Option<String>, _>("last_attempt_json")?
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
            });
        }
        let allowed = matches!(
            (current, next),
            (
                DeliveryState::Pending,
                DeliveryState::Relayed
                    | DeliveryState::Admitted
                    | DeliveryState::Failed
                    | DeliveryState::Recalled
            ) | (
                DeliveryState::Relayed,
                DeliveryState::Relayed | DeliveryState::Acknowledged | DeliveryState::Failed
            ) | (
                DeliveryState::Admitted,
                DeliveryState::Acknowledged | DeliveryState::Failed
            ) | (DeliveryState::Failed, DeliveryState::Pending)
        );
        ensure!(allowed, "invalid non-monotonic delivery transition");
        let attempts = attempts + i64::from(attempt.is_some());
        sqlx::query(
            "update workspace_deliveries set state = $1, attempts = $2, \
             last_attempt_json = coalesce($3, last_attempt_json) \
             where workspace_id = $4 and sequence = $5 and recipient_id = $6",
        )
        .bind(serde_json::to_string(&next)?)
        .bind(attempts)
        .bind(attempt.as_ref().map(serde_json::to_string).transpose()?)
        .bind(workspace_id.to_string())
        .bind(i64::try_from(sequence)?)
        .bind(recipient_id.to_string())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(RecipientDelivery {
            workspace_id,
            sequence,
            recipient_id,
            mode: serde_json::from_str(row.try_get("mode")?)?,
            state: next,
            attempts: u32::try_from(attempts)?,
            last_attempt: attempt.or(row
                .try_get::<Option<String>, _>("last_attempt_json")?
                .map(|value| serde_json::from_str(&value))
                .transpose()?),
        })
    }

    async fn acquire_presence_lease(&self, lease: PresenceLease) -> Result<()> {
        ensure!(
            lease.expires_at > Utc::now(),
            "presence lease must expire in the future"
        );
        let mut transaction = self.pool.begin().await?;
        let member: bool = sqlx::query_scalar(
            "select exists(select 1 from workspace_members \
             where workspace_id = $1 and participant_id = $2)",
        )
        .bind(lease.workspace_id.to_string())
        .bind(lease.participant_id.to_string())
        .fetch_one(&mut *transaction)
        .await?;
        ensure!(member, "presence participant is not a workspace member");
        sqlx::query(
            "insert into workspace_presence_leases \
             (workspace_id, participant_id, client_id, host_id, expires_at) \
             values ($1, $2, $3, $4, $5) \
             on conflict (workspace_id, participant_id, client_id) do update set \
             host_id = excluded.host_id, expires_at = excluded.expires_at",
        )
        .bind(lease.workspace_id.to_string())
        .bind(lease.participant_id.to_string())
        .bind(lease.client_id.to_string())
        .bind(lease.host_id.map(|id| id.to_string()))
        .bind(lease.expires_at.to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn event_by_idempotency_key(
        &self,
        workspace_id: Uuid,
        author_id: Uuid,
        idempotency_key: &str,
    ) -> Result<Option<WorkspaceEvent>> {
        let row = sqlx::query(
            "select event_json from workspace_events \
             where workspace_id = $1 and author_id = $2 and idempotency_key = $3",
        )
        .bind(workspace_id.to_string())
        .bind(author_id.to_string())
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(|row| Ok(serde_json::from_str(row.try_get("event_json")?)?))
            .transpose()
    }

    async fn delivery_recipients(&self, workspace_id: Uuid, sequence: u64) -> Result<Vec<Uuid>> {
        // Ordered by recipient so a receipt can be compared to the audience
        // the caller was authorised for.
        let rows = sqlx::query(
            "select recipient_id from workspace_deliveries \
             where workspace_id = $1 and sequence = $2 order by recipient_id",
        )
        .bind(workspace_id.to_string())
        .bind(i64::try_from(sequence)?)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| Ok(Uuid::parse_str(row.try_get("recipient_id")?)?))
            .collect()
    }

    async fn ensure_execution_workspace(
        &self,
        workspace_id: Uuid,
        workspace_name: &str,
        human_participant_id: Uuid,
        human_display_name: &str,
        agent_participant_id: Uuid,
        agent_display_name: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let mut transaction = self.pool.begin().await?;
        // The workspace itself is never overwritten; participant names are
        // refreshed, so relaunching a session updates display names without
        // duplicating membership.
        sqlx::query(
            "insert into workspaces (id, name, created_at) values ($1, $2, $3) \
             on conflict (id) do nothing",
        )
        .bind(workspace_id.to_string())
        .bind(workspace_name)
        .bind(&now)
        .execute(&mut *transaction)
        .await?;
        for (participant_id, display_name, kind) in [
            (
                human_participant_id,
                human_display_name,
                ParticipantKind::Human,
            ),
            (
                agent_participant_id,
                agent_display_name,
                ParticipantKind::Agent,
            ),
        ] {
            sqlx::query(
                "insert into workspace_participants (id, display_name, kind, created_at) \
                 values ($1, $2, $3, $4) \
                 on conflict (id) do update set display_name = excluded.display_name",
            )
            .bind(participant_id.to_string())
            .bind(display_name)
            .bind(serde_json::to_string(&kind)?)
            .bind(&now)
            .execute(&mut *transaction)
            .await?;
        }
        for (participant_id, role) in [
            (human_participant_id, WorkspaceRole::Owner),
            (agent_participant_id, WorkspaceRole::Editor),
        ] {
            sqlx::query(
                "insert into workspace_members \
                 (workspace_id, participant_id, role, joined_at, joined_sequence) \
                 values ($1, $2, $3, $4, (select next_sequence from workspaces where id = $1 for share)) \
                 on conflict (workspace_id, participant_id) do nothing",
            )
            .bind(workspace_id.to_string())
            .bind(participant_id.to_string())
            .bind(serde_json::to_string(&role)?)
            .bind(&now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn ensure_direct_workspace(
        &self,
        left_participant_id: Uuid,
        right_participant_id: Uuid,
    ) -> Result<Uuid> {
        ensure!(
            left_participant_id != right_participant_id,
            "direct message recipient must differ from its author"
        );
        // Sorted before hashing so both directions name the same workspace.
        let mut participant_ids = [left_participant_id, right_participant_id];
        participant_ids.sort_unstable();
        let workspace_id = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!(
                "borg://local-direct/{}/{}",
                participant_ids[0], participant_ids[1]
            )
            .as_bytes(),
        );
        let now = Utc::now().to_rfc3339();
        let mut transaction = self.pool.begin().await?;
        for participant_id in participant_ids {
            let exists: bool = sqlx::query_scalar(
                "select exists(select 1 from workspace_participants where id = $1)",
            )
            .bind(participant_id.to_string())
            .fetch_one(&mut *transaction)
            .await?;
            ensure!(
                exists,
                "direct message participant {participant_id} is unknown"
            );
        }
        sqlx::query(
            "insert into workspaces (id, name, created_at) values ($1, $2, $3) \
             on conflict (id) do nothing",
        )
        .bind(workspace_id.to_string())
        .bind("Borg direct message")
        .bind(&now)
        .execute(&mut *transaction)
        .await?;
        for participant_id in participant_ids {
            sqlx::query(
                "insert into workspace_members \
                 (workspace_id, participant_id, role, joined_at, joined_sequence) \
                 values ($1, $2, $3, $4, (select next_sequence from workspaces where id = $1 for share)) \
                 on conflict (workspace_id, participant_id) do nothing",
            )
            .bind(workspace_id.to_string())
            .bind(participant_id.to_string())
            .bind(serde_json::to_string(&WorkspaceRole::Editor)?)
            .bind(&now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(workspace_id)
    }

    async fn message_events_after(
        &self,
        workspace_id: Uuid,
        recipient_id: Uuid,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "select e.event_json from workspace_events e \
             join workspace_deliveries d on d.workspace_id = e.workspace_id \
               and d.sequence = e.sequence and d.recipient_id = $2 \
             where e.workspace_id = $1 and e.is_message and e.sequence > $3 \
             order by e.sequence limit $4",
        )
        .bind(workspace_id.to_string())
        .bind(recipient_id.to_string())
        .bind(i64::try_from(after_sequence)?)
        .bind(i64::try_from(limit.min(256))?)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| Ok(serde_json::from_str(row.try_get("event_json")?)?))
            .collect()
    }

    async fn pending_message_events(
        &self,
        workspace_id: Uuid,
        recipient_id: Uuid,
        limit: usize,
    ) -> Result<Vec<(WorkspaceEvent, RecipientDelivery)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Releases before workspace-wide events stopped writing deliveries
        // left rows that stay pending forever until `borg session
        // prune-deliveries` removes them, so the message bit keeps this poll
        // on the pending-message index instead of scanning those rows.
        let rows = sqlx::query(
            "select d.sequence, d.recipient_id, d.mode, d.state, d.attempts, \
                    d.last_attempt_json, e.event_json \
             from workspace_deliveries d \
             join workspace_events e \
               on e.workspace_id = d.workspace_id and e.sequence = d.sequence \
             where d.workspace_id = $1 and d.recipient_id = $2 \
               and d.is_message and d.state = '\"pending\"' \
             order by d.sequence limit $3",
        )
        .bind(workspace_id.to_string())
        .bind(recipient_id.to_string())
        .bind(i64::try_from(limit)?)
        .fetch_all(&self.pool)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in &rows {
            let sequence = u64::try_from(row.try_get::<i64, _>("sequence")?)?;
            let event: WorkspaceEvent =
                serde_json::from_str(row.try_get::<&str, _>("event_json")?)?;
            let delivery = RecipientDelivery {
                workspace_id,
                sequence,
                recipient_id: Uuid::parse_str(row.try_get("recipient_id")?)?,
                mode: serde_json::from_str(row.try_get("mode")?)?,
                state: serde_json::from_str(row.try_get("state")?)?,
                attempts: u32::try_from(row.try_get::<i64, _>("attempts")?)?,
                last_attempt: row
                    .try_get::<Option<String>, _>("last_attempt_json")?
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
            };
            result.push((event, delivery));
        }
        Ok(result)
    }

    async fn import_relay_message(
        &self,
        message: WorkspaceMessage,
        author_name: &str,
        recipient_id: Uuid,
        mode: DeliveryMode,
    ) -> Result<WorkspaceEvent> {
        ensure!(
            message.author_id != recipient_id,
            "relay sender cannot be its recipient"
        );
        ensure!(
            !message.body.text.trim().is_empty(),
            "relay message is empty"
        );
        ensure!(
            message.audience
                == Audience::Direct {
                    participant: recipient_id
                },
            "relay delivery recipient mismatch"
        );

        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "insert into workspaces (id, name, created_at) values ($1, $2, $3) \
             on conflict (id) do nothing",
        )
        .bind(message.workspace_id.to_string())
        .bind("Borg instance conversation")
        .bind(message.created_at.to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "insert into workspace_participants (id, display_name, kind, created_at) \
             values ($1, $2, $3, $4) on conflict (id) do nothing",
        )
        .bind(message.author_id.to_string())
        .bind(author_name)
        .bind(serde_json::to_string(&ParticipantKind::Agent)?)
        .bind(message.created_at.to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        // A relay identity must not silently attach itself to a local human
        // participant that happens to share the id.
        let author_kind: String =
            sqlx::query_scalar("select kind from workspace_participants where id = $1")
                .bind(message.author_id.to_string())
                .fetch_one(&mut *transaction)
                .await?;
        ensure!(
            serde_json::from_str::<ParticipantKind>(&author_kind)? == ParticipantKind::Agent,
            "relay agent identity conflicts with a local human participant"
        );
        for participant_id in [message.author_id, recipient_id] {
            sqlx::query(
                "insert into workspace_members \
                 (workspace_id, participant_id, role, joined_at, joined_sequence) \
                 values ($1, $2, $3, $4, (select next_sequence from workspaces where id = $1 for share)) \
                 on conflict (workspace_id, participant_id) do nothing",
            )
            .bind(message.workspace_id.to_string())
            .bind(participant_id.to_string())
            .bind(serde_json::to_string(&WorkspaceRole::Viewer)?)
            .bind(message.created_at.to_rfc3339())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;

        let event = WorkspaceEvent {
            id: message.id,
            workspace_id: message.workspace_id,
            sequence: 0,
            author_id: message.author_id,
            idempotency_key: format!("relay-message:{}", message.id),
            created_at: message.created_at,
            kind: WorkspaceEventKind::Message { message, mode },
        };
        // Reference validation is skipped: the thread or reply this message
        // belongs to may only exist in the cloud.
        self.append_event(event, false).await
    }

    async fn upsert_relay_roster_entry(
        &self,
        workspace_id: Uuid,
        participant: Participant,
        role: WorkspaceRole,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        // A projection, not an authority grant: there must already be a local
        // workspace to project onto.
        let workspace_exists: bool =
            sqlx::query_scalar("select exists(select 1 from workspaces where id = $1)")
                .bind(workspace_id.to_string())
                .fetch_one(&mut *transaction)
                .await?;
        ensure!(
            workspace_exists,
            "relay workspace is not materialized locally"
        );
        sqlx::query(
            "insert into workspace_participants (id, display_name, kind, created_at) \
             values ($1, $2, $3, $4) on conflict (id) do update set \
             display_name = excluded.display_name, kind = excluded.kind",
        )
        .bind(participant.id.to_string())
        .bind(participant.display_name)
        .bind(serde_json::to_string(&participant.kind)?)
        .bind(participant.created_at.to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "insert into workspace_members \
             (workspace_id, participant_id, role, joined_at, joined_sequence) \
             values ($1, $2, $3, $4, (select next_sequence from workspaces where id = $1 for share)) \
             on conflict (workspace_id, participant_id) do update set role = excluded.role",
        )
        .bind(workspace_id.to_string())
        .bind(participant.id.to_string())
        .bind(serde_json::to_string(&role)?)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn message_sequence(&self, workspace_id: Uuid, message_id: Uuid) -> Result<Option<u64>> {
        // `is_message` is the stored generated column, so this stays an index
        // lookup rather than a JSON extraction per row.
        let sequence: Option<i64> = sqlx::query_scalar(
            "select sequence from workspace_events \
             where workspace_id = $1 and id = $2 and is_message",
        )
        .bind(workspace_id.to_string())
        .bind(message_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        sequence
            .map(|sequence| Ok(u64::try_from(sequence)?))
            .transpose()
    }

    async fn upsert_instance(
        &self,
        participant: Participant,
        host_id: Option<Uuid>,
        workspace_id: Option<Uuid>,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        upsert_participant_row(&mut transaction, &participant).await?;
        sqlx::query(
            "insert into agent_instances (participant_id, host_id, workspace_id, seen_at) \
             values ($1, $2, $3, $4) on conflict (participant_id) do update set \
             host_id = excluded.host_id, \
             workspace_id = coalesce(excluded.workspace_id, agent_instances.workspace_id), \
             seen_at = excluded.seen_at",
        )
        .bind(participant.id.to_string())
        .bind(host_id.map(|id| id.to_string()))
        .bind(workspace_id.map(|id| id.to_string()))
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn upsert_directory_instances(&self, instances: &[DirectoryInstance]) -> Result<()> {
        // A directory entry is a thin mirror of another host's registry: it
        // carries the launch directory and the owning host's lifecycle state,
        // and it routinely leaves the workspace out. So every column it can
        // fail to supply keeps what a local registration already knows, and
        // only the columns it does supply are authoritative.
        //
        // `stopped` is the one state that retires a peer: nothing on this
        // installation can reach it, and the listing's reap sweep only ever
        // sees local rows, so an unretired stopped row is advertised for ever.
        let mut transaction = self.pool.begin().await?;
        let now = Utc::now().to_rfc3339();
        for instance in instances {
            upsert_participant_row(&mut transaction, &instance.participant).await?;
            sqlx::query(
                "insert into agent_instances \
                 (participant_id, host_id, workspace_id, seen_at, cwd, pid, status, exited_at) \
                 values ($1, $2, $3, $4, $5, null, $6, case when $6 = 'stopped' then $4 else null end) \
                 on conflict (participant_id) do update set \
                 host_id = excluded.host_id, \
                 workspace_id = coalesce(excluded.workspace_id, agent_instances.workspace_id), \
                 seen_at = excluded.seen_at, \
                 cwd = coalesce(agent_instances.cwd, excluded.cwd), \
                 status = excluded.status, \
                 exited_at = case \
                     when excluded.status = 'stopped' \
                         then coalesce(agent_instances.exited_at, excluded.seen_at) \
                     when excluded.status in ('running', 'ready', 'starting') then null \
                     else agent_instances.exited_at \
                 end",
            )
            .bind(instance.participant.id.to_string())
            .bind(instance.host_id.map(|id| id.to_string()))
            .bind(instance.workspace_id.map(|id| id.to_string()))
            .bind(&now)
            .bind(instance.cwd.as_deref())
            .bind(instance.status.as_deref())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn message_deliveries(&self, message_id: Uuid) -> Result<Vec<RecipientDelivery>> {
        let rows = sqlx::query(
            "select d.workspace_id, d.sequence, d.recipient_id, d.mode, d.state, d.attempts, \
                    d.last_attempt_json \
             from workspace_events e \
             join workspace_deliveries d \
               on d.workspace_id = e.workspace_id and d.sequence = e.sequence \
             where e.id = $1 order by d.recipient_id",
        )
        .bind(message_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(RecipientDelivery {
                    workspace_id: Uuid::parse_str(row.try_get("workspace_id")?)?,
                    sequence: u64::try_from(row.try_get::<i64, _>("sequence")?)?,
                    recipient_id: Uuid::parse_str(row.try_get("recipient_id")?)?,
                    mode: serde_json::from_str(row.try_get("mode")?)?,
                    state: serde_json::from_str(row.try_get("state")?)?,
                    attempts: u32::try_from(row.try_get::<i64, _>("attempts")?)?,
                    last_attempt: row
                        .try_get::<Option<String>, _>("last_attempt_json")?
                        .map(|value| serde_json::from_str(&value))
                        .transpose()?,
                })
            })
            .collect()
    }

    async fn list_instances(&self, include_exited: bool) -> Result<Vec<AgentInstance>> {
        // The exit filter is applied in SQL, not in Rust: reaped rows are the
        // bulk of a long-lived installation and discovery pays a lookup per row
        // it materialises.
        let rows = sqlx::query(
            "select p.id, p.display_name, p.kind, p.created_at, i.host_id, i.workspace_id, \
                    i.seen_at, i.cwd, i.pid, i.status, i.exited_at \
             from workspace_participants p \
             left join agent_instances i on i.participant_id = p.id \
             where p.kind = $1 and ($2 or i.exited_at is null) \
             order by p.created_at, p.id",
        )
        .bind(serde_json::to_string(&ParticipantKind::Agent)?)
        .bind(include_exited)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let pid: Option<i64> = row.try_get("pid")?;
                Ok(AgentInstance {
                    participant: Participant {
                        id: Uuid::parse_str(row.try_get("id")?)?,
                        display_name: row.try_get("display_name")?,
                        kind: serde_json::from_str(row.try_get("kind")?)?,
                        created_at: DateTime::parse_from_rfc3339(row.try_get("created_at")?)?
                            .with_timezone(&Utc),
                    },
                    host_id: row
                        .try_get::<Option<String>, _>("host_id")?
                        .map(|id| Uuid::parse_str(&id))
                        .transpose()?,
                    workspace_id: row
                        .try_get::<Option<String>, _>("workspace_id")?
                        .map(|id| Uuid::parse_str(&id))
                        .transpose()?,
                    seen_at: row
                        .try_get::<Option<String>, _>("seen_at")?
                        .map(|seen| DateTime::parse_from_rfc3339(&seen))
                        .transpose()?
                        .map(|seen| seen.with_timezone(&Utc)),
                    cwd: row.try_get("cwd")?,
                    status: row.try_get("status")?,
                    pid,
                    exited_at: row
                        .try_get::<Option<String>, _>("exited_at")?
                        .map(|exited| DateTime::parse_from_rfc3339(&exited))
                        .transpose()?
                        .map(|exited| exited.with_timezone(&Utc)),
                })
            })
            .collect()
    }

    async fn register_local_instance(
        &self,
        participant_id: Uuid,
        workspace_id: Option<Uuid>,
        cwd: &Path,
        pid: u32,
    ) -> Result<()> {
        // Re-registering clears the exit tombstone: a process that is running
        // again is not exited, and coalesce keeps a previously known workspace
        // when this launch does not name one.
        sqlx::query(
            "insert into agent_instances \
             (participant_id, host_id, workspace_id, seen_at, cwd, pid, exited_at) \
             values ($1, null, $2, $3, $4, $5, null) \
             on conflict (participant_id) do update set \
             workspace_id = coalesce(excluded.workspace_id, agent_instances.workspace_id), \
             seen_at = excluded.seen_at, cwd = excluded.cwd, pid = excluded.pid, \
             exited_at = null",
        )
        .bind(participant_id.to_string())
        .bind(workspace_id.map(|id| id.to_string()))
        .bind(Utc::now().to_rfc3339())
        .bind(cwd.to_string_lossy().to_string())
        .bind(i64::from(pid))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_local_instances_exited(&self, participant_ids: &[Uuid]) -> Result<u64> {
        if participant_ids.is_empty() {
            return Ok(0);
        }
        // Tombstoned, never deleted: workspace_events.author_id and delivery
        // rows reference the participant, so removing it would break history.
        // `exited_at is null` keeps the first reaping time rather than moving
        // it on every sweep.
        let ids: Vec<String> = participant_ids.iter().map(Uuid::to_string).collect();
        let affected = sqlx::query(
            "update agent_instances set exited_at = $1 \
             where participant_id = any($2) and exited_at is null",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(&ids)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected)
    }

    async fn contains_message(&self, message_id: Uuid) -> Result<bool> {
        // `is_message` is a stored generated column here, so this is an index
        // lookup rather than a per-row JSON extraction.
        Ok(sqlx::query_scalar(
            "select exists(select 1 from workspace_events where id = $1 and is_message)",
        )
        .bind(message_id.to_string())
        .fetch_one(&self.pool)
        .await?)
    }

    async fn contains_idempotent_event(
        &self,
        workspace_id: Uuid,
        author_id: Uuid,
        idempotency_key: &str,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "select exists(select 1 from workspace_events \
             where workspace_id = $1 and author_id = $2 and idempotency_key = $3)",
        )
        .bind(workspace_id.to_string())
        .bind(author_id.to_string())
        .bind(idempotency_key)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn latest_projected_session_sequence(
        &self,
        workspace_id: Uuid,
        session_id: Uuid,
    ) -> Result<u64> {
        // Workspace bodies are plain text and never compressed, so reading
        // inside them in SQL is safe here -- unlike the session journal, where
        // a cold row would be invisible to this predicate.
        let sequence: Option<i64> = sqlx::query_scalar(
            "select max((event_json::jsonb #>> '{kind,session_sequence}')::bigint) \
             from workspace_events \
             where workspace_id = $1 \
               and (event_json::jsonb #>> '{kind,type}') = 'session_event' \
               and (event_json::jsonb #>> '{kind,session_id}') = $2",
        )
        .bind(workspace_id.to_string())
        .bind(session_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        Ok(sequence
            .and_then(|sequence| u64::try_from(sequence).ok())
            .unwrap_or(0))
    }

    async fn participant(&self, participant_id: Uuid) -> Result<Option<Participant>> {
        let row = sqlx::query(
            "select id, display_name, kind, created_at from workspace_participants \
             where id = $1",
        )
        .bind(participant_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(|row| {
                Ok(Participant {
                    id: Uuid::parse_str(row.try_get("id")?)?,
                    display_name: row.try_get("display_name")?,
                    kind: serde_json::from_str(row.try_get("kind")?)?,
                    created_at: DateTime::parse_from_rfc3339(row.try_get("created_at")?)?
                        .with_timezone(&Utc),
                })
            })
            .transpose()
    }

    async fn workspace_name(&self, workspace_id: Uuid) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("select name from workspaces where id = $1")
                .bind(workspace_id.to_string())
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    async fn workspace_roster(
        &self,
        workspace_id: Uuid,
        viewer_id: Uuid,
    ) -> Result<Vec<WorkspaceRosterEntry>> {
        // A roster is membership information, so only a member may read it.
        self.require_member(workspace_id, viewer_id).await?;
        let rows = sqlx::query(
            "select p.id, p.display_name, p.kind, p.created_at, m.role, m.joined_at \
             from workspace_members m \
             join workspace_participants p on p.id = m.participant_id \
             where m.workspace_id = $1 order by m.joined_at, p.id",
        )
        .bind(workspace_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(WorkspaceRosterEntry {
                    participant: Participant {
                        id: Uuid::parse_str(row.try_get("id")?)?,
                        display_name: row.try_get("display_name")?,
                        kind: serde_json::from_str(row.try_get("kind")?)?,
                        created_at: DateTime::parse_from_rfc3339(row.try_get("created_at")?)?
                            .with_timezone(&Utc),
                    },
                    role: serde_json::from_str(row.try_get("role")?)?,
                    joined_at: DateTime::parse_from_rfc3339(row.try_get("joined_at")?)?
                        .with_timezone(&Utc),
                })
            })
            .collect()
    }

    async fn list_workspaces_for_participant(
        &self,
        participant_id: Uuid,
    ) -> Result<Vec<Workspace>> {
        let rows = sqlx::query(
            "select w.id, w.name, w.created_at from workspaces w \
             join workspace_members m on m.workspace_id = w.id \
             where m.participant_id = $1 order by w.created_at, w.id",
        )
        .bind(participant_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(Workspace {
                    id: Uuid::parse_str(row.try_get("id")?)?,
                    name: row.try_get("name")?,
                    created_at: DateTime::parse_from_rfc3339(row.try_get("created_at")?)?
                        .with_timezone(&Utc),
                })
            })
            .collect()
    }

    async fn active_presence(
        &self,
        workspace_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<PresenceLease>> {
        sqlx::query("delete from workspace_presence_leases where expires_at <= $1")
            .bind(now.to_rfc3339())
            .execute(&self.pool)
            .await?;
        let rows = sqlx::query(
            "select participant_id, client_id, host_id, expires_at \
             from workspace_presence_leases where workspace_id = $1 and expires_at > $2",
        )
        .bind(workspace_id.to_string())
        .bind(now.to_rfc3339())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(PresenceLease {
                    workspace_id,
                    participant_id: Uuid::parse_str(row.try_get("participant_id")?)?,
                    client_id: Uuid::parse_str(row.try_get("client_id")?)?,
                    host_id: row
                        .try_get::<Option<String>, _>("host_id")?
                        .map(|id| Uuid::parse_str(&id))
                        .transpose()?,
                    expires_at: DateTime::parse_from_rfc3339(row.try_get("expires_at")?)?
                        .with_timezone(&Utc),
                })
            })
            .collect()
    }
}

fn work_event(
    workspace_id: Uuid,
    author_id: Uuid,
    idempotency_key: String,
    kind: WorkspaceEventKind,
) -> WorkspaceEvent {
    let id = Uuid::new_v5(
        &workspace_id,
        format!("work:{author_id}:{idempotency_key}").as_bytes(),
    );
    WorkspaceEvent {
        id,
        workspace_id,
        sequence: 0,
        author_id,
        idempotency_key,
        created_at: Utc::now(),
        kind,
    }
}
