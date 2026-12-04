//! Workspace tier conformance.
//!
//! The workspace store carries the rules that decide who receives a message
//! and whether a retry is a duplicate. Those rules are asserted here against
//! the shipped backend.

use chrono::{Duration, Utc};
use uuid::Uuid;

#[cfg(test)]
use crate::session_store::postgres::PostgresSessionStore;
#[cfg(test)]
use crate::session_store::postgres::testing::{ScratchDatabase, test_url};
use crate::workspace::{
    Audience, DeliveryMode, DeliveryState, DirectoryInstance, Participant, ParticipantKind,
    PresenceLease, Thread, Workspace, WorkspaceEvent, WorkspaceEventKind, WorkspaceMembership,
    WorkspaceMessage, WorkspaceMessageBody, WorkspaceRole, WorkspaceStore,
};
#[cfg(test)]
use crate::workspace_postgres::PostgresWorkspaceStore;

#[cfg(test)]
struct Harness {
    name: &'static str,
    store: Box<dyn WorkspaceStore>,
    scratch: ScratchDatabase,
}

#[cfg(test)]
impl Harness {
    async fn discard(self) {
        self.scratch.discard().await;
    }
}

#[cfg(test)]
async fn harnesses() -> Vec<Harness> {
    let Some(url) = test_url() else {
        eprintln!("workspace conformance: skipping postgres, BORG_TEST_SESSIONS_URL is not set");
        return Vec::new();
    };
    let scratch = ScratchDatabase::create(&url).await;
    // The session store owns schema bootstrap for the whole database,
    // including the satellite tiers this store reads.
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
        .await
        .expect("bootstrap postgres schema");
    vec![Harness {
        name: "postgres",
        store: Box::new(PostgresWorkspaceStore::from_pool(session.pool().clone())),
        scratch,
    }]
}

fn participant(id: Uuid, name: &str) -> Participant {
    Participant {
        id,
        display_name: name.to_string(),
        kind: ParticipantKind::Agent,
        created_at: Utc::now(),
    }
}

fn message_event(
    workspace_id: Uuid,
    author_id: Uuid,
    text: &str,
    audience: Audience,
    idempotency_key: &str,
) -> WorkspaceEvent {
    WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id,
        sequence: 0,
        author_id,
        idempotency_key: idempotency_key.to_string(),
        created_at: Utc::now(),
        kind: WorkspaceEventKind::Message {
            message: WorkspaceMessage {
                id: Uuid::new_v4(),
                workspace_id,
                thread_id: None,
                reply_to_message_id: None,
                author_id,
                body: WorkspaceMessageBody {
                    text: text.to_string(),
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                },
                audience,
                created_at: Utc::now(),
            },
            mode: DeliveryMode::Notify,
        },
    }
}

/// A workspace with three members: an author and two others.
async fn workspace_with_members(store: &dyn WorkspaceStore) -> (Uuid, Uuid, Uuid, Uuid) {
    workspace_with_roles(store, [WorkspaceRole::Editor; 3]).await
}

/// A workspace whose author, second and third members hold `roles`.
async fn workspace_with_roles(
    store: &dyn WorkspaceStore,
    roles: [WorkspaceRole; 3],
) -> (Uuid, Uuid, Uuid, Uuid) {
    let workspace_id = Uuid::new_v4();
    let author = Uuid::new_v4();
    let second = Uuid::new_v4();
    let third = Uuid::new_v4();
    for (id, name) in [(author, "author"), (second, "second"), (third, "third")] {
        store
            .create_participant(participant(id, name))
            .await
            .expect("create participant");
    }
    store
        .create_workspace(Workspace {
            id: workspace_id,
            name: "conformance".to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("create workspace");
    for (id, role) in [author, second, third].into_iter().zip(roles) {
        store
            .add_member(WorkspaceMembership {
                workspace_id,
                participant_id: id,
                role,
                joined_at: Utc::now(),
            })
            .await
            .expect("add member");
    }
    (workspace_id, author, second, third)
}

pub async fn an_appended_message_is_sequenced_and_replayable_by_its_recipients(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, second, _third) = workspace_with_members(store).await;

    let event = store
        .append(message_event(
            workspace_id,
            author,
            "hello workspace",
            Audience::Workspace,
            "key-1",
        ))
        .await
        .expect("append");
    assert_eq!(event.sequence, 1, "[{name}] sequences start at one");

    // The author sees their own event; so does a recipient.
    assert_eq!(
        store
            .replay(workspace_id, author, 0, 50)
            .await
            .expect("replay")
            .len(),
        1,
        "[{name}] an author sees their own event"
    );
    assert_eq!(
        store
            .replay(workspace_id, second, 0, 50)
            .await
            .expect("replay")
            .len(),
        1,
        "[{name}] a recipient sees a delivered event"
    );

    // A non-member cannot replay at all.
    assert!(
        store
            .replay(workspace_id, Uuid::new_v4(), 0, 50)
            .await
            .is_err(),
        "[{name}] a non-member must not read a workspace"
    );

    let second_event = store
        .append(message_event(
            workspace_id,
            author,
            "second message",
            Audience::Workspace,
            "key-2",
        ))
        .await
        .expect("append");
    assert_eq!(second_event.sequence, 2, "[{name}]");
}

pub async fn an_idempotency_key_admits_once_and_rejects_a_changed_payload(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, _second, _third) = workspace_with_members(store).await;

    let event = message_event(
        workspace_id,
        author,
        "only once",
        Audience::Workspace,
        "shared-key",
    );
    let first = store.append(event.clone()).await.expect("append");
    // A retry of the same logical event returns the original rather than
    // admitting a duplicate.
    let retried = store.append(event).await.expect("retry");
    assert_eq!(first.sequence, retried.sequence, "[{name}]");
    assert_eq!(
        store
            .replay(workspace_id, author, 0, 50)
            .await
            .unwrap()
            .len(),
        1,
        "[{name}] a retry must not create a second event"
    );

    // The same key with different content is a caller bug, not a retry.
    let conflicting = message_event(
        workspace_id,
        author,
        "something else",
        Audience::Workspace,
        "shared-key",
    );
    assert!(store.append(conflicting).await.is_err(), "[{name}]");
}

pub async fn a_direct_audience_reaches_only_its_target(store: &dyn WorkspaceStore, name: &str) {
    let (workspace_id, author, second, third) = workspace_with_members(store).await;

    store
        .append(message_event(
            workspace_id,
            author,
            "for your eyes only",
            Audience::Direct {
                participant: second,
            },
            "direct-1",
        ))
        .await
        .expect("append");

    assert_eq!(
        store
            .deliveries_after(workspace_id, second, 0, 50)
            .await
            .unwrap()
            .len(),
        1,
        "[{name}] the target receives a direct message"
    );
    assert!(
        store
            .deliveries_after(workspace_id, third, 0, 50)
            .await
            .unwrap()
            .is_empty(),
        "[{name}] an uninvolved member must not receive a direct message"
    );
    assert!(
        store
            .replay(workspace_id, third, 0, 50)
            .await
            .unwrap()
            .is_empty(),
        "[{name}] a private audience must not leak through replay"
    );

    // An audience naming a non-member is refused outright.
    assert!(
        store
            .append(message_event(
                workspace_id,
                author,
                "to a stranger",
                Audience::Direct {
                    participant: Uuid::new_v4()
                },
                "direct-2",
            ))
            .await
            .is_err(),
        "[{name}]"
    );
    // So is an author who is not a member.
    assert!(
        store
            .append(message_event(
                workspace_id,
                Uuid::new_v4(),
                "from a stranger",
                Audience::Workspace,
                "direct-3",
            ))
            .await
            .is_err(),
        "[{name}]"
    );
}

pub async fn delivery_transitions_are_monotonic_and_count_attempts(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, second, _third) = workspace_with_members(store).await;
    let event = store
        .append(message_event(
            workspace_id,
            author,
            "deliver me",
            Audience::Workspace,
            "delivery-1",
        ))
        .await
        .expect("append");

    let delivered = store
        .transition_delivery(
            workspace_id,
            event.sequence,
            second,
            DeliveryState::Relayed,
            None,
        )
        .await
        .expect("relay");
    assert_eq!(delivered.state, DeliveryState::Relayed, "[{name}]");

    // Repeating the current state is a no-op rather than an error, so a
    // retrying relay is not punished.
    let repeated = store
        .transition_delivery(
            workspace_id,
            event.sequence,
            second,
            DeliveryState::Relayed,
            None,
        )
        .await
        .expect("repeat");
    assert_eq!(repeated.attempts, delivered.attempts, "[{name}]");

    // Going backwards is refused: delivery state only moves forward.
    assert!(
        store
            .transition_delivery(
                workspace_id,
                event.sequence,
                second,
                DeliveryState::Pending,
                None
            )
            .await
            .is_err(),
        "[{name}] a non-monotonic delivery transition must be refused"
    );

    let acknowledged = store
        .transition_delivery(
            workspace_id,
            event.sequence,
            second,
            DeliveryState::Acknowledged,
            None,
        )
        .await
        .expect("acknowledge");
    assert_eq!(acknowledged.state, DeliveryState::Acknowledged, "[{name}]");

    // A delivery that was never created cannot be transitioned.
    assert!(
        store
            .transition_delivery(
                workspace_id,
                event.sequence,
                Uuid::new_v4(),
                DeliveryState::Relayed,
                None
            )
            .await
            .is_err(),
        "[{name}]"
    );
}

pub async fn presence_leases_expire_and_exclude_non_members(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, second, _third) = workspace_with_members(store).await;

    store
        .acquire_presence_lease(PresenceLease {
            workspace_id,
            participant_id: author,
            client_id: Uuid::new_v4(),
            host_id: None,
            expires_at: Utc::now() + Duration::hours(1),
        })
        .await
        .expect("acquire");
    let active = store
        .active_presence(workspace_id, Utc::now())
        .await
        .expect("active");
    assert_eq!(active.len(), 1, "[{name}]");
    assert_eq!(active[0].participant_id, author, "[{name}]");

    // A lease that has already expired is not a lease.
    assert!(
        store
            .acquire_presence_lease(PresenceLease {
                workspace_id,
                participant_id: second,
                client_id: Uuid::new_v4(),
                host_id: None,
                expires_at: Utc::now() - Duration::minutes(1),
            })
            .await
            .is_err(),
        "[{name}]"
    );
    // Nor may a non-member hold presence in a workspace.
    assert!(
        store
            .acquire_presence_lease(PresenceLease {
                workspace_id,
                participant_id: Uuid::new_v4(),
                client_id: Uuid::new_v4(),
                host_id: None,
                expires_at: Utc::now() + Duration::hours(1),
            })
            .await
            .is_err(),
        "[{name}]"
    );

    // Reading presence in the future sweeps what has lapsed.
    assert!(
        store
            .active_presence(workspace_id, Utc::now() + Duration::hours(2))
            .await
            .expect("active")
            .is_empty(),
        "[{name}] an expired lease must not remain active"
    );
}

pub async fn the_shared_read_surface_answers_identically(store: &dyn WorkspaceStore, name: &str) {
    let (workspace_id, author, second, _third) = workspace_with_members(store).await;

    assert_eq!(
        store.workspace_name(workspace_id).await.expect("name"),
        Some("conformance".to_string()),
        "[{name}]"
    );
    assert_eq!(
        store.workspace_name(Uuid::new_v4()).await.expect("name"),
        None,
        "[{name}] an unknown workspace has no name"
    );

    let found = store
        .participant(author)
        .await
        .expect("participant")
        .expect("author exists");
    assert_eq!(found.id, author, "[{name}]");
    assert!(
        store
            .participant(Uuid::new_v4())
            .await
            .expect("participant")
            .is_none(),
        "[{name}]"
    );

    let roster = store
        .workspace_roster(workspace_id, author)
        .await
        .expect("roster");
    assert_eq!(roster.len(), 3, "[{name}]");
    // A roster is membership information, so a stranger may not read it.
    assert!(
        store
            .workspace_roster(workspace_id, Uuid::new_v4())
            .await
            .is_err(),
        "[{name}] a non-member must not read the roster"
    );

    let workspaces = store
        .list_workspaces_for_participant(second)
        .await
        .expect("workspaces");
    assert_eq!(workspaces.len(), 1, "[{name}]");
    assert_eq!(workspaces[0].id, workspace_id, "[{name}]");
    assert!(
        store
            .list_workspaces_for_participant(Uuid::new_v4())
            .await
            .expect("workspaces")
            .is_empty(),
        "[{name}]"
    );

    let event = store
        .append(message_event(
            workspace_id,
            author,
            "findable",
            Audience::Workspace,
            "read-surface-1",
        ))
        .await
        .expect("append");
    assert!(
        store.contains_message(event.id).await.expect("contains"),
        "[{name}] an appended message is findable by id"
    );
    assert!(
        !store
            .contains_message(Uuid::new_v4())
            .await
            .expect("contains"),
        "[{name}]"
    );
    assert!(
        store
            .contains_idempotent_event(workspace_id, author, "read-surface-1")
            .await
            .expect("idempotent"),
        "[{name}]"
    );
    assert!(
        !store
            .contains_idempotent_event(workspace_id, author, "never-used")
            .await
            .expect("idempotent"),
        "[{name}]"
    );

    // No session projection yet, so the replay watermark is zero rather
    // than an error: a fresh workspace replays from the beginning.
    assert_eq!(
        store
            .latest_projected_session_sequence(workspace_id, Uuid::new_v4())
            .await
            .expect("watermark"),
        0,
        "[{name}]"
    );
}

pub async fn workspace_provisioning_is_idempotent_and_direction_independent(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let workspace_id = Uuid::new_v4();
    let human = Uuid::new_v4();
    let agent = Uuid::new_v4();

    store
        .ensure_execution_workspace(workspace_id, "project", human, "Human", agent, "Agent")
        .await
        .expect("provision");
    // Relaunching the same session must refresh names, not duplicate
    // membership or fail on the existing workspace.
    store
        .ensure_execution_workspace(
            workspace_id,
            "project",
            human,
            "Human Renamed",
            agent,
            "Agent",
        )
        .await
        .expect("re-provision");

    let roster = store
        .workspace_roster(workspace_id, human)
        .await
        .expect("roster");
    assert_eq!(roster.len(), 2, "[{name}] membership must not duplicate");
    let human_entry = roster
        .iter()
        .find(|entry| entry.participant.id == human)
        .expect("human is a member");
    assert_eq!(
        human_entry.participant.display_name, "Human Renamed",
        "[{name}] a relaunch refreshes display names"
    );
    assert_eq!(human_entry.role, WorkspaceRole::Owner, "[{name}]");
    for (id, role) in [
        (human, WorkspaceRole::Contributor),
        (agent, WorkspaceRole::Viewer),
    ] {
        store
            .upsert_relay_roster_entry(
                workspace_id,
                store.participant(id).await.unwrap().unwrap(),
                role,
            )
            .await
            .unwrap();
    }
    store
        .ensure_execution_workspace(workspace_id, "project", human, "Human", agent, "Agent")
        .await
        .unwrap();
    let roles = store.workspace_roster(workspace_id, human).await.unwrap();
    assert_eq!(
        roles
            .iter()
            .find(|r| r.participant.id == human)
            .unwrap()
            .role,
        WorkspaceRole::Contributor
    );
    assert_eq!(
        roles
            .iter()
            .find(|r| r.participant.id == agent)
            .unwrap()
            .role,
        WorkspaceRole::Viewer
    );
    assert!(
        store
            .update_work_plan(workspace_id, agent, agent, "viewer-write".into(), 0, vec![])
            .await
            .is_err()
    );
    assert!(
        store
            .update_work_plan(
                workspace_id,
                human,
                agent,
                "contributor-directs".into(),
                0,
                vec![]
            )
            .await
            .is_err()
    );

    // A direct workspace is derived from the sorted participant pair, so
    // both directions must land on the same workspace rather than two.
    let forward = store
        .ensure_direct_workspace(human, agent)
        .await
        .expect("direct");
    let reverse = store
        .ensure_direct_workspace(agent, human)
        .await
        .expect("direct");
    assert_eq!(forward, reverse, "[{name}] direct workspaces are symmetric");
    assert!(
        store.ensure_direct_workspace(human, human).await.is_err(),
        "[{name}] a direct message needs two distinct participants"
    );
    assert!(
        store
            .ensure_direct_workspace(human, Uuid::new_v4())
            .await
            .is_err(),
        "[{name}] an unknown participant cannot be direct-messaged"
    );
}

pub async fn a_pending_message_is_listed_until_its_delivery_settles(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, second, _third) = workspace_with_members(store).await;

    let event = store
        .append(message_event(
            workspace_id,
            author,
            "please read me",
            Audience::Workspace,
            "pending-1",
        ))
        .await
        .expect("append");

    let pending = store
        .pending_message_events(workspace_id, second, 10)
        .await
        .expect("pending");
    assert_eq!(
        pending.len(),
        1,
        "[{name}] an undelivered message is pending"
    );
    assert_eq!(pending[0].0.id, event.id, "[{name}]");
    assert_eq!(pending[0].1.state, DeliveryState::Pending, "[{name}]");
    // The author is not a recipient of their own message.
    assert!(
        store
            .pending_message_events(workspace_id, author, 10)
            .await
            .expect("pending")
            .is_empty(),
        "[{name}]"
    );
    assert!(
        store
            .pending_message_events(workspace_id, second, 0)
            .await
            .expect("pending")
            .is_empty(),
        "[{name}] a zero limit asks for nothing"
    );

    // Every recipient's row is visible for the message, across workspaces.
    let deliveries = store
        .message_deliveries(event.id)
        .await
        .expect("deliveries");
    assert_eq!(deliveries.len(), 2, "[{name}]");
    assert!(
        deliveries
            .iter()
            .all(|delivery| delivery.workspace_id == workspace_id),
        "[{name}]"
    );

    // Pending cannot jump straight to acknowledged; it is admitted first.
    store
        .transition_delivery(
            workspace_id,
            event.sequence,
            second,
            DeliveryState::Admitted,
            None,
        )
        .await
        .expect("admit");
    store
        .transition_delivery(
            workspace_id,
            event.sequence,
            second,
            DeliveryState::Acknowledged,
            None,
        )
        .await
        .expect("acknowledge");
    assert!(
        store
            .pending_message_events(workspace_id, second, 10)
            .await
            .expect("pending")
            .is_empty(),
        "[{name}] a settled delivery stops being pending"
    );
}

pub async fn a_message_cannot_reference_a_thread_or_reply_outside_its_workspace(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, _second, _third) = workspace_with_members(store).await;
    let (other_workspace, other_author, _, _) = workspace_with_members(store).await;

    // A thread that belongs to a different workspace must not be usable as
    // a parent here, or a message grafts itself onto a conversation it is
    // not part of.
    let foreign_thread = Uuid::new_v4();
    store
        .create_thread(Thread {
            id: foreign_thread,
            workspace_id: other_workspace,
            title: "elsewhere".to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("create thread");

    let mut event = message_event(
        workspace_id,
        author,
        "grafted",
        Audience::Workspace,
        "reference-1",
    );
    if let WorkspaceEventKind::Message { message, .. } = &mut event.kind {
        message.thread_id = Some(foreign_thread);
    }
    assert!(
        store.append(event).await.is_err(),
        "[{name}] a thread from another workspace must be refused"
    );

    // Same for a reply target: the message being replied to has to exist
    // in this workspace.
    let elsewhere = store
        .append(message_event(
            other_workspace,
            other_author,
            "over here",
            Audience::Workspace,
            "reference-2",
        ))
        .await
        .expect("append elsewhere");
    let WorkspaceEventKind::Message {
        message: foreign, ..
    } = &elsewhere.kind
    else {
        panic!("[{name}] message expected");
    };
    let mut event = message_event(
        workspace_id,
        author,
        "replying across a boundary",
        Audience::Workspace,
        "reference-3",
    );
    if let WorkspaceEventKind::Message { message, .. } = &mut event.kind {
        message.reply_to_message_id = Some(foreign.id);
    }
    assert!(
        store.append(event).await.is_err(),
        "[{name}] a reply target from another workspace must be refused"
    );

    // A thread in this workspace is accepted, so the check is not simply
    // rejecting every reference.
    let local_thread = Uuid::new_v4();
    store
        .create_thread(Thread {
            id: local_thread,
            workspace_id,
            title: "here".to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("create thread");
    let mut event = message_event(
        workspace_id,
        author,
        "properly threaded",
        Audience::Workspace,
        "reference-4",
    );
    if let WorkspaceEventKind::Message { message, .. } = &mut event.kind {
        message.thread_id = Some(local_thread);
    }
    store.append(event).await.expect("local thread is valid");
}

pub async fn a_relay_message_lands_locally_without_local_reference_checks(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let recipient = Uuid::new_v4();
    let remote_author = Uuid::new_v4();
    store
        .create_participant(participant(recipient, "local"))
        .await
        .expect("create recipient");
    let workspace_id = Uuid::new_v4();

    let message = WorkspaceMessage {
        id: Uuid::new_v4(),
        workspace_id,
        // Cloud identities: neither exists locally, and that must not stop
        // the message from being delivered.
        thread_id: Some(Uuid::new_v4()),
        reply_to_message_id: Some(Uuid::new_v4()),
        author_id: remote_author,
        body: WorkspaceMessageBody {
            text: "from another installation".to_string(),
            mentions: Vec::new(),
            attachments: Vec::new(),
        },
        audience: Audience::Direct {
            participant: recipient,
        },
        created_at: Utc::now(),
    };
    let event = store
        .import_relay_message(
            message.clone(),
            "Remote Agent",
            recipient,
            DeliveryMode::Notify,
        )
        .await
        .expect("import relay message");
    assert_eq!(event.author_id, remote_author, "[{name}]");
    assert!(
        store.contains_message(event.id).await.expect("contains"),
        "[{name}] an imported relay message is durable locally"
    );

    // Re-importing the same message is a replay, not a second delivery.
    let repeated = store
        .import_relay_message(
            message.clone(),
            "Remote Agent",
            recipient,
            DeliveryMode::Notify,
        )
        .await
        .expect("re-import");
    assert_eq!(repeated.sequence, event.sequence, "[{name}]");

    // The guards still hold: a message whose audience disagrees with the
    // recipient it was delivered for is refused.
    let mut mismatched = message.clone();
    mismatched.id = Uuid::new_v4();
    mismatched.audience = Audience::Direct {
        participant: Uuid::new_v4(),
    };
    assert!(
        store
            .import_relay_message(mismatched, "Remote Agent", recipient, DeliveryMode::Notify)
            .await
            .is_err(),
        "[{name}] relay recipient mismatch must be refused"
    );
    let mut self_addressed = message;
    self_addressed.id = Uuid::new_v4();
    self_addressed.author_id = recipient;
    assert!(
        store
            .import_relay_message(
                self_addressed,
                "Remote Agent",
                recipient,
                DeliveryMode::Notify
            )
            .await
            .is_err(),
        "[{name}] a relay sender cannot be its own recipient"
    );
}

pub async fn a_relay_roster_entry_projects_only_onto_a_local_workspace(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let (workspace_id, author, _second, _third) = workspace_with_members(store).await;

    // Projecting onto a workspace this machine has never materialised
    // would be inventing membership rather than caching it.
    assert!(
        store
            .upsert_relay_roster_entry(
                Uuid::new_v4(),
                participant(Uuid::new_v4(), "cloud"),
                WorkspaceRole::Viewer,
            )
            .await
            .is_err(),
        "[{name}]"
    );

    let cloud = Uuid::new_v4();
    store
        .upsert_relay_roster_entry(
            workspace_id,
            participant(cloud, "Cloud"),
            WorkspaceRole::Viewer,
        )
        .await
        .expect("project roster");
    let roster = store
        .workspace_roster(workspace_id, author)
        .await
        .expect("roster");
    let entry = roster
        .iter()
        .find(|entry| entry.participant.id == cloud)
        .expect("projected participant is a member");
    assert_eq!(entry.role, WorkspaceRole::Viewer, "[{name}]");

    // Re-projecting updates the cached role rather than duplicating it.
    store
        .upsert_relay_roster_entry(
            workspace_id,
            participant(cloud, "Cloud"),
            WorkspaceRole::Editor,
        )
        .await
        .expect("re-project");
    let roster = store
        .workspace_roster(workspace_id, author)
        .await
        .expect("roster");
    assert_eq!(roster.len(), 4, "[{name}] re-projection must not duplicate");
    assert_eq!(
        roster
            .iter()
            .find(|entry| entry.participant.id == cloud)
            .expect("member")
            .role,
        WorkspaceRole::Editor,
        "[{name}]"
    );
}

/// A local instance is discoverable, tombstoned on exit, and revived on relaunch.
///
/// Discovery is how agents find each other, so a backend that disagreed here
/// would either hide live peers or advertise dead ones. The tombstone is the
/// subtle part: exiting must not DELETE the row, because the instance's
/// identity and last-known location stay useful to anyone holding a reference
/// to it -- it must stop being advertised while remaining retrievable.
pub async fn instance_discovery_tombstones_and_revives_identically(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let participant_id = Uuid::new_v4();
    store
        .create_participant(participant(participant_id, "worker"))
        .await
        .expect("participant");

    let cwd = std::path::Path::new("/tmp/borg-conformance-checkout");
    store
        .register_local_instance(participant_id, None, cwd, 4242)
        .await
        .unwrap_or_else(|error| panic!("[{name}] register: {error:#}"));

    let live = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list: {error:#}"));
    let found = live
        .iter()
        .find(|instance| instance.participant.id == participant_id)
        .unwrap_or_else(|| panic!("[{name}] a registered instance is discoverable"));
    assert_eq!(
        found.cwd.as_deref(),
        Some("/tmp/borg-conformance-checkout"),
        "[{name}] the launch directory distinguishes checkouts"
    );
    assert_eq!(found.pid, Some(4242), "[{name}]");
    assert!(
        found.seen_at.is_some(),
        "[{name}] a local registration records when it was seen"
    );

    let reaped = store
        .mark_local_instances_exited(&[participant_id])
        .await
        .unwrap_or_else(|error| panic!("[{name}] reap: {error:#}"));
    assert_eq!(reaped, 1, "[{name}] exactly the named instance is reaped");

    let advertised = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list after reap: {error:#}"));
    assert!(
        !advertised
            .iter()
            .any(|instance| instance.participant.id == participant_id),
        "[{name}] an exited instance is no longer advertised"
    );

    let including_exited = store
        .list_instances(true)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list incl. exited: {error:#}"));
    assert!(
        including_exited
            .iter()
            .any(|instance| instance.participant.id == participant_id),
        "[{name}] an exited instance is retained, not deleted"
    );

    // Relaunching the same participant clears the tombstone rather than
    // creating a second row.
    store
        .register_local_instance(participant_id, None, cwd, 5353)
        .await
        .unwrap_or_else(|error| panic!("[{name}] re-register: {error:#}"));
    let revived: Vec<_> = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list after revive: {error:#}"))
        .into_iter()
        .filter(|instance| instance.participant.id == participant_id)
        .collect();
    assert_eq!(
        revived.len(),
        1,
        "[{name}] relaunch revives the existing instance instead of duplicating it"
    );
    assert_eq!(
        revived[0].pid,
        Some(5353),
        "[{name}] the revived instance carries the new process"
    );

    // Reaping something already gone is a no-op, not an error: the reaper
    // races with ordinary exits and must be safe to run repeatedly.
    let again = store
        .mark_local_instances_exited(&[Uuid::new_v4()])
        .await
        .unwrap_or_else(|error| panic!("[{name}] reap unknown: {error:#}"));
    assert_eq!(
        again, 0,
        "[{name}] reaping an unknown instance changes nothing"
    );
}

/// Postgres is the only backend, so an unset or broken `BORG_TEST_SESSIONS_URL`
/// leaves `harnesses()` empty and every test above passes without asserting
/// anything. This is the guard that makes that vacuum visible instead of green.
/// A directory sync is how this installation learns about peers on other
/// machines, and it is the only source of their working directory and their
/// lifecycle state. Without those, a peer on another host carries no identity
/// and no liveness, and nothing here can retire it: the reap sweep observes
/// local rows only, so a stopped peer stays in the default listing for ever and
/// buries the instances that are actually running.
pub async fn a_directory_sync_identifies_instances_and_retires_stopped_ones(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let participant_id = Uuid::new_v4();
    let remote_host = Uuid::new_v4();
    store
        .create_participant(participant(participant_id, "remote peer"))
        .await
        .expect("participant");

    let sync = move |status: &'static str, cwd: &'static str| async move {
        store
            .upsert_directory_instances(&[DirectoryInstance {
                participant: participant(participant_id, "remote peer"),
                host_id: Some(remote_host),
                workspace_id: None,
                cwd: Some(str::to_string(cwd)),
                status: Some(str::to_string(status)),
            }])
            .await
    };

    sync("running", "/home/remote/checkout")
        .await
        .unwrap_or_else(|error| panic!("[{name}] directory sync: {error:#}"));

    let listed = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list: {error:#}"));
    let found = listed
        .iter()
        .find(|instance| instance.participant.id == participant_id)
        .unwrap_or_else(|| panic!("[{name}] a running directory peer is discoverable"));
    assert_eq!(
        found.cwd.as_deref(),
        Some("/home/remote/checkout"),
        "[{name}] the owning host working directory identifies the peer"
    );
    assert_eq!(
        found.status.as_deref(),
        Some("running"),
        "[{name}] the owning host lifecycle state is carried through"
    );

    // Stopped is the state that retires a peer: nothing on this
    // installation can reach it, and no local sweep will ever see it.
    sync("stopped", "/home/remote/checkout")
        .await
        .unwrap_or_else(|error| panic!("[{name}] stopped sync: {error:#}"));
    let advertised = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list: {error:#}"));
    assert!(
        !advertised
            .iter()
            .any(|instance| instance.participant.id == participant_id),
        "[{name}] a stopped peer leaves the default listing"
    );
    let history = store
        .list_instances(true)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list incl. exited: {error:#}"));
    assert!(
        history
            .iter()
            .any(|instance| instance.participant.id == participant_id
                && instance.status.as_deref() == Some("stopped")),
        "[{name}] the stopped peer is still readable as history"
    );

    // The shape that started this: one running peer on another host, buried
    // under a long history of stopped ones. Dead rows must not occupy the
    // default view in numbers that swamp it.
    for index in 0..40 {
        store
            .upsert_directory_instances(&[DirectoryInstance {
                participant: participant(Uuid::new_v4(), &format!("stopped peer {index}")),
                host_id: Some(remote_host),
                workspace_id: None,
                cwd: Some(str::to_string("/home/remote/checkout")),
                status: Some(str::to_string("stopped")),
            }])
            .await
            .unwrap_or_else(|error| panic!("[{name}] stopped peer: {error:#}"));
    }

    // A peer that starts again is advertised again.
    sync("ready", "/home/remote/checkout")
        .await
        .unwrap_or_else(|error| panic!("[{name}] revive sync: {error:#}"));
    let revived = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list: {error:#}"));
    assert!(
        revived
            .iter()
            .any(|instance| instance.participant.id == participant_id),
        "[{name}] a peer that is ready again is discoverable again"
    );
    assert_eq!(
        revived
            .iter()
            .filter(|instance| instance.status.as_deref() == Some("stopped"))
            .count(),
        0,
        "[{name}] forty stopped peers must not swamp the one that is running"
    );
    assert_eq!(
        revived
            .iter()
            .filter(|instance| instance.host_id == Some(remote_host))
            .count(),
        1,
        "[{name}] exactly the running peer on that host is advertised"
    );
    let history = store
        .list_instances(true)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list incl. exited: {error:#}"));
    assert_eq!(
        history
            .iter()
            .filter(|instance| instance.host_id == Some(remote_host))
            .count(),
        41,
        "[{name}] the stopped peers remain readable as history"
    );
}

/// A directory entry is a thin mirror of another host registry, and it usually
/// omits the workspace. Letting that empty field overwrite what local
/// registration knows is how a peer loses the one identity that makes it
/// recognisable in a listing.
pub async fn a_directory_entry_never_erases_a_locally_known_identity(
    store: &dyn WorkspaceStore,
    name: &str,
) {
    let participant_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    store
        .create_participant(participant(participant_id, "local peer"))
        .await
        .expect("participant");
    store
        .register_local_instance(
            participant_id,
            Some(workspace_id),
            std::path::Path::new("/home/local/checkout"),
            4242,
        )
        .await
        .unwrap_or_else(|error| panic!("[{name}] register: {error:#}"));

    store
        .upsert_directory_instances(&[DirectoryInstance {
            participant: participant(participant_id, "local peer"),
            host_id: Some(Uuid::new_v4()),
            workspace_id: None,
            cwd: None,
            status: Some(str::to_string("running")),
        }])
        .await
        .unwrap_or_else(|error| panic!("[{name}] directory sync: {error:#}"));

    let listed = store
        .list_instances(false)
        .await
        .unwrap_or_else(|error| panic!("[{name}] list: {error:#}"));
    let found = listed
        .iter()
        .find(|instance| instance.participant.id == participant_id)
        .unwrap_or_else(|| panic!("[{name}] the instance is still discoverable"));
    assert_eq!(
        found.workspace_id,
        Some(workspace_id),
        "[{name}] an omitted workspace in the mirror does not erase the local one"
    );
    assert_eq!(
        found.cwd.as_deref(),
        Some("/home/local/checkout"),
        "[{name}] the locally recorded launch directory survives the mirror"
    );
    assert_eq!(found.pid, Some(4242), "[{name}]");
    assert_eq!(
        found.status.as_deref(),
        Some("running"),
        "[{name}] the mirror still supplies the lifecycle state it is the only source of"
    );
}

#[tokio::test]
async fn postgres_coverage_follows_its_configuration() {
    let configured = test_url().is_some();
    let harnesses = harnesses().await;
    let names: Vec<&str> = harnesses.iter().map(|harness| harness.name).collect();
    assert_eq!(
        names.contains(&"postgres"),
        configured,
        "postgres coverage must follow BORG_TEST_SESSIONS_URL, got {names:?}"
    );
    for harness in harnesses {
        harness.discard().await;
    }
}

// Claim CAS must hold across concurrent transactions, not just sequential callers.
pub async fn concurrent_work_claims_have_exactly_one_winner(
    store: &dyn WorkspaceStore,
    _name: &str,
) {
    use crate::workspace::{AtomicWorkClaim, SharedWork};
    let (workspace_id, author, second, third) = workspace_with_members(store).await;
    let work_id = Uuid::new_v4();
    let event = |author_id, kind| WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id,
        sequence: 0,
        author_id,
        idempotency_key: Uuid::new_v4().to_string(),
        created_at: Utc::now(),
        kind,
    };
    store
        .append(event(
            author,
            WorkspaceEventKind::WorkCreated {
                work: SharedWork {
                    id: work_id,
                    title: "exclusive assignment".into(),
                    detail: None,
                    ..SharedWork::default()
                },
                mode: DeliveryMode::Notify,
            },
        ))
        .await
        .unwrap();
    let mut expected_claim_id = None;
    for _ in 0..8 {
        let claim = |claimant_id| {
            event(
                claimant_id,
                WorkspaceEventKind::WorkClaimed {
                    claim: AtomicWorkClaim {
                        work_id,
                        claimant_id,
                        expected_claim_id,
                    },
                    mode: DeliveryMode::Notify,
                },
            )
        };
        let (a, b, c) = tokio::join!(
            store.append(claim(author)),
            store.append(claim(second)),
            store.append(claim(third)),
        );
        let results = [a, b, c];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        for result in results {
            match result {
                Ok(winner) => expected_claim_id = Some(winner.id),
                Err(error) => assert!(
                    error.to_string().contains("atomic claim conflict"),
                    "{error:#}"
                ),
            }
        }
    }
    let replay = store.replay(workspace_id, author, 0, 50).await.unwrap();
    assert_eq!(replay.len(), 9, "losing claims must not be journaled");
}

// A stale whole-plan write must not discard a director's intervening assignment;
// omission at a current revision moves work to backlog without deleting history.
pub async fn work_plan_is_a_revision_checked_assignment_projection(
    store: &dyn WorkspaceStore,
    _name: &str,
) {
    use crate::workspace::{WorkPlanUpdate, WorkStatus};
    let (workspace, actor, director, _) = workspace_with_members(store).await;
    let updates = vec![WorkPlanUpdate {
        id: None,
        content: "kept work".into(),
        status: WorkStatus::Completed,
    }];
    let first = store
        .update_work_plan(
            workspace,
            actor,
            actor,
            "plan-create".into(),
            0,
            updates.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(
        store
            .update_work_plan(workspace, actor, actor, "plan-create".into(), 0, updates)
            .await
            .unwrap(),
        first
    );
    store
        .append(message_event(
            workspace,
            actor,
            "not a work mutation",
            Audience::Workspace,
            "chat",
        ))
        .await
        .unwrap();
    assert_eq!(
        store
            .work_items(workspace, actor, Some(actor))
            .await
            .unwrap()
            .revision,
        first.revision
    );
    let other = store
        .update_work_plan(
            workspace,
            director,
            director,
            "director-plan".into(),
            0,
            vec![WorkPlanUpdate {
                id: None,
                content: "new assignment".into(),
                status: WorkStatus::InProgress,
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .work_items(workspace, actor, Some(actor))
            .await
            .unwrap()
            .revision,
        first.revision,
        "another agent plan does not invalidate this plan"
    );
    let task = &other.items[0];
    store
        .assign_work(
            workspace,
            director,
            task.work.id,
            Some(actor),
            task.assignment_id,
            "assign".into(),
        )
        .await
        .unwrap();
    let empty_director = store
        .work_items(workspace, director, Some(director))
        .await
        .unwrap();
    assert!(empty_director.items.is_empty());
    assert!(
        empty_director.revision > other.revision,
        "reassignment advances the now-empty old owner plan"
    );
    let conflict = store
        .update_work_plan(
            workspace,
            actor,
            actor,
            "stale".into(),
            first.revision,
            vec![],
        )
        .await
        .unwrap_err()
        .to_string();
    let current = store
        .work_items(workspace, actor, Some(actor))
        .await
        .unwrap();
    assert!(conflict.contains(&format!("expected {}", first.revision)));
    assert!(conflict.contains(&format!("current {}", current.revision)));
    assert_eq!(current.items.len(), 2);
    let cleared = store
        .update_work_plan(
            workspace,
            actor,
            actor,
            "clear".into(),
            current.revision,
            vec![],
        )
        .await
        .unwrap();
    assert!(cleared.items.is_empty());
    assert!(
        cleared.revision > current.revision,
        "empty plan retains unassignment revision"
    );
    let all = store.work_items(workspace, actor, None).await.unwrap();
    assert_eq!(all.items.len(), 2);
    assert!(all.items.iter().all(|item| item.work.assignee_id.is_none()));
    assert_eq!(
        all.items
            .iter()
            .find(|item| item.work.id == first.items[0].work.id)
            .unwrap()
            .work
            .status,
        WorkStatus::Completed
    );
    assert_eq!(
        all.items
            .iter()
            .find(|item| item.work.id == task.work.id)
            .unwrap()
            .work
            .status,
        WorkStatus::Pending
    );
    let current = store
        .work_items(workspace, actor, Some(actor))
        .await
        .unwrap();
    let parallel = store
        .update_work_plan(
            workspace,
            actor,
            actor,
            "parallel-work".into(),
            current.revision,
            vec![
                WorkPlanUpdate {
                    id: None,
                    content: "build".into(),
                    status: WorkStatus::InProgress,
                },
                WorkPlanUpdate {
                    id: None,
                    content: "review".into(),
                    status: WorkStatus::InProgress,
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(parallel.items.len(), 2);
    assert!(
        parallel
            .items
            .iter()
            .all(|item| item.work.status == WorkStatus::InProgress)
    );
    assert_eq!(
        store
            .work_items(workspace, actor, Some(actor))
            .await
            .unwrap(),
        parallel
    );
}

// Import is once-only even for an empty plan, and a restart cannot resurrect
// legacy content after authoritative work has been reassigned or removed.
pub async fn legacy_plans_migrate_once_and_preserve_work_identity(
    store: &dyn WorkspaceStore,
    _name: &str,
) {
    use crate::workspace::WorkStatus;
    let (workspace, actor, director, viewer) = workspace_with_roles(
        store,
        [
            WorkspaceRole::Editor,
            WorkspaceRole::Editor,
            WorkspaceRole::Viewer,
        ],
    )
    .await;
    let source = Uuid::new_v4();
    let id = Uuid::new_v4();
    let legacy = vec![crate::PlanItem {
        id,
        content: "old plan".into(),
        status: WorkStatus::Blocked,
    }];
    let first = store
        .ensure_legacy_plan_migrated(workspace, director, actor, source, legacy.clone())
        .await
        .unwrap();
    assert_eq!(first.items[0].work.id, id);
    assert!(
        store
            .legacy_plan_migrated(workspace, viewer, source)
            .await
            .unwrap()
    );
    assert!(
        !store
            .legacy_plan_migrated(workspace, viewer, Uuid::new_v4())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .work_items(workspace, viewer, Some(actor))
            .await
            .unwrap(),
        first
    );
    assert!(
        store
            .legacy_plan_migrated(workspace, Uuid::new_v4(), source)
            .await
            .is_err()
    );

    store
        .update_work_plan(
            workspace,
            actor,
            actor,
            "clear-import".into(),
            first.revision,
            vec![],
        )
        .await
        .unwrap();
    assert!(
        store
            .ensure_legacy_plan_migrated(workspace, actor, actor, source, legacy.clone())
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let empty_source = Uuid::new_v4();
    store
        .ensure_legacy_plan_migrated(workspace, actor, actor, empty_source, vec![])
        .await
        .unwrap();
    assert!(
        store
            .ensure_legacy_plan_migrated(workspace, actor, actor, empty_source, legacy)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let all = store.work_items(workspace, actor, None).await.unwrap();
    assert_eq!(all.items.len(), 1);
}

pub async fn work_assignment_permissions_and_parent_cycles_are_enforced_by_store(
    store: &dyn WorkspaceStore,
    _name: &str,
) {
    use crate::workspace::{SharedWork, WorkPatch, WorkStatus};
    let (workspace, director, contributor, viewer) = workspace_with_roles(
        store,
        [
            WorkspaceRole::Editor,
            WorkspaceRole::Contributor,
            WorkspaceRole::Viewer,
        ],
    )
    .await;
    let id = Uuid::new_v4();
    let created = WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id: workspace,
        sequence: 0,
        author_id: director,
        idempotency_key: "backlog".into(),
        created_at: Utc::now(),
        kind: WorkspaceEventKind::WorkCreated {
            work: SharedWork {
                id,
                title: "backlog".into(),
                ..SharedWork::default()
            },
            mode: DeliveryMode::Notify,
        },
    };
    store.append(created).await.unwrap();
    let backlog = store
        .work_items(workspace, contributor, None)
        .await
        .unwrap()
        .items
        .remove(0);
    assert!(backlog.work.assignee_id.is_none());
    assert!(
        store
            .assign_work(
                workspace,
                viewer,
                id,
                Some(viewer),
                None,
                "viewer-claim".into()
            )
            .await
            .is_err()
    );
    let claimed = store
        .assign_work(
            workspace,
            contributor,
            id,
            Some(contributor),
            None,
            "self-claim".into(),
        )
        .await
        .unwrap();
    assert!(
        store
            .assign_work(
                workspace,
                contributor,
                id,
                Some(director),
                claimed.assignment_id,
                "foreign-assign".into()
            )
            .await
            .is_err()
    );
    let edited = store
        .update_work(
            workspace,
            contributor,
            id,
            claimed.revision,
            WorkPatch {
                status: Some(WorkStatus::AwaitingReview),
                blocked_reason: Some(Some("review needed".into())),
                ..WorkPatch::default()
            },
            "review-state".into(),
        )
        .await
        .unwrap();
    assert_eq!(edited.work.status, WorkStatus::AwaitingReview);
    assert!(
        store
            .update_work(
                workspace,
                contributor,
                id,
                edited.revision,
                WorkPatch {
                    parent_id: Some(Some(id)),
                    ..WorkPatch::default()
                },
                "cycle".into()
            )
            .await
            .is_err()
    );
    let moved = store
        .assign_work(
            workspace,
            director,
            id,
            Some(director),
            edited.assignment_id,
            "director-reassign".into(),
        )
        .await
        .unwrap();
    assert_eq!(moved.work.assignee_id, Some(director));
    assert!(
        store
            .update_work(
                workspace,
                contributor,
                id,
                moved.revision,
                WorkPatch {
                    title: Some("stolen".into()),
                    ..WorkPatch::default()
                },
                "not-owned".into()
            )
            .await
            .is_err()
    );
}

/// Plan reads run for every agent on every refresh. Queued behind the
/// workspace write lock they held pool connections until a whole team
/// session stalled, so a read must never wait for a writer.
#[tokio::test]
async fn work_plan_reads_do_not_wait_for_the_workspace_writer() {
    let Some(url) = test_url() else {
        return;
    };
    let scratch = ScratchDatabase::create(&url).await;
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
        .await
        .expect("bootstrap postgres schema");
    let store = PostgresWorkspaceStore::from_pool(session.pool().clone());
    let (workspace, actor, _, _) = workspace_with_members(&store).await;
    let mut writer = session.pool().begin().await.unwrap();
    sqlx::query("select id from workspaces where id = $1 for update")
        .bind(workspace.to_string())
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.work_items(workspace, actor, Some(actor)),
    )
    .await
    .expect("plan read waited for the workspace writer")
    .unwrap();
    writer.rollback().await.unwrap();
}

#[tokio::test]
async fn legacy_work_backfill_preserves_canonical_retries_and_claim_tokens() {
    use crate::workspace::{AtomicWorkClaim, SharedWork};
    for harness in harnesses().await {
        let store = harness.store.as_ref();
        let (workspace, actor, _, _) = workspace_with_members(store).await;
        let work_id = Uuid::new_v4();
        let old_work = serde_json::json!({"id": work_id, "title": "legacy work", "detail": null});
        let work: SharedWork = serde_json::from_value(old_work.clone()).unwrap();
        assert_eq!(serde_json::to_value(&work).unwrap(), old_work);
        let event = WorkspaceEvent {
            id: Uuid::new_v4(),
            workspace_id: workspace,
            sequence: 0,
            author_id: actor,
            idempotency_key: "legacy-create".into(),
            created_at: Utc::now(),
            kind: WorkspaceEventKind::WorkCreated {
                work,
                mode: DeliveryMode::Notify,
            },
        };
        let admitted = store.append(event.clone()).await.unwrap();
        let claim = store
            .append(WorkspaceEvent {
                id: Uuid::new_v4(),
                workspace_id: workspace,
                sequence: 0,
                author_id: actor,
                idempotency_key: "legacy-claim".into(),
                created_at: Utc::now(),
                kind: WorkspaceEventKind::WorkClaimed {
                    claim: AtomicWorkClaim {
                        work_id,
                        claimant_id: actor,
                        expected_claim_id: None,
                    },
                    mode: DeliveryMode::Notify,
                },
            })
            .await
            .unwrap();
        // Simulate pre-projection rows, leaving immutable legacy events intact.
        let pool = sqlx::PgPool::connect(&harness.scratch.url).await.unwrap();
        sqlx::query("update workspaces set work_projection_version=0,work_revision=0 where id=$1")
            .bind(workspace.to_string())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update workspace_work_items set item_json=null,updated_sequence=0 where workspace_id=$1").bind(workspace.to_string()).execute(&pool).await.unwrap();
        let restored = store.work_items(workspace, actor, None).await.unwrap();
        assert_eq!(restored.items.len(), 1);
        assert_eq!(restored.items[0].assignment_id, Some(claim.id));
        assert_eq!(restored.items[0].work.assignee_id, Some(actor));
        assert_eq!(store.append(event).await.unwrap(), admitted);
        let dependency_id = Uuid::new_v4();
        store
            .append(WorkspaceEvent {
                id: Uuid::new_v4(),
                workspace_id: workspace,
                sequence: 0,
                author_id: actor,
                idempotency_key: "legacy-dependency".into(),
                created_at: Utc::now(),
                kind: WorkspaceEventKind::WorkCreated {
                    work: SharedWork {
                        id: dependency_id,
                        title: "dependency".into(),
                        ..SharedWork::default()
                    },
                    mode: DeliveryMode::Notify,
                },
            })
            .await
            .unwrap();
        store
            .append(WorkspaceEvent {
                id: Uuid::new_v4(),
                workspace_id: workspace,
                sequence: 0,
                author_id: actor,
                idempotency_key: "legacy-edge".into(),
                created_at: Utc::now(),
                kind: WorkspaceEventKind::DependencyDeclared {
                    dependency: crate::WorkDependency {
                        work_id,
                        depends_on_work_id: dependency_id,
                    },
                    mode: DeliveryMode::Notify,
                },
            })
            .await
            .unwrap();
        let before_import = store
            .work_items(workspace, actor, Some(actor))
            .await
            .unwrap();
        let migrated = store
            .ensure_legacy_plan_migrated(
                workspace,
                actor,
                actor,
                Uuid::new_v4(),
                vec![crate::PlanItem {
                    id: work_id,
                    content: "stale legacy title".into(),
                    status: crate::WorkStatus::Completed,
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            migrated.items, before_import.items,
            "same-owner legacy reference keeps canonical metadata and claim token"
        );
        assert_eq!(
            store
                .work_items(workspace, actor, None)
                .await
                .unwrap()
                .items
                .len(),
            2,
            "migration must not duplicate shared work"
        );
        let edge_count: i64 = sqlx::query_scalar("select count(*) from workspace_work_dependencies where workspace_id=$1 and work_id=$2 and depends_on_work_id=$3").bind(workspace.to_string()).bind(work_id.to_string()).bind(dependency_id.to_string()).fetch_one(&pool).await.unwrap();
        assert_eq!(edge_count, 1);
        pool.close().await;
        harness.discard().await;
    }
}

/// One portable conformance case, run against a store under test.
pub type Case =
    for<'a> fn(&'a dyn WorkspaceStore, &'a str) -> futures::future::LocalBoxFuture<'a, ()>;

macro_rules! portable_cases {
    ($($case:ident),* $(,)?) => {
        /// The cases every `WorkspaceStore` must pass, so a store implemented
        /// outside this crate can run them against its own backend.
        pub const CASES: &[(&str, Case)] = &[$((stringify!($case), |store, name| Box::pin($case(store, name)))),*];

        #[cfg(test)]
        mod postgres {
            $(
                #[tokio::test]
                async fn $case() {
                    for harness in super::harnesses().await {
                        super::$case(harness.store.as_ref(), harness.name).await;
                        harness.discard().await;
                    }
                }
            )*
        }
    };
}

portable_cases!(
    an_appended_message_is_sequenced_and_replayable_by_its_recipients,
    an_idempotency_key_admits_once_and_rejects_a_changed_payload,
    a_direct_audience_reaches_only_its_target,
    delivery_transitions_are_monotonic_and_count_attempts,
    presence_leases_expire_and_exclude_non_members,
    the_shared_read_surface_answers_identically,
    workspace_provisioning_is_idempotent_and_direction_independent,
    a_pending_message_is_listed_until_its_delivery_settles,
    a_message_cannot_reference_a_thread_or_reply_outside_its_workspace,
    a_relay_message_lands_locally_without_local_reference_checks,
    a_relay_roster_entry_projects_only_onto_a_local_workspace,
    instance_discovery_tombstones_and_revives_identically,
    a_directory_sync_identifies_instances_and_retires_stopped_ones,
    a_directory_entry_never_erases_a_locally_known_identity,
    concurrent_work_claims_have_exactly_one_winner,
    work_plan_is_a_revision_checked_assignment_projection,
    legacy_plans_migrate_once_and_preserve_work_identity,
    work_assignment_permissions_and_parent_cycles_are_enforced_by_store,
);

#[cfg(test)]
#[tokio::test]
async fn large_team_concurrent_fanout_preserves_every_delivery() {
    let url = crate::session_store::postgres::testing::required_test_url();
    let scratch = ScratchDatabase::create(&url).await;
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 8)
        .await
        .expect("bootstrap scratch schema");
    let store = std::sync::Arc::new(PostgresWorkspaceStore::from_pool(session.pool().clone()));
    let (workspace, author, _, _) = workspace_with_members(store.as_ref()).await;
    for i in 0..80 {
        let id = Uuid::new_v4();
        store
            .create_participant(participant(id, &format!("worker-{i}")))
            .await
            .unwrap();
        store
            .add_member(WorkspaceMembership {
                workspace_id: workspace,
                participant_id: id,
                role: WorkspaceRole::Editor,
                joined_at: Utc::now(),
            })
            .await
            .unwrap();
    }
    let mut writes = tokio::task::JoinSet::new();
    for i in 0..16 {
        let store = store.clone();
        writes.spawn(async move {
            store
                .append(message_event(
                    workspace,
                    author,
                    "burst",
                    Audience::Workspace,
                    &format!("burst-{i}"),
                ))
                .await
                .expect("concurrent fanout")
        });
    }
    let mut sequences = std::collections::HashSet::new();
    while let Some(result) = writes.join_next().await {
        assert!(sequences.insert(result.unwrap().sequence));
    }
    assert_eq!(sequences.len(), 16);
    let deliveries: i64 =
        sqlx::query_scalar("select count(*) from workspace_deliveries where workspace_id=$1")
            .bind(workspace.to_string())
            .fetch_one(session.pool())
            .await
            .unwrap();
    // Authors replay their own events without a delivery row.
    assert_eq!(deliveries, 82 * 16);
    let replay = store.replay(workspace, author, 0, 50).await.unwrap();
    assert_eq!(replay.len(), 16);
    drop(store);
    session.pool().close().await;
    scratch.discard().await;
}

#[cfg(test)]
fn session_projection(workspace_id: Uuid, author_id: Uuid) -> WorkspaceEvent {
    let session_event_id = Uuid::new_v4();
    WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id,
        sequence: 0,
        author_id,
        idempotency_key: format!("session-{session_event_id}"),
        created_at: Utc::now(),
        kind: WorkspaceEventKind::SessionEvent {
            session_id: author_id,
            session_event_id,
            session_sequence: 1,
            mode: DeliveryMode::Notify,
        },
    }
}

#[cfg(test)]
async fn replayed_sequences(store: &dyn WorkspaceStore, workspace: Uuid, viewer: Uuid) -> Vec<u64> {
    store
        .replay(workspace, viewer, 0, 100)
        .await
        .expect("replay")
        .into_iter()
        .map(|event| event.sequence)
        .collect()
}

#[cfg(test)]
async fn delivery_count(pool: &sqlx::PgPool, workspace: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from workspace_deliveries where workspace_id = $1")
        .bind(workspace.to_string())
        .fetch_one(pool)
        .await
        .expect("count deliveries")
}

#[cfg(test)]
async fn join_late(store: &dyn WorkspaceStore, workspace: Uuid) -> Uuid {
    let late = Uuid::new_v4();
    store
        .create_participant(participant(late, "late"))
        .await
        .unwrap();
    store
        .add_member(WorkspaceMembership {
            workspace_id: workspace,
            participant_id: late,
            role: WorkspaceRole::Editor,
            joined_at: Utc::now(),
        })
        .await
        .unwrap();
    late
}

/// Workspace-wide events once wrote a delivery row per member that nothing
/// ever read for state; the table reached hundreds of millions of rows. They
/// must write none, while replay still shows them exactly to the members who
/// had joined, and messages keep their per-recipient rows and private
/// audience.
#[cfg(test)]
#[tokio::test]
async fn workspace_wide_events_write_no_deliveries_and_keep_their_audience() {
    let url = crate::session_store::postgres::testing::required_test_url();
    let scratch = ScratchDatabase::create(&url).await;
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
        .await
        .expect("bootstrap scratch schema");
    let store = PostgresWorkspaceStore::from_pool(session.pool().clone());
    let (workspace, author, second, third) = workspace_with_members(&store).await;

    store
        .append_session_event_batch(&[session_projection(workspace, author)])
        .await
        .expect("project session event");
    let direct = message_event(
        workspace,
        author,
        "for second only",
        Audience::Direct {
            participant: second,
        },
        "direct",
    );
    // Message reads are keyed by the event id.
    let message_id = direct.id;
    store.append(direct).await.expect("direct message");
    assert_eq!(
        delivery_count(session.pool(), workspace).await,
        1,
        "only the message has a delivery row"
    );
    assert_eq!(replayed_sequences(&store, workspace, author).await, [1, 2]);
    assert_eq!(replayed_sequences(&store, workspace, second).await, [1, 2]);
    assert_eq!(
        replayed_sequences(&store, workspace, third).await,
        [1],
        "a private audience must not leak through replay"
    );

    // A member who joins later sees workspace-wide events from then on only.
    let late = join_late(&store, workspace).await;
    assert!(replayed_sequences(&store, workspace, late).await.is_empty());
    store
        .append_session_event_batch(&[session_projection(workspace, second)])
        .await
        .expect("project session event");
    assert_eq!(replayed_sequences(&store, workspace, late).await, [3]);
    assert_eq!(replayed_sequences(&store, workspace, third).await, [1, 3]);
    assert_eq!(delivery_count(session.pool(), workspace).await, 1);

    // Message delivery state is still tracked per recipient.
    let admitted = store
        .transition_message_delivery(workspace, message_id, second, DeliveryState::Admitted, None)
        .await
        .unwrap()
        .expect("second was addressed");
    assert_eq!(admitted.state, DeliveryState::Admitted);
    assert!(
        store
            .transition_message_delivery(
                workspace,
                message_id,
                third,
                DeliveryState::Admitted,
                None
            )
            .await
            .unwrap()
            .is_none(),
        "an unaddressed member has no delivery to transition"
    );
    assert!(
        store
            .pending_message_events(workspace, second, 10)
            .await
            .unwrap()
            .is_empty()
    );
    drop(store);
    session.pool().close().await;
    scratch.discard().await;
}

/// Older releases left a delivery row per member per workspace-wide event.
/// The schema must derive each member's `joined_sequence` from them before
/// they go, and both removal paths must delete exactly those rows -- the
/// online prune resuming from its recorded progress -- without changing what
/// anyone can replay or touching message delivery state.
#[cfg(test)]
#[tokio::test]
async fn legacy_delivery_rows_convert_then_prune_resumably_or_reclaim() {
    let url = crate::session_store::postgres::testing::required_test_url();
    let scratch = ScratchDatabase::create(&url).await;
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
        .await
        .expect("bootstrap scratch schema");
    let pool = session.pool().clone();
    let store = PostgresWorkspaceStore::from_pool(pool.clone());
    let (workspace, author, second, third) = workspace_with_members(&store).await;
    store
        .append_session_event_batch(&[session_projection(workspace, author)])
        .await
        .unwrap();
    let broadcast = message_event(workspace, author, "hello", Audience::Workspace, "hello");
    let message_id = broadcast.id;
    store.append(broadcast).await.unwrap();
    let late = join_late(&store, workspace).await;
    store
        .append_session_event_batch(&[session_projection(workspace, second)])
        .await
        .unwrap();

    // What an older release stored: a pending row for every non-author member
    // of a workspace-wide event, and no joined_sequence at all.
    let legacy_rows = [
        (1_i64, second),
        (1, third),
        (3, author),
        (3, third),
        (3, late),
    ];
    let insert_legacy_rows = || async {
        for (sequence, recipient) in legacy_rows {
            sqlx::query(
                "insert into workspace_deliveries \
                 (workspace_id, sequence, recipient_id, mode, state) \
                 values ($1, $2, $3, '\"notify\"', '\"pending\"')",
            )
            .bind(workspace.to_string())
            .bind(sequence)
            .bind(recipient.to_string())
            .execute(&pool)
            .await
            .expect("insert legacy row");
        }
    };
    insert_legacy_rows().await;
    sqlx::query("update workspace_members set joined_sequence = null")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update borg_session_schema set definition_hash = null")
        .execute(&pool)
        .await
        .unwrap();
    session.ensure_schema().await.expect("schema backfill");

    let expected = [
        (author, vec![1, 2, 3]),
        (second, vec![1, 2, 3]),
        (third, vec![1, 2, 3]),
        (late, vec![3]),
    ];
    let assert_visibility = |stage: &'static str| {
        let store = &store;
        let expected = &expected;
        async move {
            for (viewer, sequences) in expected {
                assert_eq!(
                    &replayed_sequences(store, workspace, *viewer).await,
                    sequences,
                    "{stage}: visibility changed"
                );
            }
        }
    };
    assert_visibility("after backfill").await;

    let report = session.delivery_storage_report().await.unwrap();
    assert_eq!(report.message_deliveries, 2);
    assert_eq!(report.members_missing_joined_sequence, 0);
    assert_eq!(delivery_count(&pool, workspace).await, 7);

    // An interrupted prune that committed its first one-event batch.
    sqlx::query("delete from workspace_deliveries where workspace_id = $1 and sequence = 1")
        .bind(workspace.to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into workspace_delivery_prune_progress (workspace_id, through_sequence) \
         values ($1, 1)",
    )
    .bind(workspace.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let resumed = session.prune_legacy_deliveries(1, |_| {}).await.unwrap();
    assert_eq!(resumed.batches, 2, "resumes after the committed batch");
    assert_eq!(resumed.deleted_rows, 3);
    assert_eq!(delivery_count(&pool, workspace).await, 2);
    assert_visibility("after prune").await;
    let again = session.prune_legacy_deliveries(1, |_| {}).await.unwrap();
    assert_eq!((again.batches, again.deleted_rows), (0, 0));

    // The offline path reaches the same end state in one truncation and
    // keeps message delivery state.
    insert_legacy_rows().await;
    store
        .transition_message_delivery(workspace, message_id, third, DeliveryState::Admitted, None)
        .await
        .unwrap()
        .expect("third was addressed");
    let reclaimed = session.reclaim_delivery_storage(5).await.unwrap();
    assert_eq!(reclaimed.kept_rows, 2);
    assert_eq!(delivery_count(&pool, workspace).await, 2);
    let states: Vec<(Uuid, DeliveryState)> = store
        .message_deliveries(message_id)
        .await
        .unwrap()
        .into_iter()
        .map(|delivery| (delivery.recipient_id, delivery.state))
        .collect();
    assert!(states.contains(&(third, DeliveryState::Admitted)));
    assert!(states.contains(&(second, DeliveryState::Pending)));
    assert_visibility("after reclaim").await;

    // A leftover scratch database is listed, but a dry run drops nothing.
    let leftover = ScratchDatabase::create(&url).await;
    let listed = session.stale_test_databases(false).await.unwrap();
    let entry = listed
        .iter()
        .find(|database| leftover.url.contains(&database.name))
        .expect("leftover scratch database is listed");
    assert!(!entry.in_use && !entry.dropped);
    leftover.discard().await;

    drop(store);
    pool.close().await;
    scratch.discard().await;
}

// A revision-only idle check must not deserialize the workspace, and a plan
// read must not deserialize another assignee's payload. A corrupt unrelated
// projection catches both regressions without relying on query instrumentation.
#[tokio::test]
async fn work_revision_and_assignee_reads_do_not_load_unrelated_items() {
    use crate::workspace::SharedWork;
    let (scratch, session) = crate::session_store::postgres::testing::session_store().await;
    let store = PostgresWorkspaceStore::from_pool(session.pool().clone());
    let (workspace, actor, other, _) = workspace_with_members(&store).await;
    let mut events = Vec::new();
    for assignee in [actor, other] {
        events.push(
            store
                .append(WorkspaceEvent {
                    id: Uuid::new_v4(),
                    workspace_id: workspace,
                    sequence: 0,
                    author_id: actor,
                    idempotency_key: assignee.to_string(),
                    created_at: Utc::now(),
                    kind: WorkspaceEventKind::WorkCreated {
                        work: SharedWork {
                            id: Uuid::new_v4(),
                            title: "assigned work".into(),
                            assignee_id: Some(assignee),
                            ..SharedWork::default()
                        },
                        mode: DeliveryMode::Notify,
                    },
                })
                .await
                .unwrap(),
        );
    }
    let revision = events.last().unwrap().sequence;
    assert_eq!(
        store.work_revision(workspace, actor).await.unwrap(),
        revision
    );
    assert!(
        store
            .work_revision(workspace, Uuid::new_v4())
            .await
            .is_err()
    );
    // A pre-v2 workspace must still derive the revision from canonical work
    // events rather than trusting its not-yet-backfilled revision column.
    sqlx::query("update workspaces set work_projection_version=0,work_revision=0 where id=$1")
        .bind(workspace.to_string())
        .execute(session.pool())
        .await
        .unwrap();
    assert_eq!(
        store.work_revision(workspace, actor).await.unwrap(),
        revision
    );
    sqlx::query("update workspaces set work_projection_version=2,work_revision=$2 where id=$1")
        .bind(workspace.to_string())
        .bind(i64::try_from(revision).unwrap())
        .execute(session.pool())
        .await
        .unwrap();
    sqlx::query("update workspace_work_items set item_json=$2 where workspace_id=$1 and item_json::jsonb #>> '{work,assignee_id}'=$3")
        .bind(workspace.to_string())
        .bind(serde_json::json!({"work": {"assignee_id": other}}).to_string())
        .bind(other.to_string()).execute(session.pool()).await.unwrap();
    assert_eq!(
        store.work_revision(workspace, actor).await.unwrap(),
        revision
    );
    let own = store
        .work_items(workspace, actor, Some(actor))
        .await
        .unwrap();
    assert_eq!(own.items.len(), 1);
    assert_eq!(own.items[0].work.assignee_id, Some(actor));
    assert!(store.work_items(workspace, actor, None).await.is_err());
    // Table locks prove the hot revision path does not read either payload
    // table, including after an unrelated message advances workspace sequence.
    store
        .append(message_event(
            workspace,
            actor,
            "not work",
            Audience::Workspace,
            "revision-message",
        ))
        .await
        .unwrap();
    let mut blocker = session.pool().begin().await.unwrap();
    sqlx::query("lock table workspace_work_items, workspace_events in access exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.work_revision(workspace, actor)
        )
        .await
        .expect("idle revision check read full work payloads")
        .unwrap(),
        revision
    );
    blocker.rollback().await.unwrap();
    drop(store);
    drop(session);
    scratch.discard().await;
}

// Work written through an independent pool must wake all actor subscribers,
// while messages/rolled-back transactions must not. The subscription call
// itself is the LISTEN barrier: no timing sleeps are needed before the write.
#[tokio::test]
async fn work_changes_are_commit_coupled_cross_pool_and_shared_by_actors() {
    use crate::{SessionStore, workspace::SharedWork};
    use std::time::Duration;
    let (scratch, session) = crate::session_store::postgres::testing::session_store().await;
    let store = session.workspace_store().await.unwrap().unwrap();
    let same = session.clone().workspace_store().await.unwrap().unwrap();
    assert!(std::sync::Arc::ptr_eq(&store, &same));
    let (workspace, actor, _, _) = workspace_with_members(store.as_ref()).await;
    let writer_pool = sqlx::PgPool::connect(&scratch.url).await.unwrap();
    let writer = PostgresWorkspaceStore::from_pool(writer_pool.clone());
    let mut first = store.subscribe_work_changes().await.unwrap().unwrap();
    let mut second = same.subscribe_work_changes().await.unwrap().unwrap();
    let mut messages = same.subscribe_message_changes().await.unwrap().unwrap();
    let listeners: i64 = sqlx::query_scalar("select count(*) from pg_stat_activity where datname=current_database() and query like 'LISTEN %borg_workspace_work_committed%'")
        .fetch_one(&writer_pool).await.unwrap();
    assert_eq!(listeners, 1, "actors must share one LISTEN connection");
    let event = WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id: workspace,
        sequence: 0,
        author_id: actor,
        idempotency_key: "cross-pool-work".into(),
        created_at: Utc::now(),
        kind: WorkspaceEventKind::WorkCreated {
            work: SharedWork {
                id: Uuid::new_v4(),
                title: "cross-pool work".into(),
                ..SharedWork::default()
            },
            mode: DeliveryMode::Notify,
        },
    };
    let appended = writer.append(event.clone()).await.unwrap();
    for receiver in [&mut first, &mut second] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap(),
            workspace
        );
    }
    assert_eq!(
        store.work_revision(workspace, actor).await.unwrap(),
        appended.sequence
    );
    assert!(matches!(
        messages.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    writer.append(event).await.unwrap(); // Idempotent retry is not a new commit.
    writer
        .append(message_event(
            workspace,
            actor,
            "message only",
            Audience::Workspace,
            "no-work-wake",
        ))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), messages.recv())
            .await
            .unwrap()
            .unwrap(),
        workspace
    );
    let mut rollback = writer_pool.begin().await.unwrap();
    sqlx::query("select pg_notify('borg_workspace_work_committed',$1)")
        .bind(workspace.to_string())
        .execute(&mut *rollback)
        .await
        .unwrap();
    rollback.rollback().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), first.recv())
            .await
            .is_err()
    );
    // Disconnect only the listener in this test's UUID-named scratch DB. No
    // production server or process is restarted; reconnect must invalidate all.
    sqlx::query("select pg_terminate_backend(pid) from pg_stat_activity where datname=current_database() and query like 'LISTEN %borg_workspace_work_committed%'")
        .execute(&writer_pool).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), first.recv())
            .await
            .unwrap()
            .unwrap(),
        Uuid::nil()
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), second.recv())
            .await
            .unwrap()
            .unwrap(),
        Uuid::nil()
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), messages.recv())
            .await
            .unwrap()
            .unwrap(),
        Uuid::nil()
    );
    sqlx::query("select pg_notify('borg_workspace_work_committed',$1)")
        .bind(workspace.to_string())
        .execute(&writer_pool)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), first.recv())
            .await
            .unwrap()
            .unwrap(),
        workspace
    );
    drop((store, same, writer, session));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), first.recv())
            .await
            .unwrap(),
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), messages.recv())
            .await
            .unwrap(),
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    drop((first, second, messages));
    writer_pool.close().await;
    scratch.discard().await;
}

// Rolling upgrades have old writers that persist revisions but know nothing
// about the new NOTIFY channel. A process-wide metadata check must wake all
// work consumers without also waking receipts or reading work-item payloads.
#[tokio::test]
async fn work_changes_recover_old_writers_without_notifications() {
    use std::time::Duration;
    let (scratch, session) = crate::session_store::postgres::testing::session_store().await;
    let store = PostgresWorkspaceStore::from_pool(session.pool().clone());
    let (workspace, _, _, _) = workspace_with_members(&store).await;
    let mut work = store.subscribe_work_changes().await.unwrap().unwrap();
    let mut messages = store.subscribe_message_changes().await.unwrap().unwrap();
    sqlx::query("update workspaces set work_revision=work_revision+1 where id=$1")
        .bind(workspace.to_string())
        .execute(session.pool())
        .await
        .unwrap();
    let mut blocker = session.pool().begin().await.unwrap();
    sqlx::query("lock table workspace_work_items, workspace_events in access exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), work.recv())
            .await
            .unwrap()
            .unwrap(),
        Uuid::nil()
    );
    assert!(matches!(
        messages.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), work.recv())
            .await
            .is_err(),
        "unchanged process-wide safety tick must not wake any actor"
    );
    blocker.rollback().await.unwrap();
    drop((work, messages, store, session));
    scratch.discard().await;
}

/// Pruning old session-event pointers must keep each session's newest one:
/// the projection resumes from that watermark, and losing it would make every
/// session re-project its whole journal into the workspace on next open.
#[cfg(test)]
#[tokio::test]
async fn pruning_session_pointers_keeps_the_projection_watermark_and_messages() {
    let url = crate::session_store::postgres::testing::required_test_url();
    let scratch = ScratchDatabase::create(&url).await;
    let session = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
        .await
        .expect("bootstrap scratch schema");
    let store = PostgresWorkspaceStore::from_pool(session.pool().clone());
    let (workspace, author, second, _) = workspace_with_members(&store).await;
    let old = Utc::now() - chrono::Duration::days(30);
    let pointer = |source: Uuid, sequence: u64| {
        let mut event = session_projection(workspace, source);
        event.created_at = old;
        if let WorkspaceEventKind::SessionEvent {
            session_sequence, ..
        } = &mut event.kind
        {
            *session_sequence = sequence;
        }
        event
    };
    store
        .append_session_event_batch(&[pointer(author, 1), pointer(author, 2), pointer(second, 1)])
        .await
        .unwrap();
    store
        .append(message_event(
            workspace,
            author,
            "kept",
            Audience::Workspace,
            "kept",
        ))
        .await
        .unwrap();
    store
        .append_session_event_batch(&[pointer(author, 3)])
        .await
        .unwrap();

    let deleted = session
        .prune_session_event_pointers(Utc::now() - chrono::Duration::days(7), |_, _, _| {})
        .await
        .unwrap();
    assert_eq!(deleted, 2);
    for (source, watermark) in [(author, 3), (second, 1)] {
        assert_eq!(
            store
                .latest_projected_session_sequence(workspace, source)
                .await
                .unwrap(),
            watermark
        );
    }
    let kinds: Vec<_> = store
        .replay(workspace, author, 0, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(kinds.len(), 3);
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, WorkspaceEventKind::Message { .. }))
    );
    drop(store);
    session.pool().close().await;
    scratch.discard().await;
}

#[tokio::test]
async fn postgres_workspace_append_survives_lock_timeout() {
    use crate::workspace::SharedWork;
    use std::time::Duration;

    let url = crate::session_store::postgres::testing::required_test_url();
    let scratch = crate::session_store::postgres::testing::ScratchDatabase::create(&url).await;
    let session = crate::session_store::postgres::PostgresSessionStore::connect_with_pool_size(
        &scratch.url,
        1,
    )
    .await
    .expect("connect");
    sqlx::query("set lock_timeout='50ms'")
        .execute(session.pool())
        .await
        .expect("short contention deadline");
    let store = std::sync::Arc::new(PostgresWorkspaceStore::from_pool(session.pool().clone()));
    let (workspace, actor, _, _) = workspace_with_members(store.as_ref()).await;

    let blocker = sqlx::PgPool::connect(&scratch.url).await.expect("blocker");
    let mut lock = blocker.begin().await.expect("lock tx");
    sqlx::query("select id from workspaces where id = $1 for update")
        .bind(workspace.to_string())
        .fetch_one(&mut *lock)
        .await
        .expect("hold workspace row");

    let event = WorkspaceEvent {
        id: Uuid::new_v4(),
        workspace_id: workspace,
        sequence: 0,
        author_id: actor,
        idempotency_key: "contended-work".into(),
        created_at: Utc::now(),
        kind: WorkspaceEventKind::WorkCreated {
            work: SharedWork {
                id: Uuid::new_v4(),
                title: "contended work".into(),
                ..SharedWork::default()
            },
            mode: DeliveryMode::Notify,
        },
    };
    let writer = store.clone();
    let mut task = tokio::spawn(async move { writer.append(event).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut task)
            .await
            .is_err(),
        "a rolled-back workspace lock timeout must remain retryable"
    );
    lock.rollback().await.expect("release workspace row");
    let committed = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("retry deadline")
        .expect("writer task")
        .expect("workspace append");
    assert_eq!(committed.idempotency_key, "contended-work");
    drop(store);
    session.pool().close().await;
    blocker.close().await;
    scratch.discard().await;
}
