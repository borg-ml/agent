//! PostgreSQL backend for the Borg session journal.
//!
//! WHY THIS EXISTS: SQLite permits exactly one writer per FILE, and every Borg
//! process on a machine shares one journal file. Under real load that produced
//! measured lock starvation -- 171,861 "database is locked" waits in a single
//! log window, rising to 8,537/hour. Postgres serialises writers per SESSION
//! ROW instead (see the `next_sequence` allocator in postgres_schema.sql), so
//! concurrent agents writing to different sessions never block each other.
//!
//! This module owns connection lifecycle, schema bootstrap and health only.
//! The `SessionStore` implementation is layered on top of it.

use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::ConnectOptions;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use super::{SESSION_SCHEMA_VERSION, SessionStoreHealth};

pub mod actions;
pub mod archive;
pub mod body;
pub mod cold;
pub mod delivery_maintenance;
pub mod fork;
pub mod harness;
pub mod host;
pub mod live_text;
pub mod maintenance;
pub mod payloads;
pub mod publication;
pub mod recovery;
pub mod runtime;
pub mod schema;
pub mod search;
pub mod storage;
pub mod store;
pub mod sync;
pub mod workflow;

#[cfg(any(test, feature = "test-support"))]
pub mod testing;

#[cfg(test)]
mod contracts;

/// The journal schema. Its fingerprint prevents replaying DDL on ordinary opens.
const POSTGRES_SCHEMA_SQL: &str = include_str!("postgres_schema.sql");

/// The satellite tiers -- workspaces, autonomy, plugin state, receipts and the
/// relay queue. They share the journal's database because they shared the
/// SQLite file; the difference is that here sharing a database no longer means
/// sharing one write lock.
const POSTGRES_SATELLITE_SCHEMA_SQL: &str = include_str!("postgres_satellite_schema.sql");

/// Environment override for the journal connection string.
pub const SESSIONS_URL_ENV: &str = "BORG_SESSIONS_URL";

/// Opt-in for a journal deliberately shared between machines or OS users.
pub const SESSIONS_SHARED_ENV: &str = "BORG_SESSIONS_SHARED";

/// Connections held per process. SQLite was capped at 4 because additional
/// connections only deepened contention on the single write lock. Postgres has
/// no such ceiling; this is sized so one busy process can overlap reads with
/// its writer without monopolising a 200-connection server shared by dozens of
/// agent processes.
/// One owner process hosts the whole agent tree (root plus every child), so the
/// pool must cover dozens of concurrent agents; 8 starved ~20 children. Override
/// with BORG_SESSIONS_POOL_SIZE.
const POSTGRES_MAX_CONNECTIONS: u32 = 64;
const POSTGRES_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(60);
const POSTGRES_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

fn production_pool_size() -> u32 {
    std::env::var("BORG_SESSIONS_POOL_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|size| *size > 0)
        .unwrap_or(POSTGRES_MAX_CONNECTIONS)
}

/// Advisory lock key guarding schema bootstrap. Arbitrary but fixed: every
/// process must choose the same number for the lock to mean anything.
const SCHEMA_BOOTSTRAP_LOCK: i64 = 0x0B01_65E5_5101;

/// The durable session journal, backed by PostgreSQL.
#[derive(Debug, Clone)]
pub struct PostgresSessionStore {
    pool: PgPool,
    /// Dictionaries are append-only and immutable, so caching one is safe for
    /// the life of the process and saves a fetch per cold read.
    dictionaries: cold::DictionaryCache,
    /// Controller-supplied workspace projection. A product that already owns a
    /// durable workspace store (for example Borg Web's participant and shared
    /// work tables) supplies it here so the runtime projects into that
    /// authority instead of a second workspace schema.
    workspace_override: Option<WorkspaceStoreOverride>,
    workspace: std::sync::Arc<crate::workspace_postgres::PostgresWorkspaceStore>,
    autonomy: std::sync::Arc<crate::autonomy_postgres::PostgresAutonomyStore>,
    /// The last bootstrap could not apply every statement (see schema.rs);
    /// background maintenance retries it.
    schema_incomplete: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether `sessions.archive_ref` exists, cached; see `archive_column`.
    archive_column: std::sync::Arc<archive::ColumnCache>,
    committed: std::sync::Arc<publication::CommittedHints>,
    /// Process-local cache of durable live anchors (message rows and first
    /// nonblank reasoning display anchors) so streaming updates skip redundant
    /// existence/chunk-scan queries once anchored.
    live_anchors: std::sync::Arc<std::sync::Mutex<LiveAnchorCache>>,
}

const LIVE_ANCHOR_CACHE_LIMIT: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct LiveAnchorCache {
    message_anchors: std::collections::HashSet<(uuid::Uuid, uuid::Uuid)>,
    reasoning_visible: std::collections::HashSet<(uuid::Uuid, String)>,
}

impl LiveAnchorCache {
    pub(super) fn has_message_anchor(
        &self,
        session_id: uuid::Uuid,
        message_id: uuid::Uuid,
    ) -> bool {
        self.message_anchors.contains(&(session_id, message_id))
    }

    pub(super) fn mark_message_anchor(&mut self, session_id: uuid::Uuid, message_id: uuid::Uuid) {
        if self.message_anchors.len() >= LIVE_ANCHOR_CACHE_LIMIT {
            self.message_anchors.clear();
        }
        self.message_anchors.insert((session_id, message_id));
    }

    pub(super) fn has_reasoning_visible(&self, session_id: uuid::Uuid, live_key: &str) -> bool {
        self.reasoning_visible
            .contains(&(session_id, live_key.to_owned()))
    }

    pub(super) fn mark_reasoning_visible(&mut self, session_id: uuid::Uuid, live_key: &str) {
        if self.reasoning_visible.len() >= LIVE_ANCHOR_CACHE_LIMIT {
            self.reasoning_visible.clear();
        }
        self.reasoning_visible
            .insert((session_id, live_key.to_owned()));
    }

    pub(super) fn clear_live_key(&mut self, session_id: uuid::Uuid, live_key: &str) {
        self.reasoning_visible
            .remove(&(session_id, live_key.to_owned()));
    }

    pub(super) fn clear_session_reasoning(&mut self, session_id: uuid::Uuid) {
        self.reasoning_visible
            .retain(|(owner, _)| *owner != session_id);
    }
}

/// A workspace projection supplied by the embedding controller.
///
/// Wrapped so [`PostgresSessionStore`] keeps its `Debug` derive; the trait
/// object itself is not `Debug`.
#[derive(Clone)]
pub struct WorkspaceStoreOverride(pub std::sync::Arc<dyn crate::WorkspaceStore>);

impl std::fmt::Debug for WorkspaceStoreOverride {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WorkspaceStoreOverride(<controller>)")
    }
}

// These server errors abort the transaction. Network/unknown commit errors must not replay writes.
pub(crate) fn retryable_transaction_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .is_some_and(|code| matches!(code.as_ref(), "40P01" | "55P03" | "40001"))
    })
}

/// Waits between attempts after a transport failure. Each retry acquires a
/// fresh connection, and the pool's own connect loop already waits out a
/// server that is restarting or in recovery, so these only space attempts.
const TRANSIENT_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// The connection under the operation was lost, not the data: the socket
/// closed or reset, the backend was terminated (admin/crash shutdown or
/// `25P03` idle-in-transaction timeout, each of which terminates the backend
/// and rolls back any uncommitted transaction), the server is still
/// recovering, or no connection could be acquired in time. A fresh connection
/// can succeed where this one failed. Data errors such as constraint
/// violations or serialization failures are not included.
pub(crate) fn transient_connection_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| match cause.downcast_ref::<sqlx::Error>() {
            Some(sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut) => true,
            Some(sqlx::Error::Database(error)) => error.code().is_some_and(|code| {
                code.starts_with("08")
                    || matches!(code.as_ref(), "25P03" | "57P01" | "57P02" | "57P03")
            }),
            _ => false,
        })
}

/// Run an idempotent store operation, repeating it on a fresh connection after
/// a transport failure. Only operations that are safe to replay may use this.
pub(crate) async fn retry_transient<T, F, Fut>(mut operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delays = TRANSIENT_RETRY_DELAYS.iter();
    loop {
        match operation().await {
            Err(error) if transient_connection_error(&error) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                tracing::warn!(%error, "session store connection lost; retrying");
                tokio::time::sleep(*delay).await;
            }
            result => return result,
        }
    }
}

/// Run an idempotent transactional write, retrying rollback-safe lock or
/// serialization contention (`40P01`, `55P03`, `40001`) as well as lost
/// connections (`08xxx`, `25P03`, `57P01`–`57P03`, I/O, pool timeout). Only
/// operations that are safe to replay if a COMMIT reply was lost may use this.
pub(crate) async fn retry_idempotent_write<T, F, Fut>(mut operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut contended = 0u32;
    let mut transient_delays = TRANSIENT_RETRY_DELAYS.iter();
    loop {
        let delay = match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if retryable_transaction_error(&error) && contended < 5 => {
                contended += 1;
                tracing::warn!(
                    attempt = contended,
                    %error,
                    "retrying contended Postgres store write"
                );
                Duration::from_millis(100 << (contended - 1))
            }
            Err(error) if transient_connection_error(&error) => {
                let Some(delay) = transient_delays.next() else {
                    return Err(error);
                };
                tracing::warn!(%error, "session store connection lost; retrying write");
                *delay
            }
            Err(error) => return Err(error),
        };
        tokio::time::sleep(delay).await;
    }
}

impl PostgresSessionStore {
    /// Connect with a caller-chosen pool size.
    ///
    /// Tests run one store per core against one server, so they ask for a small
    /// pool; production uses `connect`, which is sized for a busy agent.
    pub async fn connect_with_pool_size(url: &str, max_connections: u32) -> Result<Self> {
        Self::connect_inner(url, max_connections).await
    }

    /// Connect to `url` and bring the schema up to the current version.
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_inner(url, production_pool_size()).await
    }

    async fn connect_inner(url: &str, max_connections: u32) -> Result<Self> {
        let options: PgConnectOptions = url
            .parse::<PgConnectOptions>()
            .with_context(|| format!("invalid Postgres session store URL: {url}"))?
            .application_name("borg-session-journal")
            // Database waits must not strand the actor behind its own watchdog.
            .options([
                ("lock_timeout", "60s"),
                ("idle_in_transaction_session_timeout", "60s"),
            ])
            // Statement logging at INFO would echo event bodies into the
            // process log; the journal is the authority for that content.
            .log_statements(tracing::log::LevelFilter::Debug);
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(0)
            .idle_timeout(POSTGRES_IDLE_TIMEOUT)
            .acquire_timeout(POSTGRES_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .with_context(|| format!("failed to connect to Postgres session store: {url}"))?;
        Self::from_pool(pool).await
    }

    /// Adopt an existing pool. Tests and embedded callers use this to share one
    /// server across stores without reconnecting.
    pub async fn from_pool(pool: PgPool) -> Result<Self> {
        let store = Self {
            autonomy: std::sync::Arc::new(
                crate::autonomy_postgres::PostgresAutonomyStore::from_pool(pool.clone()),
            ),
            workspace: std::sync::Arc::new(
                crate::workspace_postgres::PostgresWorkspaceStore::from_pool(pool.clone()),
            ),
            pool,
            dictionaries: cold::DictionaryCache::default(),
            workspace_override: None,
            schema_incomplete: Default::default(),
            archive_column: Default::default(),
            committed: Default::default(),
            live_anchors: Default::default(),
        };
        store.ensure_schema().await?;
        store.clear_stranded_turn_live_state().await?;
        tokio::spawn(maintain_session_event_indexes(store.pool.clone()));
        Ok(store)
    }

    /// Project this session's multiplayer state into a controller-owned
    /// workspace store instead of the runtime's own workspace schema.
    ///
    /// The journal and every other tier still live in this store's PostgreSQL
    /// database; only the workspace projection is redirected. This is how an
    /// embedding product (Borg Web) keeps one authority for participants,
    /// shared work and presence.
    pub fn with_workspace_store(
        mut self,
        workspace: std::sync::Arc<dyn crate::WorkspaceStore>,
    ) -> Self {
        self.workspace_override = Some(WorkspaceStoreOverride(workspace));
        self
    }

    /// Erase turn live state belonging to sessions that are not running.
    ///
    /// WHY THIS EXISTS: live state is the one part of the journal that is not
    /// written as events, so nothing replays it back into a correct shape. A
    /// process that dies mid-turn leaves its last streamed frames behind, and
    /// the session they describe is terminal by the time anyone looks. Without
    /// this, reopening serves those frames to a client as though a turn were
    /// still in flight -- a finished session that appears to be responding, and
    /// stays that way until someone runs another turn on it.
    ///
    /// `append_live` already refuses to write turn live state unless the status
    /// is `running` or `waiting_for_approval`. This restores that same
    /// invariant for rows that predate a crash rather than inventing a second
    /// rule, which is why the predicate is the writer's, negated, rather than a
    /// list of terminal names that could drift away from it.
    ///
    /// CONCURRENCY: this must not delete the live state of a session someone
    /// has just resumed. It takes `for update` on the canonical `sessions` row
    /// -- the same lock `append_live` takes before it decides whether writing
    /// is allowed -- so a live writer and this repair cannot interleave. Rows
    /// already locked are SKIPPED rather than waited on: a held session row
    /// means another process is mid-write on that session, which is precisely
    /// the case this must not touch. Anything skipped is repaired by whichever
    /// process opens next, because the condition is durable.
    ///
    /// The context-window snapshot is kept. It describes the session's capacity
    /// rather than a turn in progress, and remains true while idle.
    async fn clear_stranded_turn_live_state(&self) -> Result<u64> {
        let deleted = sqlx::query(
            "with stranded as (                  select s.id from sessions s                  where s.id in (                      select session_id from session_live_state                      where live_key <> 'context_window'                  )                  and coalesce(s.state_json::jsonb ->> 'status', '')                      not in ('running', 'waiting_for_approval')                  for update skip locked              )              delete from session_live_state              where live_key <> 'context_window'                and session_id in (select id from stranded)",
        )
        .execute(&self.pool)
        .await
        .context("failed to clear stranded turn live state")?;
        let deleted = deleted.rows_affected();
        if deleted > 0 {
            tracing::info!(
                rows = deleted,
                "cleared turn live state left behind by an interrupted turn"
            );
        }
        Ok(deleted)
    }

    /// The connection string this process should use, from the environment.
    pub fn url_from_env() -> Option<String> {
        std::env::var(SESSIONS_URL_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// This machine and OS user, as one stable string.
    ///
    /// Hostname plus username, because that pair IS the boundary in question:
    /// workspace membership and `/broadcast` are scoped to one OS user on one
    /// machine, and a shared journal widens them to everyone who can reach the
    /// database.
    fn owner_fingerprint() -> Result<(String, String)> {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| "unknown-host".to_string());
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .ok()
            .filter(|user| !user.trim().is_empty())
            .or_else(|| {
                #[cfg(unix)]
                unsafe {
                    let mut record: libc::passwd = std::mem::zeroed();
                    let mut result = std::ptr::null_mut();
                    let mut buffer = vec![0u8; 16 * 1024];
                    if libc::getpwuid_r(
                        libc::geteuid(),
                        &mut record,
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                        &mut result,
                    ) == 0
                        && !result.is_null()
                        && !record.pw_name.is_null()
                    {
                        return Some(
                            std::ffi::CStr::from_ptr(record.pw_name)
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                }
                None
            })
            .context("cannot determine the OS user for journal ownership")?;
        Ok((format!("{user}@{host}"), format!("{user} on {host}")))
    }

    /// Record this process as an owner, and refuse a journal that silently
    /// acquired a second one.
    ///
    /// NOT a policy decision about whether sharing is allowed -- it is allowed,
    /// by setting `BORG_SESSIONS_SHARED`. What is refused is arriving at a
    /// shared journal by ACCIDENT, because the thing being shared is a trust
    /// boundary: every participant in that database can see and address every
    /// other. SQLite could not be shared by accident; a connection string can.
    pub async fn ensure_single_owner(&self) -> Result<()> {
        let (fingerprint, display) = Self::owner_fingerprint()?;
        sqlx::query(
            "insert into borg_journal_owners (fingerprint, display) values ($1, $2) \
             on conflict (fingerprint) do update set last_seen = now()",
        )
        .bind(&fingerprint)
        .bind(&display)
        .execute(&self.pool)
        .await
        .context("failed to record this journal owner")?;

        if std::env::var(SESSIONS_SHARED_ENV)
            .map(|value| !value.trim().is_empty() && value != "0")
            .unwrap_or(false)
        {
            return Ok(());
        }

        let others: Vec<String> = sqlx::query_scalar(
            "select display from borg_journal_owners where fingerprint <> $1 \
             order by first_seen limit 8",
        )
        .bind(&fingerprint)
        .fetch_all(&self.pool)
        .await
        .context("failed to read this journal's owners")?;
        anyhow::ensure!(
            others.is_empty(),
            "this journal has already been used by {}, and this process is {display}. \
             Sharing one journal means sharing a trust boundary: workspace membership \
             and /broadcast are scoped per machine and OS user, so every owner of this \
             database can see and address every other. If that is what you intend, set \
             {SESSIONS_SHARED_ENV}=1. If it is not, point {} at a database of its own.",
            others.join(", "),
            display
        );
        Ok(())
    }

    /// Whether the connected database already carries the current schema.
    pub async fn has_current_schema(&self) -> Result<bool> {
        let version: Option<i64> =
            sqlx::query_scalar("select version from borg_session_schema where id = 1")
                .fetch_optional(&self.pool)
                .await
                .unwrap_or(None);
        Ok(version == Some(SESSION_SCHEMA_VERSION))
    }

    /// Reject a database written by a newer Borg than this binary.
    pub async fn validate_current_schema(&self) -> Result<()> {
        let version: Option<i64> =
            sqlx::query_scalar("select version from borg_session_schema where id = 1")
                .fetch_optional(&self.pool)
                .await?;
        match version {
            Some(version) if version > SESSION_SCHEMA_VERSION => anyhow::bail!(
                "unsupported future Borg session schema version {version}; current is {SESSION_SCHEMA_VERSION}"
            ),
            _ => Ok(()),
        }
    }

    /// Cheap liveness snapshot, without the expensive integrity check.
    pub async fn readiness(&self) -> Result<SessionStoreHealth> {
        self.health_snapshot(false).await
    }

    /// Full health snapshot.
    pub async fn health(&self) -> Result<SessionStoreHealth> {
        self.health_snapshot(true).await
    }

    async fn health_snapshot(&self, check_integrity: bool) -> Result<SessionStoreHealth> {
        let integrity = if check_integrity {
            // Postgres has no `quick_check`. The equivalent cheap assertion is
            // that the journal is readable and its constraints are intact;
            // deep verification belongs to amcheck, which is not assumed here.
            sqlx::query_scalar::<_, i64>("select count(*) from borg_session_schema")
                .fetch_one(&self.pool)
                .await
                .map(|_| "ok".to_string())?
        } else {
            "not_checked".to_string()
        };
        // Report the effective policy, including an operator's explicit override.
        let commit_durability: String = sqlx::query_scalar("show synchronous_commit")
            .fetch_one(&self.pool)
            .await?;
        let sessions: i64 = sqlx::query_scalar("select count(*) from sessions")
            .fetch_one(&self.pool)
            .await?;
        let events: i64 = sqlx::query_scalar("select count(*) from session_events")
            .fetch_one(&self.pool)
            .await?;
        let actions: i64 = sqlx::query_scalar("select count(*) from session_actions")
            .fetch_one(&self.pool)
            .await?;
        let payloads: i64 = sqlx::query_scalar("select count(*) from session_payloads")
            .fetch_one(&self.pool)
            .await?;
        Ok(SessionStoreHealth {
            integrity,
            integrity_checked: check_integrity,
            durable_commits: matches!(
                commit_durability.as_str(),
                "on" | "local" | "remote_apply" | "remote_write"
            ),
            commit_durability,
            sessions,
            events,
            actions,
            payloads,
            projection_version: super::SESSION_PROJECTION_VERSION,
        })
    }
}

/// Builds the team-roster index on a journal too large to index inside the
/// startup schema transaction, where the build would block every session's
/// writes for minutes. `create index concurrently` runs here instead, under a
/// session advisory lock so only one process builds (and only it may drop an
/// invalid leftover of its own crash). Queries are correct without the index;
/// it only makes them fast. Small journals get it from the schema itself.
async fn maintain_session_event_indexes(pool: PgPool) {
    const LOCK_KEY: i64 = 0x626f_7267_5f69_6478; // "borg_idx"
    let result: Result<()> = async {
        // Detached: the session-level advisory lock dies with this connection
        // on any exit path instead of riding a pooled connection.
        let mut conn = pool.acquire().await?.detach();
        let locked: bool = sqlx::query_scalar("select pg_try_advisory_lock($1)")
            .bind(LOCK_KEY)
            .fetch_one(&mut conn)
            .await?;
        if !locked {
            return Ok(());
        }
        let valid: Option<bool> = sqlx::query_scalar(
            "select i.indisvalid from pg_index i join pg_class c on c.oid = i.indexrelid \
             where c.relname = 'idx_session_events_team'",
        )
        .fetch_optional(&mut conn)
        .await?;
        if valid == Some(false) {
            sqlx::query("drop index concurrently if exists idx_session_events_team")
                .execute(&mut conn)
                .await?;
        }
        if valid != Some(true) {
            // Team-roster recovery reads these two rare kinds across a whole
            // session; without this it scans every event the session has.
            sqlx::query(
                "create index concurrently if not exists idx_session_events_team \
                 on session_events (session_id, sequence) \
                 where event_kind in ('agent_message_received', 'team_director_changed')",
            )
            .execute(&mut conn)
            .await?;
        }
        sqlx::query("select pg_advisory_unlock($1)")
            .bind(LOCK_KEY)
            .execute(&mut conn)
            .await?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "session event index maintenance did not complete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These tests need a real server: Postgres semantics (identity columns,
    /// `overriding system value`, extension availability) are exactly what a
    /// mock would get wrong. Without one they skip rather than fail, so the
    /// suite still runs on a machine with no database.
    use super::testing::{ScratchDatabase, test_url};

    /// A crash-restart of the server terminates every backend, including one
    /// in the middle of a journal append. That append must land, exactly
    /// once, on a fresh connection instead of failing the session's actor.
    #[tokio::test]
    async fn journal_append_survives_its_connection_being_terminated() {
        use crate::{SessionEvent, SessionEventKind, SessionStatus, SessionStore};

        let (scratch, store) = testing::session_store().await;
        let session_id = uuid::Uuid::new_v4();
        store.create_session(session_id).await.unwrap();
        // Hold the session row so the append waits mid-transaction, where its
        // backend can be found and terminated.
        let mut blocker = store.pool().begin().await.unwrap();
        sqlx::query("select 1 from sessions where id = $1 for update")
            .bind(session_id)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let event = SessionEvent::new(
            session_id,
            0,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Running,
                lifecycle: None,
                detail: Some("working".into()),
            },
        );
        let appending = tokio::spawn({
            let store = store.clone();
            let event = event.clone();
            async move { store.append(event).await }
        });
        let victim: i32 = loop {
            let waiting = sqlx::query_scalar(
                "select pid from pg_stat_activity \
                 where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_optional(store.pool())
            .await
            .unwrap();
            if let Some(pid) = waiting {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let terminated: bool = sqlx::query_scalar("select pg_terminate_backend($1)")
            .bind(victim)
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert!(terminated);
        blocker.rollback().await.unwrap();

        tokio::time::timeout(Duration::from_secs(30), appending)
            .await
            .expect("retry is bounded")
            .unwrap()
            .expect("a terminated connection must not fail the append");
        let journal = store.read(session_id).await.unwrap();
        assert_eq!(journal.iter().filter(|e| e.id == event.id).count(), 1);
        assert_eq!(
            store.state(session_id).await.unwrap().status,
            Some(SessionStatus::Running)
        );
        drop(store);
        scratch.discard().await;
    }

    /// A backend terminated by PostgreSQL `idle_in_transaction_session_timeout`
    /// (`25P03`) rolls back its transaction and closes the socket just like
    /// `57P01`. Classify it as a transient connection loss and retry on a fresh
    /// connection so runtime process journaling recovers instead of failing.
    #[tokio::test]
    async fn idle_in_transaction_timeout_is_classified_and_retried_on_fresh_connection() {
        use crate::{SessionEvent, SessionEventKind, SessionStore};
        use sqlx::{Connection, Executor};

        let (scratch, store) = testing::session_store().await;
        let session_id = uuid::Uuid::new_v4();
        store.create_session(session_id).await.unwrap();

        let mut victim = sqlx::PgConnection::connect(&scratch.url).await.unwrap();
        victim
            .execute("set idle_in_transaction_session_timeout='50ms'; begin")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let idle_tx_error: anyhow::Error = victim
            .execute("select 1")
            .await
            .expect_err("idle transaction must expire")
            .into();
        assert_eq!(
            idle_tx_error
                .downcast_ref::<sqlx::Error>()
                .and_then(sqlx::Error::as_database_error)
                .and_then(|e| e.code())
                .as_deref(),
            Some("25P03")
        );
        assert!(transient_connection_error(&idle_tx_error));

        let process_id = uuid::Uuid::new_v4();
        let event = SessionEvent::new(
            session_id,
            0,
            SessionEventKind::RuntimeProcessStarted {
                process_id,
                pid: 4242,
                command: "echo hi".into(),
                cwd: std::path::PathBuf::from("/tmp"),
                tool_call_id: None,
            },
        );
        let mut injected = Some(idle_tx_error);
        let appended = retry_idempotent_write(|| {
            let first_err = injected.take();
            let store = store.clone();
            let event = event.clone();
            async move {
                if let Some(err) = first_err {
                    return Err(err);
                }
                store.append(event).await
            }
        })
        .await
        .expect("25P03 must retry on a fresh connection");
        assert_eq!(appended.id, event.id);
        let journal = store.read(session_id).await.unwrap();
        assert_eq!(journal.iter().filter(|e| e.id == event.id).count(), 1);
        store.pool().close().await;
        scratch.discard().await;
    }

    #[tokio::test]
    async fn journal_connections_bound_stranded_transactions() {
        use crate::SessionStore;

        let (scratch, store) = testing::session_store().await;
        let mut blocked = store.pool().acquire().await.unwrap();
        let lock_timeout: String = sqlx::query_scalar("show lock_timeout")
            .fetch_one(&mut *blocked)
            .await
            .unwrap();
        let idle_timeout: String = sqlx::query_scalar("show idle_in_transaction_session_timeout")
            .fetch_one(&mut *blocked)
            .await
            .unwrap();
        assert_eq!(lock_timeout, "1min");
        assert_eq!(idle_timeout, "1min");
        let session = uuid::Uuid::new_v4();
        store.create_session(session).await.unwrap();
        let mut holder = store.pool().begin().await.unwrap();
        sqlx::query("select id from sessions where id=$1 for update")
            .bind(session)
            .execute(&mut *holder)
            .await
            .unwrap();
        // Exercise the failure without making this regression wait a minute.
        sqlx::query("set lock_timeout='50ms'")
            .execute(&mut *blocked)
            .await
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query("select id from sessions where id=$1 for update")
                .bind(session)
                .execute(&mut *blocked),
        )
        .await
        .expect("row lock wait must be bounded")
        .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("55P03")
        );
        holder.rollback().await.unwrap();
        sqlx::query("select id from sessions where id=$1 for update")
            .bind(session)
            .execute(&mut *blocked)
            .await
            .unwrap();
        drop(blocked);
        store.pool().close().await;
        scratch.discard().await;
    }

    #[tokio::test]
    async fn idle_sessions_release_connections_and_reconnect() {
        use crate::{SessionEvent, SessionEventKind, SessionStore};

        let url = testing::required_test_url();
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
            .await
            .unwrap();
        let mut sessions = Vec::new();
        for _ in 0..12 {
            let session = uuid::Uuid::new_v4();
            store.create_session(session).await.unwrap();
            store
                .append(SessionEvent::new(
                    session,
                    0,
                    SessionEventKind::SessionStarted,
                ))
                .await
                .unwrap();
            sessions.push(session);
        }
        let observer = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let database = scratch.url.parse::<PgConnectOptions>().unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let connections: i64 =
                    sqlx::query_scalar("select count(*) from pg_stat_activity where datname = $1")
                        .bind(database.get_database())
                        .fetch_one(&observer)
                        .await
                        .unwrap();
                if connections == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("idle sessions must release all database connections");
        for session in sessions {
            assert_eq!(store.state(session).await.unwrap().latest_sequence, 1);
        }
        store.pool.close().await;
        observer.close().await;
        scratch.discard().await;
    }

    #[tokio::test]
    async fn concurrent_bootstraps_do_not_race_on_schema_objects() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let scratch_url = scratch.url.clone();

        // Every borg process bootstraps on open, so a cold start with several
        // agents launching at once hits exactly this path. Before the advisory
        // lock, `create index if not exists` raced and the loser failed with a
        // duplicate key on pg_class.
        let mut bootstraps = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let url = scratch_url.clone();
            bootstraps.spawn(async move {
                PostgresSessionStore::connect_with_pool_size(&url, 2)
                    .await
                    .map(|_| ())
            });
        }
        let mut failures = Vec::new();
        while let Some(joined) = bootstraps.join_next().await {
            if let Err(error) = joined.expect("bootstrap task panicked") {
                failures.push(format!("{error:#}"));
            }
        }
        assert!(
            failures.is_empty(),
            "concurrent bootstrap must serialise, got: {failures:?}"
        );

        let store = PostgresSessionStore::connect(&scratch_url)
            .await
            .expect("connect after concurrent bootstrap");
        let rows: i64 = sqlx::query_scalar("select count(*) from borg_session_schema")
            .fetch_one(store.pool())
            .await
            .expect("count schema rows");
        assert_eq!(rows, 1);
        drop(store);

        scratch.discard().await;
    }

    #[tokio::test]
    async fn current_schema_opens_without_blocking_live_journal_writers() {
        let Some(url) = test_url() else {
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect(&scratch.url).await.unwrap();
        let mut writer = store.pool.begin().await.unwrap();
        sqlx::query("lock table sessions in row exclusive mode")
            .execute(&mut *writer)
            .await
            .unwrap();
        let opened = tokio::time::timeout(
            Duration::from_secs(2),
            PostgresSessionStore::connect(&scratch.url),
        )
        .await;
        writer.rollback().await.unwrap();
        let opened = opened
            .expect("opening a current schema must not request DDL locks")
            .expect("open alongside journal writer");
        drop(opened);
        drop(store);
        scratch.discard().await;
    }

    #[tokio::test]
    async fn schema_bootstrap_retries_a_transient_migration_lock_timeout() {
        let Some(url) = test_url() else {
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect(&scratch.url).await.unwrap();
        // A schema that really needs migrating: a complete one would be left
        // alone, fingerprint and all.
        sqlx::raw_sql(
            "update borg_session_schema set definition_hash = null; \
             alter table sessions drop column archive_ref",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let mut blocker = store.pool.begin().await.unwrap();
        sqlx::query("select pg_advisory_xact_lock($1)")
            .bind(SCHEMA_BOOTSTRAP_LOCK)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let retrying = store.clone();
        let opening = tokio::spawn(async move { retrying.ensure_schema().await });
        tokio::time::sleep(Duration::from_secs(6)).await;
        blocker.rollback().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), opening)
            .await
            .expect("bootstrap retry is bounded")
            .unwrap()
            .expect("transient migration contention must recover");
        let applied: Option<String> =
            sqlx::query_scalar("select definition_hash from borg_session_schema where id = 1")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(applied.is_some());
        drop(store);
        scratch.discard().await;
    }

    #[tokio::test]
    async fn schema_bootstrap_is_idempotent_and_reports_health() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let store = PostgresSessionStore::connect_with_pool_size(&url, 4)
            .await
            .expect("connect and bootstrap");
        assert!(
            store.has_current_schema().await.expect("schema version"),
            "bootstrap must record the current schema version"
        );

        // Re-running bootstrap is what every process does on open.
        store.ensure_schema().await.expect("second bootstrap");
        store.validate_current_schema().await.expect("validate");
        assert!(store.has_current_schema().await.expect("schema version"));

        // The version row is constrained to exactly one row; a second
        // bootstrap must update it rather than insert beside it.
        let rows: i64 = sqlx::query_scalar("select count(*) from borg_session_schema")
            .fetch_one(store.pool())
            .await
            .expect("count schema rows");
        assert_eq!(rows, 1, "schema marker must stay a single row");

        let health = store.health().await.expect("health");
        assert_eq!(health.integrity, "ok");
        assert!(health.integrity_checked);
        assert_eq!(health.projection_version, crate::SESSION_PROJECTION_VERSION);
        // The fixture may be synchronous or asynchronous: report which, but
        // don't mark a healthy async store unavailable.
        assert_eq!(
            health.durable_commits,
            matches!(
                health.commit_durability.as_str(),
                "on" | "local" | "remote_apply" | "remote_write"
            )
        );
        assert!(
            !health.commit_durability.is_empty(),
            "the setting behind the verdict must be reported for diagnosis"
        );

        let readiness = store.readiness().await.expect("readiness");
        assert_eq!(readiness.integrity, "not_checked");
        assert!(!readiness.integrity_checked);
        assert!(
            readiness.is_ready(),
            "a freshly bootstrapped journal must report ready: {readiness:?}"
        );
    }

    #[tokio::test]
    async fn every_schema_object_the_store_depends_on_exists() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let store = PostgresSessionStore::connect_with_pool_size(&url, 4)
            .await
            .expect("connect");
        for table in [
            "sessions",
            "session_events",
            "session_event_dicts",
            "session_live_state",
            "session_payloads",
            "session_event_search",
            "session_actions",
            "session_action_transitions",
        ] {
            let present: bool = sqlx::query_scalar("select to_regclass($1) is not null")
                .bind(table)
                .fetch_one(store.pool())
                .await
                .expect("table lookup");
            assert!(present, "missing table {table}");
        }

        // Every satellite tier must be present too: leaving one in SQLite
        // would keep its writers on that file's single write lock.
        for table in [
            "workspaces",
            "workspace_participants",
            "workspace_members",
            "workspace_events",
            "workspace_deliveries",
            "workspace_threads",
            "workspace_work_items",
            "workspace_work_claims",
            "workspace_work_dependencies",
            "workspace_presence_leases",
            "agent_instances",
            "autonomy_jobs",
            "autonomy_job_transitions",
            "autonomy_checkpoints",
            "plugin_state",
            "plugin_artifacts",
            "plugin_mutation_receipts",
            "receipt_records",
            "receipt_transitions",
            "host_operation_queue",
        ] {
            let present: bool = sqlx::query_scalar("select to_regclass($1) is not null")
                .bind(table)
                .fetch_one(store.pool())
                .await
                .expect("table lookup");
            assert!(present, "missing satellite table {table}");
        }

        // The trigram index cannot be created without pg_trgm, so its presence
        // proves the extension bootstrap worked rather than silently skipping.
        let trigram_index: bool = sqlx::query_scalar(
            "select exists(select 1 from pg_indexes where indexname = 'idx_session_event_search_trgm')",
        )
        .fetch_one(store.pool())
        .await
        .expect("index lookup");
        assert!(trigram_index, "trigram search index is missing");
    }
}
