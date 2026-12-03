use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tempfile::tempdir;
use tokio::sync::Notify;

use borg_provider::ProviderCallUsage;

use super::*;

/// How long a test waits for something that must happen. A hang guard, not a
/// latency budget: a positive wait returns as soon as the event arrives, and
/// the full suite runs in parallel on loaded machines where a session actor can
/// take seconds to start.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// A real, decodable PNG.
///
/// Image attachments are decoded before they reach a provider now, so a
/// fixture of `b"png"` is not a stand-in for a picture: it is exactly the
/// payload a provider answers with "does not represent a valid image". The
/// bytes have to be real for the test to mean anything.
/// The same PNG, as it is expected to arrive on the wire.
fn real_png_base64() -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(real_png_bytes())
}

fn real_png_bytes() -> Vec<u8> {
    let mut png = Vec::new();
    image::DynamicImage::new_rgba8(1, 1)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("png");
    png
}

#[tokio::test]
async fn speed_modes_are_exclusive_durable_and_model_scoped() {
    let probe = SpeedProbe::default();
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let mut journal = RuntimeSessionStore::new(Arc::clone(&store), Vec::new(), true);
    let (events, mut receiver) = mpsc::channel(16);
    let mut launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: Some(true),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    use crate::SessionConfigAction::{SetFast, SetProvider, SetUltrafast};
    for (action, fast, ultrafast) in [
        (SetUltrafast { enabled: true }, false, true),
        (SetFast { enabled: true }, true, false),
        (SetUltrafast { enabled: false }, false, false),
        (SetUltrafast { enabled: true }, false, true),
    ] {
        apply_session_config(
            &mut journal,
            &events,
            session_id,
            &mut launch,
            &probe,
            action,
        )
        .await
        .unwrap();
        assert_eq!(launch.fast, Some(fast));
        assert_eq!(launch.ultrafast, Some(ultrafast));
        let configuration = store
            .state(session_id)
            .await
            .unwrap()
            .configuration
            .unwrap();
        assert_eq!(
            (configuration.fast, configuration.ultrafast),
            (fast, ultrafast)
        );
        assert!(matches!(receiver.recv().await.unwrap().kind,
            SessionEventKind::SessionConfigured { fast: saved_fast, ultrafast: saved_ultrafast, .. }
                if (saved_fast, saved_ultrafast) == (fast, ultrafast)));
    }
    // A model without the selected tier drops it rather than carrying it to
    // fail at turn time, and publishes what the new model offers.
    let fast_only = crate::SpeedSupport {
        fast: true,
        ultrafast: false,
    };
    apply_session_config(
        &mut journal,
        &events,
        session_id,
        &mut launch,
        &probe,
        crate::SessionConfigAction::SetModel {
            model: "fast-only".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(launch.ultrafast, None);
    assert!(matches!(receiver.recv().await.unwrap().kind,
        SessionEventKind::SessionConfigured { ultrafast: false, speed_support, .. }
            if speed_support == fast_only));
    // A tier the model does not offer is refused before anything changes.
    let before = store.state(session_id).await.unwrap().configuration;
    assert!(
        apply_session_config(
            &mut journal,
            &events,
            session_id,
            &mut launch,
            &probe,
            SetUltrafast { enabled: true }
        )
        .await
        .is_err()
    );
    assert_eq!(launch.ultrafast, None);
    assert_eq!(store.state(session_id).await.unwrap().configuration, before);
    // An unrelated change while the provider cannot be asked keeps the
    // confirmed tiers and the selection.
    apply_session_config(
        &mut journal,
        &events,
        session_id,
        &mut launch,
        &probe,
        SetFast { enabled: true },
    )
    .await
    .unwrap();
    probe.failing.store(true, Ordering::SeqCst);
    apply_session_config(
        &mut journal,
        &events,
        session_id,
        &mut launch,
        &probe,
        crate::SessionConfigAction::SetEffort {
            effort: "high".into(),
        },
    )
    .await
    .unwrap();
    let configuration = store
        .state(session_id)
        .await
        .unwrap()
        .configuration
        .unwrap();
    assert!(configuration.fast);
    assert_eq!(configuration.speed_support, fast_only);
    apply_session_config(
        &mut journal,
        &events,
        session_id,
        &mut launch,
        &probe,
        SetProvider {
            provider: CodingProvider::Claude,
            model: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(launch.ultrafast, None);
    assert!(
        apply_session_config(
            &mut journal,
            &events,
            session_id,
            &mut launch,
            &probe,
            SetUltrafast { enabled: true }
        )
        .await
        .is_err()
    );
    let configuration = store
        .state(session_id)
        .await
        .unwrap()
        .configuration
        .unwrap();
    assert!(!configuration.ultrafast);
    let mut legacy = serde_json::to_value(configuration).unwrap();
    legacy.as_object_mut().unwrap().remove("ultrafast");
    legacy.as_object_mut().unwrap().remove("speed_support");
    let restored: crate::SessionConfiguration = serde_json::from_value(legacy).unwrap();
    assert!(!restored.ultrafast);
    assert_eq!(restored.speed_support, crate::SpeedSupport::default());
    scratch.discard().await;
}

/// Speed tiers by model name, standing in for the provider catalog.
#[derive(Default)]
struct SpeedProbe {
    failing: AtomicBool,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for SpeedProbe {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        unreachable!("configuration never runs a turn")
    }

    async fn speed_support(
        &self,
        _provider: CodingProvider,
        model: &str,
        _provider_context: Option<&crate::RuntimeProviderContext>,
    ) -> Result<crate::SpeedSupport> {
        anyhow::ensure!(!self.failing.load(Ordering::SeqCst), "catalog unavailable");
        Ok(crate::SpeedSupport {
            fast: true,
            ultrafast: model != "fast-only",
        })
    }
}

#[test]
fn fresh_replay_reattaches_images_the_model_never_finished_answering() {
    let dir = tempdir().unwrap();
    let image = |name: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, real_png_bytes()).unwrap();
        path
    };
    let (answered, steered, current) = (image("a.png"), image("b.png"), image("c.png"));
    let session_id = Uuid::new_v4();
    let prompt = |attachments: Vec<PathBuf>| {
        SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "look [Image 1]".to_string(),
                attachments,
                status: MessageStatus::Complete,
                delivery: None,
            },
        )
    };
    let completed = |error: Option<&str>| {
        SessionEvent::new(
            session_id,
            0,
            SessionEventKind::TurnCompleted {
                message_id: Uuid::new_v4(),
                provider_session_id: None,
                final_text: String::new(),
                error: error.map(str::to_string),
            },
        )
    };
    let events = [
        prompt(vec![answered]),
        completed(None),
        prompt(vec![steered.clone(), dir.path().join("deleted.png")]),
        completed(Some("turn interrupted")),
        prompt(vec![current.clone()]),
    ];
    assert_eq!(
        unanswered_prompt_attachments(&events, std::slice::from_ref(&current)),
        [steered]
    );
}

#[tokio::test]
async fn claude_to_native_replay_preserves_available_images_and_marks_omissions() {
    use borg_provider::provider::ModelMessage;

    let dir = tempdir().unwrap();
    let image = dir.path().join("available.png");
    std::fs::write(&image, real_png_bytes()).unwrap();
    let unsupported = dir.path().join("unsupported.txt");
    std::fs::write(&unsupported, b"text").unwrap();
    let oversized = dir.path().join("oversized.png");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(26 * 1024 * 1024)
        .unwrap();
    let attachments = vec![
        image,
        dir.path().join("missing.png"),
        unsupported,
        oversized,
    ];
    let session_id = Uuid::new_v4();
    let claude_turn = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id: claude_turn,
                actor: EventActor::User,
                text: "inspect these images".to_string(),
                attachments: attachments.clone(),
                status: MessageStatus::InProgress,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnStarted {
                message_id: claude_turn,
                provider: CodingProvider::Claude,
                model: Some("claude-opus-5-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id: claude_turn,
                actor: EventActor::User,
                text: "inspect these images".to_string(),
                attachments,
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::TurnCompleted {
                message_id: claude_turn,
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::TurnStarted {
                message_id: Uuid::new_v4(),
                provider: CodingProvider::Codex,
                model: Some("gpt-6-sol".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
    ];

    let replay =
        native_conversation_with_historical_images(&events, CodingProvider::Codex, dir.path())
            .await
            .unwrap();
    assert_eq!(replay.len(), 1);
    match &replay[0] {
        ModelMessage::User {
            content,
            attachments,
        } => {
            assert!(content.contains("[3 historical images not replayed]"));
            assert_eq!(attachments.len(), 1);
            assert_eq!(attachments[0].media_type, "image/png");
            assert_eq!(attachments[0].data_base64, real_png_base64());
        }
        other => panic!("expected replayed user image, got {other:?}"),
    }
}

#[tokio::test]
async fn failed_compaction_start_keeps_native_history_and_claude_images() {
    use borg_provider::provider::ModelMessage;

    let dir = tempdir().unwrap();
    let image = dir.path().join("screenshot.png");
    std::fs::write(&image, real_png_bytes()).unwrap();
    let session_id = Uuid::new_v4();
    let claude_turn = Uuid::new_v4();
    let native_turn = Uuid::new_v4();
    let event = |sequence, kind| SessionEvent::new(session_id, sequence, kind);
    let events = vec![
        event(
            1,
            SessionEventKind::Message {
                message_id: claude_turn,
                actor: EventActor::User,
                text: "inspect screenshot".into(),
                attachments: vec![image.clone()],
                status: MessageStatus::InProgress,
                delivery: None,
            },
        ),
        event(
            2,
            SessionEventKind::TurnStarted {
                message_id: claude_turn,
                provider: CodingProvider::Claude,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        event(
            3,
            SessionEventKind::TurnCompleted {
                message_id: claude_turn,
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ),
        event(
            4,
            SessionEventKind::TurnStarted {
                message_id: native_turn,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        event(
            5,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".into(),
                payload: serde_json::to_value(ModelMessage::user("native follow-up")).unwrap(),
            },
        ),
        event(
            6,
            SessionEventKind::TurnCompleted {
                message_id: native_turn,
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ),
        event(
            7,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".into(),
                payload: json!({"status": "started", "summary": "Compacting context…"}),
            },
        ),
        event(
            8,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction_failed".into(),
                payload: json!({"error": "provider unavailable"}),
            },
        ),
    ];

    let replay =
        native_conversation_with_historical_images(&events, CodingProvider::Codex, dir.path())
            .await
            .unwrap();
    assert_eq!(replay.len(), 2);
    match &replay[0] {
        ModelMessage::User {
            content,
            attachments,
        } => {
            assert_eq!(
                content,
                &crate::native_harness::native_user_message_content(
                    "inspect screenshot",
                    std::slice::from_ref(&image),
                )
            );
            assert_eq!(attachments.len(), 1);
            assert_eq!(attachments[0].data_base64, real_png_base64());
        }
        other => panic!("expected Claude image prompt, got {other:?}"),
    }
    assert!(
        matches!(&replay[1], ModelMessage::User { content, .. } if content == "native follow-up")
    );
}

#[tokio::test]
async fn failed_claude_turn_keeps_recent_images_in_its_interruption_record() {
    use borg_provider::provider::ModelMessage;

    let dir = tempdir().unwrap();
    let images = (0..5)
        .map(|index| {
            let path = dir.path().join(format!("image-{index}.png"));
            std::fs::write(&path, real_png_bytes()).unwrap();
            path
        })
        .collect::<Vec<_>>();
    let session_id = Uuid::new_v4();
    let claude_turn = Uuid::new_v4();
    let steer_id = Uuid::new_v4();
    let message = |sequence, message_id, text: &str, attachments| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: text.to_string(),
                attachments,
                status: MessageStatus::InProgress,
                delivery: None,
            },
        )
    };
    let events = vec![
        message(1, claude_turn, "inspect originals", images[..4].to_vec()),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnStarted {
                message_id: claude_turn,
                provider: CodingProvider::Claude,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        message(3, steer_id, "compare latest", images[4..].to_vec()),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::TurnCompleted {
                message_id: claude_turn,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("connection closed before message completed".to_string()),
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::TurnStarted {
                message_id: Uuid::new_v4(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
    ];

    let replay =
        native_conversation_with_historical_images(&events, CodingProvider::Codex, dir.path())
            .await
            .unwrap();
    assert_eq!(replay.len(), 1);
    match &replay[0] {
        ModelMessage::User {
            content,
            attachments,
        } => {
            assert!(content.contains("completed actions must not be repeated"));
            assert!(content.contains("inspect originals"));
            assert!(content.contains("compare latest"));
            assert!(!content.contains("not replayed"));
            assert_eq!(attachments.len(), 5);
            assert_eq!(attachments[0].filename.as_deref(), Some("image-0.png"));
            assert_eq!(attachments[4].filename.as_deref(), Some("image-4.png"));
        }
        other => panic!("expected interrupted user record, got {other:?}"),
    }
}

#[test]
fn prompt_title_has_a_durable_fallback_for_attachment_only_messages() {
    assert_eq!(prompt_session_title("  \n"), "New conversation");
    assert_eq!(
        prompt_session_title("  **Plan this work**\nMore detail"),
        "Plan this work"
    );
}

#[test]
fn title_route_respects_scope_and_never_bills_titles_to_an_api_key() {
    use crate::ThreadTitleScope;
    let eligible = |launch: &LaunchSession, api_key: bool| title_route(launch, api_key).is_some();
    let mut launch: LaunchSession = serde_json::from_value(json!({
        "request_id": Uuid::new_v4(),
        "cwd": "/tmp",
        "provider": "claude",
        "model": null,
        "effort": null,
        "permission_mode": "auto",
        "name": null,
        "initial_prompt": null
    }))
    .unwrap();
    assert_eq!(
        launch.capabilities.thread_titles,
        ThreadTitleScope::SameProvider
    );
    launch.capabilities.provider_capabilities = vec![
        serde_json::from_value(json!({
            "provider": "codex",
            "installed": true,
            "version": null,
            "authenticated": true,
            "auth_detail": null,
            "can_spawn": true,
            "billing": "subscription"
        }))
        .unwrap(),
    ];
    assert!(
        !eligible(&launch, false),
        "Luna does not title Claude threads by default"
    );
    launch.capabilities.thread_titles = ThreadTitleScope::AllProviders;
    assert!(eligible(&launch, false));
    assert!(!eligible(&launch, true), "API keys cannot bill title turns");
    launch.capabilities.provider_capabilities[0].billing = Some(crate::BillingLane::ApiKey);
    assert!(!eligible(&launch, false));
    launch.capabilities.provider_capabilities[0].billing = Some(crate::BillingLane::Subscription);
    launch.capabilities.provider_capabilities[0].can_spawn = false;
    assert!(!eligible(&launch, false));
    launch.capabilities.provider_capabilities[0].can_spawn = true;
    launch.capabilities.runtime_provider_context = Some(crate::RuntimeProviderContext {
        persist_session: Some(false),
        ..Default::default()
    });
    assert!(
        !eligible(&launch, false),
        "controller access cannot use host credentials"
    );
    launch.capabilities.runtime_provider_context = None;
    launch.capabilities.thread_titles = ThreadTitleScope::Off;
    assert!(!eligible(&launch, false));
    launch.capabilities.thread_titles = ThreadTitleScope::SameProvider;
    launch.provider = CodingProvider::Codex;
    assert!(
        eligible(&launch, false),
        "Codex subscription is eligible by default"
    );
    launch.capabilities.title_model = Some("claude-haiku-5-5@low".into());
    assert!(
        !eligible(&launch, false),
        "a Claude title model does not see Codex threads by default"
    );
}

use crate::{
    AgentCompaction, AgentTurnResult, CodingProvider, LocalAgentTurnExecutor, PermissionMode,
    PostgresSessionStore,
};

/// Run the canonical session actor against a caller-owned Postgres store.
///
/// The path-based entry points are gone with the file-backed store: a filesystem
/// path no longer implies a store. Tests therefore own the store, and this
/// mirrors what the removed wrapper did around the writer lease so the call
/// sites keep reading as "run the actor over this journal".
async fn run_session_actor(
    lock_path: &std::path::Path,
    session_id: Uuid,
    launch: LaunchSession,
    commands: mpsc::Receiver<HostCommand>,
    events: mpsc::Sender<SessionEvent>,
    executor: Arc<dyn AgentTurnExecutor>,
    store: Arc<dyn SessionStore>,
) -> anyhow::Result<()> {
    let writer = SessionWriterLease::acquire(lock_path)?;
    let session_root = lock_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    run_agent_session_with_store_and_writer(
        session_root,
        session_id,
        launch,
        commands,
        events,
        executor,
        store,
        writer,
    )
    .await
}

type RecordedTurns = Arc<Mutex<Vec<(PathBuf, Option<serde_json::Value>)>>>;
type RecordedPromptTurns = Arc<Mutex<Vec<(String, Vec<PathBuf>)>>>;
type RecordedContextTurns = Arc<Mutex<Vec<(String, Option<String>)>>>;
type RecordedDurableResumeTurns = Arc<Mutex<Vec<(String, Option<String>, Option<String>, usize)>>>;
type RecordedProviderTurns =
    Arc<Mutex<Vec<(CodingProvider, Option<String>, Option<String>, String)>>>;
type RecordedCompactionTurns = Arc<Mutex<Vec<(CodingProvider, Option<String>, String)>>>;
type SeenConsultProvider = Arc<Mutex<Vec<(CodingProvider, Option<String>, String)>>>;

#[tokio::test]
async fn aborting_session_cancels_its_provider_turn_and_action_heartbeat() {
    struct PendingExecutor {
        started: Arc<Notify>,
        dropped: Arc<Notify>,
    }
    struct NotifyDrop(Arc<Notify>);
    impl Drop for NotifyDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for PendingExecutor {
        async fn execute(
            &self,
            _turn: AgentTurn,
            _events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            let _lifetime = NotifyDrop(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending().await
        }
    }
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let postgres = Arc::new(postgres);
    let store: Arc<dyn SessionStore> = postgres.clone();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (_commands, command_rx) = mpsc::channel(8);
    let (events, _event_rx) = mpsc::channel(128);
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let executor = Arc::new(PendingExecutor {
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    });
    let actor = tokio::spawn(async move {
        run_agent_session_with_store_and_writer(
            &root_path,
            session_id,
            LaunchSession {
                request_id: message_id,
                cwd: root_path.clone(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: Some("wait until cancelled".to_string()),
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: vec![],
                team_policy: None,
            },
            command_rx,
            events,
            executor,
            store,
            writer,
        )
        .await
    });
    tokio::time::timeout(EVENT_TIMEOUT, started.notified())
        .await
        .unwrap();
    let before = postgres
        .action(session_id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert!(before.lease_token.is_some());
    actor.abort();
    assert!(actor.await.unwrap_err().is_cancelled());
    tokio::time::timeout(EVENT_TIMEOUT, dropped.notified())
        .await
        .expect("aborting the actor must also drop its pending provider execution");
    assert!(
        SessionWriterLease::try_acquire(root.path().join(format!("{session_id}.lock")))
            .unwrap()
            .is_some()
    );
    tokio::time::sleep(Duration::from_secs(16)).await;
    let after = postgres
        .action(session_id, message_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.lease_heartbeat_at, before.lease_heartbeat_at,
        "an abandoned actor must not keep renewing its action lease"
    );
    let recovered = postgres
        .recover_expired_actions(session_id, Utc::now() + chrono::Duration::seconds(120), 8)
        .await
        .unwrap();
    assert!(
        recovered
            .iter()
            .any(|action| action.action_id == message_id)
    );
    scratch.discard().await;
}

#[tokio::test]
async fn session_generation_waits_on_silence_and_resumes_without_exposing_fragment_pulses() {
    struct FragmentExecutor {
        resume: Arc<Notify>,
        finish: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for FragmentExecutor {
        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            events
                .send(SessionEventKind::ProviderEvent {
                    provider: turn.provider,
                    kind: "action/preparing".into(),
                    payload: json!({"tool_call_id": "call", "label": "read file"}),
                })
                .await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            events
                .send(SessionEventKind::ReasoningDelta {
                    text: "unrelated output".into(),
                })
                .await?;
            self.resume.notified().await;
            events
                .send(SessionEventKind::ProviderEvent {
                    provider: turn.provider,
                    kind: "action/input_delta".into(),
                    payload: json!({"tool_call_id": "call"}),
                })
                .await?;
            self.finish.notified().await;
            events
                .send(SessionEventKind::ToolStarted {
                    tool_call_id: "call".into(),
                    name: "read_file".into(),
                    input: json!({}),
                    input_ref: None,
                    parent_tool_call_id: None,
                })
                .await?;
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "done".into(),
            })
        }
    }
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let resume = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let executor = Arc::new(FragmentExecutor {
        resume: resume.clone(),
        finish: finish.clone(),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &root.path().join("session.lock"),
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Claude,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: Some("test generation".into()),
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });
    let mut statuses = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = event_rx.recv().await {
            match event.kind {
                SessionEventKind::ProviderEvent { kind, payload, .. } => {
                    assert_ne!(
                        kind, "action/input_delta",
                        "fragment pulses are internal, not timeline rows"
                    );
                    if kind == "action/generation_status" {
                        assert_eq!(payload["label"], "read file");
                        let waiting = payload["waiting"].as_bool().unwrap();
                        statuses.push(waiting);
                        if waiting {
                            resume.notify_one();
                        } else {
                            finish.notify_one();
                        }
                    }
                }
                SessionEventKind::TurnCompleted { error, .. } => {
                    assert!(error.is_none());
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("session must publish waiting, immediate resumption and completion");
    assert_eq!(statuses, [true, false]);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, actor)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    scratch.discard().await;
}

fn subscription_prompt_ends_with(prompt: &str, text: &str) -> bool {
    let frame = format_subscription_frame(&format_subscription_actor_value(EventActor::User, text));
    prompt.ends_with(&frame)
}

#[tokio::test]
async fn generation_boundary_waits_for_a_busy_live_projection() {
    let session_id = Uuid::new_v4();
    let (events, mut receiver) = mpsc::channel(1);
    events
        .send(SessionEvent::new(
            session_id,
            1,
            SessionEventKind::ReasoningCompleted,
        ))
        .await
        .unwrap();
    let boundary = SessionEvent::new(
        session_id,
        0,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "action/preparing".to_string(),
            payload: serde_json::json!({"label": "", "tool_call_id": null}),
        },
    );
    let delivery = tokio::spawn(async move {
        deliver_recorded_event(
            &events,
            session_id,
            boundary,
            crate::EventPersistence::Ephemeral,
        )
        .await;
    });

    tokio::task::yield_now().await;
    assert!(matches!(
        receiver.recv().await.unwrap().kind,
        SessionEventKind::ReasoningCompleted
    ));
    delivery.await.unwrap();
    assert!(matches!(
        receiver.recv().await.unwrap().kind,
        SessionEventKind::ProviderEvent { ref kind, .. } if kind == "action/preparing"
    ));
}

#[test]
fn provider_event_batch_coalescing_preserves_text_and_boundaries() {
    let first_message_id = Uuid::new_v4();
    let second_message_id = Uuid::new_v4();
    let mut batch = Vec::new();
    for kind in [
        SessionEventKind::ReasoningDelta {
            text: "hel".to_string(),
        },
        SessionEventKind::ReasoningDelta {
            text: "lo".to_string(),
        },
        SessionEventKind::ReasoningDelta {
            text: "hello world".to_string(),
        },
        SessionEventKind::Message {
            message_id: first_message_id,
            actor: EventActor::Assistant,
            text: "draft".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: None,
        },
        SessionEventKind::Message {
            message_id: first_message_id,
            actor: EventActor::Assistant,
            text: "finished draft".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: None,
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Running,
            detail: Some("durable boundary".to_string()),
        },
        SessionEventKind::Message {
            message_id: second_message_id,
            actor: EventActor::Assistant,
            text: "next message".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: None,
        },
    ] {
        push_coalesced_provider_event(&mut batch, kind);
    }

    assert_eq!(batch.len(), 4);
    assert!(matches!(
        &batch[0],
        SessionEventKind::ReasoningDelta { text } if text == "hello world"
    ));
    assert!(matches!(
        &batch[1],
        SessionEventKind::Message { message_id, text, .. }
            if *message_id == first_message_id && text == "finished draft"
    ));
    assert!(matches!(batch[2], SessionEventKind::StatusChanged { .. }));
    assert!(matches!(
        &batch[3],
        SessionEventKind::Message { message_id, .. } if *message_id == second_message_id
    ));
}

async fn runtime_store(
    session_id: Uuid,
) -> (
    crate::session_store::postgres::testing::ScratchDatabase,
    Arc<dyn SessionStore>,
    RuntimeSessionStore,
) {
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let postgres = Arc::new(postgres);
    postgres.create_session(session_id).await.unwrap();
    let store: Arc<dyn SessionStore> = postgres;
    let runtime = RuntimeSessionStore::new(Arc::clone(&store), Vec::new(), true);
    (scratch, store, runtime)
}

#[tokio::test]
async fn accepted_steers_settle_in_fifo_order_when_acknowledgements_arrive_out_of_order() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (events, mut event_rx) = mpsc::channel(8);
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let steer = |message_id| {
        let admission = SteerAdmission::pending();
        assert!(admission.accept());
        PendingSteer {
            wake: false,
            prompt: QueuedPrompt {
                message_id,
                text: message_id.to_string(),
                actor: EventActor::User,
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
                visible: true,
                interrupt_batch: true,
                batch: Vec::new(),
            },
            admission,
            state: PendingSteerState::AwaitingAcknowledgement,
            acknowledgement_id: Uuid::new_v4(),
            attempt_boundary: 0,
        }
    };
    let mut pending_steers = VecDeque::from([steer(first_id), steer(second_id)]);

    pending_steers[1].state = PendingSteerState::Accepted;
    settle_accepted_steers(
        &mut journal,
        &events,
        session_id,
        &mut pending_steers,
        false,
        &mut HashMap::new(),
    )
    .await
    .unwrap();
    assert!(event_rx.try_recv().is_err());
    assert_eq!(pending_steers.len(), 2);

    pending_steers[0].state = PendingSteerState::Accepted;
    settle_accepted_steers(
        &mut journal,
        &events,
        session_id,
        &mut pending_steers,
        false,
        &mut HashMap::new(),
    )
    .await
    .unwrap();

    let mut settled = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let SessionEventKind::Message {
            message_id, status, ..
        } = event.kind
        {
            settled.push((message_id, status));
        }
    }
    assert_eq!(
        settled,
        [
            (first_id, MessageStatus::InProgress),
            (first_id, MessageStatus::Complete),
            (second_id, MessageStatus::InProgress),
            (second_id, MessageStatus::Complete),
        ]
    );
    assert!(pending_steers.is_empty());
    scratch.discard().await;
}

#[test]
fn structured_claude_result_terminations_classify_without_prose() {
    assert!(is_safe_automatic_retry_error(
        "Codex subscription response did not complete. Provider error: code=other, param=unknown. Provider terminal failure is retryable."
    ));
    for status in [500, 502, 503, 504, 529] {
        assert!(provider_error_is_transient_api_failure(&format!(
            "openrouter request failed with HTTP {status}: Provider returned error"
        )));
    }
    for status in [400, 401, 403, 404, 429, 5020] {
        assert!(!provider_error_is_transient_api_failure(&format!(
            "openrouter request failed with HTTP {status}: Provider returned error"
        )));
    }

    for status in [500, 502, 503, 504, 529] {
        assert!(is_safe_automatic_retry_error(&format!(
            "Codex subscription response did not complete. HTTP {status}. No billing fallback was attempted; no tools from this response were executed."
        )));
    }
    for status in [400, 401, 403, 404, 429] {
        assert!(!is_safe_automatic_retry_error(&format!(
            "Codex subscription response did not complete. HTTP {status}. No billing fallback was attempted; no tools from this response were executed."
        )));
    }

    assert!(is_safe_automatic_retry_error(
        r#"claude SDK error_during_execution: upstream failed "terminal_reason":"api_error" "status":529"#
    ));
    assert!(is_safe_automatic_retry_error(
        r#"claude SDK error_during_execution: gateway "terminal_reason":"api_error""#
    ));
    assert!(!is_safe_automatic_retry_error(
        r#"claude SDK error_during_execution: bad request "terminal_reason":"api_error" "status":400"#
    ));
    assert!(provider_error_is_usage_limited(
        r#"claude SDK error_during_execution: slow down "terminal_reason":"api_error" "status":429"#
    ));
    assert!(!is_safe_automatic_retry_error(
        "claude SDK error_max_turns: stopped"
    ));
}

#[tokio::test]
async fn claude_steers_stay_pending_input_until_the_cli_reports_consumption() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (events, mut event_rx) = mpsc::channel(16);
    let consumed_id = Uuid::new_v4();
    let leftover_id = Uuid::new_v4();
    let steer = |message_id| {
        let admission = SteerAdmission::pending();
        assert!(admission.accept());
        PendingSteer {
            wake: false,
            prompt: QueuedPrompt {
                message_id,
                text: message_id.to_string(),
                actor: EventActor::User,
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
                visible: true,
                interrupt_batch: true,
                batch: Vec::new(),
            },
            admission,
            state: PendingSteerState::Accepted,
            acknowledgement_id: Uuid::new_v4(),
            attempt_boundary: 0,
        }
    };
    let mut pending_steers = VecDeque::from([steer(consumed_id), steer(leftover_id)]);
    let mut awaiting = HashMap::new();
    settle_accepted_steers(
        &mut journal,
        &events,
        session_id,
        &mut pending_steers,
        true,
        &mut awaiting,
    )
    .await
    .unwrap();
    assert_eq!(awaiting.len(), 2, "deferred steers wait for consumption");

    // Unrelated lifecycle traffic (the original prompt's own command) is ignored.
    let lifecycle = |state: &str, message_id: Option<Uuid>| {
        let mut payload = serde_json::json!({"type": "command_lifecycle", "state": state});
        if let Some(message_id) = message_id {
            payload["client_user_message_id"] = serde_json::json!(message_id.to_string());
        }
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Claude,
            kind: "claude.command_lifecycle".to_string(),
            payload,
        }
    };
    complete_consumed_steers(
        &lifecycle("started", None),
        &mut awaiting,
        &mut journal,
        &events,
        session_id,
    )
    .await
    .unwrap();
    complete_consumed_steers(
        &lifecycle("queued", Some(consumed_id)),
        &mut awaiting,
        &mut journal,
        &events,
        session_id,
    )
    .await
    .unwrap();
    assert_eq!(awaiting.len(), 2);
    complete_consumed_steers(
        &lifecycle("started", Some(consumed_id)),
        &mut awaiting,
        &mut journal,
        &events,
        session_id,
    )
    .await
    .unwrap();
    assert_eq!(awaiting.len(), 1);
    flush_awaiting_steers(&mut awaiting, false, &mut journal, &events, session_id)
        .await
        .unwrap();
    assert!(awaiting.is_empty());

    let mut settled = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let SessionEventKind::Message {
            message_id, status, ..
        } = event.kind
        {
            settled.push((message_id, status));
        }
    }
    assert_eq!(
        settled,
        [
            (consumed_id, MessageStatus::InProgress),
            (leftover_id, MessageStatus::InProgress),
            (consumed_id, MessageStatus::Complete),
            (leftover_id, MessageStatus::Complete),
        ]
    );
    scratch.discard().await;
}

#[tokio::test]
async fn durable_session_events_project_once_into_the_bound_workspace() {
    let session_id = Uuid::new_v4();
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let binding = session_store
        .workspace_binding(session_id)
        .await
        .unwrap()
        .unwrap();
    let workspace_store = session_store.workspace_store().await.unwrap().unwrap();
    let human_id = crate::local_human_participant_id("Human");
    workspace_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "test workspace",
            human_id,
            "Human",
            binding.participant_id,
            "Agent",
        )
        .await
        .unwrap();
    let projection = WorkspaceProjection::new(
        workspace_store.clone(),
        binding.workspace_id,
        binding.participant_id,
        human_id,
        0,
        0,
    );
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());
    let message_id = Uuid::new_v4();
    workspace_store
        .append(WorkspaceEvent {
            id: message_id,
            workspace_id: binding.workspace_id,
            sequence: 0,
            author_id: human_id,
            idempotency_key: format!("test-team-message:{message_id}"),
            created_at: chrono::Utc::now(),
            kind: WorkspaceEventKind::Message {
                message: crate::WorkspaceMessage {
                    id: message_id,
                    workspace_id: binding.workspace_id,
                    thread_id: None,
                    reply_to_message_id: None,
                    author_id: human_id,
                    body: crate::WorkspaceMessageBody {
                        text: "coordinate this".to_string(),
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                    },
                    audience: crate::Audience::Direct {
                        participant: binding.participant_id,
                    },
                    created_at: chrono::Utc::now(),
                },
                mode: crate::DeliveryMode::Boundary,
            },
        })
        .await
        .unwrap();
    let queued = runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "coordinate this".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    let pending = workspace_store
        .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(pending[0].state, crate::DeliveryState::Pending);
    assert_eq!(pending[0].sequence, 1);
    drop(runtime);
    // A restarted actor reopens the durable session/workspace stores. The
    // queued session event is not an admission acknowledgement.
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());
    let _admitted = runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "coordinate this".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    projection.repair(store.clone(), session_id).await.unwrap();
    let admitted_delivery = workspace_store
        .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(admitted_delivery[0].state, crate::DeliveryState::Admitted);
    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: Some("provider-session".to_string()),
                final_text: "done".to_string(),
                error: None,
            },
        ))
        .await
        .unwrap();
    projection.repair(store.clone(), session_id).await.unwrap();
    let acknowledged = workspace_store
        .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(acknowledged[0].state, crate::DeliveryState::Acknowledged);

    // A coordinator-authored team notification can be mirrored into the
    // root session after its workspace delivery was already acknowledged.
    // It is transcript provenance, not a second admission boundary, so it
    // must never try to move that delivery backwards to Admitted.
    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                text: "team report".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .expect("a completed team notification must not regress delivery state");
    projection.repair(store.clone(), session_id).await.unwrap();
    let after_team_report = workspace_store
        .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(
        after_team_report[0].state,
        crate::DeliveryState::Acknowledged
    );
    assert!(!store.read(session_id).await.unwrap().iter().any(|event| {
        matches!(
            &event.kind,
            SessionEventKind::Error { message }
                if message.contains("invalid non-monotonic delivery transition")
        )
    }));

    for event in store.read(session_id).await.unwrap() {
        projection.project(&event).await.unwrap();
    }
    let acknowledged_after_restart = workspace_store
        .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(
        acknowledged_after_restart[0].state,
        crate::DeliveryState::Acknowledged
    );

    let replay = workspace_store
        .replay(binding.workspace_id, binding.participant_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(replay.len(), 5, "repair replay must be idempotent");
    assert_eq!(replay[1].author_id, human_id);
    assert!(matches!(
        replay[1].kind,
        WorkspaceEventKind::SessionEvent {
            session_id: projected_session,
            session_event_id,
            session_sequence: 1,
            ..
        } if projected_session == session_id && session_event_id == queued.id
    ));
    scratch.discard().await;
}

#[tokio::test]
async fn pending_prompt_admission_does_not_wait_for_workspace_repair() {
    let session_id = Uuid::new_v4();
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let binding = session_store
        .workspace_binding(session_id)
        .await
        .unwrap()
        .unwrap();
    let workspace = session_store.workspace_store().await.unwrap().unwrap();
    let human = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(
            binding.workspace_id,
            "test",
            human,
            "Human",
            binding.participant_id,
            "Agent",
        )
        .await
        .unwrap();
    let projection = WorkspaceProjection::new(
        workspace,
        binding.workspace_id,
        binding.participant_id,
        human,
        0,
        0,
    );
    let message_id = Uuid::new_v4();
    let queued = session_store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "next request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    let mut runtime = RuntimeSessionStore::new(session_store, Vec::new(), true)
        .with_workspace_projection(projection.clone());
    let blocked_repair = projection.projected_sequence.lock().await;
    assert_eq!(
        tokio::time::timeout(
            Duration::from_millis(250),
            runtime.prompt_admission_state(session_id, message_id),
        )
        .await
        .expect("admission waited for background repair")
        .unwrap(),
        PromptAdmissionState::Pending,
    );
    let completed = tokio::time::timeout(
        Duration::from_millis(250),
        runtime.append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "next request".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        )),
    )
    .await
    .expect("delivery settlement waited behind the busy workspace mirror")
    .unwrap();
    assert!(completed.sequence > queued.sequence);
    assert_eq!(*blocked_repair, 0);
    drop(blocked_repair);
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while *projection.projected_sequence.lock().await < completed.sequence {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deferred repair must still project the queued prompt");
    scratch.discard().await;
}

#[tokio::test]
async fn projection_delivery_failure_is_durable_and_does_not_fail_the_session_append() {
    let session_id = Uuid::new_v4();
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let projection = WorkspaceProjection::new(
        session_store.workspace_store().await.unwrap().unwrap(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        0,
        0,
    );
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime =
        RuntimeSessionStore::new(store, Vec::new(), true).with_workspace_projection(projection);

    let (event_tx, mut event_rx) = mpsc::channel(4);
    record(
        &mut runtime,
        &event_tx,
        session_id,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::User,
            text: "deliver this".to_string(),
            status: MessageStatus::Complete,
            attachments: Vec::new(),
            delivery: None,
        },
    )
    .await
    .expect("repairable projection failure must not fail the source append");

    let projected = event_rx.recv().await.unwrap();
    let diagnostic = event_rx.recv().await.unwrap();
    assert_eq!(projected.sequence, 1);
    assert_eq!(diagnostic.sequence, 2);
    assert!(matches!(
        &diagnostic.kind,
        SessionEventKind::Error { message }
            if message.contains("workspace projection delivery failed")
    ));

    let durable = session_store.read(session_id).await.unwrap();
    assert!(durable.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Error { message }
            if message.contains("workspace projection delivery failed")
                && message.contains("sequence 1")
    )));
    scratch.discard().await;
}

/// A rewind forks the session into the parent's workspace under a brand new
/// participant.  Replaying the inherited ancestry there would re-append
/// every parent event and then fail on the first message the new
/// participant was never an audience of.
#[tokio::test]
async fn a_forked_session_never_reprojects_the_inherited_ancestry() {
    let session_id = Uuid::new_v4();
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let binding = session_store
        .workspace_binding(session_id)
        .await
        .unwrap()
        .unwrap();
    let workspace_store = session_store.workspace_store().await.unwrap().unwrap();
    let human_id = crate::local_human_participant_id("Human");
    workspace_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "test workspace",
            human_id,
            "Human",
            binding.participant_id,
            "Agent",
        )
        .await
        .unwrap();
    let projection = WorkspaceProjection::new(
        workspace_store.clone(),
        binding.workspace_id,
        binding.participant_id,
        human_id,
        0,
        0,
    );
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());

    // A team message the parent participant is addressed by, mirrored into
    // the session transcript under the same message id.
    let message_id = Uuid::new_v4();
    workspace_store
        .append(WorkspaceEvent {
            id: message_id,
            workspace_id: binding.workspace_id,
            sequence: 0,
            author_id: human_id,
            idempotency_key: format!("test-team-message:{message_id}"),
            created_at: chrono::Utc::now(),
            kind: WorkspaceEventKind::Message {
                message: crate::WorkspaceMessage {
                    id: message_id,
                    workspace_id: binding.workspace_id,
                    thread_id: None,
                    reply_to_message_id: None,
                    author_id: human_id,
                    body: crate::WorkspaceMessageBody {
                        text: "coordinate this".to_string(),
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                    },
                    audience: crate::Audience::Direct {
                        participant: binding.participant_id,
                    },
                    created_at: chrono::Utc::now(),
                },
                mode: crate::DeliveryMode::Boundary,
            },
        })
        .await
        .unwrap();
    for status in [MessageStatus::Queued, MessageStatus::Complete] {
        runtime
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: "coordinate this".to_string(),
                    attachments: Vec::new(),
                    status,
                    delivery: Some(PromptDelivery::Steer),
                },
            ))
            .await
            .unwrap();
    }
    // Appends wake the background mirror; the watermark is not an append barrier.
    projection.repair(store.clone(), session_id).await.unwrap();
    let parent_events = workspace_store
        .replay(binding.workspace_id, binding.participant_id, 0, 64)
        .await
        .unwrap()
        .len();

    // Restarting the parent itself resumes from the watermark instead of
    // re-walking the transcript to re-prove idempotency.
    assert_eq!(
        workspace_store
            .latest_projected_session_sequence(binding.workspace_id, session_id)
            .await
            .unwrap(),
        2
    );
    assert!(
        store
            .events_after(session_id, 2, usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );

    let fork_id = Uuid::new_v4();
    let fork = store.fork_before(session_id, fork_id, 3).await.unwrap();
    // The queue entry is not inheritable, so only the admission survives.
    assert_eq!(fork.inherited_event_count, 1);
    let fork_binding = store.workspace_binding(fork_id).await.unwrap().unwrap();
    assert_eq!(fork_binding.workspace_id, binding.workspace_id);
    workspace_store
        .ensure_execution_workspace(
            fork_binding.workspace_id,
            "test workspace",
            human_id,
            "Human",
            fork_binding.participant_id,
            "Agent",
        )
        .await
        .unwrap();
    let fork_projection = WorkspaceProjection::new(
        workspace_store.clone(),
        fork_binding.workspace_id,
        fork_binding.participant_id,
        human_id,
        fork.inherited_event_count,
        0,
    );

    // The hazard: a plain read renumbers the ancestry into the fork's own
    // identity, so filtering on session_id cannot separate the two.
    let read_back = store.read(fork_id).await.unwrap();
    assert_eq!(read_back.len(), 1);
    assert!(read_back.iter().all(|event| event.session_id == fork_id));

    // Exactly what the session kernel does when it resumes the fork.
    let inherited = store.inherited_event_count(fork_id).await.unwrap();
    assert_eq!(inherited, 1);
    let replayed = store
        .events_after(fork_id, inherited, usize::MAX)
        .await
        .unwrap();
    assert!(replayed.is_empty(), "a fresh fork has authored nothing");
    for event in replayed {
        fork_projection.project(&event).await.unwrap();
    }
    assert_eq!(
        workspace_store
            .replay(binding.workspace_id, binding.participant_id, 0, 64)
            .await
            .unwrap()
            .len(),
        parent_events,
        "resuming a fork must not re-append the ancestry"
    );

    // Even so, a participant outside a message's audience transitions
    // nothing instead of failing the session.
    assert!(
        workspace_store
            .transition_message_delivery(
                fork_binding.workspace_id,
                message_id,
                fork_binding.participant_id,
                crate::DeliveryState::Recalled,
                None,
            )
            .await
            .unwrap()
            .is_none()
    );
    scratch.discard().await;
}

struct RecordingExecutor {
    seen: RecordedTurns,
    called: Arc<Notify>,
}

struct ContextRecordingExecutor {
    seen: RecordedContextTurns,
}

struct ReusableContextExecutor {
    prompt_lengths: Arc<Mutex<Vec<usize>>>,
    called: Arc<Notify>,
}

struct InterruptibleReusableContextExecutor {
    prompt_lengths: Arc<Mutex<Vec<usize>>>,
    called: Arc<Notify>,
    calls: AtomicUsize,
    compaction_calls: Arc<AtomicUsize>,
}

struct DurableResumeExecutor {
    seen: RecordedDurableResumeTurns,
    called: Arc<Notify>,
    compaction_calls: Arc<AtomicUsize>,
}

struct ProviderRecordingExecutor {
    seen: RecordedProviderTurns,
    called: Arc<Notify>,
}

struct ConsultingExecutor {
    seen_tool: Arc<Mutex<Vec<(String, String)>>>,
    seen_provider: SeenConsultProvider,
    called: Arc<Notify>,
}

struct CrossProviderCompactionExecutor {
    seen: RecordedCompactionTurns,
    released: Arc<Mutex<Vec<CodingProvider>>>,
}

struct OversizedCompactionExecutor {
    calls: Arc<AtomicUsize>,
    /// The kind to fail the second fold with, or `None` to never fail. The
    /// distinction is the point: a fold that drops its connection is retried,
    /// while a refusal no repeat can fix still ends the compaction.
    fail_on_second_with: Option<borg_provider::provider::ProviderErrorKind>,
}

fn test_provider_capabilities() -> Vec<crate::ProviderCapability> {
    [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
    ]
    .into_iter()
    .map(|provider| crate::ProviderCapability {
        provider,
        installed: true,
        version: Some("test".to_string()),
        authenticated: true,
        auth_detail: Some("test credentials".to_string()),
        auth_methods: vec![crate::ProviderAuthMethod::Subscription],
        can_spawn: true,
        usage: None,
        billing: None,
        accounts: Vec::new(),
        account_strategy: None,
    })
    .collect()
}

#[async_trait::async_trait]
impl AgentTurnExecutor for RecordingExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen
            .lock()
            .unwrap()
            .push((turn.cwd, turn.output_schema));
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "managed executor response".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        self.called.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "managed executor response".to_string(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for ContextRecordingExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen
            .lock()
            .unwrap()
            .push((turn.prompt, turn.provider_session_id));
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "done".to_string(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for ReusableContextExecutor {
    fn supports_subscription_context_reuse(&self, provider: CodingProvider) -> bool {
        matches!(provider, CodingProvider::Codex | CodingProvider::Claude)
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.prompt_lengths.lock().unwrap().push(turn.prompt.len());
        let final_text = "r".repeat(650_000);
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: final_text.clone(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        self.called.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: Some("reusable-provider-session".to_string()),
            final_text,
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for InterruptibleReusableContextExecutor {
    fn supports_subscription_context_reuse(&self, provider: CodingProvider) -> bool {
        provider == CodingProvider::Codex
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.prompt_lengths.lock().unwrap().push(turn.prompt.len());
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        self.called.notify_one();
        let final_text = match call {
            0 => {
                let text = "r".repeat(650_000);
                events
                    .send(SessionEventKind::Message {
                        message_id: Uuid::new_v4(),
                        actor: EventActor::Assistant,
                        text: text.clone(),
                        attachments: Vec::new(),
                        status: MessageStatus::Complete,
                        delivery: None,
                    })
                    .await
                    .unwrap();
                text
            }
            1 => {
                let mut controls = controls.expect("active turn has controls");
                while !matches!(
                    controls.recv().await,
                    Some(AgentTurnControl::Interrupt) | None
                ) {}
                String::new()
            }
            _ => "done".to_string(),
        };
        Ok(AgentTurnResult {
            provider_session_id: Some("reusable-provider-session".to_string()),
            final_text,
        })
    }

    async fn compact_retained_context(&self, _turn: AgentTurn) -> Result<AgentCompaction> {
        self.compaction_calls.fetch_add(1, Ordering::AcqRel);
        Ok(AgentCompaction {
            summary: "unexpected compaction".to_string(),
            usage: ProviderCallUsage::default(),
            provider_session_id: None,
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for DurableResumeExecutor {
    fn supports_subscription_context_reuse(&self, provider: CodingProvider) -> bool {
        provider == CodingProvider::Codex
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen.lock().unwrap().push((
            turn.prompt,
            turn.provider_session_id,
            turn.provider_fork_turn_id,
            turn.conversation.len(),
        ));
        self.called.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: Some("resumed-codex-thread".to_string()),
            final_text: "resumed".to_string(),
        })
    }

    async fn compact_retained_context(&self, _turn: AgentTurn) -> Result<AgentCompaction> {
        self.compaction_calls.fetch_add(1, Ordering::AcqRel);
        Ok(AgentCompaction {
            summary: "unexpected compaction".to_string(),
            usage: ProviderCallUsage::default(),
            provider_session_id: None,
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for ProviderRecordingExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen
            .lock()
            .unwrap()
            .push((turn.provider, turn.model, turn.effort, turn.prompt));
        self.called.notify_waiters();
        Ok(AgentTurnResult {
            provider_session_id: Some(format!("{:?}-session", turn.provider)),
            final_text: "done".to_string(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for ConsultingExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let consultation = turn
            .agent_tools
            .call(
                "consult_model",
                json!({
                    "profile": "claude-fable-5-2@high",
                    "prompt": "Review the selected interface and call out hidden risks."
                }),
            )
            .await?;
        self.seen_tool.lock().unwrap().push((
            "claude".to_string(),
            consultation["response"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        ));
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: consultation["response"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        self.called.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: Some("main-session".to_string()),
            final_text: "reconciled consultation".to_string(),
        })
    }

    async fn consult(&self, request: ConsultationRequest) -> Result<ConsultationResult> {
        self.seen_provider
            .lock()
            .unwrap()
            .push((request.provider, request.effort, request.prompt));
        Ok(ConsultationResult {
            provider: request.provider,
            model: request.model,
            final_text: "The interface hides a cancellation edge case.".to_string(),
            usage: Default::default(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for CrossProviderCompactionExecutor {
    fn supports_subscription_context_reuse(&self, provider: CodingProvider) -> bool {
        provider == CodingProvider::Codex
    }

    async fn release_provider_context(
        &self,
        _session_id: Uuid,
        provider: CodingProvider,
    ) -> Result<()> {
        self.released.lock().unwrap().push(provider);
        Ok(())
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen.lock().unwrap().push((
            turn.provider,
            turn.provider_session_id.clone(),
            turn.prompt.clone(),
        ));
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: format!("response to {}", turn.prompt),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        Ok(AgentTurnResult {
            provider_session_id: Some(format!("{:?}-session", turn.provider)),
            final_text: format!("response to {}", turn.prompt),
        })
    }

    async fn compact_retained_context(&self, turn: AgentTurn) -> Result<AgentCompaction> {
        assert_eq!(turn.provider, CodingProvider::Codex);
        assert!(turn.prompt.contains("first"));
        assert!(turn.prompt.contains("response to"));
        Ok(AgentCompaction {
            summary: "retained summary".to_string(),
            usage: Default::default(),
            provider_session_id: Some("codex-compacted-session".to_string()),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for OversizedCompactionExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        anyhow::bail!("ordinary execution is not used by the compaction test")
    }

    async fn compact_retained_context(&self, _turn: AgentTurn) -> Result<AgentCompaction> {
        let previous_calls = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(kind) = self.fail_on_second_with
            && previous_calls == 1
        {
            return Err(borg_provider::provider::ProviderStreamError {
                kind,
                message: "second compaction fold refused".to_string(),
            }
            .into());
        }
        Ok(AgentCompaction {
            summary: format!(
                "summary-start{}summary-end",
                "s".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS * 4)
            ),
            usage: ProviderCallUsage {
                duration_ms: 11,
                input_tokens: 101,
                cached_input_tokens: 20,
                cache_creation_input_tokens: 5,
                output_tokens: 9,
                total_tokens: 135,
                context_tokens: Some(300),
                context_window_tokens: Some(500),
                cost_microusd: Some(700),
                cost_basis: borg_provider::CostBasis::SubscriptionEquivalent,
            },
            provider_session_id: None,
        })
    }
}

struct InterruptibleQueueExecutor {
    abort_error: Option<&'static str>,
    seen: RecordedPromptTurns,
    provider_sessions: Arc<Mutex<Vec<Option<String>>>>,
    called: Arc<Notify>,
}

struct RejectingSteerExecutor {
    turns: RecordedPromptTurns,
    steers: RecordedPromptTurns,
    turn_started: Arc<Notify>,
    steer_seen: Arc<Notify>,
}

struct HoldingSteerExecutor {
    turns: RecordedPromptTurns,
    turn_started: Arc<Notify>,
    steer_seen: Arc<Notify>,
    native: bool,
    /// Stream model output before holding, so the turn has acted on its prompt.
    emit_output: bool,
}

struct CommittingSteerExecutor {
    turn_started: Arc<Notify>,
    steer_accepted: Arc<Notify>,
}

struct BoundaryRetrySteerExecutor {
    turn_started: Arc<Notify>,
    first_attempt_rejected: Arc<Notify>,
    release_tool_boundary: Arc<Notify>,
    retry_accepted: Arc<Notify>,
}

struct BoundaryQueueExecutor {
    turns: RecordedPromptTurns,
    first_started: Arc<Notify>,
    release_first: Arc<Notify>,
}

struct PrematureReadyExecutor {
    first_started: Arc<Notify>,
    release_first: Arc<Notify>,
}

struct EmptyThenSuccessExecutor {
    calls: Arc<AtomicUsize>,
    prompts: RecordedPromptTurns,
}

struct UsageLimitThenSuccessExecutor {
    calls: Arc<AtomicUsize>,
    /// Emit a tool call before the first failure so the turn counts as having
    /// side effects, and record every prompt text the executor receives.
    side_effects_before_limit: bool,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for UsageLimitThenSuccessExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.prompts.lock().unwrap().push(turn.prompt.clone());
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            if self.side_effects_before_limit {
                let _ = events
                    .send(SessionEventKind::ToolStarted {
                        tool_call_id: "call-1".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "git commit"}),
                        input_ref: None,
                        parent_tool_call_id: None,
                    })
                    .await;
                let _ = events
                    .send(SessionEventKind::ToolCompleted {
                        tool_call_id: "call-1".into(),
                        output: "committed".into(),
                        output_ref: None,
                        is_error: false,
                        input: None,
                        input_ref: None,
                        parent_tool_call_id: None,
                    })
                    .await;
            }
            return Err(anyhow::anyhow!(
                "You've hit your usage limit. Try again later."
            ));
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "resumed after reset".to_string(),
        })
    }
}

/// Hits a usage limit whose reset is an hour away, then succeeds.
struct LongUsageLimitExecutor {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for LongUsageLimitExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(anyhow::anyhow!(
                "You've hit your usage limit. Provider-reported retry delay: 3600 seconds."
            ));
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "ran after the top-up".to_string(),
        })
    }
}

struct HungProviderExecutor;

struct NarrationThenDelayedCompletionExecutor;

struct ReadyThenHungExecutor;

struct CleanupBarrierExecutor {
    cooperative: bool,
    started: Arc<Notify>,
    cleanup_started: Arc<Notify>,
    release_cleanup: Arc<Notify>,
    cleanup_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for HungProviderExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        std::future::pending().await
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for NarrationThenDelayedCompletionExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "I am starting the consultation now.".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        tokio::time::sleep(PROVIDER_DRAIN_LIVENESS_TIMEOUT + Duration::from_millis(50)).await;
        events
            .send(SessionEventKind::Message {
                message_id: turn.message_id,
                actor: EventActor::Assistant,
                text: "consultation complete".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        events
            .send(SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Ready,
                detail: None,
            })
            .await
            .unwrap();
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "consultation complete".to_string(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for ReadyThenHungExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        events
            .send(SessionEventKind::Message {
                message_id: turn.message_id,
                actor: EventActor::Assistant,
                text: "final answer".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        events
            .send(SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Ready,
                detail: None,
            })
            .await
            .unwrap();
        std::future::pending().await
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for CleanupBarrierExecutor {
    fn uses_native_harness(&self, _provider: CodingProvider) -> bool {
        self.cooperative
    }

    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        events
            .send(SessionEventKind::ReasoningDelta {
                text: "provider active".to_string(),
            })
            .await
            .ok();
        self.started.notify_one();
        if self.cooperative {
            let mut controls = controls.expect("active native turn has controls");
            while !matches!(
                controls.recv().await,
                Some(AgentTurnControl::Interrupt) | None
            ) {}
            anyhow::bail!("native provider turn interrupted");
        }
        std::future::pending().await
    }

    async fn stop_session(&self, _session_id: Uuid) -> Result<()> {
        if self.cleanup_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            self.cleanup_started.notify_one();
            self.release_cleanup.notified().await;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for InterruptibleQueueExecutor {
    fn supports_subscription_context_reuse(&self, provider: CodingProvider) -> bool {
        provider == CodingProvider::Codex
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen
            .lock()
            .unwrap()
            .push((turn.prompt.clone(), turn.attachments.clone()));
        self.provider_sessions
            .lock()
            .unwrap()
            .push(turn.provider_session_id.clone());
        self.called.notify_one();
        if subscription_prompt_ends_with(&turn.prompt, "first") {
            let mut controls = controls.expect("active turn has controls");
            while !matches!(
                controls.recv().await,
                Some(AgentTurnControl::Interrupt) | None
            ) {}
            if let Some(error) = self.abort_error {
                events
                    .send(SessionEventKind::Error {
                        message: error.to_string(),
                    })
                    .await
                    .unwrap();
                anyhow::bail!(error);
            }
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for RejectingSteerExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turns
            .lock()
            .unwrap()
            .push((turn.prompt.clone(), turn.attachments.clone()));
        self.turn_started.notify_one();
        if subscription_prompt_ends_with(&turn.prompt, "first") {
            let mut controls = controls.expect("active turn has controls");
            if let Some(AgentTurnControl::Steer {
                text,
                attachments,
                ack,
                ..
            }) = controls.recv().await
            {
                self.steers.lock().unwrap().push((text, attachments));
                let _ = ack.send(Err("turn ended before steer was accepted".to_string()));
                self.steer_seen.notify_one();
            }
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for HoldingSteerExecutor {
    fn uses_native_harness(&self, _provider: CodingProvider) -> bool {
        self.native
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turns
            .lock()
            .unwrap()
            .push((turn.prompt.clone(), turn.attachments));
        if self.emit_output {
            let _ = events
                .send(SessionEventKind::MessageDelta {
                    message_id: Uuid::new_v4(),
                    delta: "working on it".to_string(),
                })
                .await;
        }
        self.turn_started.notify_one();
        // A native turn carries the raw prompt; a subscription turn frames it.
        if subscription_prompt_ends_with(&turn.prompt, "first")
            || (self.native && turn.prompt.trim_end().ends_with("first"))
        {
            let mut controls = controls.expect("active turn has controls");
            let mut held_ack = None;
            while let Some(control) = controls.recv().await {
                match control {
                    AgentTurnControl::Steer { ack, .. } => {
                        held_ack = Some(ack);
                        self.steer_seen.notify_one();
                    }
                    AgentTurnControl::Interrupt => break,
                    AgentTurnControl::Approval { .. }
                    | AgentTurnControl::ProviderInteractionResponse { .. } => {}
                }
            }
            drop(held_ack);
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for CommittingSteerExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turn_started.notify_one();
        let mut controls = controls.expect("active turn has controls");
        if let Some(AgentTurnControl::Steer { admission, ack, .. }) = controls.recv().await {
            assert!(admission.accept());
            let _ = ack.send(Ok(()));
            self.steer_accepted.notify_one();
        }
        while !matches!(
            controls.recv().await,
            Some(AgentTurnControl::Interrupt) | None
        ) {}
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

struct NativeFoldSteerExecutor {
    turn_started: Arc<Notify>,
    steer_handled: Arc<Notify>,
    /// Journal the fold marker before acknowledging, rather than after.
    marker_first: bool,
    /// Whether the steer is folded into the model input at all.
    fold: bool,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for NativeFoldSteerExecutor {
    fn uses_native_harness(&self, _provider: CodingProvider) -> bool {
        true
    }

    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turn_started.notify_one();
        let mut controls = controls.expect("active turn has controls");
        if let Some(AgentTurnControl::Steer {
            message_id,
            admission,
            ack,
            ..
        }) = controls.recv().await
        {
            assert!(admission.accept());
            // The array shape the harness actually emits: one fold can
            // capture several steer controls. Emitting the singular form
            // here would have let the actor read a field the harness never
            // sends and still pass.
            let marker = |id: Uuid| SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: crate::session::NATIVE_STEER_APPLIED.to_string(),
                payload: json!({ "message_ids": [id] }),
            };
            if self.marker_first {
                if self.fold {
                    let _ = events.send(marker(message_id)).await;
                }
                let _ = ack.send(Ok(()));
            } else {
                let _ = ack.send(Ok(()));
                if self.fold {
                    let _ = events.send(marker(message_id)).await;
                }
            }
            self.steer_handled.notify_one();
        }
        while !matches!(
            controls.recv().await,
            Some(AgentTurnControl::Interrupt) | None
        ) {}
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for BoundaryRetrySteerExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turn_started.notify_one();
        let mut controls = controls.expect("active turn has controls");
        events
            .send(SessionEventKind::ToolStarted {
                tool_call_id: "tool-1".to_string(),
                name: "command_execution".to_string(),
                input: json!({"command": "long-running-check"}),
                input_ref: None,
                parent_tool_call_id: None,
            })
            .await
            .unwrap();

        let Some(AgentTurnControl::Steer { ack, .. }) = controls.recv().await else {
            panic!("first steer attempt");
        };
        let _ = ack.send(Err("temporary active-turn boundary rejection".to_string()));
        self.first_attempt_rejected.notify_one();

        self.release_tool_boundary.notified().await;
        events
            .send(SessionEventKind::ToolCompleted {
                tool_call_id: "tool-1".to_string(),
                output: "done".to_string(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            })
            .await
            .unwrap();

        let Some(AgentTurnControl::Steer { admission, ack, .. }) = controls.recv().await else {
            panic!("boundary retry");
        };
        assert!(admission.accept());
        let _ = ack.send(Ok(()));
        self.retry_accepted.notify_one();

        while !matches!(
            controls.recv().await,
            Some(AgentTurnControl::Interrupt) | None
        ) {}
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for BoundaryQueueExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turns
            .lock()
            .unwrap()
            .push((turn.prompt.clone(), turn.attachments));
        if subscription_prompt_ends_with(&turn.prompt, "first") {
            self.first_started.notify_one();
            events
                .send(SessionEventKind::ReasoningDelta {
                    text: "working".to_string(),
                })
                .await?;
            self.release_first.notified().await;
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for PrematureReadyExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if subscription_prompt_ends_with(&turn.prompt, "first") {
            self.first_started.notify_one();
            self.release_first.notified().await;
        }
        events
            .send(SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Running,
                detail: Some("executor lifecycle".to_string()),
            })
            .await
            .unwrap();
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: format!("response to {}", turn.prompt),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        events
            .send(SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Ready,
                detail: Some("executor returned early".to_string()),
            })
            .await
            .unwrap();
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: format!("response to {}", turn.prompt),
        })
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for EmptyThenSuccessExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.prompts
            .lock()
            .unwrap()
            .push((turn.prompt, turn.attachments));
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            events
                .send(SessionEventKind::Error {
                    message: "codex returned an empty response".to_string(),
                })
                .await
                .unwrap();
            return Err(anyhow::anyhow!("codex returned an empty response"));
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "recovered".to_string(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn empty_provider_response_retries_without_losing_user_prompt() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(EmptyThenSuccessExecutor {
        calls: Arc::clone(&calls),
        prompts: Arc::clone(&prompts),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("do not lose this request".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut transitions = Vec::new();
    let mut completed = 0;
    let mut retry_error_was_rendered = false;
    while completed < 2 {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("automatic retry is bounded")
            .expect("session remains attached");
        if let SessionEventKind::Message {
            message_id: event_message_id,
            status,
            delivery: Some(delivery),
            ..
        } = &event.kind
            && *event_message_id == message_id
        {
            transitions.push((*status, *delivery));
        }
        if matches!(
            &event.kind,
            SessionEventKind::Error { message }
                if message == "codex returned an empty response"
        ) {
            retry_error_was_rendered = true;
        }
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_message_id,
                ..
            } if completed_message_id == message_id
        ) {
            completed += 1;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    let action = store.action(session_id, message_id).await.unwrap().unwrap();
    assert_eq!(action.state, crate::SessionActionState::Completed);
    assert_eq!(action.kind, crate::SessionActionKind::Prompt);
    let action_transitions = store
        .action_transitions(session_id, message_id)
        .await
        .unwrap();
    assert!(action_transitions.iter().any(|transition| {
        transition.from == Some(crate::SessionActionState::Failed)
            && transition.to == crate::SessionActionState::Queued
    }));

    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert!(!retry_error_was_rendered);
    assert_eq!(
        transitions,
        [
            (MessageStatus::InProgress, PromptDelivery::Queue),
            (MessageStatus::Queued, PromptDelivery::Queue),
            (MessageStatus::InProgress, PromptDelivery::Queue),
            (MessageStatus::Complete, PromptDelivery::Queue),
        ]
    );
    assert_eq!(prompts.lock().unwrap().len(), 2);
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn usage_limited_prompt_resumes_automatically_after_the_retry_delay() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(UsageLimitThenSuccessExecutor {
        calls: Arc::clone(&calls),
        side_effects_before_limit: false,
        prompts: Arc::default(),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut completions = 0;
    while completions < 2 {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("usage-limit retry completes")
            .expect("session remains attached");
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_message_id,
                ..
            } if completed_message_id == message_id
        ) {
            completions += 1;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);

    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .action(session_id, message_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Completed
    );
    scratch.discard().await;
}

async fn next_turn_completion(event_rx: &mut mpsc::Receiver<SessionEvent>, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, event_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{what}"))
            .expect("session remains attached");
        if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
            return;
        }
    }
}

// A configure command can settle before the old turn's usage error arrives.
// Exercise the actor boundary: the new route must run queued work immediately.
#[tokio::test]
async fn in_flight_usage_limit_does_not_park_a_new_route() {
    struct ControlledExecutor(mpsc::Sender<(AgentTurn, oneshot::Sender<bool>)>);
    #[async_trait::async_trait]
    impl AgentTurnExecutor for ControlledExecutor {
        async fn execute(
            &self,
            turn: AgentTurn,
            _events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            let (finish, finished) = oneshot::channel();
            self.0.send((turn, finish)).await.unwrap();
            if finished.await? {
                anyhow::bail!(
                    "You've hit your usage limit. Provider-reported retry delay: 3600 seconds."
                );
            }
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "finished".into(),
            })
        }
    }
    for same_provider in [false, true] {
        let root = tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let original_id = Uuid::new_v4();
        let fresh_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let (turn_tx, mut turns) = mpsc::channel(8);
        let actor = tokio::spawn({
            let journal_path = root.path().join("session.lock");
            let cwd = root.path().to_path_buf();
            let store = Arc::clone(&store);
            async move {
                run_session_actor(
                    &journal_path,
                    session_id,
                    LaunchSession {
                        request_id: original_id,
                        cwd,
                        provider: CodingProvider::Claude,
                        model: Some("claude-opus-5-5".into()),
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: Some("original task".into()),
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    Arc::new(ControlledExecutor(turn_tx)),
                    store,
                )
                .await
            }
        });
        let (first, fail_first) = tokio::time::timeout(EVENT_TIMEOUT, turns.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.provider, CodingProvider::Claude);
        let provider = if same_provider {
            CodingProvider::Claude
        } else {
            CodingProvider::Codex
        };
        let model = if same_provider {
            "claude-sonnet-5-5"
        } else {
            "gpt-6.1-sol"
        };
        command_tx
            .send(HostCommand::Configure {
                session_id,
                action: crate::SessionConfigAction::SetAgent {
                    request_id: Uuid::new_v4(),
                    provider: Some(provider),
                    model: Some(model.into()),
                    effort: Some("high".into()),
                    fast: None,
                    ultrafast: None,
                },
            })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            while let Some(event) = event_rx.recv().await {
                match event.kind {
                    SessionEventKind::SessionConfigured {
                        provider: p,
                        model: Some(m),
                        ..
                    } if p == provider && m == model => break,
                    SessionEventKind::ProviderEvent { kind, payload, .. }
                        if kind == "child_configuration_rejected" =>
                    {
                        panic!("configuration was rejected: {payload}");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("configuration settles while the old turn runs");
        command_tx
            .send(HostCommand::TeamPrompt {
                session_id,
                message_id: fresh_id,
                text: "fresh director task".into(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
                wake: false,
            })
            .await
            .unwrap();
        fail_first.send(true).unwrap();
        next_turn_completion(&mut event_rx, "old route reports its usage limit").await;
        let (retry, finish_retry) = tokio::time::timeout(EVENT_TIMEOUT, turns.recv())
            .await
            .expect("new route must not inherit the old route's hour-long wait")
            .unwrap();
        assert_eq!(retry.provider, provider);
        assert_eq!(retry.model.as_deref(), Some(model));
        assert_eq!(retry.effort.as_deref(), Some("high"));
        finish_retry.send(false).unwrap();
        next_turn_completion(&mut event_rx, "preserved work finishes on the new route").await;
        let (fresh, finish_fresh) = tokio::time::timeout(EVENT_TIMEOUT, turns.recv())
            .await
            .expect("fresh director task is admitted without a usage wait")
            .unwrap();
        assert_eq!(fresh.message_id, fresh_id);
        assert!(fresh.prompt.contains("fresh director task"));
        finish_fresh.send(false).unwrap();
        next_turn_completion(&mut event_rx, "fresh task finishes").await;
        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        assert!(
            store
                .state(session_id)
                .await
                .unwrap()
                .usage_limit_retry
                .is_none()
        );
        assert!(turns.try_recv().is_err(), "no duplicate task is scheduled");
        scratch.discard().await;
    }
}

/// Failure mode: after a usage limit, a person's new message sat queued
/// behind the automatic retry timer (up to hours) even though the account
/// had been topped up, leaving the session stuck on "starting".
#[tokio::test]
async fn a_human_message_ends_a_usage_limit_wait_immediately() {
    // Resume must release the durable deadline as well as admit one turn;
    // otherwise subsequent goal tools and continuations remain usage-blocked.
    for goal_command in [None, Some(false), Some(true)] {
        let root = tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let message_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        if goal_command.is_some() {
            for kind in [
                SessionEventKind::SessionStarted,
                SessionEventKind::SessionConfigured {
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    speed_support: Default::default(),
                },
            ] {
                store
                    .append(SessionEvent::new(session_id, 0, kind))
                    .await
                    .unwrap();
            }
            store
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::GoalUpdated {
                        goal: SessionGoal::new("finish this task".into(), None),
                    },
                ))
                .await
                .unwrap();
        }
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let calls = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(LongUsageLimitExecutor {
            calls: Arc::clone(&calls),
        });
        let actor = tokio::spawn({
            let journal_path = root.path().join("session.lock");
            let cwd = root.path().to_path_buf();
            let store = Arc::clone(&store);
            async move {
                run_session_actor(
                    &journal_path,
                    session_id,
                    LaunchSession {
                        request_id: message_id,
                        cwd,
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: Some("finish this task".to_string()),
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    executor,
                    store,
                )
                .await
            }
        });
        next_turn_completion(&mut event_rx, "the first turn hits the usage limit").await;
        assert_eq!(calls.load(Ordering::Acquire), 1);

        command_tx
            .send(match goal_command {
                Some(true) => HostCommand::AgentGoal {
                    session_id,
                    action: GoalAction::Resume,
                },
                Some(false) => HostCommand::Goal {
                    session_id,
                    action: GoalAction::Resume,
                },
                None => HostCommand::Prompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: "I topped up, carry on".to_string(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Queue,
                },
            })
            .await
            .unwrap();
        if goal_command.is_some() {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let event = tokio::time::timeout_at(deadline, event_rx.recv())
                    .await
                    .expect("resume releases the deadline")
                    .unwrap();
                if matches!(event.kind, SessionEventKind::ProviderEvent { ref kind, .. }
                if kind == "usage_limit_retry_released")
                {
                    break;
                }
            }
            loop {
                let event = tokio::time::timeout_at(deadline, event_rx.recv())
                    .await
                    .expect("resume starts the saved retry")
                    .unwrap();
                if let SessionEventKind::TurnStarted {
                    message_id: started,
                    ..
                } = event.kind
                {
                    assert_eq!(started, message_id, "resume must reuse the saved retry");
                    break;
                }
            }
        }
        next_turn_completion(
            &mut event_rx,
            "the human message runs without waiting an hour",
        )
        .await;
        assert!(calls.load(Ordering::Acquire) >= 2);

        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        scratch.discard().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn usage_limit_after_side_effects_continues_instead_of_replaying_the_prompt() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let calls = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(UsageLimitThenSuccessExecutor {
        calls: Arc::clone(&calls),
        side_effects_before_limit: true,
        prompts: Arc::clone(&prompts),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut completions = 0;
    let mut user_statuses = Vec::new();
    let mut continuation_message_id = None;
    let mut checkpoint = None;
    while completions < 2 {
        let Some(event) = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("continuation turn completes")
        else {
            let result = actor.await.unwrap();
            panic!(
                "session exited early after {completions} completion(s): {result:?}; statuses {user_statuses:?}"
            );
        };
        match &event.kind {
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "usage_limit_retry" =>
            {
                assert_eq!(event.kind.persistence(), crate::EventPersistence::Durable);
                checkpoint = Some(
                    serde_json::from_value::<crate::session_store::PendingUsageLimitRetry>(
                        payload.clone(),
                    )
                    .unwrap(),
                );
            }
            SessionEventKind::Message {
                message_id: id,
                actor: EventActor::User,
                status,
                ..
            } if *id == message_id => user_statuses.push(*status),
            SessionEventKind::TurnCompleted { message_id: id, .. } => {
                completions += 1;
                if *id != message_id {
                    continuation_message_id = Some(*id);
                }
            }
            _ => {}
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    // The delivered message is settled as complete, never re-queued into
    // pending input, and the resume is a distinct internal continuation turn.
    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert_eq!(user_statuses.last(), Some(&MessageStatus::Complete));
    assert!(
        !user_statuses
            .iter()
            .skip(2)
            .any(|status| *status == MessageStatus::Queued),
        "user prompt must not return to the queue: {user_statuses:?}"
    );
    assert!(continuation_message_id.is_some());
    let checkpoint = checkpoint.unwrap();
    assert!(checkpoint.retry_at.is_some());
    assert_eq!(Some(checkpoint.prompt.message_id), continuation_message_id);
    assert_eq!(checkpoint.replaced_message_ids, vec![message_id]);
    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let prompts = prompts.lock().unwrap();
        assert!(prompts[1].contains(&serde_json::to_string(&checkpoint.prompt.text).unwrap()));
        assert!(prompts[0].contains("finish this task"));
        assert!(prompts[1].contains("Continue from exactly where it left off"));
        assert!(prompts[1].contains("finish this task"));
    }
    scratch.discard().await;
}

// Seed the crash boundary immediately after the atomic checkpoint, before
// the old message was settled. Same-process retry tests cannot cover this.
#[tokio::test(flavor = "current_thread")]
async fn usage_limit_checkpoint_survives_restart_without_early_or_duplicate_delivery() {
    for (continuation, cancel, already_started, model_changed) in [
        (false, false, false, false),
        (true, false, false, false),
        (true, false, true, false),
        (true, false, false, true),
        (true, true, false, false),
    ] {
        let root = tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let original = QueuedPrompt {
            message_id: Uuid::new_v4(),
            text: "finish the committed work".into(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        };
        let prompt = if continuation {
            usage_limit_continuation(&original)
        } else {
            original.clone()
        };
        // Under a concurrent workspace suite the shared PostgreSQL setup can
        // delay Ready; leave enough time to send Interrupt before retry fires.
        let deadline = Utc::now() + chrono::Duration::seconds(10);
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
            SessionEventKind::Message {
                message_id: original.message_id,
                actor: original.actor,
                text: original.text.clone(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Queue),
            },
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "usage_limit_retry".into(),
                payload: serde_json::to_value(crate::session_store::PendingUsageLimitRetry {
                    retry_at: Some(deadline),
                    prompt: prompt.clone(),
                    replaced_message_ids: vec![original.message_id],
                    continuation,
                    in_progress: false,
                })
                .unwrap(),
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
        if already_started {
            store
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::TurnStarted {
                        message_id: prompt.message_id,
                        provider: CodingProvider::Codex,
                        model: model_changed.then(|| "replacement-model".into()),
                        effort: None,
                        fast: false,
                        ultrafast: false,
                    },
                ))
                .await
                .unwrap();
        }
        if model_changed {
            store
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::SessionConfigured {
                        cwd: root.path().to_path_buf(),
                        provider: CodingProvider::Codex,
                        model: Some("replacement-model".into()),
                        effort: None,
                        fast: false,
                        ultrafast: false,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        speed_support: Default::default(),
                    },
                ))
                .await
                .unwrap();
            let retry = store
                .state(session_id)
                .await
                .unwrap()
                .usage_limit_retry
                .unwrap();
            assert!(retry.retry_at.is_none());
            assert_eq!(retry.prompt, prompt);
        }
        let state = store.state(session_id).await.unwrap();
        let fork_id = Uuid::new_v4();
        store
            .fork_before(session_id, fork_id, state.latest_sequence + 1)
            .await
            .unwrap();
        assert!(
            store
                .state(fork_id)
                .await
                .unwrap()
                .usage_limit_retry
                .is_none()
        );
        let calls = Arc::new(AtomicUsize::new(1));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        // A second actor generation must not resurrect the completed original
        // or a cancelled continuation after the retry checkpoint is gone.
        for generation in 0..2 {
            let (command_tx, command_rx) = mpsc::channel(8);
            let (event_tx, mut event_rx) = mpsc::channel(128);
            let executor: Arc<dyn AgentTurnExecutor> = Arc::new(UsageLimitThenSuccessExecutor {
                calls: Arc::clone(&calls),
                side_effects_before_limit: false,
                prompts: Arc::clone(&prompts),
            });
            let journal_path = root.path().join("session.lock");
            let cwd = root.path().to_path_buf();
            let actor_store = Arc::clone(&store);
            let actor = tokio::spawn(async move {
                run_session_actor(
                    &journal_path,
                    session_id,
                    LaunchSession {
                        request_id: Uuid::new_v4(),
                        cwd,
                        provider: CodingProvider::Codex,
                        model: model_changed.then(|| "replacement-model".into()),
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: None,
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    executor,
                    actor_store,
                )
                .await
            });
            loop {
                let event = tokio::time::timeout(Duration::from_secs(12), event_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                match event.kind {
                    SessionEventKind::TurnStarted { message_id, .. } => {
                        assert_eq!(generation, 0);
                        assert!(!cancel);
                        assert_eq!(message_id, prompt.message_id);
                        assert!(already_started || model_changed || Utc::now() >= deadline);
                    }
                    SessionEventKind::TurnCompleted { error, .. } => {
                        assert!(error.is_none());
                        break;
                    }
                    SessionEventKind::StatusChanged {
                        status: SessionStatus::Ready,
                        ..
                    } if generation == 1 || cancel => break,
                    _ => {}
                }
            }
            if generation == 0 && cancel {
                assert!(
                    Utc::now() < deadline,
                    "cancel while the deadline is pending"
                );
                command_tx
                    .send(HostCommand::Interrupt { session_id })
                    .await
                    .unwrap();
                loop {
                    let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    if matches!(
                        event.kind,
                        SessionEventKind::StatusChanged {
                            status: SessionStatus::Ready,
                            ..
                        }
                    ) {
                        break;
                    }
                }
            }
            if generation == 1 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            command_tx
                .send(HostCommand::Stop { session_id })
                .await
                .unwrap();
            actor.await.unwrap().unwrap();
            assert!(
                store
                    .state(session_id)
                    .await
                    .unwrap()
                    .usage_limit_retry
                    .is_none()
            );
            assert!(
                recover_prompts_on_resume(&store.recovery(session_id).await.unwrap().queue_events)
                    .is_empty()
            );
        }
        // Drop the guard before the scratch database is discarded: the
        // assertions need it, the teardown await must not hold it.
        {
            let prompts = prompts.lock().unwrap();
            assert_eq!(prompts.len(), usize::from(!cancel));
            if !cancel {
                assert!(prompts[0].contains(&serde_json::to_string(&prompt.text).unwrap()));
            }
        }
        scratch.discard().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn queued_retry_can_be_recalled_while_waiting_without_later_delivery() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(UsageLimitThenSuccessExecutor {
        calls: Arc::clone(&calls),
        side_effects_before_limit: false,
        prompts: Arc::default(),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event.kind, SessionEventKind::StatusChanged {
            status: SessionStatus::Ready, detail: Some(ref detail),

            ..
        } if detail.contains("usage limit"))
        {
            break;
        }
    }
    command_tx
        .send(HostCommand::RecallQueuedPrompt {
            session_id,
            message_id: Some(message_id),
        })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("idle retry recall is acknowledged")
            .unwrap();
        if let SessionEventKind::PromptRecalled {
            message_id: recalled,
            text,
            ..
        } = event.kind
        {
            assert_eq!(recalled, message_id);
            assert_eq!(text, "finish this task");
            break;
        }
    }
    tokio::time::sleep(USAGE_LIMIT_RETRY_INITIAL_DELAY * 3).await;

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 1);
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn ready_is_emitted_only_after_all_queued_turn_events_are_complete() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let cwd = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let initial_message_id = Uuid::new_v4();
    let queued_message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let executor = Arc::new(PrematureReadyExecutor {
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: initial_message_id,
                cwd,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: Some("first".to_string()),
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    tokio::time::timeout(EVENT_TIMEOUT, first_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: queued_message_id,
            text: "second".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();

    let mut observed = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("queued event arrives")
            .expect("session event stream remains open");
        let queued = matches!(
            event.kind,
            SessionEventKind::Message {
                message_id,
                status: MessageStatus::Queued,
                ..
            } if message_id == queued_message_id
        );
        observed.push(event.kind);
        if queued {
            break;
        }
    }
    release_first.notify_one();

    while observed
        .iter()
        .filter(|kind| matches!(kind, SessionEventKind::TurnCompleted { .. }))
        .count()
        < 2
    {
        observed.push(
            tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .expect("turn event arrives")
                .expect("session event stream remains open")
                .kind,
        );
    }
    // The first Ready may be preceded by the launch plan projection it settles.
    loop {
        let kind = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("canonical ready event arrives")
            .expect("session event stream remains open")
            .kind;
        let ready = matches!(
            kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        );
        observed.push(kind);
        if ready {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let running = observed
        .iter()
        .enumerate()
        .filter_map(|(index, kind)| {
            matches!(
                kind,
                SessionEventKind::StatusChanged {
                    status: SessionStatus::Running,
                    ..
                }
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    let ready = observed
        .iter()
        .enumerate()
        .filter_map(|(index, kind)| {
            matches!(
                kind,
                SessionEventKind::StatusChanged {
                    status: SessionStatus::Ready,
                    ..
                }
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    let completed = observed
        .iter()
        .enumerate()
        .filter_map(|(index, kind)| {
            matches!(kind, SessionEventKind::TurnCompleted { .. }).then_some(index)
        })
        .collect::<Vec<_>>();

    assert_eq!(
        running.len(),
        4,
        "each turn must expose exactly one awaiting and one active phase"
    );
    assert_eq!(
        running
            .iter()
            .filter_map(|index| match &observed[*index] {
                SessionEventKind::StatusChanged { detail, .. } => detail.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![
            "turn phase: awaiting provider",
            "turn phase: provider active",
            "turn phase: awaiting provider",
            "turn phase: provider active",
        ],
        "executor lifecycle statuses stay filtered while Borg phases remain deterministic"
    );
    assert_eq!(completed.len(), 2);
    assert_eq!(ready.len(), 1, "executor Ready events must be filtered");
    assert!(
        ready[0] > completed[1],
        "Ready must follow the final queued TurnCompleted event"
    );
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn provider_setup_stall_has_a_durable_terminal_boundary() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("hang".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(HungProviderExecutor),
                actor_store,
            )
            .await
        }
    });

    let mut observed = Vec::new();
    loop {
        // The event this waits for IS the setup-liveness timeout firing, so the
        // wait has to outlast that budget plus the watchdog's poll, not be a
        // flat two seconds. Derived from the constant so the two cannot drift.
        let event = tokio::time::timeout(
            PROVIDER_SETUP_LIVENESS_TIMEOUT + Duration::from_secs(2),
            event_rx.recv(),
        )
        .await
        .expect("liveness timeout is bounded")
        .expect("actor remains attached");
        let ready = matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        );
        observed.push(event.kind);
        if ready {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert!(observed.iter().any(|kind| matches!(
        kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Running,
            detail: Some(detail),

            ..
        } if detail == TurnPhase::AwaitingProvider.detail()
    )));
    assert!(observed.iter().any(|kind| matches!(
        kind,
        SessionEventKind::TurnCompleted {
            message_id: completed,
            final_text,
            error: Some(error),
            ..
        } if *completed == message_id && final_text.is_empty()
            && error.contains("liveness timeout while awaiting provider")
    )));

    let durable = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    let durable = durable.read(session_id).await.unwrap();
    assert!(durable.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::TurnCompleted {
            message_id: completed,
            error: Some(error),
            ..
        } if *completed == message_id
            && error.contains("liveness timeout while awaiting provider")
    )));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn intermediate_narration_does_not_start_provider_drain_timeout() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Claude,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("consult the peer".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(NarrationThenDelayedCompletionExecutor),
                actor_store,
            )
            .await
        }
    });

    let mut observed = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("delayed consultation remains live");
        let Some(event) = event else {
            panic!("session ended early: {:?}", actor.await.unwrap());
        };
        let ready = matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        );
        observed.push(event.kind);
        if ready {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert!(observed.iter().any(|kind| matches!(
        kind,
        SessionEventKind::TurnCompleted {
            message_id: completed_id,
            final_text,
            error: None,
            ..
        } if *completed_id == message_id && final_text == "consultation complete"
    )));
    assert!(!observed.iter().any(|kind| matches!(
        kind,
        SessionEventKind::Error { message }
            if message.contains("provider draining")
    )));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn executor_ready_has_a_bounded_provider_drain() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Claude,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish and hang".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(ReadyThenHungExecutor),
                actor_store,
            )
            .await
        }
    });

    let mut observed = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("provider drain timeout is bounded")
            .expect("session remains attached");
        let ready = matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        );
        observed.push(event.kind);
        if ready {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let completed = observed.iter().position(|kind| {
        matches!(
            kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_id,
                error: Some(error),
                ..
            } if *completed_id == message_id && error.contains("provider draining")
        )
    });
    let ready = observed.iter().position(|kind| {
        matches!(
            kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        )
    });
    assert!(
        completed.is_some(),
        "draining timeout must complete the turn"
    );
    assert!(
        ready.is_some_and(|ready| ready > completed.unwrap()),
        "Ready must follow the draining TurnCompleted boundary"
    );
    assert!(observed.iter().any(|kind| matches!(
        kind,
        SessionEventKind::Message {
            actor: EventActor::Assistant,
            text,
            status: MessageStatus::Complete,
            ..
        } if text == "final answer"
    )));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_immediate_input_is_persisted_as_queue_before_turn_admission() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let cwd = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RecordingExecutor {
        seen: Arc::clone(&seen),
        called,
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id,
            text: "start this idle turn".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();

    let mut in_progress_delivery = None;
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("idle prompt reaches a terminal turn boundary")
            .expect("session remains attached");
        if let SessionEventKind::Message {
            message_id: event_message_id,
            status: MessageStatus::InProgress,
            delivery,
            ..
        } = &event.kind
            && *event_message_id == message_id
        {
            in_progress_delivery = *delivery;
        }
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_id,
                error: None,
                ..
            } if completed_id == message_id
        ) {
            break;
        }
    }

    assert_eq!(in_progress_delivery, Some(PromptDelivery::Queue));
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    let action = store.action(session_id, message_id).await.unwrap().unwrap();
    assert_eq!(action.kind, crate::SessionActionKind::Prompt);
    assert_eq!(action.state, crate::SessionActionState::Completed);
    assert_eq!(seen.lock().unwrap().len(), 1);
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stopping_an_active_turn_marks_its_prompt_failed() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(HungProviderExecutor),
                actor_store,
            )
            .await
        }
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id,
            text: "stop me".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("prompt enters the active turn")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::Message {
                message_id: event_message_id,
                status: MessageStatus::InProgress,
                ..
            } if event_message_id == message_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let mut terminal_events = Vec::new();
    while let Some(event) = event_rx.recv().await {
        terminal_events.push(event.kind);
    }
    assert!(terminal_events.iter().any(|kind| matches!(
        kind,
        SessionEventKind::Message {
            message_id: event_message_id,
            status: MessageStatus::Failed,
            ..
        } if *event_message_id == message_id
    )));
    assert!(terminal_events.iter().any(|kind| matches!(
        kind,
        SessionEventKind::TurnCompleted {
            message_id: event_message_id,
            error: Some(error),
            ..
        } if *event_message_id == message_id && error == "session stopped during turn"
    )));

    let durable = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    let durable = durable.read(session_id).await.unwrap();
    assert!(durable.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message {
            message_id: event_message_id,
            status: MessageStatus::Failed,
            ..
        } if *event_message_id == message_id
    )));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn detached_live_projection_cannot_block_durable_turn_terminalization() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(2);
    let (event_tx, event_rx) = mpsc::channel(1);
    drop(event_rx);
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store: Arc<dyn SessionStore> = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let (actor_result_tx, mut actor_result_rx) = tokio::sync::oneshot::channel();
    let actor_store = Arc::clone(&session_store);
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        async move {
            let result = run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("hang while detached".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(HungProviderExecutor),
                actor_store,
            )
            .await;
            let _ = actor_result_tx.send(result.as_ref().map(|_| ()).map_err(ToString::to_string));
            result
        }
    });

    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let durable = session_store.read(session_id).await.unwrap();
            if durable.iter().any(|event| {
                matches!(
                    &event.kind,
                    SessionEventKind::TurnStarted {
                        message_id: started,
                        ..
                    } if *started == message_id
                )
            }) {
                break;
            }
            tokio::select! {
                result = &mut actor_result_rx => {
                    panic!("detached actor exited before the durable turn boundary: {result:?}");
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("detached actor can reach the durable turn boundary");
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let durable = session_store.read(session_id).await.unwrap();
            if durable.iter().any(|event| {
                matches!(
                    &event.kind,
                    SessionEventKind::TurnCompleted {
                        message_id: completed,
                        error: Some(error),
                        ..
                    } if *completed == message_id && error.contains("liveness timeout")
                )
            }) {
                break;
            }
            tokio::select! {
                result = &mut actor_result_rx => {
                    panic!("detached actor exited before durable terminalization: {result:?}");
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("detached consumer can recover the durable timeout boundary");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, actor)
        .await
        .expect("detached projection cannot wedge the actor")
        .unwrap()
        .unwrap();

    let durable = session_store.read(session_id).await.unwrap();
    assert!(durable.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::TurnCompleted {
            message_id: completed,
            error: Some(error),
            ..
        } if *completed == message_id && error.contains("liveness timeout")
    )));
    assert!(matches!(
        durable.last().map(|event| &event.kind),
        Some(SessionEventKind::StatusChanged {
            status: SessionStatus::Stopped,
            ..
        })
    ));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn all_queued_prompts_can_be_recalled_at_the_turn_completion_boundary() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let queued_message_ids = [Uuid::new_v4(), Uuid::new_v4()];
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let executor = Arc::new(BoundaryQueueExecutor {
        turns: Arc::clone(&turns),
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, first_started.notified())
        .await
        .expect("first turn starts");
    for (message_id, text) in queued_message_ids
        .into_iter()
        .zip(["recall first", "recall second"])
    {
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id,
                text: text.to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
    }
    let mut queued = Vec::new();
    while queued.len() < queued_message_ids.len() {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("queued event arrives")
            .expect("session event stream remains open");
        if let SessionEventKind::Message {
            message_id,
            status: MessageStatus::Queued,
            ..
        } = event.kind
            && queued_message_ids.contains(&message_id)
        {
            queued.push(message_id);
        }
    }

    release_first.notify_one();
    tokio::task::yield_now().await;
    command_tx
        .send(HostCommand::RecallQueuedPrompt {
            session_id,
            message_id: None,
        })
        .await
        .unwrap();
    let mut recalled = Vec::new();
    while recalled.len() < queued_message_ids.len() {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("recall event arrives")
            .expect("session event stream remains open");
        if let SessionEventKind::PromptRecalled { message_id, .. } = event.kind
            && queued_message_ids.contains(&message_id)
        {
            recalled.push(message_id);
        }
    }
    assert_eq!(recalled, queued_message_ids);

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(
            turns.lock().unwrap().as_slice(),
            [(
                "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>".to_string(),
                Vec::new()
            )]
        );
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn recalled_queue_prompt_is_not_started_after_the_pre_turn_handoff() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let queued_message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel::<SessionEvent>(64);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let queued_ready = Arc::new(Notify::new());
    let handoff_ready = Arc::new(Notify::new());
    let release_handoff = Arc::new(Notify::new());
    let recalled_seen = Arc::new(Notify::new());
    let cwd = root.path().to_path_buf();
    let executor = Arc::new(BoundaryQueueExecutor {
        turns: Arc::clone(&turns),
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    });
    let collector = tokio::spawn({
        let queued_ready = Arc::clone(&queued_ready);
        let handoff_ready = Arc::clone(&handoff_ready);
        let release_handoff = Arc::clone(&release_handoff);
        let recalled_seen = Arc::clone(&recalled_seen);
        async move {
            while let Some(event) = event_rx.recv().await {
                match &event.kind {
                    SessionEventKind::Message {
                        message_id,
                        status: MessageStatus::Queued,
                        ..
                    } if *message_id == queued_message_id => queued_ready.notify_one(),
                    SessionEventKind::Message {
                        message_id,
                        status: MessageStatus::InProgress,
                        ..
                    } if *message_id == queued_message_id => {
                        handoff_ready.notify_one();
                        release_handoff.notified().await;
                    }
                    SessionEventKind::PromptRecalled { message_id, .. }
                        if *message_id == queued_message_id =>
                    {
                        recalled_seen.notify_one()
                    }
                    _ => {}
                }
            }
        }
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, first_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: queued_message_id,
            text: "recall during handoff".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, queued_ready.notified())
        .await
        .expect("queued prompt is durable before the turn ends");
    release_first.notify_one();

    tokio::time::timeout(EVENT_TIMEOUT, handoff_ready.notified())
        .await
        .expect("queued prompt reaches the pre-turn handoff");
    command_tx
        .send(HostCommand::RecallQueuedPrompt {
            session_id,
            message_id: Some(queued_message_id),
        })
        .await
        .unwrap();
    release_handoff.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, recalled_seen.notified())
        .await
        .expect("recall is durable before provider admission");

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    collector.await.unwrap();

    assert_eq!(turns.lock().unwrap().len(), 1);
    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .action(session_id, queued_message_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Cancelled
    );
    assert!(
        !store
            .read(session_id)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                event.kind,
                SessionEventKind::TurnStarted {
                    message_id,
                    ..
                } if message_id == queued_message_id
            ))
    );
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn multiple_queue_mode_prompts_drain_fifo_after_a_natural_turn_boundary() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let queued_message_ids = [Uuid::new_v4(), Uuid::new_v4()];
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let executor = Arc::new(BoundaryQueueExecutor {
        turns: Arc::clone(&turns),
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, first_started.notified())
        .await
        .expect("first turn starts");

    for (message_id, text) in queued_message_ids.iter().copied().zip(["second", "third"]) {
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id,
                text: text.to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
    }
    let mut queued = Vec::new();
    while queued.len() < queued_message_ids.len() {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("queued event arrives")
            .expect("session event stream remains open");
        if let SessionEventKind::Message {
            message_id,
            status: MessageStatus::Queued,
            ..
        } = event.kind
            && queued_message_ids.contains(&message_id)
        {
            queued.push(message_id);
        }
    }

    // Releasing the first turn must batch all queue-mode prompts at the
    // natural boundary. They are one provider input, in FIFO text order.
    release_first.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            if turns.lock().unwrap().len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all queued turns drain");
    assert_eq!(
        turns
            .lock()
            .unwrap()
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        [
            "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>",
            "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>\n<borg-message>{\"content\":\"second\\n\\nthird\",\"role\":\"user\"}</borg-message>",
        ]
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn interrupted_turn_reaches_fifo_drain_boundary() {
    assert_interrupted_fifo(CodingProvider::Codex, None, true, false).await;
}

#[tokio::test]
async fn claude_interrupt_preserves_queue_and_only_normalizes_expected_aborts() {
    for (error, expected) in [
        (
            "claude SDK error_during_execution: claude SDK returned subtype=error_during_execution",
            true,
        ),
        (
            r#"claude SDK error_during_execution: stopped "terminal_reason":"aborted_tools""#,
            true,
        ),
        (
            "claude SDK error_during_execution: permission denied",
            false,
        ),
    ] {
        assert_interrupted_fifo(CodingProvider::Claude, Some(error), expected, false).await;
    }
}

#[tokio::test]
async fn escape_flush_opencode_redirects_pending_input_without_user_stop() {
    assert_interrupted_fifo(CodingProvider::OpenCode, None, true, true).await;
}

async fn assert_interrupted_fifo(
    provider: CodingProvider,
    abort_error: Option<&'static str>,
    expected_interrupt: bool,
    flush: bool,
) {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider_sessions = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(InterruptibleQueueExecutor {
        abort_error,
        seen: Arc::clone(&seen),
        provider_sessions: Arc::clone(&provider_sessions),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("first turn starts");
    // Queued behind the running turn: sent as a burst, which is one request,
    // and the interrupt must still leave it to run.
    for (text, attachments) in [
        (
            "second [Image 1]",
            vec![PathBuf::from("/tmp/queued-image.png")],
        ),
        ("third", Vec::new()),
    ] {
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id: Uuid::new_v4(),
                text: text.to_string(),
                attachments,
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
    }
    command_tx
        .send(if flush {
            HostCommand::FlushPendingInput { session_id }
        } else {
            HostCommand::Interrupt { session_id }
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("queued turn starts after interruption");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let events = std::iter::from_fn(|| event_rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(
        events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::TurnCompleted {
                error: Some(error),
                ..
            } if error.starts_with("turn interrupted")
        )),
        expected_interrupt
    );
    assert!(!events.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Error { message }
            if message.contains("provider completed without a visible response")
    )));

    if let Some(error) = abort_error {
        assert_eq!(
            events.iter().any(|event| matches!(
                &event.kind, SessionEventKind::Error { message } if message == error
            )),
            !expected_interrupt
        );
    }

    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
                seen[0],
                (
                    "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>".to_string(),
                    Vec::new()
                )
            );
        if provider == CodingProvider::Codex {
            assert_eq!(
                seen[1].0,
                format_subscription_frame(&format_subscription_actor_value(
                    EventActor::User,
                    "second [Image 1]\n\nthird"
                ))
            );
        } else {
            // Escaped rather than a raw multi-line literal: this assertion
            // is nested one block deeper than it used to be, and the
            // re-indent that moved it silently indented the literal's second
            // line too, so the expected text grew four spaces it never had.
            assert!(subscription_prompt_ends_with(
                &seen[1].0,
                "second [Image 1]\n\nthird"
            ));
        }
        assert_eq!(
            seen[1].1,
            [PathBuf::from("/tmp/queued-image.png")],
            "queued image attachments must stay on their FIFO prompt"
        );
        if provider == CodingProvider::Codex {
            assert_eq!(
                provider_sessions.lock().unwrap().as_slice(),
                [None, Some("provider-session".to_string())],
                "interrupting a Codex turn must preserve its provider thread"
            );
        }
    }
    scratch.discard().await;
}

#[tokio::test]
async fn legacy_user_stop_does_not_block_background_wake_after_actor_restart() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let first_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    store.create_session(session_id).await.unwrap();
    // A prior actor generation ran a turn and then the human pressed Escape.
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: first_id,
            actor: EventActor::User,
            text: "first".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: first_id,
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::ProviderSessionLinked {
            provider_session_id: "codex-thread".to_string(),
            provider_turn_id: Some("codex-turn".to_string()),
            context_contract_version: Some(crate::agent::PROVIDER_CONTEXT_CONTRACT_VERSION),
        },
        SessionEventKind::TurnCompleted {
            message_id: first_id,
            provider_session_id: Some("codex-thread".to_string()),
            final_text: String::new(),
            error: Some("turn interrupted".to_string()),
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Ready,
            detail: Some("Interrupted".to_string()),
        },
        SessionEventKind::UserStopChanged { engaged: true },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let (command_tx, command_rx) = mpsc::channel(16);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider_sessions = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(InterruptibleQueueExecutor {
        abort_error: None,
        seen: Arc::clone(&seen),
        provider_sessions: Arc::clone(&provider_sessions),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    // Legacy stop events remain replayable but cannot suppress a new wake.
    command_tx
        .send(HostCommand::TeamPrompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "Team message from /root/worker:\n\npost-restart report".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
            wake: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("legacy stop replay must not block a background wake");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(seen.lock().unwrap().len(), 1);
    let events = std::iter::from_fn(|| event_rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(seen.lock().unwrap()[0].0.contains("post-restart report"));
    assert!(
        events
            .iter()
            .any(|event| matches!(&event.kind, SessionEventKind::TurnStarted { .. }))
    );
    scratch.discard().await;
}

#[tokio::test]
async fn interrupt_timeout_cannot_publish_ready_before_provider_cleanup_finishes() {
    assert_interrupt_waits_for_cleanup(false).await;
}

#[tokio::test]
async fn cooperative_native_interrupt_waits_for_process_cleanup_before_completion() {
    assert_interrupt_waits_for_cleanup(true).await;
}

async fn assert_interrupt_waits_for_cleanup(cooperative: bool) {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let started = Arc::new(Notify::new());
    let cleanup_started = Arc::new(Notify::new());
    let release_cleanup = Arc::new(Notify::new());
    let executor = Arc::new(CleanupBarrierExecutor {
        cooperative,
        started: Arc::clone(&started),
        cleanup_started: Arc::clone(&cleanup_started),
        release_cleanup: Arc::clone(&release_cleanup),
        cleanup_calls: AtomicUsize::new(0),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "run until interrupted".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, started.notified())
        .await
        .expect("provider starts");
    while event_rx.try_recv().is_ok() {}

    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), cleanup_started.notified())
        .await
        .expect("interrupt enters provider cleanup");

    let mut before_cleanup = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("cancelling is visible while cleanup remains blocked")
            .expect("session remains open");
        let cancelling = matches!(
            &event.kind,
            SessionEventKind::StatusChanged { detail: Some(detail), .. }
                if detail == "turn phase: cancelling"
        );
        before_cleanup.push(event);
        if cancelling {
            break;
        }
    }
    assert!(before_cleanup.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Running,
            detail: Some(detail),

            ..
        } if detail == "turn phase: cancelling"
    )));
    assert!(!before_cleanup.iter().any(|event| matches!(
        event.kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            ..
        } | SessionEventKind::TurnCompleted { .. }
    )));

    release_cleanup.notify_one();
    let mut saw_turn_completed = false;
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("terminal event after cleanup")
            .expect("session remains open");
        match event.kind {
            SessionEventKind::TurnCompleted { .. } => saw_turn_completed = true,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                detail: Some(detail),
                ..
            } if detail == "Interrupted" => {
                assert!(saw_turn_completed, "Ready must follow TurnCompleted");
                break;
            }
            _ => {}
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

/// Failure mode this pins: with provider cleanup unresponsive, a human who
/// presses Escape gets no terminal boundary until the cleanup bound expires.
/// That bound used to be the watchdog's, which is sized for recovering a wedged
/// provider unattended, so the cancelling footer could sit on screen for tens of
/// seconds after the keypress.
///
/// The ordering invariant is deliberately NOT changed here: `Ready` still
/// follows cleanup, which
/// `interrupt_timeout_cannot_publish_ready_before_provider_cleanup_finishes`
/// pins. Only the wait is human-sized. Note what this test does and does not
/// claim: it proves the human is answered promptly, NOT that the processes were
/// reaped -- an expired bound reports that they may still be running.
///
/// Measured on the real clock, deliberately, and not on a paused one.
///
/// A paused clock is the usual way to make a timing assertion deterministic,
/// but it cannot work here and narrowing the paused window does not rescue it.
/// The interval this test measures is not made of timers: between Escape and
/// the boundary the actor records terminal events through Postgres.
/// While a write is outstanding no task is runnable,
/// so a paused clock advances to the next armed timer -- and the turn loop's
/// watchdog poll re-arms every 20ms under cfg(test), so one slow real write can
/// be converted into an unbounded run of simulated advances. The reading it
/// would corrupt is exactly the one asserted below.
///
/// What keeps real time honest here is that the assertion is a ratio, not an
/// absolute: the boundary must land short of the watchdog budget this path used
/// to inherit. Under cfg(test) that is a 100ms human bound against a 500ms
/// watchdog budget, and under the old code the wait IS the watchdog budget, so
/// this fails loudly rather than marginally.
#[tokio::test]
async fn an_unresponsive_cleanup_answers_escape_on_a_human_bound() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let started = Arc::new(Notify::new());
    let cleanup_started = Arc::new(Notify::new());
    // Never released: this cleanup never returns.
    let release_cleanup = Arc::new(Notify::new());
    let executor = Arc::new(CleanupBarrierExecutor {
        cooperative: true,
        started: Arc::clone(&started),
        cleanup_started: Arc::clone(&cleanup_started),
        release_cleanup: Arc::clone(&release_cleanup),
        cleanup_calls: AtomicUsize::new(0),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "run until interrupted".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, started.notified())
        .await
        .expect("provider starts");

    let escape_at = std::time::Instant::now();
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, cleanup_started.notified())
        .await
        .expect("interrupt enters provider cleanup");

    let mut boundary_at = None;
    while boundary_at.is_none() {
        let event = tokio::time::timeout(TURN_WATCHDOG_STOP_TIMEOUT * 4, event_rx.recv())
            .await
            .expect("the human is answered without waiting on a cleanup that never returns")
            .expect("session remains open");
        if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
            boundary_at = Some(std::time::Instant::now());
        }
    }
    let waited = boundary_at.expect("terminal boundary observed") - escape_at;
    assert!(
        waited < TURN_WATCHDOG_STOP_TIMEOUT,
        "Escape must not inherit the watchdog budget: waited {waited:?}"
    );

    // The successor is unharmed: an explicit human prompt still runs a turn,
    // and the previous generation's cleanup never reached it.
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "carry on".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, started.notified())
        .await
        .expect("a successor turn still starts after an unresponsive cleanup");

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// Queue batching, end to end over the queue itself.
///
/// Failure mode this pins: with an active goal the actor admits one queued
/// prompt per model turn, so a backlog of team notifications is serviced one
/// note per provider turn. A 419-note backlog measured 191 system turns against
/// 16 human ones, with notes waiting hours. Nothing was lost or duplicated --
/// it is a service rate problem.
///
/// One test rather than a fixture per property, because the properties are only
/// meaningful together: batching is worthless if it drops a note, and dangerous
/// if it borrows human priority or swallows a class it should not.
#[test]
fn queued_team_notifications_batch_without_borrowing_priority_or_losing_members() {
    fn note(text: &str, attachment: &str) -> QueuedPrompt {
        QueuedPrompt {
            message_id: Uuid::new_v4(),
            text: text.into(),
            actor: EventActor::System,
            attachments: vec![std::path::PathBuf::from(attachment)],
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: false,
            batch: Vec::new(),
        }
    }

    let human = QueuedPrompt {
        actor: EventActor::User,
        ..note("a person is talking", "human.png")
    };
    let watcher_steer = QueuedPrompt {
        delivery: PromptDelivery::Steer,
        ..note("watcher output", "watch.png")
    };
    // Autonomy prompts and goal continuations are System but not visible.
    let autonomy = QueuedPrompt {
        visible: false,
        ..note("autonomy job", "job.png")
    };
    let continuation = note("usage limit continuation", "limit.png");
    // Only the first notes carry an image, so the member cap, not the
    // per-message image cap, is what bounds this batch.
    let notes: Vec<QueuedPrompt> = (0..40)
        .map(|i| {
            let mut prompt = note(&format!("note {i}"), "note.png");
            if i >= crate::MAX_PROMPT_IMAGES {
                prompt.attachments.clear();
            }
            prompt
        })
        .collect();
    let note_ids: Vec<Uuid> = notes.iter().map(|prompt| prompt.message_id).collect();

    let mut pending = VecDeque::new();
    pending.push_back(human.clone());
    pending.push_back(watcher_steer.clone());
    pending.push_back(autonomy.clone());
    pending.push_back(continuation.clone());
    for prompt in notes {
        pending.push_back(prompt);
    }

    let mut autonomy_ids = HashSet::new();
    autonomy_ids.insert(autonomy.message_id);
    coalesce_pending_team_notifications(&mut pending, &autonomy_ids, Some(continuation.message_id));

    // The member cap bounds one turn: 32 of the 40 notes merge, 8 remain queued
    // in order for the next turn. Nothing is expired.
    let merged = pending
        .iter()
        .find(|prompt| prompt.batch.len() > 1)
        .expect("the backlog batches");
    assert_eq!(merged.batch.len(), TEAM_BATCH_MAX_MEMBERS);
    assert_eq!(
        merged
            .batch
            .iter()
            .map(|entry| entry.message_id)
            .collect::<Vec<_>>(),
        note_ids[..TEAM_BATCH_MAX_MEMBERS].to_vec(),
        "members settle in arrival order, so every note keeps its durable identity"
    );
    assert_eq!(
        merged.attachments.len(),
        TEAM_BATCH_MAX_MEMBERS.min(crate::MAX_PROMPT_IMAGES),
        "every member's attachments survive the merge"
    );
    for index in 0..TEAM_BATCH_MAX_MEMBERS {
        assert!(merged.text.contains(&format!("note {index}")));
    }

    // The batch never borrows human standing.
    assert_eq!(merged.actor, EventActor::System);
    assert_eq!(merged.delivery, PromptDelivery::Queue);
    assert!(!merged.interrupt_batch);

    // Human priority is untouched: the person is still admitted first.
    let admitted = pop_next_pending_prompt(&mut pending, false).expect("a prompt is admitted");
    assert_eq!(admitted.message_id, human.message_id);

    // Excluded classes kept their places rather than being absorbed.
    for excluded in [&watcher_steer, &autonomy, &continuation] {
        assert!(
            pending
                .iter()
                .any(|prompt| prompt.message_id == excluded.message_id && prompt.batch.is_empty()),
            "an excluded prompt must stay queued on its own"
        );
    }
    let remaining = pending
        .iter()
        .filter(|prompt| note_ids[TEAM_BATCH_MAX_MEMBERS..].contains(&prompt.message_id))
        .count();
    assert_eq!(remaining, note_ids.len() - TEAM_BATCH_MAX_MEMBERS);

    // A note too large for the byte cap still progresses instead of starving.
    let mut oversized = VecDeque::new();
    let huge = note(&"x".repeat(TEAM_BATCH_MAX_TEXT_BYTES + 1), "huge.png");
    let huge_id = huge.message_id;
    oversized.push_back(huge);
    oversized.push_back(note("small", "small.png"));
    coalesce_pending_team_notifications(&mut oversized, &HashSet::new(), None);
    let first = oversized
        .front()
        .expect("the oversized note is still queued");
    assert_eq!(first.message_id, huge_id);
    assert!(
        first.batch.is_empty(),
        "an oversized note is admitted alone rather than dragging another in"
    );

    // Re-running cannot grow an existing batch past the cap.
    let before = pending.clone();
    coalesce_pending_team_notifications(&mut pending, &autonomy_ids, Some(continuation.message_id));
    let rebatched = pending
        .iter()
        .find(|prompt| prompt.batch.len() > 1)
        .expect("the batch survives");
    assert!(
        rebatched.batch.len() <= TEAM_BATCH_MAX_MEMBERS,
        "counting members across an existing batch keeps re-entry bounded"
    );
    assert_eq!(
        before.len(),
        pending.len(),
        "re-entry neither drops nor invents prompts"
    );
}

#[tokio::test]
async fn rejected_multimodal_steer_falls_back_to_the_front_of_the_fifo() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(32);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let steers = Arc::new(Mutex::new(Vec::new()));
    let turn_started = Arc::new(Notify::new());
    let steer_seen = Arc::new(Notify::new());
    let executor = Arc::new(RejectingSteerExecutor {
        turns: Arc::clone(&turns),
        steers: Arc::clone(&steers),
        turn_started: Arc::clone(&turn_started),
        steer_seen: Arc::clone(&steer_seen),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    let image = PathBuf::from("/tmp/steered-image.png");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "inspect this [Image 1]".to_string(),
            attachments: vec![image.clone()],
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_seen.notified())
        .await
        .expect("provider receives the multimodal steer");
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("rejected steer starts as the next queued turn");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(
        steers.lock().unwrap().as_slice(),
        [("inspect this [Image 1]".to_string(), vec![image.clone()])]
    );
    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let turns = turns.lock().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(
                turns[0],
                (
                    "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>".to_string(),
                    Vec::new()
                )
            );
        assert_eq!(
            turns[1].0,
            "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>\n<borg-message>{\"content\":\"inspect this [Image 1]\",\"role\":\"user\"}</borg-message>"
        );
        assert_eq!(turns[1].1, [image]);
    }
    scratch.discard().await;
}

async fn assert_native_steer_settlement(marker_first: bool, fold: bool) {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let steer_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let turn_started = Arc::new(Notify::new());
    let steer_handled = Arc::new(Notify::new());
    let executor = Arc::new(NativeFoldSteerExecutor {
        turn_started: Arc::clone(&turn_started),
        steer_handled: Arc::clone(&steer_handled),
        marker_first,
        fold,
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::OpenRouter,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "start the turn".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: steer_id,
            text: "fold this in".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_handled.notified())
        .await
        .expect("provider handles the steer");
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    if !fold {
        // The requeued steer opens the next turn on its own. Waiting for that
        // turn rather than stopping into it is what makes "delivered, not
        // lost" an observation instead of a race.
        tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
            .await
            .expect("the requeued steer is delivered on the next turn");
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor)
        .await
        .expect("session stops");

    let journal = store.read(session_id).await.unwrap();
    let completions = journal
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                SessionEventKind::Message {
                    message_id,
                    status: MessageStatus::Complete,
                    ..
                } if *message_id == steer_id
            )
        })
        .collect::<Vec<_>>();
    if fold {
        let marker = journal
            .iter()
            .find(|event| {
                matches!(
                    &event.kind,
                    SessionEventKind::ProviderEvent { kind, .. }
                        if kind == NATIVE_STEER_APPLIED
                )
            })
            .expect("the fold marker is durable");
        assert_eq!(
            completions.len(),
            1,
            "a folded steer completes exactly once"
        );
        assert!(
            marker.sequence < completions[0].sequence,
            "the marker is persisted before the completion it justifies, whichever \
             order the provider acknowledged and folded in"
        );
    } else {
        // Never settled as consumed: that is what the marker is for, and
        // there was no marker.
        assert!(
            !journal.iter().any(|event| matches!(
                &event.kind,
                SessionEventKind::Message {
                    message_id,
                    status: MessageStatus::Complete,
                    delivery: Some(PromptDelivery::Steer),
                    ..
                } if *message_id == steer_id
            )),
            "an accepted steer the model was never handed must not be settled as consumed"
        );
        // Returned to the input queue rather than dropped...
        assert!(
            journal.iter().any(|event| matches!(
                &event.kind,
                SessionEventKind::Message {
                    message_id,
                    status: MessageStatus::Queued,
                    delivery: Some(PromptDelivery::Queue),
                    ..
                } if *message_id == steer_id
            )),
            "it is requeued as ordinary input"
        );
        // ...and actually handed to the model on the next turn. Asserting the
        // queue still held it was wrong: by then it has been taken off the
        // queue and delivered, which is the outcome this is here to require.
        assert!(
            journal.iter().any(|event| matches!(
                &event.kind,
                SessionEventKind::TurnStarted { message_id, .. } if *message_id == steer_id
            )),
            "and a turn is opened for it, so it is delivered rather than lost"
        );
    }
    scratch.discard().await;
}

#[tokio::test]
async fn a_native_steer_completes_only_once_its_fold_is_journaled() {
    // An acknowledgement says the provider accepted the text for admission.
    // Only the journaled fold says the model was handed it, so it is the only
    // thing that may complete a native steer -- and the two can arrive in
    // either order without changing the outcome.
    assert_native_steer_settlement(false, true).await;
    assert_native_steer_settlement(true, true).await;
    // Accepted, then the turn ends without a fold. Completing here would
    // record input the model never saw and silently lose the human's steer.
    assert_native_steer_settlement(false, false).await;
}

#[test]
fn a_fold_marker_is_read_from_the_array_the_harness_emits() {
    // The protocol is `message_ids`, because one fold can capture several
    // steer controls. This is pinned separately from the actor tests: a fake
    // executor that emits whatever the actor happens to read agrees with
    // itself and proves nothing about the harness.
    let marker = |payload: Value| SessionEventKind::ProviderEvent {
        provider: CodingProvider::OpenRouter,
        kind: NATIVE_STEER_APPLIED.to_string(),
        payload,
    };
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    assert_eq!(
        native_steer_applied_to(&marker(
            json!({ "message_ids": [first.to_string(), second.to_string()] })
        )),
        vec![first, second]
    );
    assert_eq!(
        native_steer_applied_to(&marker(json!({ "message_id": first.to_string() }))),
        vec![first]
    );
    assert!(
        native_steer_applied_to(&SessionEventKind::ProviderEvent {
            provider: CodingProvider::OpenRouter,
            kind: "something_else".to_string(),
            payload: json!({ "message_ids": [first.to_string()] }),
        })
        .is_empty()
    );
}

#[tokio::test]
async fn a_fold_marker_settles_every_steer_batched_under_one_acknowledgement() {
    // Grouped dispatch folds several steers into one request under a single
    // acknowledgement id, and the marker can only name the representative the
    // combined text was built from. Settling that one alone would strand the
    // rest and re-deliver them at teardown.
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let (events, _events_rx) = mpsc::channel::<SessionEvent>(64);
    let representative = Uuid::new_v4();
    let folded_in = Uuid::new_v4();
    let acknowledgement_id = Uuid::new_v4();
    let steer = |message_id: Uuid| PendingSteer {
        wake: false,
        prompt: QueuedPrompt {
            message_id,
            text: "batched".to_string(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
            visible: true,
            interrupt_batch: false,
            batch: Vec::new(),
        },
        acknowledgement_id,
        admission: SteerAdmission::pending(),
        state: PendingSteerState::AwaitingAcknowledgement,
        attempt_boundary: 0,
    };
    let mut pending_steers = VecDeque::from(vec![steer(representative), steer(folded_in)]);
    let mut awaiting = HashMap::new();

    settle_marked_native_steers(
        representative,
        &mut pending_steers,
        &mut journal,
        &events,
        session_id,
        &mut awaiting,
    )
    .await
    .unwrap();

    assert!(
        pending_steers.is_empty(),
        "the whole batch settles, not only the prompt the marker names"
    );
    let settled = store.read(session_id).await.unwrap();
    for message_id in [representative, folded_in] {
        assert!(
            settled.iter().any(|event| matches!(
                &event.kind,
                SessionEventKind::Message {
                    message_id: id,
                    status: MessageStatus::Complete,
                    ..
                } if *id == message_id
            )),
            "every batched steer reaches Complete"
        );
    }
    scratch.discard().await;
}

#[tokio::test]
async fn accepted_codex_steer_is_settled_before_turn_is_interrupted() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let followup_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let turn_started = Arc::new(Notify::new());
    let steer_accepted = Arc::new(Notify::new());
    let executor = Arc::new(CommittingSteerExecutor {
        turn_started: Arc::clone(&turn_started),
        steer_accepted: Arc::clone(&steer_accepted),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "steer at the next boundary".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_accepted.notified())
        .await
        .expect("provider accepts steer transport");

    let mut transitions = Vec::new();
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("interrupted steer status arrives")
            .expect("session remains open");
        if let SessionEventKind::Message {
            message_id,
            status,
            delivery: Some(delivery),
            ..
        } = event.kind
            && message_id == followup_id
        {
            transitions.push((status, delivery));
            if status == MessageStatus::Complete && delivery == PromptDelivery::Steer {
                break;
            }
        }
    }
    assert_eq!(
        transitions,
        [
            (MessageStatus::Queued, PromptDelivery::Steer),
            (MessageStatus::InProgress, PromptDelivery::Steer),
            (MessageStatus::Complete, PromptDelivery::Steer),
        ],
        "provider-accepted input must settle before a later interruption can resurrect it"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn escape_flush_cancels_and_resumes_pending_input() {
    for provider in [CodingProvider::Codex, CodingProvider::Claude] {
        assert_interrupted_fifo(provider, None, true, true).await;
    }
}

#[tokio::test]
async fn accepted_claude_steer_is_settled_before_turn_is_interrupted() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let followup_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let turn_started = Arc::new(Notify::new());
    let steer_accepted = Arc::new(Notify::new());
    let executor = Arc::new(CommittingSteerExecutor {
        turn_started: Arc::clone(&turn_started),
        steer_accepted: Arc::clone(&steer_accepted),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Claude,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "steer at the next boundary".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_accepted.notified())
        .await
        .expect("Claude accepts steer transport");

    let mut transitions = Vec::new();
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("interrupted Claude steer status arrives")
            .expect("session remains open");
        if let SessionEventKind::Message {
            message_id,
            status,
            delivery: Some(delivery),
            ..
        } = event.kind
            && message_id == followup_id
        {
            transitions.push((status, delivery));
            if matches!(status, MessageStatus::Complete | MessageStatus::Failed)
                && delivery == PromptDelivery::Steer
            {
                break;
            }
        }
    }
    // Claude reports consumption per stdin message, so an accepted steer stays
    // InProgress (pending input) until the CLI starts it. An interrupt before
    // that settles it as Failed, like the interrupted prompt itself, rather
    // than claiming the model saw it; either way it is settled and cannot be
    // resurrected by the interruption.
    assert_eq!(
        transitions,
        [
            (MessageStatus::Queued, PromptDelivery::Steer),
            (MessageStatus::InProgress, PromptDelivery::Steer),
            (MessageStatus::Failed, PromptDelivery::Steer),
        ],
        "provider-accepted Claude input must settle before a later interruption can resurrect it"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn rejected_codex_steer_retries_at_the_next_tool_boundary() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let followup_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let turn_started = Arc::new(Notify::new());
    let first_attempt_rejected = Arc::new(Notify::new());
    let release_tool_boundary = Arc::new(Notify::new());
    let retry_accepted = Arc::new(Notify::new());
    let executor = Arc::new(BoundaryRetrySteerExecutor {
        turn_started: Arc::clone(&turn_started),
        first_attempt_rejected: Arc::clone(&first_attempt_rejected),
        release_tool_boundary: Arc::clone(&release_tool_boundary),
        retry_accepted: Arc::clone(&retry_accepted),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "apply after the running tool".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, first_attempt_rejected.notified())
        .await
        .expect("first steer attempt is rejected");

    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut transitions = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let SessionEventKind::Message {
            message_id,
            status,
            delivery: Some(delivery),
            ..
        } = event.kind
            && message_id == followup_id
        {
            transitions.push((status, delivery));
        }
    }
    assert_eq!(
        transitions,
        [(MessageStatus::Queued, PromptDelivery::Steer)],
        "a transient rejection must not downgrade a same-turn steer"
    );

    release_tool_boundary.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, retry_accepted.notified())
        .await
        .expect("steer retries when the tool completes");
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("interrupted retry event arrives")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::Message {
                message_id,
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
                ..
            } if message_id == followup_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn compaction_defers_steers_preserves_next_attachments_and_respects_stop() {
    struct ControlledTurn {
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: mpsc::Receiver<AgentTurnControl>,
        finish: oneshot::Sender<()>,
    }
    struct ControlledExecutor(mpsc::Sender<ControlledTurn>);
    #[async_trait::async_trait]
    impl AgentTurnExecutor for ControlledExecutor {
        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            let (finish, finished) = oneshot::channel();
            self.0
                .send(ControlledTurn {
                    turn,
                    events,
                    controls: controls.unwrap(),
                    finish,
                })
                .await
                .unwrap();
            finished.await?;
            Ok(AgentTurnResult {
                provider_session_id: Some("provider-session".to_string()),
                final_text: String::new(),
            })
        }
    }
    async fn next<T>(rx: &mut mpsc::Receiver<T>) -> T {
        tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
            .await
            .expect("session makes progress")
            .expect("channel remains open")
    }
    async fn observe(rx: &mut mpsc::Receiver<SessionEvent>, kind: &SessionEventKind) {
        loop {
            if serde_json::to_value(next(rx).await.kind).unwrap()
                == serde_json::to_value(kind).unwrap()
            {
                break;
            }
        }
    }
    let tool_boundary = || SessionEventKind::ToolCompleted {
        tool_call_id: "tool-1".to_string(),
        output: "done".to_string(),
        output_ref: None,
        is_error: false,
        input: None,
        input_ref: None,
        parent_tool_call_id: None,
    };
    for completion_kind in ["context_compaction", "item/completed:contextCompaction"] {
        for stop in [false, true] {
            let root = tempdir().unwrap();
            let journal_path = root.path().join("session.lock");
            let session_id = Uuid::new_v4();
            let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
            let store: Arc<dyn SessionStore> = Arc::new(store);
            store.create_session(session_id).await.unwrap();
            let (command_tx, command_rx) = mpsc::channel(8);
            let (event_tx, mut event_rx) = mpsc::channel(128);
            let (turn_tx, mut turns) = mpsc::channel(8);
            let actor_store = Arc::clone(&store);
            let actor = tokio::spawn(async move {
                run_session_actor(
                    &journal_path,
                    session_id,
                    LaunchSession {
                        request_id: Uuid::new_v4(),
                        cwd: root.path().to_path_buf(),
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: None,
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    Arc::new(ControlledExecutor(turn_tx)),
                    actor_store,
                )
                .await
            });
            let prompt = |message_id, delivery| HostCommand::Prompt {
                session_id,
                message_id,
                text: "follow up".to_string(),
                attachments: vec![PathBuf::from("screenshot.png")],
                output_schema: None,
                delivery,
            };
            command_tx
                .send(prompt(Uuid::new_v4(), PromptDelivery::Steer))
                .await
                .unwrap();
            let mut active = next(&mut turns).await;
            let rejected_id = Uuid::new_v4();
            command_tx
                .send(prompt(rejected_id, PromptDelivery::Steer))
                .await
                .unwrap();
            let AgentTurnControl::Steer {
                ack: rejected_ack, ..
            } = next(&mut active.controls).await
            else {
                panic!("initial steer");
            };
            // A boundary passes while the first acknowledgement is still outstanding.
            active.events.send(tool_boundary()).await.unwrap();
            let started = SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "item/started:contextCompaction".to_string(),
                payload: json!({}),
            };
            active.events.send(started.clone()).await.unwrap();
            observe(&mut event_rx, &started).await;
            let steer_id = Uuid::new_v4();
            let queued_id = Uuid::new_v4();
            for (message_id, delivery) in [
                (steer_id, PromptDelivery::Steer),
                (queued_id, PromptDelivery::Queue),
            ] {
                command_tx.send(prompt(message_id, delivery)).await.unwrap();
                observe(
                    &mut event_rx,
                    &SessionEventKind::Message {
                        message_id,
                        actor: EventActor::User,
                        text: "follow up".to_string(),
                        attachments: vec![PathBuf::from("screenshot.png")],
                        status: MessageStatus::Queued,
                        delivery: Some(delivery),
                    },
                )
                .await;
            }
            rejected_ack.send(Err("compacting".to_string())).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), active.controls.recv())
                    .await
                    .is_err(),
                "late rejection must not retry during compaction"
            );
            if stop {
                command_tx
                    .send(HostCommand::Interrupt { session_id })
                    .await
                    .unwrap();
                assert!(matches!(
                    next(&mut active.controls).await,
                    AgentTurnControl::Interrupt
                ));
            }
            let completed = SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: completion_kind.to_string(),
                payload: if completion_kind == "context_compaction" {
                    json!({"status": "completed"})
                } else {
                    json!({})
                },
            };
            active.events.send(completed.clone()).await.unwrap();
            observe(&mut event_rx, &completed).await;
            if !stop {
                let AgentTurnControl::Steer {
                    message_id,
                    attachments,
                    admission,
                    ack,
                    ..
                } = next(&mut active.controls).await
                else {
                    panic!("compaction completion retries the pending steer");
                };
                assert_eq!(message_id, rejected_id);
                assert_eq!(attachments, vec![PathBuf::from("screenshot.png"); 2]);
                assert!(admission.accept());
                ack.send(Ok(())).unwrap();
                for expected_id in [rejected_id, steer_id] {
                    observe(
                        &mut event_rx,
                        &SessionEventKind::Message {
                            message_id: expected_id,
                            actor: EventActor::User,
                            text: "follow up".to_string(),
                            attachments: vec![PathBuf::from("screenshot.png")],
                            status: MessageStatus::Complete,
                            delivery: Some(PromptDelivery::Steer),
                        },
                    )
                    .await;
                }
            }
            if stop {
                // Cancellation can close the turn before these late provider events.
                let _ = active.events.send(completed).await;
                let _ = active.events.send(tool_boundary()).await;
            } else {
                active.events.send(completed).await.unwrap();
                active.events.send(tool_boundary()).await.unwrap();
            }
            assert!(
                !matches!(
                    tokio::time::timeout(Duration::from_millis(50), active.controls.recv()).await,
                    Ok(Some(_))
                ),
                "stop, accepted steers, and Next input must not be retried on later boundaries"
            );
            if stop {
                let _ = active.finish.send(());
            } else {
                active.finish.send(()).unwrap();
            }
            // Escape cancels the active turn, not already-queued human input.
            // Rejected steers join that input.
            let queued = next(&mut turns).await;
            assert_eq!(queued.turn.message_id, queued_id);
            assert_eq!(
                queued.turn.attachments,
                vec![PathBuf::from("screenshot.png"); if stop { 3 } else { 1 }]
            );
            queued.finish.send(()).unwrap();
            command_tx
                .send(HostCommand::Stop { session_id })
                .await
                .unwrap();
            actor.await.unwrap().unwrap();
            scratch.discard().await;
        }
    }
}

#[tokio::test]
async fn unacknowledged_steer_does_not_block_interrupt_or_fifo_fallback() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let turn_started = Arc::new(Notify::new());
    let steer_seen = Arc::new(Notify::new());
    let executor = Arc::new(HoldingSteerExecutor {
        turns: Arc::clone(&turns),
        turn_started: Arc::clone(&turn_started),
        steer_seen: Arc::clone(&steer_seen),
        native: false,
        emit_output: false,
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");
    let followup_id = Uuid::new_v4();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "followup".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_seen.notified())
        .await
        .expect("provider receives steer");
    let mut transitions = Vec::new();

    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("unacknowledged steer falls back to the FIFO");
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the FIFO turn reaches a terminal boundary")
            .expect("session remains open");
        if let SessionEventKind::Message {
            message_id,
            status,
            delivery: Some(delivery),
            ..
        } = event.kind
            && message_id == followup_id
        {
            transitions.push((status, delivery));
            if status == MessageStatus::Complete {
                break;
            }
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    {
        let turns = turns.lock().unwrap();
        assert_eq!(turns.len(), 2);
        assert!(subscription_prompt_ends_with(&turns[0].0, "first"));
        assert!(subscription_prompt_ends_with(&turns[1].0, "followup"));
    }

    while let Some(event) = event_rx.recv().await {
        if let SessionEventKind::Message {
            message_id,
            status,
            delivery: Some(delivery),
            ..
        } = event.kind
            && message_id == followup_id
        {
            transitions.push((status, delivery));
        }
    }
    assert_eq!(
        transitions,
        [
            (MessageStatus::Queued, PromptDelivery::Steer),
            (MessageStatus::Queued, PromptDelivery::Queue),
            (MessageStatus::InProgress, PromptDelivery::Queue),
            (MessageStatus::Complete, PromptDelivery::Queue),
        ]
    );
    scratch.discard().await;
}

#[tokio::test]
async fn recalling_unacknowledged_active_steer_emits_prompt_recalled() {
    // Native harness steers wait for the tool boundary; until then they must
    // stay recallable, whether Up recalls everything or one message is named.
    for (native, targeted) in [(false, true), (false, false), (true, true), (true, false)] {
        let root = tempdir().unwrap();
        let journal_path = root.path().join("session.lock");
        let session_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(32);
        let turns = Arc::new(Mutex::new(Vec::new()));
        let turn_started = Arc::new(Notify::new());
        let steer_seen = Arc::new(Notify::new());
        let executor = Arc::new(HoldingSteerExecutor {
            turns,
            turn_started: Arc::clone(&turn_started),
            steer_seen: Arc::clone(&steer_seen),
            native,
            emit_output: false,
        });
        let actor_store = Arc::clone(&store);
        let actor = tokio::spawn(async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        });

        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id: Uuid::new_v4(),
                text: "first".to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
            })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
            .await
            .expect("first turn starts");

        // Two steers back to back: the second is drained behind the first and
        // must stay the human's, or Up cannot recall it.
        let followup_id = Uuid::new_v4();
        let drained_id = Uuid::new_v4();
        for (message_id, text) in [
            (followup_id, "recall this follow-up"),
            (drained_id, "and this one"),
        ] {
            command_tx
                .send(HostCommand::Prompt {
                    session_id,
                    message_id,
                    text: text.to_string(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                })
                .await
                .unwrap();
        }
        tokio::time::timeout(EVENT_TIMEOUT, steer_seen.notified())
            .await
            .expect("provider has received the unacknowledged steer");

        command_tx
            .send(HostCommand::RecallQueuedPrompt {
                session_id,
                // Up in the composer names no message; recall every pending one.
                message_id: targeted.then_some(drained_id),
            })
            .await
            .unwrap();
        let mut expected = if targeted {
            HashSet::from([drained_id])
        } else {
            HashSet::from([followup_id, drained_id])
        };
        let mut seen = Vec::new();
        while !expected.is_empty() {
            let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "recall event arrives (native={native}, targeted={targeted}) after {seen:?}"
                    )
                })
                .expect("session remains open");
            seen.push(
                format!("{:?}", event.kind)
                    .chars()
                    .take(160)
                    .collect::<String>(),
            );
            if let SessionEventKind::PromptRecalled { message_id, .. } = event.kind {
                expected.remove(&message_id);
            }
        }

        command_tx
            .send(HostCommand::Interrupt { session_id })
            .await
            .unwrap();
        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        scratch.discard().await;
    }
}

#[tokio::test]
async fn session_semantics_are_independent_of_turn_execution_location() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    std::fs::create_dir_all(root.path().join("managed-workspace")).unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(2);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RecordingExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
    });
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().join("managed-workspace"),
        provider: CodingProvider::Codex,
        model: Some("managed-model".to_string()),
        effort: Some("medium".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            launch,
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });
    let output_schema = json!({
        "type": "object",
        "required": ["answer"],
        "properties": {"answer": {"type": "string"}}
    });
    let message_id = Uuid::new_v4();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id,
            text: "work in the remote workspace".to_string(),
            attachments: Vec::new(),
            output_schema: Some(output_schema.clone()),
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    called.notified().await;
    let mut observed_managed_response = false;
    let mut observed_turn_completion = false;
    while !observed_turn_completion {
        let event = event_rx.recv().await.expect("session event");
        if matches!(
            &event.kind,
            SessionEventKind::Message {
                actor: EventActor::Assistant,
                text,
                ..
            } if text == "managed executor response"
        ) {
            observed_managed_response = true;
        }
        if matches!(
            &event.kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_message_id,
                provider_session_id,
                final_text,
                error: None,
            } if *completed_message_id == message_id
                && provider_session_id.as_deref() == Some("provider-session")
                && final_text == "managed executor response"
        ) {
            observed_turn_completion = true;
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    drop(command_tx);
    actor.await.unwrap().unwrap();

    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [(root.path().join("managed-workspace"), Some(output_schema))]
    );
    while let Some(event) = event_rx.recv().await {
        if matches!(
            &event.kind,
            SessionEventKind::Message {
                actor: EventActor::Assistant,
                text,
                ..
            } if text == "managed executor response"
        ) {
            observed_managed_response = true;
        }
    }
    assert!(observed_managed_response);
    assert!(observed_turn_completion);
    scratch.discard().await;
}

#[tokio::test]
async fn compaction_after_provider_switch_rehydrates_the_new_provider_session() {
    const EVENT_WAIT: Duration = Duration::from_secs(30);
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let released = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(CrossProviderCompactionExecutor {
        seen: Arc::clone(&seen),
        released: Arc::clone(&released),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Claude,
                    model: Some("claude-test".to_string()),
                    effort: Some("medium".to_string()),
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let first_id = Uuid::new_v4();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: first_id,
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_WAIT, event_rx.recv())
            .await
            .expect("first turn completes")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted { message_id, error: None, .. }
                if message_id == first_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Configure {
            session_id,
            action: crate::SessionConfigAction::SetProvider {
                provider: CodingProvider::Codex,
                model: Some("gpt-test".to_string()),
            },
        })
        .await
        .unwrap();
    command_tx
        .send(HostCommand::Compact { session_id })
        .await
        .unwrap();

    let mut observed_compaction = false;
    let mut compaction_operation = None;
    let mut compaction_frames = 0;
    while !observed_compaction {
        let event = tokio::time::timeout(EVENT_WAIT, event_rx.recv())
            .await
            .expect("compaction completes")
            .expect("session remains open");
        if let SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind,
            payload,
        } = &event.kind
            && kind == "context_compaction"
        {
            let operation_id = payload["operation_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .expect("actor compaction frame has an execution identity");
            assert_eq!(
                *compaction_operation.get_or_insert(operation_id),
                operation_id
            );
            compaction_frames += 1;
        }
        observed_compaction = matches!(
            event.kind,
            SessionEventKind::ProviderEvent { provider: CodingProvider::Codex, kind, payload }
                if kind == "context_compaction" && payload["status"] == "completed"
        );
    }

    assert!(
        compaction_frames >= 2,
        "start and completion share one operation"
    );

    let followup_id = Uuid::new_v4();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "continue".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(EVENT_WAIT, event_rx.recv())
            .await
            .expect("follow-up turn completes")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted { message_id, error: None, .. }
                if message_id == followup_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    drop(command_tx);
    actor.await.unwrap().unwrap();

    assert_eq!(
        released.lock().unwrap().as_slice(),
        [CodingProvider::Claude]
    );

    assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                (
                    CodingProvider::Claude,
                    None,
                    "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>".to_string(),
                ),
                (
                    CodingProvider::Codex,
                    Some("codex-compacted-session".to_string()),
                    format_subscription_frame(&format_subscription_actor_value(
                        EventActor::User,
                        "continue"
                    )),
                ),
            ]
        );
    scratch.discard().await;
}

#[tokio::test]
async fn clear_context_starts_the_next_turn_without_provider_or_retained_context() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ContextRecordingExecutor {
        seen: Arc::clone(&seen),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    for text in ["first", "second"] {
        command_tx
            .send(if text == "second" {
                HostCommand::ClearContext { session_id }
            } else {
                HostCommand::Prompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: text.to_string(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                }
            })
            .await
            .unwrap();
        let awaited_clear = text == "second";
        while let Some(event) = event_rx.recv().await {
            if (awaited_clear && matches!(event.kind, SessionEventKind::ContextCleared))
                || (!awaited_clear && matches!(event.kind, SessionEventKind::TurnCompleted { .. }))
            {
                break;
            }
        }
        if awaited_clear {
            command_tx
                .send(HostCommand::Prompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: text.to_string(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                })
                .await
                .unwrap();
            while let Some(event) = event_rx.recv().await {
                if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
                    break;
                }
            }
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                (
                    "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"first\",\"role\":\"user\"}</borg-message>".to_string(),
                    None
                ),
                (
                    "Borg canonical provider context v2. The history below is a read-only, provider-neutral projection of durable Borg state; answer the current request normally.\n<borg-message>{\"content\":\"second\",\"role\":\"user\"}</borg-message>".to_string(),
                    None
                ),
            ]
        );
    scratch.discard().await;
}

#[tokio::test]
async fn fresh_idle_session_has_one_durable_lifecycle() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(2);
    let (event_tx, mut event_rx) = mpsc::channel(8);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    drop(command_tx);

    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    run_session_actor(
        &journal_path,
        session_id,
        LaunchSession {
            request_id: Uuid::new_v4(),
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: Some(false),
            ultrafast: None,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            name: None,
            initial_prompt: None,
            capabilities: Default::default(),
            subagent_concurrency_limit: None,
            extension_skill_roots: Vec::new(),
            team_policy: None,
        },
        command_rx,
        event_tx,
        Arc::new(LocalAgentTurnExecutor::default()),
        Arc::clone(&store),
    )
    .await
    .unwrap();

    let mut observed = Vec::new();
    while let Some(event) = event_rx.recv().await {
        observed.push(event);
    }
    assert!(
        observed
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::PlanProjected { .. }))
    );
    let lifecycle: Vec<_> = observed
        .iter()
        .filter(|event| !matches!(event.kind, SessionEventKind::PlanProjected { .. }))
        .collect();
    assert_eq!(lifecycle.len(), 5);
    assert!(matches!(
        lifecycle[0].kind,
        SessionEventKind::SessionStarted
    ));
    assert!(matches!(
        lifecycle[1].kind,
        SessionEventKind::SessionConfigured { .. }
    ));
    assert!(matches!(
        lifecycle[2].kind,
        SessionEventKind::EffectiveCapabilitiesUpdated { .. }
    ));
    assert!(matches!(
        lifecycle[3].kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            ..
        }
    ));
    assert!(matches!(
        lifecycle[4].kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Stopped,
            ..
        }
    ));
    let journal_events = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    let journal_events = journal_events.read(session_id).await.unwrap();
    assert_eq!(
        journal_events
            .iter()
            .map(|event| (event.id, event.sequence))
            .collect::<Vec<_>>(),
        observed
            .iter()
            .map(|event| (event.id, event.sequence))
            .collect::<Vec<_>>()
    );
    scratch.discard().await;
}

#[tokio::test]
async fn durably_preadmitted_prompt_executes_once_after_actor_handoff() {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let postgres = Arc::new(postgres);
    let store: Arc<dyn SessionStore> = postgres.clone();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RecordingExecutor {
        seen: Arc::new(Mutex::new(Vec::new())),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_agent_session_with_store_and_writer(
            &root_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root_path.clone(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
            writer,
        )
        .await
    });

    loop {
        let event = event_rx.recv().await.expect("actor emits ready");
        if matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        ) {
            break;
        }
    }
    store
        .admit_prompt(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "saved before in-memory handoff".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id,
            text: "saved before in-memory handoff".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("preadmitted prompt reaches the executor");
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("preadmitted prompt completes")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::Message {
                message_id: event_message_id,
                status: MessageStatus::Complete,
                ..
            } if event_message_id == message_id
        ) {
            break;
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let statuses = store
        .read(session_id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::Message {
                message_id: event_message_id,
                status,
                ..
            } if event_message_id == message_id => Some(status),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            MessageStatus::Queued,
            MessageStatus::InProgress,
            MessageStatus::Complete,
        ]
    );
    assert_eq!(
        store
            .action(session_id, message_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Completed
    );
    scratch.discard().await;
}

#[tokio::test]
async fn the_session_store_runs_the_canonical_session_actor() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let (command_tx, command_rx) = mpsc::channel(2);
    let (event_tx, mut event_rx) = mpsc::channel(8);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    drop(command_tx);

    run_agent_session_with_store_and_writer(
        root.path(),
        session_id,
        LaunchSession {
            request_id: Uuid::new_v4(),
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: Some(false),
            ultrafast: None,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            name: None,
            initial_prompt: None,
            capabilities: Default::default(),
            subagent_concurrency_limit: None,
            extension_skill_roots: Vec::new(),
            team_policy: None,
        },
        command_rx,
        event_tx,
        Arc::new(LocalAgentTurnExecutor::default()),
        store.clone(),
        writer,
    )
    .await
    .unwrap();

    let mut observed = Vec::new();
    while let Some(event) = event_rx.recv().await {
        observed.push(event);
    }
    let stored = store.read(session_id).await.unwrap();
    assert_eq!(stored.len(), 6);
    assert!(
        stored
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::PlanProjected { .. }))
    );
    assert_eq!(
        stored
            .iter()
            .map(|event| (event.id, event.sequence))
            .collect::<Vec<_>>(),
        observed
            .iter()
            .map(|event| (event.id, event.sequence))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store.state(session_id).await.unwrap().status,
        Some(SessionStatus::Stopped)
    );
    scratch.discard().await;
}

#[tokio::test]
async fn an_autonomy_job_runs_through_the_session_turn_boundary() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let autonomy = store
        .autonomy_store()
        .await
        .unwrap()
        .expect("the Postgres store exposes the autonomy projection");
    let job = autonomy
        .enqueue(crate::EnqueueAutonomyJob {
            job_id: None,
            idempotency_key: format!("scheduled-{session_id}"),
            kind: "prompt".to_string(),
            payload: json!({"prompt": "run the scheduled verification"}),
            due_at: Utc::now(),
            max_attempts: 2,
            session_id: Some(session_id),
            goal_id: None,
        })
        .await
        .unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let actor = tokio::spawn({
        let root = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_agent_session_with_store_and_writer(
                &root,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root.clone(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(RecordingExecutor {
                    seen: Arc::new(Mutex::new(Vec::new())),
                    called: Arc::new(Notify::new()),
                }),
                store,
                writer,
            )
            .await
        }
    });

    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            if autonomy
                .get(job.job_id)
                .await
                .unwrap()
                .is_some_and(|job| job.state == crate::AutonomyJobState::Completed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("scheduled job completes through the actor");
    let completed = autonomy.get(job.job_id).await.unwrap().unwrap();
    assert_eq!(
        completed.result,
        Some(json!({"final_text": "managed executor response"}))
    );
    assert!(completed.attempt >= 1);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    while event_rx.try_recv().is_ok() {}
    scratch.discard().await;
}

#[tokio::test]
async fn a_blu_workflow_job_runs_without_blocking_the_session_actor() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let autonomy = store
        .autonomy_store()
        .await
        .unwrap()
        .expect("the Postgres store exposes the autonomy projection");
    let job = autonomy
        .enqueue(crate::EnqueueAutonomyJob {
            job_id: None,
            idempotency_key: format!("blu-scheduled-{session_id}"),
            kind: "blu_workflow".to_string(),
            payload: json!({"name": "scheduled", "source": "return 7"}),
            due_at: Utc::now(),
            max_attempts: 1,
            session_id: Some(session_id),
            goal_id: None,
        })
        .await
        .unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let actor = tokio::spawn({
        let root = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_agent_session_with_store_and_writer(
                &root,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root.clone(),
                    provider: CodingProvider::OpenRouter,
                    model: Some("openrouter/auto".to_string()),
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(LocalAgentTurnExecutor::default()),
                store,
                writer,
            )
            .await
        }
    });

    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            if autonomy
                .get(job.job_id)
                .await
                .unwrap()
                .is_some_and(|job| job.state == crate::AutonomyJobState::Completed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Blu workflow job completes");
    let completed = autonomy.get(job.job_id).await.unwrap().unwrap();
    assert_eq!(
        completed
            .result
            .as_ref()
            .and_then(|value| value["success"].as_bool()),
        Some(true)
    );
    let events = store.read(session_id).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::BluWorkflowStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::BluWorkflowCompleted { .. }))
    );
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    while event_rx.try_recv().is_ok() {}
    scratch.discard().await;
}

#[tokio::test]
async fn crash_reconciled_child_stop_is_durable_before_resumed_ready() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let cwd = root.path().to_path_buf();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: cwd.clone(),
            provider: CodingProvider::Codex,
            model: Some("gpt-test".to_string()),
            effort: Some("low".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Updated,
            agent: crate::SubagentSnapshot {
                lifecycle: None,
                source: None,
                desktop: false,
                session_id: child_id,
                parent_session_id: session_id,
                task_name: "/root/worker".to_string(),
                status: crate::SubagentStatus::Running,
                provider: CodingProvider::Codex,
                model: Some("gpt-test".to_string()),
                effort: Some("low".to_string()),
                fast: false,
                ultrafast: false,
                cwd: cwd.clone(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                detail: Some("turn phase: provider active".to_string()),
                final_text: None,
                usage: Default::default(),
                interrupted_by: None,
            },
            event: None,
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Stopped,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let child_path = root
        .path()
        .join("subagents")
        .join(format!("{child_id}.lock"));
    store.create_session(child_id).await.unwrap();
    store
        .append(SessionEvent::new(
            child_id,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            child_id,
            0,
            SessionEventKind::SessionConfigured {
                cwd: cwd.clone(),
                provider: CodingProvider::Codex,
                model: Some("gpt-test".to_string()),
                effort: Some("low".to_string()),
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            child_id,
            0,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Stopped,
                detail: Some("crash cleanup completed".to_string()),
            },
        ))
        .await
        .unwrap();

    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (command_tx, command_rx) = mpsc::channel(2);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    drop(command_tx);

    run_agent_session_with_store_and_writer(
        root.path(),
        session_id,
        LaunchSession {
            request_id: Uuid::new_v4(),
            cwd,
            provider: CodingProvider::Codex,
            model: Some("gpt-test".to_string()),
            effort: Some("low".to_string()),
            fast: Some(false),
            ultrafast: None,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            name: None,
            initial_prompt: None,
            capabilities: Default::default(),
            subagent_concurrency_limit: None,
            extension_skill_roots: Vec::new(),
            team_policy: None,
        },
        command_rx,
        event_tx,
        Arc::new(LocalAgentTurnExecutor::default()),
        store,
        writer,
    )
    .await
    .unwrap();

    let mut observed = Vec::new();
    while let Some(event) = event_rx.recv().await {
        observed.push(event);
    }
    let correction = observed
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                SessionEventKind::SubagentActivity {
                    activity: SubagentActivityKind::Stopped,
                    agent,
                    ..
                } if agent.session_id == child_id
            )
        })
        .expect("child terminal correction");
    let ready = observed
        .iter()
        .position(|event| {
            matches!(
                event.kind,
                SessionEventKind::StatusChanged {
                    status: SessionStatus::Ready,
                    ..
                }
            )
        })
        .expect("resumed Ready");
    assert!(correction < ready);
    let idle_writer = SessionWriterLease::try_acquire(&child_path)
        .unwrap()
        .expect("crash reconciliation must not start the child actor");
    drop(idle_writer);
    scratch.discard().await;
}

#[tokio::test]
async fn initial_mixed_provider_peer_starts_with_isolated_provider_configuration() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let store = Arc::new(
        PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
            .await
            .unwrap(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(ProviderRecordingExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
    });
    let (command_tx, command_rx) = mpsc::channel(4);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let actor_root = root.path().to_path_buf();
    let actor_store = store.clone();
    let actor = tokio::spawn(async move {
        run_agent_session_with_store_writer_and_peers(
            &actor_root,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: actor_root.clone(),
                provider: CodingProvider::Codex,
                model: Some("gpt-test".to_string()),
                effort: Some("low".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                name: None,
                initial_prompt: Some("root topic".to_string()),
                capabilities: crate::SessionCapabilities {
                    provider_capabilities: test_provider_capabilities(),
                    ..crate::SessionCapabilities::default()
                },
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
            writer,
            vec![crate::SpawnSubagent {
                desktop: false,
                task_name: "peer_claude".to_string(),
                message: "peer topic".to_string(),
                provider: Some(CodingProvider::Claude),
                model: None,
                effort: None,
                fast: None,
                ultrafast: None,
            }],
        )
        .await
    });

    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            if seen.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("root and peer turns start");

    let turns = seen.lock().unwrap().clone();
    assert!(turns.iter().any(|(provider, model, effort, prompt)| {
        *provider == CodingProvider::Codex
            && model.as_deref() == Some("gpt-test")
            && effort.as_deref() == Some("low")
            && subscription_prompt_ends_with(prompt, "root topic")
    }));
    assert!(turns.iter().any(|(provider, model, effort, prompt)| {
        // Borg runs Claude itself, so the peer resolves Claude's own
        // defaults rather than inheriting the Codex root's model and effort.
        *provider == CodingProvider::Claude
            && model.as_deref() == Some(borg_provider::claude_product_model())
            && effort.as_deref() == Some(borg_provider::claude_default_effort())
            && subscription_prompt_ends_with(prompt, "peer topic")
    }));

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn model_consultation_dispatches_a_freeform_briefing_to_an_isolated_provider() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(4);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let seen_tool = Arc::new(Mutex::new(Vec::new()));
    let seen_provider = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(ConsultingExecutor {
        seen_tool: Arc::clone(&seen_tool),
        seen_provider: Arc::clone(&seen_provider),
        called: Arc::clone(&called),
    });
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("medium".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: crate::SessionCapabilities {
            provider_capabilities: test_provider_capabilities(),
            ..crate::SessionCapabilities::default()
        },
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            launch,
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "/ask claude review the design".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("main executor received the consultation result");

    assert_eq!(
        seen_provider.lock().unwrap().as_slice(),
        [(
            CodingProvider::Claude,
            Some("high".to_string()),
            "Review the selected interface and call out hidden risks.".to_string()
        )]
    );
    assert_eq!(
        seen_tool.lock().unwrap().as_slice(),
        [(
            "claude".to_string(),
            "The interface hides a cancellation edge case.".to_string()
        )]
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn resuming_an_idle_goal_emits_starting_before_running() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let mut goal = SessionGoal::new("Keep going".to_string(), None);
    goal.status = GoalStatus::Paused;
    journal
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .unwrap();
    journal
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::SessionConfigured {
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ))
        .await
        .unwrap();
    journal
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::GoalUpdated { goal },
        ))
        .await
        .unwrap();
    drop(journal);

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let executor = Arc::new(RecordingExecutor {
        seen: Arc::new(Mutex::new(Vec::new())),
        called: Arc::new(Notify::new()),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("idle session reaches Ready");
        let Some(event) = event else {
            let outcome = actor.await;
            panic!("session actor ended before Ready: {outcome:?}");
        };
        if matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Goal {
            session_id,
            action: GoalAction::Resume,
        })
        .await
        .unwrap();

    let mut statuses = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("resumed goal starts a turn")
            .expect("session event stream remains open");
        if let SessionEventKind::StatusChanged { status, .. } = event.kind {
            statuses.push(status);
            if status == SessionStatus::Running {
                break;
            }
        }
    }
    assert_eq!(statuses, [SessionStatus::Starting, SessionStatus::Running]);

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    // Stopping settles goal time and records the stop, both journal writes, so
    // the wait is bounded by Postgres rather than by the actor's own work.
    tokio::time::timeout(Duration::from_secs(30), actor)
        .await
        .expect("session stops after the lifecycle assertion")
        .unwrap()
        .unwrap();
    assert!(store.state(session_id).await.unwrap().goal.is_some());
    scratch.discard().await;
}

/// A human resume can activate a paused goal while a turn is running.
#[tokio::test]
async fn resuming_a_goal_mid_turn_activates_the_goal() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let mut goal = SessionGoal::new("Keep going".to_string(), None);
    goal.status = GoalStatus::Paused;
    for event in [
        SessionEvent::new(session_id, 0, SessionEventKind::SessionStarted),
        SessionEvent::new(
            session_id,
            0,
            SessionEventKind::SessionConfigured {
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ),
        SessionEvent::new(session_id, 0, SessionEventKind::GoalUpdated { goal }),
        SessionEvent::new(
            session_id,
            0,
            SessionEventKind::UserStopChanged { engaged: true },
        ),
        // A queued prompt still runs while the goal is paused.
        SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "the pre-stop prompt".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ] {
        journal.append(event).await.unwrap();
    }
    drop(journal);

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(HungProviderExecutor),
                actor_store,
            )
            .await
        }
    });

    // The pre-stop prompt opens a turn that the hung executor never finishes.
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the queued prompt starts a turn")
            .expect("session event stream remains open");
        if matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Running,
                ..
            }
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Goal {
            session_id,
            action: GoalAction::Resume,
        })
        .await
        .unwrap();

    let resumed = tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let Some(event) = event_rx.recv().await else {
                panic!("session event stream closed before the goal resumed");
            };
            if matches!(
                event.kind,
                SessionEventKind::GoalUpdated { ref goal } if goal.status == GoalStatus::Active
            ) {
                return;
            }
        }
    })
    .await;
    assert!(
        resumed.is_ok(),
        "a mid-turn goal resume must activate the goal"
    );
    assert!(
        store
            .state(session_id)
            .await
            .unwrap()
            .goal
            .is_some_and(|goal| goal.status == GoalStatus::Active)
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), actor).await;
    scratch.discard().await;
}

/// A human message never resumes a parked goal unless
/// `resume_paused_goal_on_message` opts in, including after legacy stop replay.
#[tokio::test]
async fn fresh_human_input_resumes_a_parked_goal_only_when_opted_in() {
    // With the opt-in a blocked goal reopens too: fresh human input is the new
    // direction it was waiting for.
    for opt_in in [false, true] {
        for (stopped, pre_stop_turn, initial) in [
            (true, false, GoalStatus::Paused),
            (true, true, GoalStatus::Paused),
            (false, false, GoalStatus::Paused),
            (false, false, GoalStatus::Blocked),
        ] {
            let resumes = opt_in;
            let root = tempdir().unwrap();
            let session_id = Uuid::new_v4();
            let (scratch, store, mut journal) = runtime_store(session_id).await;
            let mut goal = SessionGoal::new("Finish verification".to_string(), None);
            goal.status = initial;
            let mut events = vec![
                SessionEventKind::SessionStarted,
                SessionEventKind::SessionConfigured {
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    speed_support: Default::default(),
                },
                SessionEventKind::GoalUpdated { goal },
            ];
            if stopped {
                events.push(SessionEventKind::UserStopChanged { engaged: true });
            }
            if pre_stop_turn {
                events.push(SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "queued before Escape".to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Queued,
                    delivery: Some(PromptDelivery::Queue),
                });
            }
            for kind in events {
                journal
                    .append(SessionEvent::new(session_id, 0, kind))
                    .await
                    .unwrap();
            }
            drop(journal);

            let (command_tx, command_rx) = mpsc::channel(8);
            let (event_tx, mut event_rx) = mpsc::channel(128);
            let actor_store = Arc::clone(&store);
            let actor = tokio::spawn({
                let journal_path = root.path().join("session.lock");
                let cwd = root.path().to_path_buf();
                async move {
                    run_session_actor(
                        &journal_path,
                        session_id,
                        LaunchSession {
                            request_id: Uuid::new_v4(),
                            cwd,
                            provider: CodingProvider::Codex,
                            model: None,
                            effort: None,
                            fast: Some(false),
                            ultrafast: None,
                            response_language: crate::ResponseLanguage::Auto,
                            permission_mode: PermissionMode::Manual,
                            name: None,
                            initial_prompt: None,
                            capabilities: crate::SessionCapabilities {
                                resume_paused_goal_on_message: opt_in,
                                ..Default::default()
                            },
                            subagent_concurrency_limit: None,
                            extension_skill_roots: Vec::new(),
                            team_policy: None,
                        },
                        command_rx,
                        event_tx,
                        Arc::new(HungProviderExecutor),
                        actor_store,
                    )
                    .await
                }
            });
            // The pre-stop queued turn is already running; the other cases are idle.
            let expected = if pre_stop_turn {
                SessionStatus::Running
            } else {
                SessionStatus::Ready
            };
            tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event.kind, SessionEventKind::StatusChanged { status, .. } if status == expected) {
                    break;
                }
            }
        }).await.expect("session is ready for the fresh prompt");
            assert_eq!(
                store.state(session_id).await.unwrap().goal.unwrap().status,
                if pre_stop_turn && opt_in {
                    GoalStatus::Active
                } else {
                    initial
                }
            );

            command_tx
                .send(HostCommand::Prompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: "continue verification".to_string(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event.kind, SessionEventKind::Message { actor: EventActor::User, ref text, .. } if text == "continue verification") {
                    break;
                }
            }
        }).await.expect("fresh prompt is admitted");
            let state = tokio::time::timeout(EVENT_TIMEOUT, async {
                loop {
                    let state = store.state(session_id).await.unwrap();
                    if !resumes
                        || (state
                            .goal
                            .as_ref()
                            .is_some_and(|goal| goal.status == GoalStatus::Active))
                    {
                        break state;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("fresh input resumes the interrupted goal");
            assert_eq!(
                state.goal.unwrap().status,
                if resumes { GoalStatus::Active } else { initial }
            );
            command_tx
                .send(HostCommand::Stop { session_id })
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
            scratch.discard().await;
        }
    }
}

#[tokio::test]
async fn goal_state_is_recoverable_from_the_session_journal() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let mut goal = None;
    let mut active_since = None;

    apply_goal_action(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        GoalAction::Set {
            objective: "Ship it".to_string(),
            token_budget: Some(100),
        },
    )
    .await
    .unwrap();
    apply_goal_action(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        GoalAction::Pause,
    )
    .await
    .unwrap();
    assert_eq!(goal.as_ref().unwrap().status, GoalStatus::Paused);
    assert!(active_since.is_none());
    assert_eq!(
        store.state(session_id).await.unwrap().goal.unwrap().status,
        GoalStatus::Paused
    );
    apply_goal_action(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        GoalAction::Resume,
    )
    .await
    .unwrap();
    assert!(active_since.is_some());
    let usage = SessionEventKind::UsageUpdated {
        provider_duration_ms: 0,
        turn_id: None,
        provider_context_reused: None,
        input_tokens: 3,
        output_tokens: 7,
        cached_input_tokens: 80,
        cache_creation_input_tokens: 10,
        total_tokens: 100,
        cost_microusd: None,
        cost_basis: "unavailable".to_string(),
        cost_usd: None,
        context_tokens: None,
        context_window_tokens: None,
    };
    account_goal_tokens(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        goal_token_usage(&usage, &mut HashMap::new()).unwrap(),
    )
    .await
    .unwrap();

    let recovered = store.state(session_id).await.unwrap().goal.unwrap();
    assert_eq!(recovered.objective, "Ship it");
    assert_eq!(recovered.tokens_used, 100);
    assert_eq!(recovered.status, GoalStatus::BudgetLimited);

    apply_goal_action(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        GoalAction::Clear,
    )
    .await
    .unwrap();
    assert!(store.state(session_id).await.unwrap().goal.is_none());

    drop(event_tx);
    let mut kinds = Vec::new();
    while let Some(event) = event_rx.recv().await {
        kinds.push(event.kind);
    }
    assert!(matches!(
        kinds.as_slice(),
        [
            SessionEventKind::GoalUpdated { .. },
            SessionEventKind::GoalUpdated { .. },
            SessionEventKind::GoalUpdated { .. },
            SessionEventKind::GoalUpdated { .. },
            SessionEventKind::GoalCleared { .. }
        ]
    ));
    scratch.discard().await;
}

#[test]
fn watcher_yield_instruction_requires_opt_in() {
    let goal = SessionGoal::new("work".to_string(), None);
    assert!(!continuation_prompt(&goal, false).contains("await_watchers"));
    assert!(continuation_prompt(&goal, true).contains("await_watchers"));
}

#[test]
fn automatic_goal_continuation_supports_unbudgeted_goals() {
    let unbudgeted = SessionGoal::new("work continuously".to_string(), None);
    assert!(goal_allows_automatic_continuation(&unbudgeted));

    let mut budgeted = SessionGoal::new("bounded continuation".to_string(), Some(100));
    assert!(goal_allows_automatic_continuation(&budgeted));
    budgeted.tokens_used = 100;
    assert!(!goal_allows_automatic_continuation(&budgeted));
}

#[tokio::test]
async fn model_goal_tools_preserve_identity_and_refuse_unsafe_reactivation() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let (event_tx, _event_rx) = mpsc::channel(16);
    let mut goal = Some(SessionGoal::new("Need user input".to_string(), Some(100)));
    goal.as_mut().unwrap().tokens_used = 17;
    goal.as_mut().unwrap().time_used_seconds = 41;
    let mut active_since = None;

    let response = apply_model_goal_request(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
        true,
        SessionGoalToolRequest::Update {
            status: ModelGoalStatus::Blocked,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        response.goal.as_ref().map(|goal| goal.status),
        Some(GoalStatus::Blocked)
    );
    assert!(active_since.is_none());
    assert_eq!(
        store.state(session_id).await.unwrap().goal.unwrap().status,
        GoalStatus::Blocked
    );
    let blocked = goal.clone().unwrap();
    for status in [GoalStatus::Blocked, GoalStatus::Paused] {
        goal.as_mut().unwrap().status = status;
        active_since = None;
        let response = apply_model_goal_request(
            &mut journal,
            &event_tx,
            session_id,
            &mut goal,
            &mut active_since,
            true,
            serde_json::from_value(serde_json::json!({"type": "update", "status": "active"}))
                .unwrap(),
        )
        .await
        .unwrap();
        let resumed = response.goal.unwrap();
        assert_eq!(resumed.status, GoalStatus::Active);
        let mut expected = blocked.clone();
        expected.status = GoalStatus::Active;
        expected.updated_at = resumed.updated_at;
        assert_eq!(resumed, expected);
        assert!(active_since.is_some());
        assert_eq!(store.state(session_id).await.unwrap().goal, goal);
        assert_eq!(
            SessionState::reduce(&store.read(session_id).await.unwrap())
                .unwrap()
                .goal,
            goal
        );
    }
    for (status, tokens_used, resume_allowed) in [
        (GoalStatus::Complete, 17, true),
        (GoalStatus::BudgetLimited, 17, true),
        (GoalStatus::UsageLimited, 17, true),
        (GoalStatus::Blocked, 100, true),
        (GoalStatus::Blocked, 17, false),
    ] {
        let current = goal.as_mut().unwrap();
        current.status = status;
        current.tokens_used = tokens_used;
        active_since = None;
        record_goal(&mut journal, &event_tx, session_id, &goal)
            .await
            .unwrap();
        let before = goal.clone();
        assert!(
            apply_model_goal_request(
                &mut journal,
                &event_tx,
                session_id,
                &mut goal,
                &mut active_since,
                resume_allowed,
                SessionGoalToolRequest::Update {
                    status: ModelGoalStatus::Active
                },
            )
            .await
            .is_err()
        );
        assert_eq!(goal, before);
        assert!(active_since.is_none());
        assert_eq!(store.state(session_id).await.unwrap().goal, before);
        assert_eq!(
            SessionState::reduce(&store.read(session_id).await.unwrap())
                .unwrap()
                .goal,
            before
        );
    }
    goal = None;
    assert!(
        apply_model_goal_request(
            &mut journal,
            &event_tx,
            session_id,
            &mut goal,
            &mut active_since,
            true,
            SessionGoalToolRequest::Update {
                status: ModelGoalStatus::Active
            },
        )
        .await
        .is_err()
    );
    assert!(goal.is_none());
    scratch.discard().await;
}

#[test]
fn goal_turn_failure_audit_reaches_three_only_for_the_same_blocker() {
    let mut failures = ConsecutiveGoalTurnFailures::default();

    assert_eq!(failures.record("provider unavailable"), 1);
    assert_eq!(failures.record("provider unavailable"), 2);
    assert_eq!(failures.record("permission denied"), 1);
    assert_eq!(failures.record("permission denied"), 2);
    assert_eq!(failures.record("permission denied"), 3);

    failures.reset();
    assert_eq!(failures.record("permission denied"), 1);
}

#[test]
fn structured_rate_and_billing_errors_are_usage_limited() {
    // A fast-credit refusal requires billing action, not a network/reset wait.
    let credits = "Usage credits are required for fast mode.";
    assert!(provider_error_is_usage_limited(credits));
    assert!(!provider_error_is_temporary_usage_limited(credits));
    assert!(provider_error_is_usage_limited(
        r#"claude SDK API error: limit reached "kind":"rate_limit" "status":429"#
    ));
    assert!(provider_error_is_usage_limited(
        r#"claude SDK API error: payment required "kind": "billing_error""#
    ));
    assert!(provider_error_is_usage_limited(
        "You've hit your usage limit. Try again later."
    ));
    assert!(provider_error_is_usage_limited(
        "OpenCode request failed: rate limit exceeded"
    ));
    assert!(provider_error_is_temporary_usage_limited(
        "You've hit your usage limit. Try again later."
    ));
    assert!(!provider_error_is_temporary_usage_limited(
        r#"claude SDK API error: payment required "kind": "billing_error""#
    ));
    assert!(!provider_error_is_usage_limited(
        r#"claude SDK API error: overloaded "kind":"overloaded" "status":529"#
    ));
}

#[test]
fn usage_limit_reset_honors_provider_time_zone_and_long_waits() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-09-15T13:47:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let delay = |message| provider_error_usage_limit_reset_delay_at(message, now);
    assert_eq!(
        delay("You've hit your session limit · resets 5:50pm (Europe/London)"),
        Some(Duration::from_secs(3 * 3600 + 3 * 60))
    );
    assert_eq!(
        delay("resets 1am (Europe/London)"),
        Some(Duration::from_secs(10 * 3600 + 13 * 60))
    );
    assert_eq!(
        delay("Provider-reported reset: 2026-09-17 13:47:00 UTC."),
        Some(Duration::from_secs(2 * 86400))
    );
    assert_eq!(
        delay("Provider-reported retry delay: 7200 seconds."),
        Some(Duration::from_secs(7200))
    );
    assert_eq!(delay("resets 5pm (Unknown/Zone)"), None);
    assert!(provider_error_is_temporary_usage_limited(
        "You've hit your session limit · resets 5:50pm (Europe/London)"
    ));
}

#[test]
fn usage_limit_auto_resume_is_restricted_to_subscription_cli_providers() {
    assert!(provider_supports_usage_limit_resume(CodingProvider::Claude));
    assert!(provider_supports_usage_limit_resume(CodingProvider::Codex));
    assert!(provider_supports_usage_limit_resume(CodingProvider::Gemini));
    assert!(provider_supports_usage_limit_resume(
        CodingProvider::OpenCode
    ));
    assert!(!provider_supports_usage_limit_resume(
        CodingProvider::OpenRouter
    ));
    assert!(!provider_supports_usage_limit_resume(
        CodingProvider::OpenAiCompatible
    ));
}

#[tokio::test]
async fn usage_limit_failure_stops_an_active_goal() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let (event_tx, _event_rx) = mpsc::channel(16);
    let mut goal = Some(SessionGoal::new("Keep working".to_string(), None));
    let mut active_since = Some(Instant::now());

    usage_limit_active_goal(
        &mut journal,
        &event_tx,
        session_id,
        &mut goal,
        &mut active_since,
    )
    .await
    .unwrap();

    assert_eq!(
        goal.as_ref().map(|goal| goal.status),
        Some(GoalStatus::UsageLimited)
    );
    assert!(active_since.is_none());
    assert_eq!(
        store.state(session_id).await.unwrap().goal.unwrap().status,
        GoalStatus::UsageLimited
    );
    scratch.discard().await;
}

#[test]
fn todo_list_accepts_multiple_in_progress_items() {
    let items = vec![
        PlanItem {
            id: Uuid::new_v4(),
            content: "First".into(),
            status: PlanItemStatus::InProgress,
        },
        PlanItem {
            id: Uuid::new_v4(),
            content: "Second".into(),
            status: PlanItemStatus::InProgress,
        },
    ];

    let validated = validate_todos(items.clone()).unwrap();
    assert_eq!(validated, items);
}

#[test]
fn recalling_prompts_targets_the_exact_queue_entry_and_skips_steers() {
    let first_visible_id = Uuid::new_v4();
    let internal_id = Uuid::new_v4();
    let second_visible_id = Uuid::new_v4();
    let mut pending = VecDeque::from([
        QueuedPrompt {
            message_id: first_visible_id,
            text: "first".to_string(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
        QueuedPrompt {
            message_id: internal_id,
            text: "internal continuation".to_string(),
            actor: EventActor::System,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: false,
            interrupt_batch: false,
            batch: Vec::new(),
        },
        QueuedPrompt {
            message_id: second_visible_id,
            text: "second".to_string(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
        QueuedPrompt {
            message_id: Uuid::new_v4(),
            text: "pending steer".to_string(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
    ]);

    let recalled = recall_visible_queued_prompts(&mut pending, Some(first_visible_id));

    assert_eq!(
        recalled
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        [first_visible_id]
    );
    assert_eq!(pending.len(), 3);
    assert_eq!(pending[0].message_id, internal_id);
    assert_eq!(pending[1].message_id, second_visible_id);
    assert_eq!(pending[2].delivery, PromptDelivery::Steer);
    let steer_id = pending[2].message_id;
    assert!(recall_visible_queued_prompts(&mut pending, Some(steer_id)).is_empty());

    let recalled = recall_visible_queued_prompts(&mut pending, None);
    assert_eq!(
        recalled
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        [second_visible_id]
    );
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].message_id, internal_id);
    assert_eq!(pending[1].message_id, steer_id);
}

/// A visible, queued peer message is System input the human never authored.
/// Neither a targeted recall nor recall-all may retract it: the actor
/// predicate, not visibility, is what protects imported relay deliveries.
#[test]
fn recalling_prompts_preserves_visible_system_queued_input() {
    let human_id = Uuid::new_v4();
    let imported_id = Uuid::new_v4();
    let queued = |message_id, actor, text: &str| QueuedPrompt {
        message_id,
        text: text.to_string(),
        actor,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        // Imported peer input is rendered in the transcript, so visibility
        // alone cannot distinguish it from a human draft.
        visible: true,
        interrupt_batch: false,
        batch: Vec::new(),
    };
    let mut pending = VecDeque::from([
        queued(imported_id, EventActor::System, "Team message from peer"),
        queued(human_id, EventActor::User, "my own draft"),
    ]);

    // Targeted recall of the peer message is a no-op.
    assert!(recall_visible_queued_prompts(&mut pending, Some(imported_id)).is_empty());
    assert_eq!(pending.len(), 2);

    // Recall-all takes only the human draft.
    let recalled = recall_visible_queued_prompts(&mut pending, None);
    assert_eq!(
        recalled
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        [human_id]
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, imported_id);
    assert_eq!(pending[0].actor, EventActor::System);
}

/// ↑ on an empty composer must give back exactly the work whose provider
/// admission is still unclaimed. Once provider admission wins, recall cannot
/// claim or remove the steer.
#[test]
fn only_an_uncommitted_steer_is_withdrawable_from_the_active_turn() {
    let rejected_id = Uuid::new_v4();
    let awaiting_id = Uuid::new_v4();
    let accepted_id = Uuid::new_v4();
    let team_id = Uuid::new_v4();
    let steer =
        |message_id: Uuid, state: PendingSteerState, admission: SteerAdmission| PendingSteer {
            wake: false,
            prompt: QueuedPrompt {
                message_id,
                text: "steer".to_string(),
                actor: EventActor::User,
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
                visible: true,
                interrupt_batch: true,
                batch: Vec::new(),
            },
            admission,
            state,
            acknowledgement_id: Uuid::new_v4(),
            attempt_boundary: 0,
        };
    let accepted = SteerAdmission::pending();
    assert!(accepted.accept());
    let mut pending_steers = VecDeque::from([
        steer(
            awaiting_id,
            PendingSteerState::AwaitingAcknowledgement,
            SteerAdmission::pending(),
        ),
        steer(
            rejected_id,
            PendingSteerState::RetryAtBoundary {
                error: "provider refused the steer".to_string(),
            },
            SteerAdmission::pending(),
        ),
        steer(
            accepted_id,
            PendingSteerState::AwaitingAcknowledgement,
            accepted,
        ),
    ]);
    let mut team = steer(
        team_id,
        PendingSteerState::AwaitingAcknowledgement,
        pending_steers[0].admission.clone(),
    );
    team.prompt.actor = EventActor::System;
    team.prompt.interrupt_batch = false;
    team.acknowledgement_id = pending_steers[0].acknowledgement_id;
    pending_steers.insert(1, team);

    let recalled = recall_withdrawable_steers(&mut pending_steers, Some(accepted_id));
    assert!(recalled.is_empty());
    assert!(recall_withdrawable_steers(&mut pending_steers, Some(team_id)).is_empty());
    assert_eq!(pending_steers.len(), 4);

    let recalled = recall_withdrawable_steers(&mut pending_steers, None);
    assert_eq!(
        recalled
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        [awaiting_id, rejected_id]
    );
    assert_eq!(pending_steers.len(), 2);
    assert_eq!(pending_steers[0].prompt.message_id, team_id);
    assert_eq!(pending_steers[1].prompt.message_id, accepted_id);
}

#[test]
fn coalescing_keeps_the_last_prompts_attachments_on_its_batch_entry() {
    // A retried prompt is pushed back and coalesced on its own before the
    // next admission. Its journaled batch entry must keep the attachments,
    // otherwise the transcript loses the image preview on retry.
    let image = PathBuf::from("/tmp/only.png");
    let id = Uuid::new_v4();
    let mut pending = VecDeque::from([QueuedPrompt {
        message_id: id,
        text: "why [Image 1]".to_string(),
        actor: EventActor::User,
        attachments: vec![image.clone()],
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: true,
        batch: Vec::new(),
    }]);

    coalesce_queued_prompts(&mut pending);

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attachments, std::slice::from_ref(&image));
    let entries = pending[0].batch_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].message_id, id);
    assert_eq!(entries[0].attachments, [image]);
}

#[tokio::test]
async fn interrupt_overtakes_a_full_command_queue_and_deferred_input() {
    let session_id = Uuid::new_v4();
    let (normal_tx, normal_rx) = mpsc::channel(1);
    let (urgent_tx, urgent_rx) = mpsc::channel(1);
    normal_tx
        .try_send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "queued".into(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .unwrap();
    urgent_tx
        .try_send(HostCommand::Interrupt { session_id })
        .unwrap();
    let mut inbox = HostCommandInbox::new(
        normal_rx,
        Some((urgent_rx, SessionInterrupt::default())),
        session_id,
    );
    let mut deferred = VecDeque::from([HostCommand::FlushPendingInput { session_id }]);
    assert!(matches!(
        next_host_command(&mut deferred, &mut inbox).await,
        Some(HostCommand::Interrupt { .. })
    ));
    assert!(matches!(
        next_host_command(&mut deferred, &mut inbox).await,
        Some(HostCommand::FlushPendingInput { .. })
    ));
    assert!(matches!(
        next_host_command(&mut deferred, &mut inbox).await,
        Some(HostCommand::Prompt { .. })
    ));
}

#[test]
fn all_queued_human_input_is_one_turn_even_without_an_interrupt() {
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let prompt = |message_id, text: &str| QueuedPrompt {
        message_id,
        text: text.to_string(),
        actor: EventActor::User,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: false,
        batch: Vec::new(),
    };
    let mut pending = VecDeque::from([
        prompt(first_id, "first follow-up"),
        prompt(second_id, "second follow-up"),
    ]);
    coalesce_queued_prompts(&mut pending);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "first follow-up\n\nsecond follow-up");
    assert_eq!(
        pending[0]
            .batch_entries()
            .iter()
            .map(|entry| entry.message_id)
            .collect::<Vec<_>>(),
        [first_id, second_id],
    );
}

#[test]
fn escape_batch_coalesces_queued_prompts_in_fifo_order() {
    let first_image = PathBuf::from("/tmp/first.png");
    let last_image = PathBuf::from("/tmp/last.png");
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let last_id = Uuid::new_v4();
    let mut pending = VecDeque::from([
        QueuedPrompt {
            message_id: first_id,
            text: "first [Image 1]".to_string(),
            actor: EventActor::User,
            attachments: vec![first_image.clone()],
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
        QueuedPrompt {
            message_id: second_id,
            text: "second".to_string(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
        QueuedPrompt {
            message_id: last_id,
            text: "last [Image 2]".to_string(),
            actor: EventActor::User,
            attachments: vec![last_image.clone()],
            output_schema: None,
            delivery: PromptDelivery::Queue,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
    ]);

    coalesce_queued_prompts(&mut pending);

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, last_id);
    assert_eq!(
        pending[0].text,
        "first [Image 1]\n\nsecond\n\nlast [Image 2]"
    );
    assert_eq!(pending[0].attachments, [first_image, last_image]);
    assert_eq!(pending[0].delivery, PromptDelivery::Queue);
    // Every durable message keeps its own identity and original text; the
    // combined text is provider input only and is never journaled as a
    // user message under the last member's id.
    assert_eq!(
        pending[0]
            .batch
            .iter()
            .map(|entry| (entry.message_id, entry.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (first_id, "first [Image 1]"),
            (second_id, "second"),
            (last_id, "last [Image 2]")
        ]
    );
    assert_eq!(
        pending[0]
            .batch_entries()
            .iter()
            .map(|entry| entry.message_id)
            .collect::<Vec<_>>(),
        [first_id, second_id, last_id]
    );
}

#[tokio::test]
async fn batched_prompt_status_settles_every_durable_message() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut runtime) = runtime_store(session_id).await;
    let (events, mut received) = mpsc::channel(16);
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let last_id = Uuid::new_v4();
    let prompt = |message_id: Uuid, text: &str| QueuedPrompt {
        message_id,
        text: text.to_string(),
        actor: EventActor::User,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: true,
        batch: Vec::new(),
    };
    let mut pending = VecDeque::from([
        prompt(first_id, "first"),
        prompt(second_id, "second"),
        prompt(last_id, "last"),
    ]);
    coalesce_queued_prompts(&mut pending);
    let combined = pending.pop_front().unwrap();

    record_prompt_status(
        &mut runtime,
        &events,
        session_id,
        &combined,
        MessageStatus::Complete,
        PromptDelivery::Queue,
    )
    .await
    .unwrap();

    let mut settled = Vec::new();
    while let Ok(event) = received.try_recv() {
        if let SessionEventKind::Message {
            message_id,
            status: MessageStatus::Complete,
            ..
        } = event.kind
        {
            settled.push(message_id);
        }
    }
    assert_eq!(settled, [first_id, second_id, last_id]);
    scratch.discard().await;
}

#[test]
fn escape_batch_runs_user_prompts_before_separate_team_messages() {
    let prompt = |text: &str, interrupt_batch| QueuedPrompt {
        message_id: Uuid::new_v4(),
        text: text.to_string(),
        actor: if interrupt_batch {
            EventActor::User
        } else {
            EventActor::System
        },
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch,
        batch: Vec::new(),
    };
    let mut pending = VecDeque::from([
        prompt("Team message from /root/worker:\n\ninternal report", false),
        prompt("first user follow-up", true),
        prompt("second user follow-up", true),
    ]);

    coalesce_queued_prompts(&mut pending);

    assert_eq!(pending.len(), 2);
    assert_eq!(
        pending[0].text,
        "first user follow-up\n\nsecond user follow-up"
    );
    assert_eq!(
        pending[1].text,
        "Team message from /root/worker:\n\ninternal report"
    );
    assert!(pending[0].interrupt_batch);
    assert!(!pending[1].interrupt_batch);
}

#[test]
fn pending_user_input_always_owns_the_next_turn_boundary() {
    let prompt = |actor, text: &str| QueuedPrompt {
        message_id: Uuid::new_v4(),
        text: text.to_string(),
        actor,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: actor == EventActor::User,
        batch: Vec::new(),
    };
    let mut pending = VecDeque::from([
        prompt(EventActor::System, "internal report"),
        prompt(EventActor::User, "human request"),
    ]);

    let next = pop_next_pending_prompt(&mut pending, false).unwrap();

    assert_eq!(next.actor, EventActor::User);
    assert_eq!(next.text, "human request");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].actor, EventActor::System);

    // After a Stop, internal input stays queued until the human speaks.
    assert!(pop_next_pending_prompt(&mut pending, true).is_none());
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pop_next_pending_prompt(&mut pending, false).unwrap().text,
        "internal report"
    );
}

#[test]
fn resumed_team_backlog_is_deferred_behind_the_triggering_user_prompt() {
    let session_id = Uuid::new_v4();
    let current_user_id = Uuid::new_v4();
    let already_deferred_id = Uuid::new_v4();
    let team_ids = [Uuid::new_v4(), Uuid::new_v4()];
    let prompt = |message_id, text: &str| HostCommand::Prompt {
        session_id,
        message_id,
        text: text.to_string(),
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
    };
    let mut deferred = VecDeque::from([prompt(already_deferred_id, "next human prompt")]);
    let inbox = team_ids
        .into_iter()
        .map(|message_id| TeamInboxMessage {
            message_id,
            text: "Team message from /root/worker:\n\nold report".to_string(),
            report_text: "old report".to_string(),
            sender_session_id: Uuid::new_v4(),
            delivery: PromptDelivery::Queue,
            wake: false,
            attachments: Vec::new(),
        })
        .collect();
    let mut team_message_ids = HashSet::new();

    defer_root_inbox_behind_current_command(
        &mut deferred,
        session_id,
        prompt(current_user_id, "triggering user prompt"),
        inbox,
        &mut team_message_ids,
    );

    let ordered_ids = deferred
        .iter()
        .filter_map(|command| match command {
            HostCommand::Prompt { message_id, .. } | HostCommand::TeamPrompt { message_id, .. } => {
                Some(*message_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ordered_ids,
        vec![
            current_user_id,
            already_deferred_id,
            team_ids[0],
            team_ids[1]
        ]
    );
    assert!(!team_message_ids.contains(&current_user_id));
    assert!(team_ids.iter().all(|id| team_message_ids.contains(id)));
}

#[tokio::test]
async fn inactive_team_reports_settle_without_starting_a_provider_turn() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut runtime) = runtime_store(session_id).await;
    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut pending = VecDeque::from([QueuedPrompt {
        message_id: Uuid::new_v4(),
        text: "Team message from /root/worker:\n\nfinished".to_string(),
        actor: EventActor::System,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: false,
        batch: Vec::new(),
    }]);

    settle_non_waking_team_notifications(&mut runtime, &event_tx, session_id, &mut pending, None)
        .await
        .unwrap();

    assert!(pending.is_empty());
    let event = event_rx.recv().await.unwrap();
    assert!(matches!(
        event.kind,
        SessionEventKind::Message {
            actor: EventActor::System,
            status: MessageStatus::Complete,
            ..
        }
    ));
    assert!(
        !store
            .read(session_id)
            .await
            .unwrap()
            .iter()
            .any(|event| { matches!(event.kind, SessionEventKind::TurnStarted { .. }) })
    );
    scratch.discard().await;
}

#[tokio::test]
async fn inactive_wake_report_is_retained_for_the_root_provider_turn() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut runtime) = runtime_store(session_id).await;
    let (event_tx, mut event_rx) = mpsc::channel(8);
    let message_id = Uuid::new_v4();
    let mut pending = VecDeque::from([QueuedPrompt {
        message_id,
        text: "Team message from /root/worker:\n\nfinished".to_string(),
        actor: EventActor::System,
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Steer,
        visible: true,
        interrupt_batch: false,
        batch: Vec::new(),
    }]);

    settle_non_waking_team_notifications(&mut runtime, &event_tx, session_id, &mut pending, None)
        .await
        .unwrap();

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, message_id);
    assert!(event_rx.try_recv().is_err());
    scratch.discard().await;
}

#[tokio::test]
async fn setup_recall_returns_all_pending_prompts_in_submission_order() {
    for last_delivery in [PromptDelivery::Steer, PromptDelivery::Queue] {
        let session_id = Uuid::new_v4();
        let (scratch, store, mut journal) = runtime_store(session_id).await;
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (command_tx, command_rx) = mpsc::channel(8);
        let expected = ["first", "second", "third"].map(|text| {
            (
                Uuid::new_v4(),
                text.to_string(),
                vec![PathBuf::from(format!("{text}.png"))],
            )
        });
        let mut pending = VecDeque::new();
        let mut team_ids = HashSet::new();
        queue_pending_prompt(
            &mut journal,
            &event_tx,
            session_id,
            &mut pending,
            &mut team_ids,
            expected[0].0,
            expected[0].1.clone(),
            expected[0].2.clone(),
            None,
        )
        .await
        .unwrap();
        let current = pending.pop_front().unwrap();
        for (index, (message_id, text, attachments)) in expected.iter().enumerate().skip(1) {
            command_tx
                .send(HostCommand::Prompt {
                    session_id,
                    message_id: *message_id,
                    text: text.clone(),
                    attachments: attachments.clone(),
                    output_schema: None,
                    delivery: if index == 1 {
                        PromptDelivery::Steer
                    } else {
                        last_delivery
                    },
                })
                .await
                .unwrap();
        }
        let team_id = Uuid::new_v4();
        command_tx
            .send(HostCommand::TeamPrompt {
                session_id,
                message_id: team_id,
                text: "worker report".into(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
                wake: false,
            })
            .await
            .unwrap();
        let mut commands = HostCommandInbox::new(command_rx, None, session_id);
        let mut deferred = VecDeque::new();
        assert!(
            !recall_queued_prompt_before_provider_admission(
                &mut journal,
                &event_tx,
                session_id,
                &mut pending,
                &mut commands,
                &mut deferred,
                &mut team_ids,
                &current,
            )
            .await
            .unwrap()
        );
        assert!(
            deferred.iter().any(|command| matches!(command,
                HostCommand::Prompt { message_id, delivery: PromptDelivery::Steer, .. }
                    if *message_id == expected[1].0
            )),
            "without recall, follow-ups must still steer the active turn"
        );

        command_tx
            .send(HostCommand::RecallQueuedPrompt {
                session_id,
                message_id: None,
            })
            .await
            .unwrap();
        assert!(
            recall_queued_prompt_before_provider_admission(
                &mut journal,
                &event_tx,
                session_id,
                &mut pending,
                &mut commands,
                &mut deferred,
                &mut team_ids,
                &current,
            )
            .await
            .unwrap()
        );
        let mut recalled = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let SessionEventKind::PromptRecalled {
                message_id,
                text,
                attachments,
            } = event.kind
            {
                recalled.push((message_id, text, attachments));
            }
        }
        assert_eq!(recalled, expected);
        assert!(pending.is_empty());
        assert!(
            matches!(deferred.pop_front(), Some(HostCommand::TeamPrompt { message_id, .. })
                if message_id == team_id
            )
        );
        assert!(deferred.is_empty());
        assert!(recover_queued_prompts(&store.read(session_id).await.unwrap()).is_empty());
        scratch.discard().await;
    }
}

#[tokio::test]
async fn recovered_pending_batch_is_admitted_before_flush_at_turn_boundary() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (event_tx, _event_rx) = mpsc::channel(8);
    let (command_tx, command_rx) = mpsc::channel(8);
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    command_tx
        .send(HostCommand::RecoverPendingInput {
            session_id,
            prompts: ids
                .iter()
                .enumerate()
                .map(|(index, message_id)| crate::RecoveredPendingPrompt {
                    message_id: *message_id,
                    text: format!("follow-up {index}"),
                    attachments: Vec::new(),
                    output_schema: None,
                })
                .collect(),
        })
        .await
        .unwrap();
    command_tx
        .send(HostCommand::FlushPendingInput { session_id })
        .await
        .unwrap();
    let mut commands = HostCommandInbox::new(command_rx, None, session_id);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    let mut team_ids = HashSet::new();
    collect_input_at_turn_boundary(
        &mut journal,
        &event_tx,
        session_id,
        &mut pending,
        &mut commands,
        &mut deferred,
        &mut team_ids,
    )
    .await
    .unwrap();
    coalesce_queued_prompts(&mut pending);
    assert!(deferred.is_empty());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "follow-up 0\n\nfollow-up 1");
    assert_eq!(
        pending[0]
            .batch_entries()
            .iter()
            .map(|entry| entry.message_id)
            .collect::<Vec<_>>(),
        ids
    );
    scratch.discard().await;
}

#[tokio::test]
async fn turn_boundary_waits_for_a_late_sibling_of_pending_input() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (event_tx, _event_rx) = mpsc::channel(8);
    let (command_tx, command_rx) = mpsc::channel(8);
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let mut pending = VecDeque::new();
    let mut team_message_ids = HashSet::new();
    queue_pending_prompt(
        &mut journal,
        &event_tx,
        session_id,
        &mut pending,
        &mut team_message_ids,
        first_id,
        "first".into(),
        Vec::new(),
        None,
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id: second_id,
                text: "second".into(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
    });
    let mut command_rx = HostCommandInbox::new(command_rx, None, session_id);
    let mut deferred = VecDeque::new();
    collect_input_at_turn_boundary(
        &mut journal,
        &event_tx,
        session_id,
        &mut pending,
        &mut command_rx,
        &mut deferred,
        &mut team_message_ids,
    )
    .await
    .unwrap();
    coalesce_queued_prompts(&mut pending);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "first\n\nsecond");
    assert_eq!(
        pending[0]
            .batch_entries()
            .iter()
            .map(|entry| entry.message_id)
            .collect::<Vec<_>>(),
        [first_id, second_id]
    );
    scratch.discard().await;
}

#[tokio::test]
async fn turn_boundary_collects_all_emitted_prompts_before_escape() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (event_tx, _event_rx) = mpsc::channel(8);
    let (command_tx, command_rx) = mpsc::channel(8);
    let (priority_tx, priority_rx) = mpsc::channel(8);
    let interrupt = SessionInterrupt::default();
    let last_id = Uuid::new_v4();
    for (message_id, text) in [
        (Uuid::new_v4(), "first follow-up"),
        (last_id, "second follow-up"),
    ] {
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id,
                text: text.to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
    }
    interrupt.request();
    priority_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();

    let mut pending = VecDeque::new();
    let mut command_rx = HostCommandInbox::new(
        command_rx,
        Some((priority_rx, interrupt.clone())),
        session_id,
    );
    let mut deferred = VecDeque::new();
    let mut team_message_ids = HashSet::new();
    let interrupted = collect_input_at_turn_boundary(
        &mut journal,
        &event_tx,
        session_id,
        &mut pending,
        &mut command_rx,
        &mut deferred,
        &mut team_message_ids,
    )
    .await
    .unwrap();

    assert!(interrupted);
    let next_turn = tokio::spawn(async {});
    interrupt.install(next_turn.abort_handle());
    assert!(
        next_turn.await.is_ok(),
        "the settled Escape must not cancel the next turn"
    );
    interrupt.request();
    assert!(
        collect_input_at_turn_boundary(
            &mut journal,
            &event_tx,
            session_id,
            &mut pending,
            &mut command_rx,
            &mut deferred,
            &mut team_message_ids,
        )
        .await
        .unwrap(),
        "a later Escape must still be delivered"
    );
    assert!(!interrupt.requested());
    assert!(deferred.is_empty());
    assert_eq!(pending.len(), 2);
    coalesce_queued_prompts(&mut pending);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, last_id);
    assert_eq!(pending[0].text, "first follow-up\n\nsecond follow-up");
    scratch.discard().await;
}

#[test]
fn subagent_concurrency_defaults_to_sixteen_and_accepts_a_lower_launch_limit() {
    let mut launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: PathBuf::from("/workspace"),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };

    assert_eq!(
        subagent_concurrency_limit(&launch),
        crate::DEFAULT_MAX_SUBAGENTS
    );
    assert_eq!(crate::DEFAULT_MAX_SUBAGENTS, 16);

    launch.subagent_concurrency_limit = Some(4);
    assert_eq!(subagent_concurrency_limit(&launch), 4);

    launch.subagent_concurrency_limit = Some(0);
    assert!(validate_launch_session(&mut launch).is_err());
}

#[test]
fn launch_rejects_serialized_skill_root_outside_host_extension_bases() {
    let root = tempdir().unwrap();
    let cwd = root.path().join("workspace");
    std::fs::create_dir_all(cwd.join(".borg/extensions")).unwrap();
    let serialized = serde_json::json!({
        "request_id": Uuid::new_v4(),
        "cwd": cwd,
        "provider": "codex",
        "permission_mode": "manual",
        "extension_skill_roots": ["/tmp"]
    });
    let mut launch: LaunchSession = serde_json::from_value(serialized).unwrap();

    let error = validate_launch_session(&mut launch).unwrap_err();

    assert!(error.to_string().contains("outside this host"));
}

#[test]
fn extension_skill_root_resolution_accepts_project_and_user_bases() {
    let root = tempdir().unwrap();
    let project_base = root.path().join("workspace/.borg/extensions");
    let user_base = root.path().join("user-config/borg/extensions");
    let project_skill = project_base.join("trusted-project/skills");
    let user_skill = user_base.join("trusted-user/skills");
    std::fs::create_dir_all(&project_skill).unwrap();
    std::fs::create_dir_all(&user_skill).unwrap();
    let bases = vec![
        project_base.canonicalize().unwrap(),
        user_base.canonicalize().unwrap(),
    ];

    let resolved =
        resolve_extension_skill_roots(&[project_skill.clone(), user_skill.clone()], &bases)
            .unwrap();

    let mut expected = vec![
        project_skill.canonicalize().unwrap(),
        user_skill.canonicalize().unwrap(),
    ];
    expected.sort();
    assert_eq!(resolved, expected);
}

#[test]
fn extension_skill_root_resolution_rejects_sibling_and_missing_roots() {
    let root = tempdir().unwrap();
    let base = root.path().join("workspace/.borg/extensions");
    let sibling = root.path().join("workspace/.borg/not-extensions/skills");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let bases = vec![base.canonicalize().unwrap()];

    let sibling_error = resolve_extension_skill_roots(&[sibling], &bases).unwrap_err();
    assert!(sibling_error.to_string().contains("outside this host"));

    let missing = base.join("trusted/skills");
    let missing_error = resolve_extension_skill_roots(&[missing], &bases).unwrap_err();
    assert!(missing_error.to_string().contains("missing or unreadable"));

    assert!(resolve_extension_skill_roots(&[], &[]).unwrap().is_empty());
}

#[test]
fn active_provider_steer_uses_turn_control_across_provider_lanes() {
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::Gemini,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
    ] {
        let native = provider.uses_native_harness();
        assert!(steers_active_provider_turn(
            provider,
            PromptDelivery::Steer,
            native
        ));
        assert!(!steers_active_provider_turn(
            provider,
            PromptDelivery::Queue,
            native
        ));
    }
    // `opencode-go` steers because its session runs Borg's native harness even
    // though the billing provider itself is not native; the CLI compatibility
    // route (native_harness=false) still cannot take a steer.
    assert!(steers_active_provider_turn(
        CodingProvider::OpenCode,
        PromptDelivery::Steer,
        true
    ));
    assert!(!steers_active_provider_turn(
        CodingProvider::OpenCode,
        PromptDelivery::Steer,
        false
    ));
}

#[test]
fn queued_prompt_recovery_preserves_fifo_and_excludes_settled_messages() {
    let session_id = Uuid::new_v4();
    let settled_id = Uuid::new_v4();
    let pending_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id: settled_id,
                actor: EventActor::User,
                text: "settled".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: pending_id,
                actor: EventActor::User,
                text: "still pending".to_string(),
                attachments: vec![PathBuf::from("/tmp/image.png")],
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id: settled_id,
                actor: EventActor::User,
                text: "settled".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ];

    let recovered = recover_queued_prompts(&events);

    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, pending_id);
    assert_eq!(recovered[0].text, "still pending");
    assert_eq!(recovered[0].attachments, [PathBuf::from("/tmp/image.png")]);
    assert_eq!(recovered[0].delivery, PromptDelivery::Queue);
}

#[test]
fn resume_recovers_unresolved_queue_entries_for_any_session_status() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let queued = SessionEvent::new(
        session_id,
        1,
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "do not replay this old queue entry".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Queue),
        },
    );
    let in_progress = SessionEvent::new(
        session_id,
        2,
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "recover this admitted turn".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
    );

    let recovered = recover_prompts_on_resume(std::slice::from_ref(&queued));
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, message_id);
    assert_eq!(recovered[0].text, "do not replay this old queue entry");

    let recovered = recover_prompts_on_resume(&[queued, in_progress]);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, message_id);
    assert_eq!(recovered[0].text, "recover this admitted turn");

    let recovered = recover_prompts_on_resume(&[SessionEvent::new(
        session_id,
        3,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::User,
            text: "old queue entry without an admitted turn".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Queue),
        },
    )]);
    assert_eq!(recovered.len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn resumed_session_drains_unresolved_input_and_preserves_last_context_usage() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let stale_id = Uuid::new_v4();
    let next_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::OpenRouter,
            model: Some("test-model".to_string()),
            effort: Some("medium".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::FullAccess,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: stale_id,
            actor: EventActor::User,
            text: "stale queued input".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::UsageUpdated {
            provider_duration_ms: 1,
            turn_id: None,
            provider_context_reused: None,
            input_tokens: 95_000,
            output_tokens: 0,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: 95_000,
            cost_microusd: None,
            cost_basis: String::new(),
            cost_usd: None,
            context_tokens: Some(95_000),
            context_window_tokens: Some(100_000),
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Ready,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let root = root.path().to_path_buf();
        let seen = Arc::clone(&seen);
        let called = Arc::clone(&called);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root,
                    provider: CodingProvider::OpenRouter,
                    model: Some("test-model".to_string()),
                    effort: Some("medium".to_string()),
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(RecordingExecutor { seen, called }),
                actor_store,
            )
            .await
        }
    });

    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let event = event_rx.recv().await.expect("session remains live");
            if matches!(
                event.kind,
                SessionEventKind::TurnCompleted { message_id, error: None, .. }
                    if message_id == stale_id
            ) {
                break;
            }
        }
    })
    .await
    .expect("unresolved input starts and completes during resume");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(
        !store
            .live_events_after(session_id, 0)
            .await
            .unwrap()
            .iter()
            .any(|live| matches!(
                live.event.kind,
                SessionEventKind::ContextWindowUpdated {
                    context_tokens: 0,
                    ..
                }
            ))
    );
    assert_eq!(
        store.state(session_id).await.unwrap().usage.context_tokens,
        Some(95_000)
    );

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: next_id,
            text: "fresh input".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let event = event_rx.recv().await.expect("session remains live");
            if matches!(
                event.kind,
                SessionEventKind::TurnCompleted { message_id, error: None, .. }
                    if message_id == next_id
            ) {
                break;
            }
        }
    })
    .await
    .expect("fresh input starts a turn");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(
        store
            .action(session_id, stale_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Completed
    );
    scratch.discard().await;
}

#[test]
fn in_progress_prompt_recovery_preserves_input_after_a_host_crash() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "recover this request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "recover this request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
    ];

    let recovered = recover_queued_prompts(&events);

    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, message_id);
    assert_eq!(recovered[0].text, "recover this request");
    assert_eq!(recovered[0].delivery, PromptDelivery::Queue);
}

fn crashed_turn_events(session_id: Uuid, message_id: Uuid) -> Vec<SessionEventKind> {
    vec![
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "how often does it send them".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Steer),
        },
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "how often does it send them".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id,
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "every 90% of the cache lifetime".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::ToolStarted {
            tool_call_id: format!("call-{session_id}"),
            name: "Bash".to_string(),
            input: json!({}),
            input_ref: None,
            parent_tool_call_id: None,
        },
    ]
}

#[tokio::test]
async fn a_turn_cut_off_by_a_crash_resumes_its_prompt_instead_of_re_asking_it() {
    // A host OOM killed a605872f mid-turn on 2026-09-20. The prompt that
    // opened that turn had already been answered, but `Complete` is only
    // written when a turn ends, so it stayed at `InProgress` and resume
    // re-dispatched it as a brand new turn: the same question answered
    // twice, 13 minutes apart.
    //
    // Both halves of the contract are asserted here, because either one
    // alone is a different bug. The prompt must STILL be recovered -- that
    // turn went on working for seven minutes after it answered, and dropping
    // it would silently discard unfinished work. And it must be recognisable
    // as interrupted, so dispatch can resume it rather than ask again.
    //
    // Driven through the real recovery projection on purpose: the turn
    // boundaries this depends on live only in `context_events`, and a
    // hand-built slice would let a scan that can never fire in production
    // look correct here.
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    for kind in crashed_turn_events(session_id, message_id) {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let recovery = store.recovery(session_id).await.unwrap();
    assert_eq!(
        interrupted_turn_prompt(&recovery.context_events),
        Some(message_id),
        "an unmatched TurnStarted is the only durable evidence that the turn was cut off"
    );
    assert_eq!(
        recover_prompts_on_resume(&recovery.queue_events)
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        vec![message_id],
        "the interrupted prompt is resumed, not dropped: its turn had unfinished work"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn a_turn_killed_before_it_produced_anything_replays_its_prompt_verbatim() {
    // The other side of the line, and the one that keeps this honest. A turn
    // whose boundary is journaled and is then killed before the provider
    // emitted anything has nothing to continue from. Telling the model it may
    // already have answered and made progress would be false, and the request
    // it never acted on is owed a plain replay -- byte for byte, so a
    // subscription prompt still ends with exactly the input.
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "recover this exact input".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id,
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        // The host died here, between the boundary and the first output.
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let recovery = store.recovery(session_id).await.unwrap();
    assert_eq!(
        interrupted_turn_prompt(&recovery.context_events),
        None,
        "a boundary alone is not progress: there is nothing to continue from"
    );
    assert_eq!(
        recover_prompts_on_resume(&recovery.queue_events)
            .iter()
            .map(|prompt| prompt.message_id)
            .collect::<Vec<_>>(),
        vec![message_id],
        "and the input it never acted on is still replayed"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn a_resumed_turn_continues_the_original_prompt_and_settles_it_once() {
    // The runtime half of the crash-resume contract. The classifier test
    // above would still pass if the dispatch and admission wiring were
    // deleted, so this drives a real actor over a journal that ends inside a
    // turn and checks what the provider was actually handed.
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("max".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "how often does it send them".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("max".to_string()),
            fast: false,
            ultrafast: false,
        },
        // The answer the human already read, and a side effect that already
        // landed. Both must reach the resumed turn as history.
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "every 90% of the cache lifetime".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::ToolStarted {
            tool_call_id: "call-1".to_string(),
            name: "Bash".to_string(),
            input: json!({}),
            input_ref: None,
            parent_tool_call_id: None,
        },
        SessionEventKind::ToolCompleted {
            tool_call_id: "call-1".to_string(),
            output: "worker spawned".to_string(),
            output_ref: None,
            is_error: false,
            input: None,
            input_ref: None,
            parent_tool_call_id: None,
        },
        // No TurnCompleted: this is the host dying mid-turn.
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let admissions_before = in_progress_admissions(store.as_ref(), session_id, message_id).await;
    assert_eq!(admissions_before, 1, "the crashed run admitted it once");

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(DurableResumeExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
        compaction_calls: Arc::clone(&compaction_calls),
    });
    let actor_store = Arc::clone(&store);
    let actor_cwd = root.path().to_path_buf();
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: actor_cwd,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    // Nothing is sent: recovery alone must resume the interrupted turn.
    tokio::time::timeout(Duration::from_secs(10), called.notified())
        .await
        .expect("the interrupted turn is resumed without a new prompt");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let dispatched = {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "resumed exactly once");
        seen[0].clone()
    };
    let (sent_prompt, _, _, _) = dispatched;
    assert!(
        sent_prompt.contains("how often does it send them"),
        "the original request is re-delivered verbatim, not paraphrased"
    );
    assert!(
        sent_prompt.ends_with(RESUMED_TURN_CONTINUATION),
        "the dispatch is demoted to a continuation rather than repeated as an instruction"
    );
    // On the channel that actually carries it. A subscription provider is
    // handed its history inside the prompt, as the canonical replay
    // `retained_conversation_context` builds; `turn.conversation` is
    // structurally empty for every non-native provider, so counting it here
    // would have tested nothing. Asserting the answer text is also stricter
    // than a count: the continuation tells the model the conversation above
    // records what was done, and this is what makes that true.
    assert!(
        sent_prompt.contains("every 90% of the cache lifetime"),
        "the resumed turn is handed the answer the crashed turn already gave"
    );
    assert!(
        sent_prompt.contains("worker spawned"),
        "and the side effect that already landed, so it does not run it twice"
    );

    let events = store.read(session_id).await.unwrap();
    assert_eq!(
        in_progress_admissions(store.as_ref(), session_id, message_id).await,
        admissions_before,
        "a resumed prompt is not admitted a second time: its original admission, \
         and its original timestamp, are already durable"
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::Message {
                message_id: id,
                status: MessageStatus::Complete,
                actor: EventActor::User,
                ..
            } if *id == message_id
        )),
        "the resumed turn still settles the message, so it cannot be recovered again"
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::TurnCompleted { message_id: id, .. } if *id == message_id
        )),
        "the resumed turn reaches a durable boundary"
    );

    let recovery = store.recovery(session_id).await.unwrap();
    assert_eq!(
        interrupted_turn_prompt(&recovery.context_events),
        None,
        "the turn is no longer interrupted once it completed"
    );
    assert!(
        recover_prompts_on_resume(&recovery.queue_events).is_empty(),
        "a second resume has nothing left to replay"
    );
    scratch.discard().await;
}

async fn in_progress_admissions(
    store: &dyn SessionStore,
    session_id: Uuid,
    message_id: Uuid,
) -> usize {
    store
        .read(session_id)
        .await
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                SessionEventKind::Message {
                    message_id: id,
                    status: MessageStatus::InProgress,
                    ..
                } if *id == message_id
            )
        })
        .count()
}

#[tokio::test]
async fn a_resumed_turn_that_hits_a_usage_limit_checkpoints_as_a_continuation() {
    // The boundary after the boundary. A turn the host killed is resumed as
    // a continuation, and then that resumed attempt hits a usage limit
    // before making any side effects of its own. The checkpoint it writes is
    // what the NEXT restart reads, so if it persists the bare prompt the
    // original question is asked again one boundary later -- the same defect
    // this contract exists to prevent, just deferred.
    //
    // The progress being continued predates this attempt: it is in the
    // conversation, not in this turn's side effects, which is exactly why
    // `turn_had_side_effects` alone is the wrong test here.
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "finish the committed work".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id,
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "starting on it".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        // No TurnCompleted: the host died inside this turn.
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let executor = Arc::new(UsageLimitThenSuccessExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
        side_effects_before_limit: false,
        prompts: Arc::new(Mutex::new(Vec::new())),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut checkpoint = None;
    while checkpoint.is_none() {
        let Some(event) = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the resumed turn checkpoints when it hits the usage limit")
        else {
            panic!("session exited before writing a usage limit checkpoint");
        };
        if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
            && kind == "usage_limit_retry"
        {
            checkpoint = Some(
                serde_json::from_value::<crate::session_store::PendingUsageLimitRetry>(
                    payload.clone(),
                )
                .unwrap(),
            );
        }
    }
    let checkpoint = checkpoint.unwrap();
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = actor.await.unwrap();

    assert!(
        checkpoint.continuation,
        "a resumed turn is still a continuation when it parks on a usage limit; \
         without this its originals never settle and it is re-announced and re-asked"
    );
    // Structural rather than prose, so rewording the continuation text does
    // not break a test that is here for the wiring.
    assert_ne!(
        checkpoint.prompt.message_id, message_id,
        "the checkpoint carries a continuation prompt, not the bare original"
    );
    assert_eq!(checkpoint.prompt.actor, EventActor::System);
    assert!(!checkpoint.prompt.visible);
    assert!(
        checkpoint.prompt.text.contains("finish the committed work"),
        "the original request travels with the continuation as reference data"
    );
    assert!(
        checkpoint.replaced_message_ids.contains(&message_id),
        "the original is named so the next resume settles it instead of replaying it"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn a_turn_that_reached_its_boundary_is_not_resumed_as_a_continuation() {
    // The other half. Once `TurnCompleted` is durable the turn ended on its
    // own terms, so nothing about it is interrupted and a later prompt with
    // the same id is an ordinary new request.
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    for kind in crashed_turn_events(session_id, message_id)
        .into_iter()
        .chain([SessionEventKind::TurnCompleted {
            message_id,
            provider_session_id: None,
            final_text: "every 90% of the cache lifetime".to_string(),
            error: None,
        }])
    {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let recovery = store.recovery(session_id).await.unwrap();
    assert_eq!(
        interrupted_turn_prompt(&recovery.context_events),
        None,
        "a turn that journaled its own boundary was not cut off"
    );
    scratch.discard().await;
}

#[test]
fn prompt_recovery_updates_delivery_and_ignores_stale_terminal_snapshots() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "retry me".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "retry me".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "retry me".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        // A completed action cannot be retried by reusing its id.
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "invalid completed retry".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        // This is a stale durable snapshot from before the terminal event.
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "coalesced retry me".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ];

    assert!(recover_queued_prompts(&events).is_empty());
}

#[test]
fn prompt_recovery_allows_an_explicit_retry_after_terminal_status() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "try again".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Failed,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "try again".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "try again".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ];

    let recovered = recover_queued_prompts(&events);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, message_id);
    assert_eq!(recovered[0].delivery, PromptDelivery::Queue);
}

#[test]
fn terminal_active_steer_is_not_recovered() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "preserve this pending steer".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "preserve this pending steer".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "preserve this pending steer".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
    ];

    let recovered = recover_queued_prompts(&events);

    assert!(recovered.is_empty());
}

#[test]
fn automatic_transport_recovery_is_single_shot_and_side_effect_free() {
    assert!(is_safe_automatic_retry_error(
        "codex returned an empty response"
    ));
    assert!(is_safe_automatic_retry_error(
        "Codex durable thread recovery unavailable; retry from Borg's durable journal"
    ));
    assert!(!is_safe_automatic_retry_error("turn interrupted"));
    assert!(!is_safe_automatic_retry_error("tool execution failed"));
    assert!(!automatic_retry_allowed(
        "Codex exposed a forbidden provider-native agent tool: subAgentActivity",
        false,
        true,
        EventActor::User,
        true,
        true,
    ));
    assert!(!automatic_retry_allowed(
        "Codex exposed a forbidden provider-native agent tool: subAgentActivity",
        false,
        true,
        EventActor::User,
        false,
        false,
    ));
    assert!(automatic_retry_allowed(
        "Codex exposed a forbidden provider-native agent tool: subAgentActivity",
        false,
        true,
        EventActor::User,
        false,
        true,
    ));
    // A replaced pooled process is detected before the provider runs, so the
    // replay retry is safe even for invisible or system-delivered prompts.
    assert!(automatic_retry_allowed(
        "durable thread recovery unavailable: the pooled Claude process for this session was replaced",
        false,
        false,
        EventActor::System,
        false,
        true,
    ));
    assert!(!automatic_retry_allowed(
        "durable thread recovery unavailable: the pooled Claude process for this session was replaced",
        false,
        false,
        EventActor::System,
        true,
        true,
    ));
}

#[test]
fn recovered_team_messages_stay_out_of_escape_batches() {
    let session_id = Uuid::new_v4();
    let events = vec![SessionEvent::new(
        session_id,
        1,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::System,
            text: "Team message from /root/worker:\n\ninternal report".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Queue),
        },
    )];

    let recovered = recover_queued_prompts(&events);

    assert_eq!(recovered.len(), 1);
    assert!(!recovered[0].interrupt_batch);
}

#[test]
fn queued_prompt_recovery_discards_entries_bypassed_by_later_admission() {
    let session_id = Uuid::new_v4();
    let stale_id = Uuid::new_v4();
    let admitted_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id: stale_id,
                actor: EventActor::User,
                text: "stale".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: admitted_id,
                actor: EventActor::User,
                text: "later".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id: admitted_id,
                actor: EventActor::User,
                text: "later".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ];

    assert!(recover_queued_prompts(&events).is_empty());
}

#[test]
fn committed_steer_does_not_consume_a_separate_next_turn_queue_on_resume() {
    let session_id = Uuid::new_v4();
    let queued_id = Uuid::new_v4();
    let steer_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id: queued_id,
                actor: EventActor::User,
                text: "run next".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: steer_id,
                actor: EventActor::User,
                text: "steer now".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id: steer_id,
                actor: EventActor::User,
                text: "steer now".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
    ];

    let recovered = recover_queued_prompts(&events);

    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].message_id, queued_id);
    assert_eq!(recovered[0].delivery, PromptDelivery::Queue);
}

// An interrupted ACP turn has no provider session to reload. The next prompt
// must get the original instruction and the completed partial text from Borg.
#[test]
fn antigravity_replay_keeps_interrupted_prompt_and_partial_output() {
    let session = Uuid::new_v4();
    let message = Uuid::new_v4();
    let events: Vec<_> = [
        SessionEventKind::TurnStarted {
            message_id: message,
            provider: CodingProvider::Gemini,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: message,
            actor: EventActor::User,
            text: "Keep working on the original task.".into(),
            attachments: vec![],
            status: MessageStatus::InProgress,
            delivery: None,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "I finished the first step.".into(),
            attachments: vec![],
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::TurnCompleted {
            message_id: message,
            provider_session_id: None,
            final_text: "I finished the first step.".into(),
            error: Some("turn interrupted".into()),
        },
    ]
    .into_iter()
    .enumerate()
    .map(|(index, kind)| SessionEvent::new(session, index as u64, kind))
    .collect();
    let context = retained_conversation_context(&events).unwrap();
    let next =
        format_subscription_provider_prompt(Some(&context), EventActor::User, "Please continue.");
    let original = next.find("Keep working on the original task.").unwrap();
    let partial = next.find("I finished the first step.").unwrap();
    let followup = next.find("Please continue.").unwrap();
    assert!(original < partial && partial < followup);
    assert_eq!(next.matches("I finished the first step.").count(), 1);
}

#[test]
fn native_replay_preserves_an_interrupted_incomplete_tool_round() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let native = |sequence, message: ModelMessage| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(message).unwrap(),
            },
        )
    };
    let events = vec![
        native(1, ModelMessage::user("inspect")),
        native(
            2,
            ModelMessage::assistant(
                None,
                None,
                None,
                vec![ModelToolCall::function(
                    "one".to_string(),
                    "read_file".to_string(),
                    r#"{"path":"Cargo.toml"}"#.to_string(),
                )],
            ),
        ),
        native(
            3,
            ModelMessage::Tool {
                tool_call_id: "one".to_string(),
                content: "workspace".to_string(),
                attachments: Vec::new(),
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_tool_round_completed".to_string(),
                payload: json!({ "round": 1 }),
            },
        ),
        native(
            5,
            ModelMessage::assistant(
                None,
                None,
                None,
                vec![ModelToolCall::function(
                    "two".to_string(),
                    "read_file".to_string(),
                    r#"{"path":"missing"}"#.to_string(),
                )],
            ),
        ),
        SessionEvent::new(
            session_id,
            6,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("turn interrupted".to_string()),
            },
        ),
    ];

    let replay = native_conversation(&events, CodingProvider::OpenRouter).unwrap();
    assert_eq!(replay.len(), 5);
    assert!(matches!(replay[0], ModelMessage::User { .. }));
    assert!(matches!(replay[2], ModelMessage::Tool { .. }));
    assert!(
        matches!(&replay[4], ModelMessage::Tool { tool_call_id, content, .. }
        if tool_call_id == "two" && content.contains("outcome unknown"))
    );
}

#[test]
fn an_oversized_native_model_message_is_deferred_and_replays_identically() {
    use crate::session_store::{
        INLINE_SESSION_PAYLOAD_BYTES, deferred_provider_payload, deferred_provider_payload_ref,
        oversized_provider_payload_bytes, resolve_provider_payload,
    };
    use crate::{SessionPayloadKind, SessionPayloadRef};
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let message = ModelMessage::user("x".repeat(INLINE_SESSION_PAYLOAD_BYTES + 1024));
    let payload = serde_json::to_value(&message).unwrap();
    let event = |payload| {
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".to_string(),
                payload,
            },
        )
    };

    // The store defers a payload above the inline limit and keeps only a
    // reference behind.
    let bytes = oversized_provider_payload_bytes(&payload)
        .unwrap()
        .expect("a payload above the inline limit must be deferred");
    let reference = SessionPayloadRef {
        id: Uuid::new_v4(),
        kind: SessionPayloadKind::ProviderModelMessage,
        byte_len: bytes.len() as u64,
    };
    let deferred = event(deferred_provider_payload(&reference));
    assert_eq!(
        deferred.kind.deferred_provider_payload_ref(),
        Some(reference.clone())
    );
    // The reference is what a relay transfer moves, so it must be visible
    // through the same accessor tool payloads use.
    assert_eq!(deferred.kind.payload_refs(), vec![reference]);
    assert!(
        serde_json::to_vec(&deferred.kind).unwrap().len()
            < serde_json::to_vec(&payload).unwrap().len()
    );

    // A legacy inline event still replays unchanged.
    let inline = event(payload);
    let expected =
        native_conversation(std::slice::from_ref(&inline), CodingProvider::Codex).unwrap();
    assert_eq!(expected, vec![message]);

    // Resolving the reference reconstructs the identical model message.
    let mut resolved = deferred.clone();
    {
        let SessionEventKind::ProviderEvent { payload, .. } = &mut resolved.kind else {
            unreachable!("provider event");
        };
        resolve_provider_payload(payload, &bytes).unwrap();
        assert_eq!(
            deferred_provider_payload_ref(payload),
            None,
            "a resolved payload is no longer deferred"
        );
    }
    assert_eq!(
        native_conversation(std::slice::from_ref(&resolved), CodingProvider::Codex).unwrap(),
        expected
    );
}

#[test]
fn native_replay_keeps_completed_batch_results_after_failure_or_crash() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let calls = ["completed", "uncertain"]
        .map(|id| {
            ModelToolCall::function(
                id.to_string(),
                "exec".to_string(),
                r#"{"cmd":"perform action"}"#.to_string(),
            )
        })
        .to_vec();
    let assistant = ModelMessage::Assistant {
        content: None,
        reasoning_content: None,
        reasoning_details: None,
        tool_calls: calls,
        provider_state: Some(serde_json::from_value(json!({
            "protocol": "open_ai_responses",
            "output": [
                {"type": "reasoning", "encrypted_content": "opaque"},
                {"type": "function_call", "call_id": "completed", "name": "exec", "arguments": "{}"},
                {"type": "function_call", "call_id": "uncertain", "name": "exec", "arguments": "{}"},
            ],
        })).unwrap()),
    };
    let completed = ModelMessage::Tool {
        tool_call_id: "completed".to_string(),
        content: "action succeeded exactly once".to_string(),
        attachments: Vec::new(),
    };
    for error in [
        None,
        Some("turn interrupted"),
        Some("connection lost"),
        Some("provider failed"),
    ] {
        let mut events = [
            ModelMessage::user("perform actions"),
            assistant.clone(),
            completed.clone(),
        ]
        .into_iter()
        .enumerate()
        .map(|(sequence, message)| {
            SessionEvent::new(
                session_id,
                sequence as u64 + 1,
                SessionEventKind::ProviderEvent {
                    provider: CodingProvider::Codex,
                    kind: "native_model_message".to_string(),
                    payload: serde_json::to_value(message).unwrap(),
                },
            )
        })
        .collect::<Vec<_>>();
        events.insert(
            0,
            SessionEvent::new(
                session_id,
                0,
                SessionEventKind::TurnStarted {
                    message_id: Uuid::new_v4(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                },
            ),
        );
        events.push(SessionEvent::new(
            session_id,
            4,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "stop the remaining actions".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ));
        if let Some(error) = error {
            events.push(SessionEvent::new(
                session_id,
                5,
                SessionEventKind::TurnCompleted {
                    message_id: Uuid::new_v4(),
                    provider_session_id: None,
                    final_text: String::new(),
                    error: Some(error.to_string()),
                },
            ));
        }
        let replay = native_conversation(&events, CodingProvider::Codex).unwrap();
        assert_eq!(replay.len(), 5, "{error:?}");
        assert_eq!(replay[1], assistant);
        assert_eq!(replay[2], completed);
        assert!(
            matches!(&replay[3], ModelMessage::Tool { tool_call_id, content, .. }
            if tool_call_id == "uncertain" && content.contains("outcome unknown"))
        );
        assert_eq!(replay[4], ModelMessage::user("stop the remaining actions"));
        let resumed_id = Uuid::new_v4();
        events.push(SessionEvent::new(
            session_id,
            6,
            SessionEventKind::TurnStarted {
                message_id: resumed_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ));
        events.push(SessionEvent::new(
            session_id,
            7,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(ModelMessage::user("check current state")).unwrap(),
            },
        ));
        events.push(SessionEvent::new(
            session_id,
            8,
            SessionEventKind::TurnCompleted {
                message_id: resumed_id,
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ));
        let resumed = native_conversation(&events, CodingProvider::Codex).unwrap();
        assert_eq!(&resumed[..5], replay.as_slice());
        assert_eq!(resumed[5], ModelMessage::user("check current state"));
    }
}

#[test]
fn native_replay_restarts_from_the_latest_compaction_summary() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let native = |sequence, content: &str| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(ModelMessage::user(content)).unwrap(),
            },
        )
    };
    let events = vec![
        native(1, "old context"),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnCompleted {
                message_id: Uuid::new_v4(),
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "context_compaction".to_string(),
                payload: json!({ "summary": "kept decisions" }),
            },
        ),
        native(4, "new context"),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::TurnCompleted {
                message_id: Uuid::new_v4(),
                provider_session_id: None,
                final_text: String::new(),
                error: None,
            },
        ),
    ];

    let replay = native_conversation(&events, CodingProvider::OpenRouter).unwrap();
    assert_eq!(replay.len(), 2);
    assert_eq!(
        replay[0],
        ModelMessage::user("Previous conversation summary:\n\nkept decisions")
    );
    assert_eq!(replay[1], ModelMessage::user("new context"));
}

#[test]
fn native_replay_retains_provider_reasoning_without_text_reconstruction() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let assistant = ModelMessage::assistant(
        Some("working".to_string()),
        Some("private retained reasoning".to_string()),
        Some(serde_json::json!([{
            "type": "reasoning.text",
            "text": "private retained reasoning"
        }])),
        vec![ModelToolCall::function(
            "tool-1".to_string(),
            "read_file".to_string(),
            r#"{"path":"README.md"}"#.to_string(),
        )],
    );
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(&assistant).unwrap(),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_tool_round_completed".to_string(),
                payload: serde_json::json!({ "round": 1 }),
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::OpenRouter).unwrap(),
        vec![assistant]
    );
}

#[test]
fn mutable_prompt_context_replays_after_the_user_tail_without_breaking_prefix_order() {
    use borg_provider::provider::ModelMessage;

    let native_session = Uuid::new_v4();
    let native_events = vec![
        SessionEvent::new(
            native_session,
            1,
            SessionEventKind::TurnStarted {
                message_id: Uuid::new_v4(),
                provider: CodingProvider::OpenRouter,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            native_session,
            2,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(ModelMessage::user("request")).unwrap(),
            },
        ),
        SessionEvent::new(
            native_session,
            3,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: crate::prompt_context::PROMPT_CONTEXT_EVENT.to_string(),
                payload: serde_json::to_value(crate::prompt_context::PromptContext {
                    slot: crate::prompt_context::ContextSlot::Harness,
                    content: "appendix".to_string(),
                })
                .unwrap(),
            },
        ),
        SessionEvent::new(
            native_session,
            4,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(ModelMessage::assistant(
                    Some("done".to_string()),
                    None,
                    None,
                    Vec::new(),
                ))
                .unwrap(),
            },
        ),
        SessionEvent::new(
            native_session,
            5,
            SessionEventKind::TurnCompleted {
                message_id: Uuid::new_v4(),
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];
    assert_eq!(
        native_conversation(&native_events, CodingProvider::OpenRouter).unwrap(),
        vec![
            ModelMessage::user("request"),
            ModelMessage::user("appendix"),
            ModelMessage::assistant(Some("done".to_string()), None, None, Vec::new()),
        ]
    );

    let subscription_session = Uuid::new_v4();
    let subscription_events = vec![
        SessionEvent::new(
            subscription_session,
            1,
            SessionEventKind::TurnStarted {
                message_id: Uuid::new_v4(),
                provider: CodingProvider::OpenCode,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            subscription_session,
            2,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            subscription_session,
            3,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenCode,
                kind: crate::prompt_context::PROMPT_CONTEXT_EVENT.to_string(),
                payload: serde_json::to_value(crate::prompt_context::PromptContext {
                    slot: crate::prompt_context::ContextSlot::Harness,
                    content: "appendix".to_string(),
                })
                .unwrap(),
            },
        ),
        SessionEvent::new(
            subscription_session,
            4,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "done".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            subscription_session,
            5,
            SessionEventKind::TurnCompleted {
                message_id: Uuid::new_v4(),
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];
    assert_eq!(
        native_conversation(&subscription_events, CodingProvider::OpenCode).unwrap(),
        vec![
            ModelMessage::user("request"),
            ModelMessage::user("appendix"),
            ModelMessage::assistant(Some("done".to_string()), None, None, Vec::new()),
        ]
    );
}

#[test]
fn retained_context_restarts_from_the_latest_cross_provider_summary() {
    let session_id = Uuid::new_v4();
    let message = |sequence: u64, actor: EventActor, text: &str| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor,
                text: text.to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        )
    };
    let events = vec![
        message(1, EventActor::User, "old request"),
        message(2, EventActor::Assistant, "old response"),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: json!({ "summary": "preserved decisions" }),
            },
        ),
        message(4, EventActor::User, "new request"),
    ];

    assert_eq!(
        retained_conversation_context(&events).as_deref(),
        Some(
            "<borg-message>{\"content\":\"Previous conversation summary:\\n\\npreserved decisions\",\"role\":\"user\"}</borg-message>\n<borg-message>{\"content\":\"new request\",\"role\":\"user\"}</borg-message>"
        )
    );
}

#[test]
fn failed_user_prompt_remains_in_provider_replay() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("codex returned an empty response".to_string()),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "the failed request is still important".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Failed,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::OpenRouter).unwrap(),
        vec![ModelMessage::user("the failed request is still important")]
    );
    assert!(
        retained_conversation_context(&events)
            .unwrap()
            .contains("the failed request is still important")
    );
}

#[test]
fn legacy_completed_prompt_before_a_failed_turn_is_not_dropped() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "recover the legacy request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("codex returned an empty response".to_string()),
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::OpenRouter).unwrap(),
        vec![ModelMessage::user("recover the legacy request")]
    );
}

#[test]
fn failed_user_prompt_survives_a_later_context_compaction_boundary() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let failed_message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id: failed_message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnCompleted {
                message_id: failed_message_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("codex returned an empty response".to_string()),
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id: failed_message_id,
                actor: EventActor::User,
                text: "preserve this before compacting".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Failed,
                delivery: Some(PromptDelivery::Queue),
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::TurnStarted {
                message_id: Uuid::new_v4(),
                provider: CodingProvider::Claude,
                model: Some("claude-sonnet-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Claude,
                kind: "context_compaction".to_string(),
                payload: json!({ "summary": "keep this decision" }),
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::Claude).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\nkeep this decision"),
            ModelMessage::user("preserve this before compacting"),
        ]
    );
}

/// A completed compaction boundary that follows a successful turn opens a new
/// context generation, so the in-memory projection can drop everything before
/// it while the rebuilt conversation stays identical. A boundary after a failed
/// or unfinished turn is the unsafe case: its unresolved prompt is carried
/// across the boundary from those pre-boundary events, so it must stay whole.
#[test]
fn a_clean_compaction_boundary_bounds_context_without_changing_replay() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let turn = |message_id: Uuid, prompt: &str, error: Option<&str>, sequence: u64| {
        [
            SessionEvent::new(
                session_id,
                sequence,
                SessionEventKind::TurnStarted {
                    message_id,
                    provider: CodingProvider::Codex,
                    model: Some("gpt-5.6-luna".to_string()),
                    effort: Some("max".to_string()),
                    fast: false,
                    ultrafast: false,
                },
            ),
            SessionEvent::new(
                session_id,
                sequence + 1,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: prompt.to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ),
            SessionEvent::new(
                session_id,
                sequence + 2,
                SessionEventKind::TurnCompleted {
                    message_id,
                    provider_session_id: None,
                    final_text: "done".to_string(),
                    error: error.map(str::to_string),
                },
            ),
        ]
    };
    let boundary = SessionEvent::new(
        session_id,
        4,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: json!({"status": "completed", "summary": "kept decisions"}),
        },
    );
    let mut superseded: Vec<SessionEvent> =
        turn(Uuid::new_v4(), "work the summary replaces", None, 1).into();
    let mut full = superseded.clone();
    full.push(boundary.clone());
    full.extend(turn(Uuid::new_v4(), "continue", None, 5));

    bound_context_at_compaction(&mut superseded, &boundary);
    assert!(
        superseded.is_empty(),
        "a clean boundary drops the superseded generation"
    );
    let mut bounded = superseded;
    bounded.push(boundary.clone());
    bounded.extend(full[4..].iter().cloned());

    assert_eq!(
        native_conversation(&bounded, CodingProvider::Codex).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\nkept decisions"),
            ModelMessage::user("continue"),
        ]
    );
    assert_eq!(
        native_conversation(&bounded, CodingProvider::Codex).unwrap(),
        native_conversation(&full, CodingProvider::Codex).unwrap(),
        "the bounded generation must rebuild the same conversation"
    );

    let mut failed: Vec<SessionEvent> = turn(
        Uuid::new_v4(),
        "owed to the model",
        Some("turn interrupted"),
        1,
    )
    .into();
    bound_context_at_compaction(&mut failed, &boundary);
    assert_eq!(failed.len(), 3, "a failed boundary keeps its carry");
}

#[test]
fn degraded_native_compaction_replays_the_original_history_once() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let native = |sequence, message: ModelMessage| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(message).unwrap(),
            },
        )
    };
    let degraded = SessionEvent::new(
        session_id,
        4,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: json!({
                "status": "completed",
                "summary": "Automatic summarization failed",
                "degraded": true,
                "retained_messages": 2,
            }),
        },
    );
    assert!(!degraded.kind.is_completed_context_compaction());
    assert!(degraded.kind.is_context_relevant());
    assert!(!starts_context_generation(&degraded.kind));
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: json!({"status": "completed", "summary": "earlier work"}),
            },
        ),
        native(2, ModelMessage::user("original request")),
        native(
            3,
            ModelMessage::assistant(Some("original answer".into()), None, None, Vec::new()),
        ),
        degraded.clone(),
        native(5, ModelMessage::user("original request")),
        native(
            6,
            ModelMessage::assistant(Some("original answer".into()), None, None, Vec::new()),
        ),
        native(
            7,
            ModelMessage::assistant(Some("next answer".into()), None, None, Vec::new()),
        ),
    ];
    assert_eq!(
        native_conversation(&events, CodingProvider::Codex).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\nearlier work"),
            ModelMessage::user("original request"),
            ModelMessage::assistant(Some("original answer".into()), None, None, Vec::new()),
            ModelMessage::assistant(Some("next answer".into()), None, None, Vec::new()),
        ]
    );
}

#[test]
fn provider_neutral_replay_carries_subscription_tools_across_provider_switches() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let first_message_id = Uuid::new_v4();
    let second_message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id: first_message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("xhigh".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: first_message_id,
                actor: EventActor::User,
                text: "inspect the repository".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::ToolStarted {
                tool_call_id: "call-1".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "Cargo.toml"}),
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ToolCompleted {
                tool_call_id: "call-1".to_string(),
                output: "workspace contents".to_string(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "I found the workspace.".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            6,
            SessionEventKind::TurnCompleted {
                message_id: first_message_id,
                provider_session_id: Some("provider-owned-id".to_string()),
                final_text: "I found the workspace.".to_string(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            7,
            SessionEventKind::TurnStarted {
                message_id: second_message_id,
                provider: CodingProvider::OpenRouter,
                model: Some("openai/gpt-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            8,
            SessionEventKind::Message {
                message_id: second_message_id,
                actor: EventActor::User,
                text: "now summarize it".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            9,
            SessionEventKind::TurnCompleted {
                message_id: second_message_id,
                provider_session_id: None,
                final_text: "summary".to_string(),
                error: None,
            },
        ),
    ];

    let replay = native_conversation(&events, CodingProvider::OpenRouter).unwrap();
    assert_eq!(
        native_conversation(&events, CodingProvider::Codex).unwrap(),
        replay
    );
    assert_eq!(replay.len(), 5);
    assert_eq!(replay[0], ModelMessage::user("inspect the repository"));
    assert_eq!(
        replay[1],
        ModelMessage::assistant(
            None,
            None,
            None,
            vec![ModelToolCall::function(
                "call-1".to_string(),
                "read_file".to_string(),
                r#"{"path":"Cargo.toml"}"#.to_string(),
            )],
        )
    );
    assert_eq!(
        replay[2],
        ModelMessage::Tool {
            tool_call_id: "call-1".to_string(),
            content: "workspace contents".to_string(),
            attachments: Vec::new(),
        }
    );
    assert_eq!(
        replay[3],
        ModelMessage::assistant(
            Some("I found the workspace.".to_string()),
            None,
            None,
            Vec::new(),
        )
    );
    assert_eq!(replay[4], ModelMessage::user("now summarize it"));
}

#[test]
fn visible_gpt_summary_survives_durable_replay_provider_switch_and_compaction() {
    use borg_core::ModelProviderState;
    use borg_provider::provider::ModelMessage;

    let original = ModelMessage::Assistant {
        content: Some("Checking the implementation".into()),
        reasoning_content: Some("not a portable summary".into()),
        reasoning_details: None,
        provider_state: Some(ModelProviderState::OpenAiResponses {
            output: vec![
                json!({"type":"reasoning", "encrypted_content":"opaque replay",
                "summary":[{"type":"summary_text", "text":"Compare persistence and replay before editing."}]}),
            ],
            account_identity: None,
            request_model: None,
            request_effort: None,
            effective_effort: None,
        }),
        tool_calls: Vec::new(),
    };
    let event = SessionEvent::new(
        Uuid::new_v4(),
        1,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "native_model_message".into(),
            payload: serde_json::to_value(&original).unwrap(),
        },
    );
    let restored: SessionEvent =
        serde_json::from_slice(&serde_json::to_vec(&event).unwrap()).unwrap();
    let events = [restored];
    assert_eq!(
        native_conversation(&events, CodingProvider::Codex).unwrap(),
        vec![original.clone()]
    );
    for provider in [CodingProvider::Claude, CodingProvider::OpenRouter] {
        let replay = native_conversation(&events, provider).unwrap();
        let ModelMessage::Assistant {
            content: Some(text),
            provider_state,
            reasoning_content,
            ..
        } = &replay[0]
        else {
            panic!("expected assistant context");
        };
        assert!(text.contains("Compare persistence and replay before editing."));
        assert!(text.contains("Checking the implementation"));
        assert!(!text.contains("opaque replay") && !text.contains("not a portable summary"));
        assert!(provider_state.is_none() && reasoning_content.is_none());
        assert_eq!(prune_conversation_for_compaction(&replay), replay);
    }
    let compacted = prune_conversation_for_compaction(std::slice::from_ref(&original));
    assert_eq!(
        compacted,
        native_conversation(&events, CodingProvider::Claude).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&events[0]).unwrap(),
        serde_json::to_value(&event).unwrap()
    );
}

#[test]
fn compaction_drops_provider_reasoning_without_mutating_durable_evidence() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let call = ModelToolCall::function(
        "call-1".into(),
        "exec".into(),
        r#"{"cmd":"cargo check"}"#.into(),
    );
    let conversation = vec![
        ModelMessage::user("Fix the build without changing the public API"),
        ModelMessage::Assistant {
            content: Some("Checking the build".into()),
            reasoning_content: Some("Private working reasoning".into()),
            reasoning_details: Some(json!([{ "type": "reasoning" }])),
            provider_state: Some(
                serde_json::from_value(json!({
                    "protocol": "open_ai_responses",
                    "output": [{"type": "reasoning", "encrypted_content": "opaque replay"}]
                }))
                .unwrap(),
            ),
            tool_calls: vec![call.clone()],
        },
        ModelMessage::Tool {
            tool_call_id: "call-1".into(),
            content: "Build succeeded".into(),
            attachments: Vec::new(),
        },
    ];
    let original = conversation.clone();
    let projected = prune_conversation_for_compaction(&conversation);
    let expected = vec![
        conversation[0].clone(),
        ModelMessage::assistant(Some("Checking the build".into()), None, None, vec![call]),
        conversation[2].clone(),
    ];
    assert_eq!(projected, expected);
    assert_eq!(conversation, original);
}

#[test]
fn subscription_compaction_projection_truncates_large_tool_results() {
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let second_message_id = Uuid::new_v4();
    let third_message_id = Uuid::new_v4();
    let tool_output = format!("old-tool-output-{}", "x".repeat(5_000));
    let recent_tool_output = format!("recent-tool-output-{}", "y".repeat(5_000));
    let newest_tool_output = format!("newest-tool-output-{}", "z".repeat(5_000));
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "inspect the repository".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::ToolStarted {
                tool_call_id: "call-1".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "large.txt"}),
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ToolCompleted {
                tool_call_id: "call-1".to_string(),
                output: tool_output.clone(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            6,
            SessionEventKind::TurnStarted {
                message_id: second_message_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            7,
            SessionEventKind::Message {
                message_id: second_message_id,
                actor: EventActor::User,
                text: "continue from the repository inspection".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            8,
            SessionEventKind::ToolStarted {
                tool_call_id: "call-2".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "recent.txt"}),
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            9,
            SessionEventKind::ToolCompleted {
                tool_call_id: "call-2".to_string(),
                output: recent_tool_output.clone(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            10,
            SessionEventKind::TurnCompleted {
                message_id: second_message_id,
                provider_session_id: None,
                final_text: "continued".to_string(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            11,
            SessionEventKind::TurnStarted {
                message_id: third_message_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            12,
            SessionEventKind::Message {
                message_id: third_message_id,
                actor: EventActor::User,
                text: "finish the inspection".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            13,
            SessionEventKind::ToolStarted {
                tool_call_id: "call-3".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "newest.txt"}),
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            14,
            SessionEventKind::ToolCompleted {
                tool_call_id: "call-3".to_string(),
                output: newest_tool_output.clone(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            15,
            SessionEventKind::TurnCompleted {
                message_id: third_message_id,
                provider_session_id: None,
                final_text: "finished".to_string(),
                error: None,
            },
        ),
    ];

    let full_context = retained_conversation_context(&events).unwrap();
    let conversation = provider_neutral_conversation(&events).unwrap();
    let compaction_context = format_subscription_conversation_with_tool_limit(
        &prune_conversation_for_compaction(&conversation),
        None,
    );

    assert!(compaction_context.contains("recent-tool-output-"));
    assert!(!compaction_context.contains(&tool_output));
    assert!(compaction_context.contains(COMPACTION_OLD_TOOL_RESULT_MARKER));
    assert!(compaction_context.contains("continue from the repository inspection"));
    assert!(compaction_context.contains(&recent_tool_output));
    assert!(compaction_context.contains(&newest_tool_output));
    assert!(compaction_context.chars().count() < full_context.chars().count());
}

#[test]
fn subscription_compaction_projection_has_a_hard_total_bound() {
    let oversized = format!(
        "head-α{}middle{}tail-🛠️",
        "x".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS),
        "y".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS)
    );

    let bounded = truncate_compaction_context(&oversized, SUBSCRIPTION_INPUT_BUDGET_CHARS);

    assert!(bounded.chars().count() <= SUBSCRIPTION_INPUT_BUDGET_CHARS);
    assert!(bounded.starts_with("head-α"));
    assert!(bounded.ends_with("tail-🛠️"));
    assert!(bounded.contains(COMPACTION_CONTEXT_ELISION));
}

/// Compaction failing because the provider refused -- a revoked token, an
/// expired OAuth session, a dropped connection -- must never license dropping
/// durable history. The turn that follows fails on that same cause whatever the
/// context looks like, so truncating it destroys the user's conversation and
/// buys nothing. Classification is now telemetry only; all failures preserve history.
#[test]
fn a_provider_side_compaction_failure_does_not_license_dropping_history() {
    use borg_provider::provider::{ProviderErrorKind, ProviderStreamError};

    let revoked = anyhow::Error::new(ProviderStreamError {
        kind: ProviderErrorKind::Fatal,
        message: "claude SDK API error: 401 OAuth access token has been revoked".to_string(),
    });
    assert!(
        compaction_failure_is_provider_side(&revoked),
        "a revoked token must keep the durable history intact"
    );

    let dropped = anyhow::Error::new(ProviderStreamError {
        kind: ProviderErrorKind::ConnectionLost,
        message: "stream ended before the summary".to_string(),
    });
    assert!(
        compaction_failure_is_provider_side(&dropped),
        "a lost connection says nothing about how large the history is"
    );

    let structural = anyhow::anyhow!("retained context is empty");
    assert!(
        !compaction_failure_is_provider_side(&structural),
        "structural failure classification is telemetry only"
    );
}

#[tokio::test]
async fn subscription_compaction_counts_every_fold_and_reports_partial_failure() {
    use borg_provider::provider::ModelMessage;

    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let cwd = root.path().to_path_buf();
    let dispatcher = crate::AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(&cwd),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        cwd.clone(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd,
        provider: CodingProvider::Codex,
        model: Some("test-model".to_string()),
        effort: Some("medium".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let agent_mcp_server = borg_provider::mcp::ExternalMcpServer {
        name: "test".to_string(),
        command: "test".to_string(),
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        allowed_tools: Vec::new(),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let executor: Arc<dyn AgentTurnExecutor> = Arc::new(OversizedCompactionExecutor {
        calls: calls.clone(),
        fail_on_second_with: None,
    });
    let prompt_id = Uuid::new_v4();
    let mut events = vec![SessionEvent::new(
        session_id,
        1,
        SessionEventKind::TurnStarted {
            message_id: prompt_id,
            provider: CodingProvider::Codex,
            model: Some("test-model".to_string()),
            effort: Some("medium".to_string()),
            fast: false,
            ultrafast: false,
        },
    )];
    for index in 0..6_u64 {
        events.push(SessionEvent::new(
            session_id,
            index + 2,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".to_string(),
                payload: serde_json::to_value(ModelMessage::user(format!(
                    "durable context {index} {}",
                    "x".repeat(180_000)
                )))
                .unwrap(),
            },
        ));
    }
    events.push(SessionEvent::new(
        session_id,
        8,
        SessionEventKind::TurnCompleted {
            message_id: prompt_id,
            provider_session_id: None,
            final_text: String::new(),
            error: None,
        },
    ));

    let compaction = compact_subscription_context_for_budget(SubscriptionCompactionRequest {
        executor: &executor,
        session_id,
        launch: &launch,
        agent_mcp_server: &agent_mcp_server,
        dispatcher: &dispatcher,
        events: &events,
        actor: EventActor::User,
        current_prompt: "continue",
        retained_tail_budget_chars: subscription_retained_tail_budget_chars(
            SUBSCRIPTION_INPUT_BUDGET_CHARS,
        ),
    })
    .await
    .unwrap()
    .compaction;

    assert!(compaction.summary.chars().count() <= SUBSCRIPTION_INPUT_BUDGET_CHARS);
    assert!(compaction.summary.starts_with("summary-start"));
    assert!(compaction.summary.ends_with("summary-end"));
    let fold_count = calls.load(Ordering::SeqCst);
    assert!(fold_count > 1, "the history must require multiple folds");
    let fold_count = fold_count as u64;
    assert_eq!(compaction.usage.duration_ms, 11 * fold_count);
    assert_eq!(compaction.usage.input_tokens, 101 * fold_count);
    assert_eq!(compaction.usage.cached_input_tokens, 20 * fold_count);
    assert_eq!(compaction.usage.cache_creation_input_tokens, 5 * fold_count);
    assert_eq!(compaction.usage.output_tokens, 9 * fold_count);
    assert_eq!(compaction.usage.total_tokens, 135 * fold_count);
    assert_eq!(compaction.usage.cost_microusd, Some(700 * fold_count));
    assert_eq!(
        compaction.usage.cost_basis,
        borg_provider::CostBasis::SubscriptionEquivalent
    );

    async fn compact_with(
        executor: &Arc<dyn AgentTurnExecutor>,
        session_id: Uuid,
        launch: &LaunchSession,
        agent_mcp_server: &borg_provider::mcp::ExternalMcpServer,
        dispatcher: &crate::AgentToolDispatcher,
        events: &[SessionEvent],
    ) -> Result<SubscriptionCompaction> {
        compact_subscription_context_for_budget(SubscriptionCompactionRequest {
            executor,
            session_id,
            launch,
            agent_mcp_server,
            dispatcher,
            events,
            actor: EventActor::User,
            current_prompt: "continue",
            retained_tail_budget_chars: subscription_retained_tail_budget_chars(
                SUBSCRIPTION_INPUT_BUDGET_CHARS,
            ),
        })
        .await
    }

    // A fold that drops its connection is retried, and the compaction lands.
    // This is the case that cost a user their context outright: one blip on
    // one fold aborted the whole sequence and failed the turn.
    let retried_calls = Arc::new(AtomicUsize::new(0));
    let transient: Arc<dyn AgentTurnExecutor> = Arc::new(OversizedCompactionExecutor {
        calls: retried_calls.clone(),
        fail_on_second_with: Some(borg_provider::provider::ProviderErrorKind::ConnectionLost),
    });
    let recovered = compact_with(
        &transient,
        session_id,
        &launch,
        &agent_mcp_server,
        &dispatcher,
        &events,
    )
    .await
    .expect("a transient fold failure is retried, not fatal");
    assert_eq!(
        retried_calls.load(Ordering::SeqCst),
        fold_count as usize + 1,
        "the blip costs exactly one extra fold attempt"
    );
    assert_eq!(recovered.compaction.usage.total_tokens, 135 * fold_count);

    // A refusal no repeat can fix still ends the compaction, and the usage
    // already banked by the completed folds survives on the error.
    let failed_calls = Arc::new(AtomicUsize::new(0));
    let fatal: Arc<dyn AgentTurnExecutor> = Arc::new(OversizedCompactionExecutor {
        calls: failed_calls.clone(),
        fail_on_second_with: Some(borg_provider::provider::ProviderErrorKind::Fatal),
    });
    let error = match compact_with(
        &fatal,
        session_id,
        &launch,
        &agent_mcp_server,
        &dispatcher,
        &events,
    )
    .await
    {
        Ok(_) => panic!("a fatal second fold should end the compaction"),
        Err(error) => error,
    };
    assert_eq!(
        failed_calls.load(Ordering::SeqCst),
        2,
        "a refusal is not retried"
    );
    let partial = error
        .downcast_ref::<crate::agent::PartialCompactionUsage>()
        .expect("completed fold usage survives the later failure");
    assert_eq!(partial.usage.total_tokens, 135);
    assert_eq!(partial.usage.cost_microusd, Some(700));
    assert!(compaction_failure_is_provider_side(&error));
}

/// A resumed or forked session loads its context from the compaction boundary
/// forward, so the messages a verbatim tail was taken from are no longer there
/// to take it from again. Rebuilding the tail from the boundary event itself is
/// the whole of its durability: derive it from the pre-boundary events instead
/// and the live turn keeps it while every resume silently drops back to a
/// summary-only context.
#[test]
fn subscription_compaction_tail_replays_from_the_boundary_event_alone() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let tail = vec![
        ModelMessage::assistant(
            None,
            None,
            None,
            vec![ModelToolCall::function(
                "call-1".to_string(),
                "read_file".to_string(),
                r#"{"path":"src/main.rs"}"#.to_string(),
            )],
        ),
        ModelMessage::tool("call-1", "fn main() {}"),
        ModelMessage::user("keep the exact identifier BORG-4821"),
    ];
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Claude,
                kind: "context_compaction".to_string(),
                payload: json!({
                    "status": "completed",
                    "summary": "preserved decisions",
                    "retained_tail": tail,
                }),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Claude,
                model: Some("claude-sonnet-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "continue".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];

    let mut expected = vec![ModelMessage::user(
        "Previous conversation summary:\n\npreserved decisions",
    )];
    expected.extend(tail);
    expected.push(ModelMessage::user("continue"));
    assert_eq!(
        native_conversation(&events, CodingProvider::Claude).unwrap(),
        expected
    );
}

// A restart must restore the encrypted continuation and request head from the boundary alone.
#[test]
fn server_compaction_replays_opaque_state_without_a_text_summary() {
    use borg_provider::provider::ModelMessage;
    let opaque = ModelMessage::Assistant {
        content: None,
        reasoning_content: None,
        reasoning_details: None,
        tool_calls: vec![],
        provider_state: Some(borg_core::ModelProviderState::OpenAiResponses {
            output: vec![json!({"type":"compaction","encrypted_content":"encrypted-checkpoint"})],
            account_identity: Some("sha256:account".into()),
            request_model: Some("test-model".into()),
            request_effort: Some("high".into()),
            effective_effort: Some("high".into()),
        }),
    };
    let prefix = crate::NativeRequestPrefix {
        provider: CodingProvider::Codex,
        model: "test-model".into(),
        system_prompt: "original system".into(),
        tools: vec![],
        prompt_cache_key: "original-cache".into(),
    };
    let tail = vec![opaque, ModelMessage::user("live tail")];
    let event = SessionEvent::new(
        Uuid::new_v4(),
        1,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".into(),
            payload: json!({"status":"completed", "server_compaction":true,
            "retained_tail":tail, "retained_request_prefix":prefix}),
        },
    );
    let restored: SessionEvent =
        serde_json::from_slice(&serde_json::to_vec(&event).unwrap()).unwrap();
    let events = vec![restored];
    assert_eq!(
        native_conversation(&events, CodingProvider::Codex).unwrap(),
        tail
    );
    let restored_prefix = native_request_prefix(&events).unwrap();
    assert_eq!(restored_prefix.system_prompt, "original system");
    assert_eq!(restored_prefix.prompt_cache_key, "original-cache");
}

/// Two ways a bounded tail turns into a corrupt one: it can open on a tool
/// result whose call fell outside the window, which asks the model to trust an
/// answer to a question it cannot see, and it can carry the prompt this turn is
/// about to send, which delivers that prompt to the provider twice.
#[test]
fn a_retained_tail_keeps_whole_tool_units_and_excludes_the_current_prompt() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let conversation = vec![
        ModelMessage::user("old request"),
        ModelMessage::assistant(
            None,
            None,
            None,
            vec![ModelToolCall::function(
                "call-1".to_string(),
                "read_file".to_string(),
                "{}".to_string(),
            )],
        ),
        ModelMessage::tool("call-1", "file contents"),
        ModelMessage::assistant(Some("done".to_string()), None, None, Vec::new()),
        ModelMessage::user("current prompt"),
    ];
    let frame_chars = |message: &ModelMessage| {
        format_subscription_frame(&format_subscription_message(message))
            .chars()
            .count()
            + 1
    };

    // A window that reaches the tool result but not the call that produced it.
    let orphaned = retain_recent_subscription_messages(
        &conversation,
        frame_chars(&conversation[2]) + frame_chars(&conversation[3]),
        "current prompt",
    );
    assert_eq!(
        orphaned,
        vec![ModelMessage::assistant(
            Some("done".to_string()),
            None,
            None,
            Vec::new()
        )]
    );

    let whole = retain_recent_subscription_messages(
        &conversation,
        SUBSCRIPTION_INPUT_BUDGET_CHARS,
        "current prompt",
    );
    assert_eq!(whole, &conversation[..4]);
}

/// The provider input budget is a hard limit: a replay that exceeds it fails
/// the turn outright. Compaction runs precisely when the conversation is large,
/// so a large prompt can leave less headroom than the tail budget, and the tail
/// has to give way rather than the summary that replaced the history.
#[test]
fn a_retained_tail_is_trimmed_until_the_compacted_replay_fits_the_budget() {
    use borg_provider::provider::ModelMessage;

    let summary = "s".repeat(COMPACTION_RUNNING_SUMMARY_BUDGET_CHARS);
    let prompt = "p".repeat(
        SUBSCRIPTION_INPUT_BUDGET_CHARS - COMPACTION_RUNNING_SUMMARY_BUDGET_CHARS - 16 * 1024,
    );
    let mut tail = vec![ModelMessage::user("x".repeat(8 * 1024)); 4];

    fit_retained_tail_to_budget(&summary, &mut tail, EventActor::User, &prompt);

    assert!(
        !tail.is_empty(),
        "the tail must give way message by message, not all at once"
    );
    assert!(tail.len() < 4);
    assert!(
        subscription_prompt_chars(
            Some(&compacted_replay_context(&summary, &tail)),
            EventActor::User,
            &prompt,
        ) <= SUBSCRIPTION_INPUT_BUDGET_CHARS
    );
}

#[test]
fn subscription_projection_is_append_only_until_compaction() {
    let session_id = Uuid::new_v4();
    let first_message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id: first_message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("xhigh".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: first_message_id,
                actor: EventActor::User,
                text: "inspect the repository".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::ToolStarted {
                tool_call_id: "call-1".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "Cargo.toml"}),
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ToolCompleted {
                tool_call_id: "call-1".to_string(),
                output: "workspace contents".to_string(),
                output_ref: None,
                is_error: false,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "I found the workspace.".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            6,
            SessionEventKind::TurnCompleted {
                message_id: first_message_id,
                provider_session_id: Some("codex-session".to_string()),
                final_text: "I found the workspace.".to_string(),
                error: None,
            },
        ),
    ];

    let first =
        format_subscription_provider_prompt(None, EventActor::User, "inspect the repository");
    let retained = retained_conversation_context(&events).expect("completed tree context");
    let second = format_subscription_provider_prompt(Some(&retained), EventActor::User, "continue");

    assert!(second.starts_with(&first));
    assert!(second.contains("read_file"));
    assert!(second.contains("workspace contents"));
    assert!(
        second
            .ends_with("<borg-message>{\"content\":\"continue\",\"role\":\"user\"}</borg-message>")
    );

    let mut compacted_events = events;
    compacted_events.push(SessionEvent::new(
        session_id,
        7,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Claude,
            kind: "context_compaction".to_string(),
            payload: json!({"summary": "preserved decisions"}),
        },
    ));
    compacted_events.push(SessionEvent::new(
        session_id,
        8,
        SessionEventKind::TurnStarted {
            message_id: Uuid::new_v4(),
            provider: CodingProvider::Claude,
            model: Some("claude-sonnet-5".to_string()),
            effort: None,
            fast: false,
            ultrafast: false,
        },
    ));
    let after_compaction = retained_conversation_context(&compacted_events)
        .expect("compaction summary remains in the tree projection");
    let compacted_prompt = format_subscription_provider_prompt(
        Some(&after_compaction),
        EventActor::User,
        "after compaction",
    );
    assert!(compacted_prompt.contains("preserved decisions"));
    assert!(!compacted_prompt.starts_with(&second));
}

#[test]
fn provider_neutral_replay_resets_subscription_history_at_compaction() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let old_message_id = Uuid::new_v4();
    let new_message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id: old_message_id,
                provider: CodingProvider::Claude,
                model: Some("claude-sonnet-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::Message {
                message_id: old_message_id,
                actor: EventActor::User,
                text: "old request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::TurnCompleted {
                message_id: old_message_id,
                provider_session_id: None,
                final_text: "old response".to_string(),
                error: None,
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Claude,
                kind: "context_compaction".to_string(),
                payload: json!({"summary": "preserved decisions"}),
            },
        ),
        SessionEvent::new(
            session_id,
            5,
            SessionEventKind::TurnStarted {
                message_id: new_message_id,
                provider: CodingProvider::OpenRouter,
                model: Some("openai/gpt-5".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            6,
            SessionEventKind::Message {
                message_id: new_message_id,
                actor: EventActor::User,
                text: "continue".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            7,
            SessionEventKind::TurnCompleted {
                message_id: new_message_id,
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::OpenRouter).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\npreserved decisions"),
            ModelMessage::user("continue"),
        ]
    );
    assert_eq!(
        retained_conversation_context(&events).as_deref(),
        Some(
            "<borg-message>{\"content\":\"Previous conversation summary:\\n\\npreserved decisions\",\"role\":\"user\"}</borg-message>\n<borg-message>{\"content\":\"continue\",\"role\":\"user\"}</borg-message>"
        )
    );
}

#[test]
fn interrupted_user_prompt_is_preserved_after_context_compaction() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "do not lose this interrupted request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            3,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("turn interrupted".to_string()),
            },
        ),
        SessionEvent::new(
            session_id,
            4,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: json!({"summary": "preserved earlier decisions"}),
            },
        ),
    ];

    assert_eq!(
        native_conversation(&events, CodingProvider::Claude).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\npreserved earlier decisions"),
            ModelMessage::user("do not lose this interrupted request"),
        ]
    );
}

#[test]
fn provider_native_compaction_keeps_borg_recovery_history_lossless() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "retain this requirement".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: json!({
                    "status": "completed",
                    "summary": "provider-only checkpoint",
                    "provider_context_preserved": true,
                }),
            },
        ),
    ];

    assert_eq!(
        provider_neutral_conversation(&events).unwrap(),
        vec![ModelMessage::user("retain this requirement")]
    );
}

#[test]
fn provider_native_recovery_checkpoint_restarts_cold_replay() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let message = |sequence: u64, text: &str| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: text.to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        )
    };
    let events = vec![
        message(1, "old context retained in the durable journal"),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: json!({
                    "status": "completed",
                    "summary": "provider recovery summary",
                    "provider_context_preserved": true,
                    "provider_recovery_checkpoint": true,
                }),
            },
        ),
        message(3, "new context after compaction"),
    ];

    assert_eq!(
        provider_neutral_conversation(&events).unwrap(),
        vec![
            ModelMessage::user("Previous conversation summary:\n\nprovider recovery summary"),
            ModelMessage::user("new context after compaction"),
        ]
    );
}

#[test]
fn subscription_context_budget_detects_oversized_resumed_transcripts() {
    let context = format!(
        "{{\"role\":\"tool\",\"content\":\"{}\"}}",
        "x".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS)
    );
    assert!(
        subscription_prompt_chars(Some(&context), EventActor::User, "continue")
            > SUBSCRIPTION_INPUT_BUDGET_CHARS
    );
}

#[test]
fn reusable_subscription_context_does_not_compact_the_full_replay() {
    let context = format!(
        "{{\"role\":\"tool\",\"content\":\"{}\"}}",
        "x".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS)
    );

    assert!(subscription_context_needs_projection(
        CodingProvider::Codex,
        &context,
        EventActor::User,
        "continue",
        false,
    ));
    assert!(!subscription_context_needs_projection(
        CodingProvider::Codex,
        &context,
        EventActor::User,
        "continue",
        true,
    ));
    assert!(
        subscription_prompt_chars(Some(&context), EventActor::User, "continue")
            > SUBSCRIPTION_INPUT_BUDGET_CHARS
    );
    assert!(
        subscription_prompt_chars(None, EventActor::User, "continue")
            <= SUBSCRIPTION_INPUT_BUDGET_CHARS
    );
}

#[test]
fn recovery_projection_depends_on_replay_size_not_stale_context_usage() {
    let oversized_context = "x".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS * 4);

    assert!(subscription_context_needs_projection(
        CodingProvider::Codex,
        &oversized_context,
        EventActor::User,
        "continue",
        false,
    ));

    let context_within_input_limit = "x".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS / 2);
    assert!(!subscription_context_needs_projection(
        CodingProvider::Codex,
        &context_within_input_limit,
        EventActor::User,
        "continue",
        false,
    ));
}

#[test]
fn gemini_subscription_input_budget_uses_utf8_bytes_below_antigravity_limit() {
    use borg_provider::provider::ModelMessage;

    // Multi-byte UTF-8 text whose character count is below the Antigravity
    // byte limit, while its UTF-8 byte length exceeds it.
    let multibyte = "—".repeat((ANTIGRAVITY_INPUT_BUDGET_BYTES / 3) + 1_024);
    assert!(multibyte.chars().count() < ANTIGRAVITY_INPUT_BUDGET_BYTES);
    assert!(multibyte.len() > ANTIGRAVITY_INPUT_BUDGET_BYTES);

    assert!(subscription_context_needs_projection(
        CodingProvider::Gemini,
        &multibyte,
        EventActor::User,
        "continue",
        false,
    ));
    assert!(!subscription_context_needs_projection(
        CodingProvider::Codex,
        &multibyte,
        EventActor::User,
        "continue",
        false,
    ));

    let budget = SubscriptionInputBudget::for_provider(CodingProvider::Gemini);
    let conversation = vec![
        ModelMessage::user(multibyte.clone()),
        ModelMessage::assistant(Some(multibyte), None, None, Vec::new()),
    ];
    let chunk_limit = budget.limit / 2;
    let chunks = compaction_context_chunks_for_budget(&conversation, budget, chunk_limit);
    assert!(chunks.len() >= 2);
    for chunk in &chunks {
        assert!(chunk.len() <= chunk_limit);
    }
}

#[test]
fn acknowledged_codex_interrupt_keeps_subscription_context_reusable() {
    assert!(subscription_context_reusable_after_turn(
        CodingProvider::Codex,
        true,
        true
    ));
    assert!(!subscription_context_reusable_after_turn(
        CodingProvider::Claude,
        true,
        true
    ));
    assert!(!subscription_context_reusable_after_turn(
        CodingProvider::Codex,
        true,
        false
    ));
}

#[test]
fn codex_resume_requires_a_terminal_checkpoint_after_the_latest_turn_start() {
    let session_id = Uuid::new_v4();
    let completed_id = Uuid::new_v4();
    let crashed_id = Uuid::new_v4();
    let mut events = vec![
        SessionEvent::new(
            session_id,
            1,
            SessionEventKind::TurnStarted {
                message_id: completed_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
        SessionEvent::new(
            session_id,
            2,
            SessionEventKind::TurnCompleted {
                message_id: completed_id,
                provider_session_id: Some("thread-1".to_string()),
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];
    assert!(codex_checkpoint_is_acknowledged(&events, "thread-1"));
    assert_eq!(codex_checkpoint_fork_turn_id(&events, Some("turn-1")), None);

    events.push(SessionEvent::new(
        session_id,
        3,
        SessionEventKind::TurnStarted {
            message_id: crashed_id,
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
    ));
    events.push(SessionEvent::new(
        session_id,
        4,
        SessionEventKind::ProviderSessionLinked {
            provider_session_id: "thread-1".to_string(),
            provider_turn_id: None,
            context_contract_version: None,
        },
    ));
    assert!(!codex_checkpoint_is_acknowledged(&events, "thread-1"));
    assert_eq!(
        codex_checkpoint_fork_turn_id(&events, Some("turn-1")).as_deref(),
        Some("turn-1")
    );
}

#[test]
fn subscription_input_budget_counts_characters_not_utf8_bytes() {
    let text = "🛠️".repeat(SUBSCRIPTION_INPUT_BUDGET_CHARS / 4);
    let prompt = format_subscription_provider_prompt(None, EventActor::User, &text);

    assert!(prompt.len() > SUBSCRIPTION_INPUT_BUDGET_CHARS);
    assert!(prompt.chars().count() <= SUBSCRIPTION_INPUT_BUDGET_CHARS);
}

#[test]
fn legacy_provider_checkpoint_contract_is_never_resumed() {
    let mut state = SessionState {
        provider_session_id: Some("stale-thread".to_string()),
        ..SessionState::default()
    };
    assert!(!provider_checkpoint_contract_is_current(&state));

    state.provider_context_contract_version = Some(crate::agent::PROVIDER_CONTEXT_CONTRACT_VERSION);
    assert!(provider_checkpoint_contract_is_current(&state));
}

#[tokio::test]
async fn reusable_subscription_pool_does_not_compact_large_durable_replay() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let called = Arc::new(Notify::new());
    let prompt_lengths = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ReusableContextExecutor {
        prompt_lengths: Arc::clone(&prompt_lengths),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: first_id,
            text: "u".repeat(450_000),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("first pooled turn completes");

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: second_id,
            text: "continue".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();

    let mut provider_input_compacted = false;
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("second pooled turn remains live")
            .expect("session remains open");
        match &event.kind {
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "context_compaction"
                    && payload.get("trigger").and_then(Value::as_str)
                        == Some("provider_input_size") =>
            {
                provider_input_compacted = true;
            }
            SessionEventKind::TurnCompleted { message_id, .. } if *message_id == second_id => {
                break;
            }
            _ => {}
        }
    }

    let prompt_lengths = prompt_lengths.lock().unwrap().clone();
    assert_eq!(prompt_lengths.len(), 2);
    assert!(prompt_lengths[1] < SUBSCRIPTION_INPUT_BUDGET_CHARS);
    assert!(
        !provider_input_compacted,
        "a healthy pooled subscription must not compact the full durable replay"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

/// Failure mode: a team message reaching an idle root is in the durable
/// transcript, but a resumed provider session only receives each turn's own
/// input, so the model never saw the peer's reply. The report wakes its own
/// turn, which must carry it on the reused provider context.
#[tokio::test]
async fn resumed_provider_turn_receives_team_messages_that_wake_an_idle_root() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (first_id, team_id, second_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let executor = Arc::new(ReusableContextExecutor {
        prompt_lengths: Arc::new(Mutex::new(Vec::new())),
        called: Arc::new(Notify::new()),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Claude,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });
    let prompt = |message_id, text: &str| HostCommand::Prompt {
        session_id,
        message_id,
        text: text.to_string(),
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
    };
    let mut wait_for = async |mut done: Box<dyn FnMut(&SessionEventKind) -> bool>| {
        let mut prompts = Vec::new();
        loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .expect("session makes progress")
                .expect("session remains open");
            if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
                && kind == crate::PROVIDER_PROMPT_EVENT_KIND
            {
                prompts.push(payload.clone());
            }
            if done(&event.kind) {
                return prompts;
            }
        }
    };

    command_tx.send(prompt(first_id, "first")).await.unwrap();
    wait_for(Box::new(move |kind| {
        matches!(kind, SessionEventKind::TurnCompleted { message_id, .. } if *message_id == first_id)
    }))
    .await;

    command_tx
        .send(HostCommand::TeamPrompt {
            session_id,
            message_id: team_id,
            text: "Team message from /root:\n\npeer reply".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            wake: false,
        })
        .await
        .unwrap();
    let prompts = wait_for(Box::new(move |kind| {
        matches!(kind, SessionEventKind::TurnCompleted { message_id, .. } if *message_id == team_id)
    }))
    .await;
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(prompts[0]["provider_context_reused"], true, "{prompts:?}");
    let sent = prompts[0]["prompt"].as_str().unwrap();
    assert!(sent.contains("peer reply"), "{sent}");

    command_tx.send(prompt(second_id, "second")).await.unwrap();
    let prompts = wait_for(Box::new(move |kind| {
        matches!(kind, SessionEventKind::TurnCompleted { message_id, .. } if *message_id == second_id)
    }))
    .await;
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(
        prompts[0]["prompt"].as_str().unwrap().contains("second"),
        "{prompts:?}"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn same_provider_model_switch_does_not_compact_reusable_context() {
    // Each turn replays hundreds of kilobytes of prompt and reply through
    // the journal and the session store, so a 5 s per-event wait is only a
    // thin margin over a loaded debug-build runner. What this test asserts is
    // compaction behaviour, not latency.
    const EVENT_WAIT: Duration = Duration::from_secs(30);
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let called = Arc::new(Notify::new());
    let prompt_lengths = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ReusableContextExecutor {
        prompt_lengths: Arc::clone(&prompt_lengths),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("xhigh".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: first_id,
            text: "u".repeat(450_000),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_WAIT, called.notified())
        .await
        .expect("first pooled turn completes");
    loop {
        let event = tokio::time::timeout(EVENT_WAIT, event_rx.recv())
            .await
            .expect("first model-switch turn remains live")
            .expect("session remains open");
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted {
                message_id,
                error: None,
                ..
            } if message_id == first_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Configure {
            session_id,
            action: crate::SessionConfigAction::SetModel {
                model: "gpt-5.6-luna".to_string(),
            },
        })
        .await
        .unwrap();
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: second_id,
            text: "continue".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();

    let mut observed_model_switch = false;
    let mut provider_input_compacted = false;
    let second_error = loop {
        let event = tokio::time::timeout(EVENT_WAIT, event_rx.recv())
            .await
            .expect("model-switch turn remains live")
            .expect("session remains open");
        match &event.kind {
            SessionEventKind::SessionConfigured {
                provider: CodingProvider::Codex,
                model: Some(model),
                ..
            } if model == "gpt-5.6-luna" => {
                observed_model_switch = true;
            }
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "context_compaction"
                    && payload.get("trigger").and_then(Value::as_str)
                        == Some("provider_input_size") =>
            {
                provider_input_compacted = true;
            }
            SessionEventKind::TurnCompleted {
                message_id, error, ..
            } if *message_id == second_id => {
                break error.clone();
            }
            _ => {}
        }
    };

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert!(observed_model_switch);
    assert!(!provider_input_compacted);
    assert!(
        second_error.is_none(),
        "model-switch turn failed: {second_error:?}"
    );
    let prompt_lengths = prompt_lengths.lock().unwrap().clone();
    assert_eq!(prompt_lengths.len(), 2);
    assert!(prompt_lengths[1] < SUBSCRIPTION_INPUT_BUDGET_CHARS);
    scratch.discard().await;
}

#[tokio::test]
async fn resumed_codex_checkpoint_avoids_large_replay_compaction_after_actor_restart() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let previous_id = Uuid::new_v4();
    let next_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("max".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: previous_id,
            actor: EventActor::User,
            text: "u".repeat(450_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: previous_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("max".to_string()),
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "r".repeat(650_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::ProviderSessionLinked {
            provider_session_id: "resumed-codex-thread".to_string(),
            provider_turn_id: Some("completed-codex-turn".to_string()),
            context_contract_version: Some(crate::agent::PROVIDER_CONTEXT_CONTRACT_VERSION),
        },
        SessionEventKind::TurnCompleted {
            message_id: previous_id,
            provider_session_id: Some("resumed-codex-thread".to_string()),
            final_text: "done".to_string(),
            error: None,
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Ready,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(DurableResumeExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
        compaction_calls: Arc::clone(&compaction_calls),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: next_id,
            text: "continue after restart".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("resumed turn starts without compaction");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(compaction_calls.load(Ordering::Acquire), 0);
    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].0,
            format_subscription_frame(&format_subscription_actor_value(
                EventActor::User,
                "continue after restart"
            ))
        );
        assert_eq!(seen[0].1.as_deref(), Some("resumed-codex-thread"));
        assert_eq!(seen[0].2, None);
        assert_eq!(seen[0].3, 0);
    }
    scratch.discard().await;
}

#[tokio::test]
async fn crash_resume_forks_the_last_completed_codex_turn_before_replaying_input() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let completed_id = Uuid::new_v4();
    let interrupted_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: completed_id,
            actor: EventActor::User,
            text: "u".repeat(450_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: completed_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "r".repeat(650_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::ProviderSessionLinked {
            provider_session_id: "codex-thread-before-crash".to_string(),
            provider_turn_id: Some("codex-turn-before-crash".to_string()),
            context_contract_version: Some(crate::agent::PROVIDER_CONTEXT_CONTRACT_VERSION),
        },
        SessionEventKind::TurnCompleted {
            message_id: completed_id,
            provider_session_id: Some("codex-thread-before-crash".to_string()),
            final_text: "done".to_string(),
            error: None,
        },
        SessionEventKind::Message {
            message_id: interrupted_id,
            actor: EventActor::User,
            text: "recover this exact input".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: interrupted_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Running,
            detail: Some("provider active when host crashed".to_string()),
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let checkpoint = store.state(session_id).await.unwrap();
    assert_eq!(
        checkpoint.provider_session_id.as_deref(),
        Some("codex-thread-before-crash")
    );
    assert_eq!(
        checkpoint.provider_turn_id.as_deref(),
        Some("codex-turn-before-crash")
    );

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(DurableResumeExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
        compaction_calls: Arc::clone(&compaction_calls),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("xhigh".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("recovered turn starts from the provider checkpoint");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(compaction_calls.load(Ordering::Acquire), 0);
    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].0,
            format_subscription_frame(&format_subscription_actor_value(
                EventActor::User,
                "recover this exact input"
            ))
        );
        assert_eq!(seen[0].1.as_deref(), Some("codex-thread-before-crash"));
        assert_eq!(seen[0].2.as_deref(), Some("codex-turn-before-crash"));
        assert_eq!(seen[0].3, 0);
    }
    scratch.discard().await;
}

#[tokio::test]
async fn crash_resume_replays_native_compaction_without_subagent_inflation() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let completed_id = Uuid::new_v4();
    let interrupted_id = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = chrono::Utc::now();
    let kinds = vec![
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: completed_id,
            actor: EventActor::User,
            text: "old-user-context".repeat(30_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: completed_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "old-assistant-context".repeat(30_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::TurnCompleted {
            message_id: completed_id,
            provider_session_id: Some("pre-compaction-thread".to_string()),
            final_text: "done".to_string(),
            error: None,
        },
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: json!({
                "status": "completed",
                "summary": "the exact compacted semantic checkpoint"
            }),
        },
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Stopped,
            agent: crate::SubagentSnapshot {
                lifecycle: None,
                source: None,
                desktop: false,
                session_id: child_id,
                parent_session_id: session_id,
                task_name: "/root/historical_agent".to_string(),
                status: crate::SubagentStatus::Stopped,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("xhigh".to_string()),
                fast: false,
                ultrafast: false,
                cwd: root.path().to_path_buf(),
                created_at: now,
                updated_at: now,
                detail: Some("historical agent card".repeat(20_000)),
                final_text: Some("historical agent output".repeat(20_000)),
                usage: Default::default(),
                interrupted_by: None,
            },
            event: None,
        },
        SessionEventKind::Message {
            message_id: interrupted_id,
            actor: EventActor::User,
            text: "recover the active request".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id: interrupted_id,
            provider: CodingProvider::Codex,
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("xhigh".to_string()),
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::UsageUpdated {
            provider_duration_ms: 1,
            turn_id: Some(interrupted_id),
            provider_context_reused: Some(true),
            input_tokens: 99_000,
            output_tokens: 1_000,
            cached_input_tokens: 90_000,
            cache_creation_input_tokens: 0,
            total_tokens: 100_000,
            cost_microusd: None,
            cost_basis: String::new(),
            cost_usd: None,
            context_tokens: Some(100_000),
            context_window_tokens: Some(258_400),
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Running,
            detail: Some("provider active when host crashed".to_string()),
        },
    ];
    let before_crash = kinds
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, kind)| SessionEvent::new(session_id, index as u64 + 1, kind))
        .collect::<Vec<_>>();
    let retained_before_crash = retained_conversation_context(&before_crash).unwrap();
    assert!(!retained_before_crash.contains("old-user-context"));
    assert!(!retained_before_crash.contains("historical agent"));

    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    store.create_session(session_id).await.unwrap();
    for event in before_crash {
        store.append(event).await.unwrap();
    }

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(DurableResumeExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
        compaction_calls: Arc::clone(&compaction_calls),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("xhigh".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("recovered turn starts without another compaction");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(compaction_calls.load(Ordering::Acquire), 0);
    // Drop the guard before the scratch database is discarded: the
    // assertions need it, the teardown await must not hold it.
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        // The interrupted prompt is part of the durable branch, but the recovered
        // turn re-issues it as the live request, so it must appear exactly once:
        // as the current request at the end, never duplicated in the history.
        let recovered = &seen[0].0;
        assert_eq!(recovered.matches("recover the active request").count(), 1);
        assert!(recovered.starts_with(SUBSCRIPTION_CONTEXT_HEADER));
        assert!(recovered.contains("Previous conversation summary"));
        assert!(!recovered.contains("old-user-context"));
        assert!(!recovered.contains("historical agent"));
        assert!(recovered.ends_with(&format_subscription_frame(
            &format_subscription_actor_value(EventActor::User, "recover the active request")
        )));
        assert_eq!(seen[0].1, None);
        assert_eq!(seen[0].2, None);
        assert_eq!(seen[0].3, 0);
    }
    scratch.discard().await;
}

#[tokio::test]
async fn acknowledged_codex_escape_does_not_compact_a_reusable_large_context() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let first_id = Uuid::new_v4();
    let interrupted_id = Uuid::new_v4();
    let corrected_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let called = Arc::new(Notify::new());
    let prompt_lengths = Arc::new(Mutex::new(Vec::new()));
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(InterruptibleReusableContextExecutor {
        prompt_lengths: Arc::clone(&prompt_lengths),
        called: Arc::clone(&called),
        calls: AtomicUsize::new(0),
        compaction_calls: Arc::clone(&compaction_calls),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-luna".to_string()),
                effort: Some("max".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: first_id,
            text: "u".repeat(450_000),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("large first turn starts");

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: interrupted_id,
            text: "cancel this turn".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("interruptible turn starts");
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();

    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("interrupted turn reaches its durable boundary")
            .expect("session remains attached");
        if matches!(
            event.kind,
            SessionEventKind::TurnCompleted { message_id, .. }
                if message_id == interrupted_id
        ) {
            break;
        }
    }

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: corrected_id,
            text: "corrected request".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("corrected turn starts without compaction");

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let remaining_events = std::iter::from_fn(|| event_rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(compaction_calls.load(Ordering::Acquire), 0);
    assert!(!remaining_events.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::ProviderEvent { kind, payload, .. }
            if kind == "context_compaction"
                && payload.get("trigger").and_then(Value::as_str)
                    == Some("provider_input_size")
    )));
    assert_eq!(prompt_lengths.lock().unwrap().len(), 3);
    scratch.discard().await;
}

#[test]
fn native_auto_compaction_starts_at_five_percent_effective_context_remaining() {
    let state = |context_tokens, context_window_tokens| SessionState {
        usage: crate::SessionUsage {
            context_tokens: Some(context_tokens),
            context_window_tokens: Some(context_window_tokens),
            ..crate::SessionUsage::default()
        },
        ..SessionState::default()
    };
    assert!(!native_auto_compaction_needed(&state(94_999, 100_000)));
    assert!(native_auto_compaction_needed(&state(95_000, 100_000)));
    assert!(native_auto_compaction_needed(&state(100_000, 100_000)));
    assert!(!native_auto_compaction_needed(&SessionState::default()));
}

#[test]
fn consultation_profiles_resolve_aliases_and_catalog_models() {
    assert_eq!(
        resolve_consultation_profile("claude").unwrap(),
        (
            CodingProvider::Claude,
            Some(borg_provider::claude_product_model().to_string()),
            None
        )
    );
    assert_eq!(
        resolve_consultation_profile("gpt").unwrap(),
        (
            CodingProvider::Codex,
            Some(borg_provider::codex_product_model().to_string()),
            None
        )
    );
    assert_eq!(
        resolve_consultation_profile("claude/claude-opus-5-5").unwrap(),
        (
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            None
        )
    );
    assert_eq!(
        resolve_consultation_profile("claude-fable-5-2@high").unwrap(),
        (
            CodingProvider::Claude,
            Some("claude-fable-5-2".to_string()),
            Some("high".to_string())
        )
    );
    assert_eq!(
        resolve_consultation_profile("gpt-5.6-sol@xhigh").unwrap(),
        (
            CodingProvider::Codex,
            Some("gpt-5.6-sol".to_string()),
            Some("xhigh".to_string())
        )
    );
    assert!(resolve_consultation_profile("not-a-provider").is_err());
}

#[tokio::test]
async fn borg_tool_approvals_route_and_cancel_without_provider_controls() {
    struct RuntimeExecutor {
        cancel: tokio_util::sync::CancellationToken,
        result: Arc<Mutex<Option<Result<Value, String>>>>,
    }

    #[async_trait::async_trait]
    impl AgentTurnExecutor for RuntimeExecutor {
        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            let mut controls = controls.unwrap();
            let call = turn.agent_tools.call_with_workflow_control(
                "runtime_exec",
                json!({"code": "40 + 2"}),
                false,
                Some(self.cancel.clone()),
            );
            tokio::pin!(call);
            let result = tokio::select! {
                biased;
                control = controls.recv() => {
                    assert!(matches!(control, Some(AgentTurnControl::Interrupt)),
                        "Borg approval must not be forwarded to the provider");
                    Err(anyhow::anyhow!("interrupted"))
                }
                result = &mut call => result,
            };
            *self.result.lock().unwrap() = Some(result.map_err(|error| error.to_string()));
            events
                .send(SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::Assistant,
                    text: "tool finished".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                })
                .await
                .unwrap();
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "tool finished".into(),
            })
        }
    }

    for outcome in ["allow", "deny", "disconnect", "interrupt"] {
        let root = tempdir().unwrap();
        let journal_path = root.path().join("session.lock");
        let session_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let cancel = tokio_util::sync::CancellationToken::new();
        let result = Arc::new(Mutex::new(None));
        let executor = Arc::new(RuntimeExecutor {
            cancel: cancel.clone(),
            result: result.clone(),
        });
        let actor_store = Arc::clone(&store);
        let actor = tokio::spawn(async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Claude,
                    model: None,
                    effort: None,
                    fast: None,
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("use runtime".into()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        });
        let (approval_id, request_event) = loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let SessionEventKind::ApprovalRequested { approval_id, .. } = event.kind {
                break (approval_id, event.id);
            }
        };
        assert!(
            result.lock().unwrap().is_none(),
            "execution must wait for authorization"
        );
        command_tx
            .send(HostCommand::Approve {
                session_id,
                approval_id: "unrelated".into(),
                decision: crate::ApprovalDecision::AllowOnce,
                expected_request: Some(request_event),
                acknowledgement: None,
                edited_input: None,
            })
            .await
            .unwrap();
        let (abandoned_ack, abandoned_receipt) = crate::ApprovalAcknowledgement::channel();
        drop(abandoned_receipt);
        command_tx
            .send(HostCommand::Approve {
                session_id,
                approval_id: approval_id.clone(),
                decision: crate::ApprovalDecision::AllowOnce,
                expected_request: Some(request_event),
                acknowledgement: Some(abandoned_ack),
                edited_input: None,
            })
            .await
            .unwrap();
        for (expected_request, edited_input) in [
            (Some(Uuid::new_v4()), None),
            (Some(request_event), Some("replacement".to_string())),
        ] {
            let (ack, receipt) = crate::ApprovalAcknowledgement::channel();
            command_tx
                .send(HostCommand::Approve {
                    session_id,
                    approval_id: approval_id.clone(),
                    decision: crate::ApprovalDecision::AllowOnce,
                    expected_request,
                    edited_input,
                    acknowledgement: Some(ack),
                })
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(EVENT_TIMEOUT, receipt)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            assert!(
                result.lock().unwrap().is_none(),
                "rejected commands must leave approval pending"
            );
        }
        match outcome {
            "disconnect" => cancel.cancel(),
            "interrupt" => {
                command_tx
                    .send(HostCommand::Interrupt { session_id })
                    .await
                    .unwrap();
                command_tx
                    .send(HostCommand::Approve {
                        session_id,
                        approval_id: approval_id.clone(),
                        decision: crate::ApprovalDecision::AllowOnce,
                        expected_request: Some(request_event),
                        acknowledgement: None,
                        edited_input: None,
                    })
                    .await
                    .unwrap();
            }
            _ => command_tx
                .send(HostCommand::Approve {
                    session_id,
                    approval_id: approval_id.clone(),
                    decision: if outcome == "allow" {
                        crate::ApprovalDecision::AllowOnce
                    } else {
                        crate::ApprovalDecision::Deny
                    },
                    expected_request: Some(request_event),
                    acknowledgement: None,
                    edited_input: None,
                })
                .await
                .unwrap(),
        }
        let mut resolved = false;
        loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            match event.kind {
                SessionEventKind::ApprovalResolved {
                    approval_id: id,
                    decision,
                } => {
                    assert_eq!(id, approval_id);
                    assert_eq!(
                        decision,
                        if outcome == "allow" {
                            crate::ApprovalDecision::AllowOnce
                        } else {
                            crate::ApprovalDecision::Deny
                        }
                    );
                    assert!(!resolved);
                    resolved = true;
                }
                SessionEventKind::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert!(
            resolved,
            "terminal turn must resolve the canonical approval"
        );
        if outcome != "interrupt" {
            let result = result.lock().unwrap();
            let result = result.as_ref().expect("tool caller completed");
            if outcome == "allow" {
                assert_eq!(result.as_ref().unwrap()["value"], 42);
            } else {
                assert!(result.is_err());
            }
        }
        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        scratch.discard().await;
    }
}

#[tokio::test]
async fn cancelling_a_turn_resolves_its_pending_approval_as_denied() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (events, mut event_rx) = mpsc::channel(4);
    let (response, receiver) = oneshot::channel();
    let mut pending = Some(PendingApproval {
        id: "approval-1".to_string(),
        response: Some(response),
    });

    deny_pending_approval(&mut journal, &events, session_id, &mut pending)
        .await
        .unwrap();

    assert!(pending.is_none());
    assert!(
        receiver.await.is_err(),
        "cancellation must not authorize the caller"
    );
    let event = event_rx.recv().await.unwrap();
    assert!(matches!(
        event.kind,
        SessionEventKind::ApprovalResolved {
            ref approval_id,
            decision: crate::ApprovalDecision::Deny,
        } if approval_id == "approval-1"
    ));
    scratch.discard().await;
}

#[tokio::test]
async fn cancelling_a_turn_resolves_its_pending_provider_interaction() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let (events, mut event_rx) = mpsc::channel(4);
    let mut pending = Some("interaction-1".to_string());

    cancel_pending_provider_interaction(&mut journal, &events, session_id, &mut pending)
        .await
        .unwrap();

    assert!(pending.is_none());
    let event = event_rx.recv().await.unwrap();
    assert!(matches!(
        event.kind,
        SessionEventKind::ProviderInteractionResolved {
            ref interaction_id,
            response: serde_json::Value::Null,
        } if interaction_id == "interaction-1"
    ));
    scratch.discard().await;
}

#[tokio::test]
async fn team_steer_admits_a_distinct_prompt_for_each_active_child() {
    let root = tempdir().unwrap();
    let parent_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(parent_id).await;
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: crate::SessionCapabilities {
            provider_capabilities: vec![crate::ProviderCapability {
                provider: CodingProvider::Codex,
                installed: true,
                version: Some("test".to_string()),
                authenticated: true,
                auth_detail: Some("mock executor".to_string()),
                auth_methods: vec![crate::ProviderAuthMethod::Subscription],
                can_spawn: true,
                usage: None,
                billing: None,
                accounts: Vec::new(),
                account_strategy: None,
            }],
            ..Default::default()
        },
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        root.path(),
        parent_id,
        launch,
        2,
        Arc::new(HungProviderExecutor),
        store.clone(),
    )
    .unwrap();
    let mut children = Vec::new();
    for name in ["first", "second"] {
        children.push(
            coordinator
                .spawn(crate::SpawnSubagent {
                    desktop: false,
                    task_name: name.to_string(),
                    message: "hold this task".to_string(),
                    provider: None,
                    model: None,
                    effort: None,
                    fast: None,
                    ultrafast: None,
                })
                .await
                .unwrap()
                .session_id,
        );
    }
    let (events, mut received) = mpsc::channel(8);
    broadcast_team_message(
        &mut journal,
        &events,
        parent_id,
        Some(&coordinator),
        &mut HashMap::new(),
        "implementation only".to_string(),
    )
    .await
    .unwrap();
    let SessionEventKind::TeamBroadcastUpdated {
        recipient_ids,
        steered,
        ..
    } = received.recv().await.unwrap().kind
    else {
        panic!("expected a successful team broadcast, not a delivery error");
    };
    assert!(steered);
    assert_eq!(recipient_ids.len(), 2);
    let mut prompt_ids = HashSet::new();
    for child in children {
        assert!(recipient_ids.contains(&child));
        let prompts = store.read(child).await.unwrap();
        let ids: Vec<_> = prompts
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text,
                    delivery: Some(PromptDelivery::Steer),
                    ..
                } if text == "implementation only" => Some(*message_id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 1, "each child has one durable team prompt");
        assert!(
            prompt_ids.insert(ids[0]),
            "prompt IDs must not cross sessions"
        );
    }
    coordinator.stop_all().await;
    scratch.discard().await;
}

#[tokio::test]
async fn parent_journal_preserves_full_child_transcript_events() {
    let root = tempdir().unwrap();
    let parent_id = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let postgres = Arc::new(postgres);
    postgres.create_session(parent_id).await.unwrap();
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        root.path(),
        parent_id,
        launch,
        16,
        Arc::new(LocalAgentTurnExecutor::default()),
        postgres.clone(),
    )
    .unwrap();
    let snapshot = crate::SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child_id,
        parent_session_id: parent_id,
        task_name: "/root/worker".to_string(),
        status: crate::SubagentStatus::Stopped,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: false,
        ultrafast: false,
        cwd: root.path().to_path_buf(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        detail: None,
        final_text: None,
        usage: Default::default(),
        interrupted_by: None,
    };
    coordinator
        .restore_from_events(&[SessionEvent::new(
            parent_id,
            1,
            SessionEventKind::SubagentActivity {
                activity: SubagentActivityKind::Stopped,
                agent: snapshot,
                event: None,
            },
        )])
        .await
        .unwrap();

    let persisted = postgres.clone();
    let store: Arc<dyn SessionStore> = postgres;
    let mut journal = RuntimeSessionStore::new(store, Vec::new(), true);
    let (events, mut event_rx) = mpsc::channel(4);
    let child_event = SessionEvent::new(
        child_id,
        7,
        SessionEventKind::ToolStarted {
            tool_call_id: "call-1".to_string(),
            name: "exec".to_string(),
            input: json!({"cmd": "cargo test"}),
            input_ref: None,
            parent_tool_call_id: None,
        },
    );

    let watches = test_watches(parent_id);
    record_subagent_activity(
        &mut journal,
        &events,
        parent_id,
        &coordinator,
        &watches,
        SubagentActivity::SessionEvent {
            parent_session_id: parent_id,
            task_name: "/root/worker".to_string(),
            event: child_event,
        },
        false,
    )
    .await
    .unwrap();

    let projected = event_rx.recv().await.unwrap();
    assert!(matches!(
        projected.kind,
        SessionEventKind::SubagentActivity {
            event: Some(child_event),
            ..
        } if matches!(
            child_event.kind,
            SessionEventKind::ToolStarted {
                ref tool_call_id,
                ref name,
                ..
            } if tool_call_id == "call-1" && name == "exec"
        )
    ));
    assert!(
        persisted
            .read(parent_id)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                event.kind,
                SessionEventKind::SubagentActivity {
                    event: Some(ref child_event),
                    ..
                } if matches!(
                    child_event.kind,
                    SessionEventKind::ToolStarted { ref tool_call_id, .. }
                        if tool_call_id == "call-1"
                )
            )),
        "child activity must remain replayable after the live projection disconnects"
    );

    let message_id = Uuid::new_v4();
    let child_message = |sequence, text: &str, status| SubagentActivity::SessionEvent {
        parent_session_id: parent_id,
        task_name: "/root/worker".to_string(),
        event: SessionEvent::new(
            child_id,
            sequence,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::Assistant,
                text: text.to_string(),
                attachments: Vec::new(),
                status,
                delivery: None,
            },
        ),
    };
    // A non-root actor observing the shared child must not consume the
    // root's projection receipt before the root records the same completion.
    let observer = Uuid::new_v4();
    persisted.create_session(observer).await.unwrap();
    let mut observer_journal = RuntimeSessionStore::new(persisted.clone(), Vec::new(), true);
    let (observer_events, mut observer_rx) = mpsc::channel(4);
    record_subagent_activity(
        &mut observer_journal,
        &observer_events,
        observer,
        &coordinator,
        &test_watches(observer),
        child_message(8, "I am complete", MessageStatus::Complete),
        false,
    )
    .await
    .unwrap();
    assert!(observer_rx.try_recv().is_ok());
    assert!(!coordinator.root_message_is_projected(message_id).await);
    record_subagent_activity(
        &mut journal,
        &events,
        parent_id,
        &coordinator,
        &watches,
        child_message(0, "I", MessageStatus::InProgress),
        false,
    )
    .await
    .unwrap();
    record_subagent_activity(
        &mut journal,
        &events,
        parent_id,
        &coordinator,
        &watches,
        child_message(8, "I am complete", MessageStatus::Complete),
        false,
    )
    .await
    .unwrap();

    let partial = event_rx.recv().await.unwrap();
    let complete = event_rx.recv().await.unwrap();
    assert!(matches!(
        partial.kind,
        SessionEventKind::SubagentActivity {
            event: Some(child_event),
            ..
        } if matches!(
            child_event.kind,
            SessionEventKind::Message {
                ref text,
                status: MessageStatus::InProgress,
                ..
            } if text == "I"
        )
    ));
    assert!(matches!(
        complete.kind,
        SessionEventKind::SubagentActivity {
            event: Some(child_event),
            ..
        } if matches!(
            child_event.kind,
            SessionEventKind::Message {
                ref text,
                status: MessageStatus::Complete,
                ..
            } if text == "I am complete"
        )
    ));
    assert!(event_rx.try_recv().is_err());
    assert!(
        !persisted
            .read(parent_id)
            .await
            .unwrap()
            .iter()
            .any(|event| { matches!(event.kind, SessionEventKind::AgentMessageReceived { .. }) }),
        "ordinary child replies must not become director message receipts"
    );
    // The streaming partial reaches a live observer but is never journaled:
    // the child itself keeps only coalesced live state for an in-progress
    // message, so mirroring every keystroke into a durable parent row is what
    // grew one orchestration session's store into the gigabytes. Only the
    // durable child events (the tool call and the completed message) persist.
    let durable_child_events: Vec<_> = persisted
        .read(parent_id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::SubagentActivity {
                event: Some(child_event),
                ..
            } => Some(child_event.kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        durable_child_events.len(),
        2,
        "the tool call and the completed message persist; the streaming partial does not"
    );
    assert!(matches!(
        durable_child_events[0],
        SessionEventKind::ToolStarted { ref tool_call_id, .. } if tool_call_id == "call-1"
    ));
    assert!(matches!(
        durable_child_events[1],
        SessionEventKind::Message {
            status: MessageStatus::Complete,
            ref text,
            ..
        } if text == "I am complete"
    ));
    assert!(
        !durable_child_events.iter().any(|kind| matches!(
            kind,
            SessionEventKind::Message {
                status: MessageStatus::InProgress,
                ..
            }
        )),
        "an in-progress child message must not become a durable parent row"
    );

    record_subagent_activity(
        &mut journal,
        &events,
        parent_id,
        &coordinator,
        &watches,
        child_message(8, "I am complete", MessageStatus::Complete),
        false,
    )
    .await
    .unwrap();
    assert!(event_rx.try_recv().is_err());
    let report_id = Uuid::new_v4();
    let mut report = child_message(0, "Please review this result", MessageStatus::Complete);
    if let SubagentActivity::SessionEvent { event, .. } = &mut report
        && let SessionEventKind::Message { message_id, .. } = &mut event.kind
    {
        *message_id = report_id;
    }
    record_subagent_activity(
        &mut journal,
        &events,
        parent_id,
        &coordinator,
        &watches,
        report,
        false,
    )
    .await
    .unwrap();
    assert!(matches!(
        event_rx.recv().await.unwrap().kind,
        SessionEventKind::AgentMessageReceived { message_id, ref text, .. }
            if message_id == report_id && text == "Please review this result"
    ));
    scratch.discard().await;
}

/// Streams durable events as fast as the channel accepts them and never
/// finishes on its own, recording when the turn is finally cancelled.
struct FloodingExecutor {
    aborted_at: Arc<Mutex<Option<std::time::Instant>>>,
    sent: Arc<std::sync::atomic::AtomicU64>,
}

struct AbortMarker(Arc<Mutex<Option<std::time::Instant>>>);

impl Drop for AbortMarker {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap();
        if slot.is_none() {
            *slot = Some(std::time::Instant::now());
        }
    }
}

#[async_trait::async_trait]
impl AgentTurnExecutor for FloodingExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let _marker = AbortMarker(Arc::clone(&self.aborted_at));
        let mut index = 0u64;
        loop {
            index += 1;
            self.sent.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
            events
                .send(SessionEventKind::ToolStarted {
                    tool_call_id: format!("flood-{index}"),
                    name: "exec_command".into(),
                    input: serde_json::json!({"cmd": "echo"}),
                    input_ref: None,
                    parent_tool_call_id: None,
                })
                .await
                .ok();
            events
                .send(SessionEventKind::ToolCompleted {
                    tool_call_id: format!("flood-{index}"),
                    output: "ok".into(),
                    output_ref: None,
                    is_error: false,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: None,
                })
                .await
                .ok();
        }
    }
}

/// An operator pressing Escape must be heard while the provider is streaming.
/// Commands and provider events share one `select!`, so any unbounded work in
/// the provider arm is time the interrupt spends waiting in the queue.
#[tokio::test(flavor = "current_thread")]
async fn interrupt_is_honoured_while_a_stalled_observer_backs_up_the_event_stream() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    // Deliberately never drained: models a wedged or far-behind observer.
    let (event_tx, _event_rx) = mpsc::channel(128);
    let aborted_at = Arc::new(Mutex::new(None));
    let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let executor = Arc::new(FloodingExecutor {
        aborted_at: Arc::clone(&aborted_at),
        sent: Arc::clone(&sent),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("stream forever".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    // Saturate the observer by EVENT COUNT, not by elapsed time.
    //
    // The interrupt waits behind whatever work has already been queued, so the
    // latency this test measures scales with how much the flood produced before
    // the interrupt was sent. A fixed 500ms warm-up makes that quantity a
    // property of the machine: measured across runs, 1,346 queued events gave
    // 1.15s and 3,586 gave 3.86s, so a faster host failed a test a slower one
    // passed. Waiting for a fixed backlog makes every run measure the same
    // thing.
    // Escape latency must not scale with provider event volume, so the volume
    // is overridable to measure that: BORG_TEST_FLOOD_EVENTS=50/450/2000.
    let saturation_events: u64 = std::env::var("BORG_TEST_FLOOD_EVENTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(400);
    let saturate = std::time::Instant::now();
    while sent.load(std::sync::atomic::Ordering::Relaxed) < saturation_events {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            // A guard on the loop, not the measurement. Every flooded event is
            // journaled, so on Postgres reaching the saturation count is bound
            // by database round trips rather than by the actor. The count is
            // what keeps the run comparable; this only has to be long enough
            // that a loaded database does not look like a hang.
            saturate.elapsed() < Duration::from_secs(120),
            "the flood never reached {saturation_events} events"
        );
    }
    // Scheduler starvation is reported with the result below. It is not the
    // cause of the latency -- it measures under a millisecond on runs that take
    // seconds -- but it is worth stating so the theory stays disproved.
    let probe = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let starvation = probe.elapsed().saturating_sub(Duration::from_millis(50));
    let requested_at = std::time::Instant::now();
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let observed = loop {
        if let Some(at) = *aborted_at.lock().unwrap() {
            break Some(at);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let latency = observed
        .expect("interrupt must cancel the turn")
        .duration_since(requested_at);

    command_tx.send(HostCommand::Stop { session_id }).await.ok();
    let _ = tokio::time::timeout(Duration::from_secs(10), actor).await;

    // The bound is the author's original 3s, unchanged. What changed is that
    // the test now has margin against it: a fixed backlog and a bounded
    // re-probe took the observed latency from 1.15-3.86s down to 1.0-2.0s.
    //
    // The counters are in the message because two plausible theories about this
    // test were wrong -- scheduler starvation, then a per-thread latch -- and
    // each was disproved by numbers rather than argument. A failure here should
    // arrive with the evidence rather than send the next reader guessing.
    assert!(
        latency < Duration::from_secs(3),
        "interrupt took {latency:?} to reach the provider turn \
         (runtime starvation {starvation:?}, {} events queued, {} delivery bursts, \
         {} of them blocked)",
        sent.load(std::sync::atomic::Ordering::Relaxed),
        crate::session::LIVE_DELIVERY_BURSTS.load(std::sync::atomic::Ordering::Relaxed),
        crate::session::LIVE_DELIVERY_BLOCKED.load(std::sync::atomic::Ordering::Relaxed),
    );
    scratch.discard().await;
}

/// A usage limit and a lost connection can arrive in one failure: an exhausted
/// lane drops its stream mid-turn, or answers through a gateway whose error body
/// also reads as a transport fault. The usage path is the only one that carries a
/// reset deadline and a visible "resumes" state, so it has to win. Read as a
/// connection instead, the same failure becomes a resend loop and the deadline
/// the user could plan around is lost.
struct UsageLimitAndConnectionExecutor {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for UsageLimitAndConnectionExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(anyhow::anyhow!(
                "usage limit reached · Provider-reported retry delay: 7200 seconds · connection reset by peer"
            ));
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "resumed after the limit cleared".to_string(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_usage_limit_is_never_retried_as_a_connection_loss() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let executor = Arc::new(UsageLimitAndConnectionExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut network_retries = 0_usize;
    let retry_at = loop {
        let event = tokio::time::timeout(Duration::from_secs(30), event_rx.recv())
            .await
            .expect("the usage limit schedules a resume")
            .expect("session remains attached");
        match &event.kind {
            SessionEventKind::ProviderEvent { kind, .. } if kind == "network_retry" => {
                network_retries += 1;
            }
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "usage_limit_retry" =>
            {
                break payload.get("retry_at").cloned();
            }
            _ => {}
        }
    };
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor).await;
    assert_eq!(
        network_retries, 0,
        "a usage limit must not be scheduled as a connection retry"
    );
    assert!(
        retry_at.is_some(),
        "the resume carries the deadline the provider reported"
    );
    scratch.discard().await;
}

struct NetworkThenSuccessExecutor {
    calls: Arc<AtomicUsize>,
    failures: usize,
    error: &'static str,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for NetworkThenSuccessExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let attempt = self.calls.fetch_add(1, Ordering::AcqRel);
        if attempt == 0 {
            events
                .send(SessionEventKind::ToolStarted {
                    tool_call_id: "completed-work".into(),
                    name: "exec_command".into(),
                    input: serde_json::json!({"cmd": "git status"}),
                    input_ref: None,
                    parent_tool_call_id: None,
                })
                .await
                .unwrap();
            events
                .send(SessionEventKind::ToolCompleted {
                    tool_call_id: "completed-work".into(),
                    output: "clean".into(),
                    output_ref: None,
                    is_error: false,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: None,
                })
                .await
                .unwrap();
        } else {
            // The first attempt ran a tool, so every later attempt must tell
            // the model to resume rather than carry the request out afresh:
            // redoing `exec_command` unattended is the failure mode here.
            assert!(
                turn.prompt.contains("do not repeat completed actions"),
                "attempt {attempt}, error {}, prompt {}",
                self.error,
                turn.prompt
            );
            assert!(
                turn.prompt
                    .contains("not as a new instruction to carry out from the start"),
                "the resend must be demoted from instruction to history: attempt {attempt}, error {}, prompt {}",
                self.error,
                turn.prompt
            );
            assert!(
                turn.prompt.contains("completed-work") || turn.prompt.contains("git status"),
                "attempt {attempt}, error {}, prompt {}",
                self.error,
                turn.prompt
            );
        }
        if attempt < self.failures {
            anyhow::bail!(self.error);
        }
        events
            .send(SessionEventKind::ToolStarted {
                tool_call_id: "resumed-work".into(),
                name: "exec".into(),
                input: json!({"cmd": "git status"}),
                input_ref: None,
                parent_tool_call_id: None,
            })
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let current = turn.agent_tools.call("get_goal", json!({})).await?;
        if current["goal"].is_null() {
            turn.agent_tools
                .call("create_goal", json!({"objective": "Finish recovered work"}))
                .await?;
        }
        // A recovered turn may resume a goal blocked on human permission.
        // Its expired connection backoff must no longer deny that request.
        for status in ["blocked", "active", "complete"] {
            turn.agent_tools
                .call("update_goal", json!({"status": status}))
                .await?;
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("reconnected".into()),
            final_text: "done".into(),
        })
    }
}

#[test]
fn connection_retry_does_not_retry_authentication_or_command_failures() {
    for error in [
        "authentication failed: connection error",
        "invalid API key",
        "permission denied",
        "shell command timed out",
        "tool execution failed",
    ] {
        assert!(!provider_error_is_connection_lost(error), "{error}");
    }
    for error in [
        "Codex subscription connection failed",
        "Codex model catalog disconnected",
        "network is unreachable",
        "error sending request for url",
        "stream disconnected before completion",
        "ConnectionError: connection closed",
        // Observed in production: OpenCode's event stream dropping mid-turn.
        // A truncated HTTP body is a lost connection, and must be retried
        // rather than counted as a goal failure.
        "failed reading OpenCode server events: error decoding response body: error reading a body from connection: unexpected EOF during chunk size line",
        "error decoding response body: unexpected end of file",
        "connection closed before message completed",
    ] {
        assert!(provider_error_is_connection_lost(error), "{error}");
    }
}

#[test]
fn a_typed_transport_failure_is_retried_whatever_its_wording() {
    use borg_provider::provider::{ProviderErrorKind, ProviderStreamError};

    // Deliberately worded so no substring in the prose allowlist can match:
    // the only signal is the typed kind the transport recorded.
    let opaque = "glorp 7 terminated";
    assert!(
        !provider_error_is_connection_lost(opaque),
        "prose matching must genuinely not recognise this wording",
    );

    let typed = anyhow::Error::new(ProviderStreamError {
        kind: ProviderErrorKind::ConnectionLost,
        message: opaque.to_string(),
    })
    .context("provider turn failed");
    assert!(
        turn_error_is_connection_lost(&typed, &format!("{typed:#}")),
        "a typed connection loss must be retried even when its text says nothing",
    );

    // The typed kind must also be able to *prevent* a retry that prose would
    // have wrongly allowed: an auth failure that happens to mention a timeout.
    let fatal = anyhow::Error::new(ProviderStreamError {
        kind: ProviderErrorKind::Fatal,
        message: "connection reset".to_string(),
    });
    assert!(
        !turn_error_is_connection_lost(&fatal, &format!("{fatal:#}")),
        "a typed fatal error must not be retried because its text looks transient",
    );

    // The native path (Codex subscription, OpenRouter, Kimi, GLM,
    // OpenAI-compatible) fails with ProviderCallError, which flattens its cause
    // into a string. Its recorded kind is therefore the only signal left, and
    // it has to survive the trip to this decision.
    let native = anyhow::Error::new(borg_provider::provider::ProviderCallError {
        message: opaque.to_string(),
        trace: Default::default(),
        session_id: None,
        kind: ProviderErrorKind::ConnectionLost,
    })
    .context("native provider turn failed");
    assert!(
        turn_error_is_connection_lost(&native, &format!("{native:#}")),
        "a native transport failure must be retried even when its text says nothing",
    );

    // With no typed cause, prose matching still decides.
    let untyped = anyhow::anyhow!("network is unreachable");
    assert!(turn_error_is_connection_lost(
        &untyped,
        &format!("{untyped:#}")
    ));
    let untyped_fatal = anyhow::anyhow!("invalid api key");
    assert!(!turn_error_is_connection_lost(
        &untyped_fatal,
        &format!("{untyped_fatal:#}")
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn connection_outage_retries_repeatedly_and_preserves_the_durable_prompt() {
    // (error, failures, expected attempts, expected terminal stops). Only a
    // failure the connection path retries can spend its attempts; a refusal such
    // as an authentication error is not retried at all and never reaches the
    // bound.
    for (error, failures, expected_attempts, expected_exhausted) in [
        ("Codex subscription connection failed", 3, 4, 0),
        ("Codex model catalog disconnected", 3, 4, 0),
        (
            "openrouter request failed with HTTP 502: Provider returned error",
            3,
            4,
            0,
        ),
        ("authentication failed", 3, 1, 0),
        (
            "Codex subscription credentials rejected; reconnect Codex",
            3,
            1,
            0,
        ),
        (
            "Codex subscription authentication lookup unavailable",
            9,
            10,
            0,
        ),
        (
            // Twelve failures is past the bound, so the chain stops: one more
            // attempt than it is allowed to resend, never a thirteenth. A
            // session must not keep resending a request the provider keeps
            // refusing while the status line only counts down.
            "Codex subscription authentication lookup unavailable",
            12,
            11,
            1,
        ),
    ] {
        let root = tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let message_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        if failures > 10 {
            let mut journal = RuntimeSessionStore::new(Arc::clone(&store), Vec::new(), true);
            journal
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::SessionStarted,
                ))
                .await
                .unwrap();
            journal
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::SessionConfigured {
                        cwd: root.path().to_path_buf(),
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: false,
                        ultrafast: false,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::FullAccess,
                        speed_support: Default::default(),
                    },
                ))
                .await
                .unwrap();
            journal
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::GoalUpdated {
                        goal: SessionGoal::new("Finish the task".into(), None),
                    },
                ))
                .await
                .unwrap();
        }
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let calls = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(NetworkThenSuccessExecutor {
            calls: Arc::clone(&calls),
            error,
            failures,
        });
        let actor_store = Arc::clone(&store);
        let actor = tokio::spawn({
            let journal_path = root.path().join("session.lock");
            let cwd = root.path().to_path_buf();
            async move {
                run_session_actor(
                    &journal_path,
                    session_id,
                    LaunchSession {
                        request_id: message_id,
                        cwd,
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::FullAccess,
                        name: None,
                        initial_prompt: Some("finish this task".to_string()),
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    executor,
                    actor_store,
                )
                .await
            }
        });

        let mut completions = 0;
        let mut visible_errors = 0;
        let mut completed_tools = 0;
        let mut retry_delays = Vec::new();
        let mut recovered = false;
        let mut exhausted = 0_usize;
        let mut exhausted_reason = None;
        while completions < expected_attempts {
            let event = tokio::time::timeout(Duration::from_secs(60), event_rx.recv())
                .await
                .expect("network retry completes")
                .expect("session remains attached");
            if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
                && kind == "network_retry"
            {
                retry_delays.push(payload["delay_ms"].as_u64().unwrap());
            }
            if matches!(&event.kind, SessionEventKind::ProviderEvent { kind, .. } if kind == "network_recovered")
            {
                recovered = true;
            }
            if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
                && kind == "network_retry_exhausted"
            {
                exhausted += 1;
                exhausted_reason = payload["error"].as_str().map(str::to_string);
            }
            if matches!(&event.kind, SessionEventKind::ToolStarted { tool_call_id, .. } if tool_call_id == "resumed-work")
            {
                assert!(
                    recovered,
                    "reconnect status must clear before resumed work finishes"
                );
            }
            if matches!(&event.kind, SessionEventKind::Error { message } if message == error) {
                visible_errors += 1;
            }
            if matches!(&event.kind, SessionEventKind::ToolCompleted { tool_call_id, .. } if tool_call_id == "completed-work")
            {
                completed_tools += 1;
            }
            assert!(
                completed_tools == 0
                    || !matches!(
                        &event.kind,
                        SessionEventKind::Message {
                            message_id: id,
                            status: MessageStatus::Queued,
                            ..
                        } if *id == message_id
                    ),
                "a delivered prompt must not reappear in pending input during reconnect: {event:?}"
            );
            if matches!(
                event.kind,
                SessionEventKind::TurnCompleted {
                    message_id: completed_message_id,
                    ..
                } if completed_message_id == message_id
            ) {
                completions += 1;
            }
        }

        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        // The terminal event is recorded after the attempt turn_completed, so it
        // can still be queued once the loop above has seen its last completion.
        while let Ok(event) = event_rx.try_recv() {
            if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
                && kind == "network_retry_exhausted"
            {
                exhausted += 1;
                exhausted_reason = payload["error"].as_str().map(str::to_string);
            }
        }
        assert_eq!(calls.load(Ordering::Acquire), expected_attempts);
        assert_eq!(completed_tools, 1);
        assert_eq!(retry_delays.len(), expected_attempts - 1);
        for (index, delay) in retry_delays.iter().enumerate() {
            assert_eq!(
                *delay,
                (NETWORK_RETRY_INITIAL_DELAY.as_millis() as u64 * (1 << index))
                    .min(NETWORK_RETRY_MAX_DELAY.as_millis() as u64)
            );
        }
        assert_eq!(visible_errors, usize::from(failures >= expected_attempts));
        // The turn stops visibly: one terminal event naming why, and no goal
        // left silently active behind it.
        assert_eq!(
            exhausted, expected_exhausted,
            "a chain that spent its attempts must stop and say so exactly once, \
             and a failure that was never retried must not claim it did"
        );
        if expected_exhausted == 1 {
            assert_eq!(
                exhausted_reason.as_deref(),
                Some(error),
                "the terminal reason is the provider error, not a countdown"
            );
        }

        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
            .await
            .unwrap();
        if failures > 10 {
            // Handed back rather than left active: the reported bug was a goal
            // listed active for hours while its session only counted down.
            assert_eq!(
                store.state(session_id).await.unwrap().goal.unwrap().status,
                GoalStatus::Blocked
            );
        }
        assert_eq!(
            store
                .action(session_id, message_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            if failures >= expected_attempts {
                crate::SessionActionState::Failed
            } else {
                crate::SessionActionState::Completed
            }
        );
        scratch.discard().await;
    }
}

struct MonitorWakeExecutor {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for MonitorWakeExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            turn.agent_tools
                .call(
                    "watch",
                    serde_json::json!({
                        "command": "printf 'deployment ready\\n'", "label": "Deployment"
                    }),
                )
                .await?;
        } else {
            assert!(
                turn.prompt.contains("Watcher event: Deployment"),
                "{}",
                turn.prompt
            );
            assert!(turn.prompt.contains("deployment ready"), "{}", turn.prompt);
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("monitored".into()),
            final_text: "watching".into(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn monitor_event_wakes_an_idle_session_without_an_active_goal() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(MonitorWakeExecutor {
        calls: Arc::clone(&calls),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut completions = 0;
    while completions < 2 {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("watch notification wakes idle agent")
            .expect("session remains attached");
        if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
            completions += 1;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);

    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .action(session_id, message_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Completed
    );
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_connection_retries_preserve_work_without_repeating_admitted_input() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    struct RetryExecutor(AtomicUsize);

    #[async_trait::async_trait]
    impl AgentTurnExecutor for RetryExecutor {
        fn uses_native_harness(&self, _: CodingProvider) -> bool {
            true
        }

        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            let attempt = self.0.fetch_add(1, Ordering::AcqRel);
            if attempt == 0 {
                // Initialization failed before the native prompt was journaled.
                anyhow::bail!("Codex subscription connection failed");
            }
            let input = crate::native_harness::native_user_message(
                &turn.cwd,
                &turn.prompt,
                &turn.attachments,
            )
            .await?;
            let mut request = turn.conversation;
            request.push(input.clone());
            crate::native_harness::canonicalize_native_messages(&mut request);
            let copies = |needle: &str| {
                request
                    .iter()
                    .map(|message| match message {
                        ModelMessage::User { content, .. } => content.matches(needle).count(),
                        _ => 0,
                    })
                    .sum::<usize>()
            };
            assert_eq!(copies("finish the original task"), 1, "attempt {attempt}");
            if attempt >= 2 {
                assert_eq!(
                    copies("also preserve the new steering"),
                    1,
                    "attempt {attempt}"
                );
                assert_eq!(
                    request
                        .iter()
                        .filter(|message| matches!(message,
                            ModelMessage::Tool { tool_call_id, content, .. }
                                if tool_call_id == "completed-work" && content == "already done"
                        ))
                        .count(),
                    1,
                    "completed tool context must survive every retry"
                );
                assert_eq!(
                    request
                        .iter()
                        .map(|message| match message {
                            ModelMessage::User { attachments, .. } => attachments.len(),
                            _ => 0,
                        })
                        .sum::<usize>(),
                    1,
                    "new pixels are delivered once, then replayed"
                );
            }
            let mut produced = vec![input];
            if attempt == 1 {
                produced.extend([
                    ModelMessage::assistant(
                        None,
                        None,
                        None,
                        vec![ModelToolCall::function(
                            "completed-work".into(),
                            "exec".into(),
                            r#"{"cmd":"touch done"}"#.into(),
                        )],
                    ),
                    ModelMessage::Tool {
                        tool_call_id: "completed-work".into(),
                        content: "already done".into(),
                        attachments: Vec::new(),
                    },
                ]);
            }
            for message in produced {
                events
                    .send(SessionEventKind::ProviderEvent {
                        provider: CodingProvider::Codex,
                        kind: "native_model_message".into(),
                        payload: serde_json::to_value(message)?,
                    })
                    .await?;
            }
            if attempt < 4 {
                anyhow::bail!("Codex subscription connection failed");
            }
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "done".into(),
            })
        }
    }

    let root = tempdir().unwrap();
    let image = root.path().join("steering.png");
    std::fs::write(&image, real_png_bytes()).unwrap();
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let followup_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let executor = Arc::new(RetryExecutor(AtomicUsize::new(0)));
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("finish the original task".into()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    let mut completed = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("native retries settle")
            .expect("session remains attached");
        match event.kind {
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "network_retry" && payload["attempt"] == 2 =>
            {
                command_tx
                    .send(HostCommand::Prompt {
                        session_id,
                        message_id: followup_id,
                        text: "also preserve the new steering".into(),
                        attachments: vec![image.clone()],
                        output_schema: None,
                        delivery: PromptDelivery::Queue,
                    })
                    .await
                    .unwrap();
            }
            SessionEventKind::Message {
                actor: EventActor::User,
                message_id,
                text,
                attachments,
                status: MessageStatus::Complete,
                ..
            } => {
                if message_id == followup_id {
                    assert_eq!(text, "also preserve the new steering");
                    assert_eq!(attachments, vec![image.clone()]);
                } else {
                    assert_eq!(text, "finish the original task");
                }
                completed.push(message_id);
            }
            SessionEventKind::Message {
                status: MessageStatus::Failed,
                ..
            } => panic!("native retry failed"),
            SessionEventKind::TurnCompleted { error: None, .. } => break,
            _ => {}
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(executor.0.load(Ordering::Acquire), 5);
    assert_eq!(completed, vec![message_id, followup_id]);
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn connection_retry_with_queued_followup_continues_completed_work() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let followup_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(NetworkThenSuccessExecutor {
        calls: Arc::clone(&calls),
        error: "Codex model stream disconnected",
        failures: 1,
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("finish this task".into()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    let mut completed = HashSet::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("batched connection retry completes")
            .expect("session remains attached");
        match event.kind {
            SessionEventKind::ProviderEvent { kind, .. } if kind == "network_retry" => {
                command_tx
                    .send(HostCommand::Prompt {
                        session_id,
                        message_id: followup_id,
                        text: "also recover destroyed-container contents".into(),
                        attachments: Vec::new(),
                        output_schema: None,
                        delivery: PromptDelivery::Queue,
                    })
                    .await
                    .unwrap();
            }
            SessionEventKind::Message {
                actor: EventActor::User,
                message_id,
                status: MessageStatus::Complete,
                ..
            } => {
                completed.insert(message_id);
            }
            SessionEventKind::TurnCompleted {
                message_id: id,
                error,
                ..
            } if id == followup_id => {
                assert!(error.is_none(), "batched retry failed: {error:?}");
                break;
            }
            _ => {}
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert_eq!(completed, HashSet::from([message_id, followup_id]));
    scratch.discard().await;
}

#[tokio::test(flavor = "current_thread")]
async fn escape_cancels_connection_retry_without_losing_the_prompt() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(NetworkThenSuccessExecutor {
        calls: Arc::clone(&calls),
        error: "Codex subscription authentication lookup unavailable",
        failures: 3,
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event.kind {
            SessionEventKind::ProviderEvent { kind, .. } if kind == "network_retry" => {
                command_tx
                    .send(HostCommand::Interrupt { session_id })
                    .await
                    .unwrap();
            }
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                detail: Some(detail),
                ..
            } if detail.contains("Reconnection cancelled") => break,
            _ => {}
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 1);

    let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .action(session_id, message_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::SessionActionState::Failed
    );
    scratch.discard().await;
}

#[tokio::test]
async fn imported_conversation_is_atomic_and_replays_both_sides_without_live_provider_state() {
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let mut events = vec![
        SessionEvent::new(id, 0, SessionEventKind::SessionStarted),
        SessionEvent::new(
            id,
            0,
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
        ),
    ];
    for (actor, text) in [
        (EventActor::User, "Imported question"),
        (EventActor::Assistant, "Imported answer"),
    ] {
        events.push(SessionEvent::new(
            id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor,
                text: text.into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ));
    }
    events.push(SessionEvent::new(
        id,
        0,
        SessionEventKind::TurnCompleted {
            message_id,
            provider_session_id: None,
            final_text: String::new(),
            error: None,
        },
    ));
    let mut invalid = events.clone();
    invalid.push(events[0].clone());
    assert!(store.import_session_events(id, invalid).await.is_err());
    assert!(store.list_sessions(10).await.unwrap().is_empty());
    assert!(
        store
            .import_session_events(id, events.clone())
            .await
            .unwrap()
    );
    assert!(!store.import_session_events(id, events).await.unwrap());
    let history = store.read(id).await.unwrap();
    let replay = native_conversation(&history, CodingProvider::Codex).unwrap();
    let serialized = serde_json::to_string(&replay).unwrap();
    assert!(serialized.contains("Imported question"));
    assert!(serialized.contains("Imported answer"));
    assert_eq!(replay.len(), 2);
    assert!(store.state(id).await.unwrap().provider_session_id.is_none());
    scratch.discard().await;
}

struct RelayPromptExecutor {
    seen: RecordedPromptTurns,
    called: Arc<Notify>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for RelayPromptExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.seen
            .lock()
            .unwrap()
            .push((turn.prompt, turn.attachments));
        self.called.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "acknowledged".to_string(),
        })
    }
}

/// An authenticated relay delivery imported by `sync_relay_inbox` must reach
/// the session actor through the same durable workspace inbox as a local team
/// message. Provenance is the property under test: the imported peer message
/// becomes `EventActor::System` provider input, never a human prompt left
/// editable and recallable in the transcript.
#[tokio::test]
async fn imported_relay_message_wakes_the_actor_as_system_provenance() {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let writer =
        SessionWriterLease::acquire(root.path().join(format!("{session_id}.lock"))).unwrap();
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let postgres = Arc::new(postgres);
    postgres.create_session(session_id).await.unwrap();
    let binding = postgres
        .workspace_binding(session_id)
        .await
        .unwrap()
        .expect("a durable session is bound to its workspace participant");
    let workspace = postgres
        .workspace_store()
        .await
        .unwrap()
        .expect("session store exposes the canonical workspace projection");
    let human_id = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(
            binding.workspace_id,
            "relay inbox test",
            human_id,
            "Human",
            binding.participant_id,
            "Agent",
        )
        .await
        .unwrap();

    // The peer lives on another host: its workspace and participant identities
    // are cloud-side and unknown locally until the pull+ack inbox imports them.
    let peer_participant_id = Uuid::new_v4();
    let relay_workspace_id = Uuid::new_v4();
    let relay_message_id = Uuid::new_v4();
    let imported = workspace
        .import_relay_message(
            crate::WorkspaceMessage {
                id: relay_message_id,
                workspace_id: relay_workspace_id,
                thread_id: None,
                reply_to_message_id: None,
                author_id: peer_participant_id,
                body: crate::WorkspaceMessageBody {
                    text: "the benchmark rerun finished".to_string(),
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                },
                audience: crate::Audience::Direct {
                    participant: binding.participant_id,
                },
                created_at: chrono::Utc::now(),
            },
            "peer-instance",
            binding.participant_id,
            crate::DeliveryMode::Wake,
        )
        .await
        .unwrap();
    assert_eq!(imported.id, relay_message_id);
    assert_eq!(
        imported.idempotency_key,
        format!("relay-message:{relay_message_id}")
    );

    let store: Arc<dyn SessionStore> = postgres.clone();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let seen: RecordedPromptTurns = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RelayPromptExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let root_path = root_path.clone();
        async move {
            run_agent_session_with_store_and_writer(
                &root_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root_path.clone(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: crate::SessionCapabilities {
                        multiplayer: true,
                        subagents: true,
                        ..Default::default()
                    },
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
                writer,
            )
            .await
        }
    });

    // The actor owns its own coordinator, so the durable root inbox tick is
    // what discovers the imported delivery. No host command is involved.
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("the imported relay message reaches the provider");

    let mut observed_statuses = Vec::new();
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the imported relay turn completes")
            .expect("session remains attached");
        if let SessionEventKind::Message {
            message_id,
            actor,
            status,
            ..
        } = &event.kind
            && *message_id == relay_message_id
        {
            // Provenance must be System at every observed transition.
            assert_eq!(
                *actor,
                EventActor::System,
                "an imported relay message must never be attributed to the human"
            );
            observed_statuses.push(*status);
            if *status == MessageStatus::Complete {
                break;
            }
        }
    }
    assert_eq!(observed_statuses.last(), Some(&MessageStatus::Complete));

    // A blanket human recall must not retract already-admitted peer input.
    command_tx
        .send(HostCommand::RecallQueuedPrompt {
            session_id,
            message_id: None,
        })
        .await
        .unwrap();
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let history = store.read(session_id).await.unwrap();
    let relay_messages = history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::Message {
                message_id,
                actor,
                status,
                text,
                ..
            } if *message_id == relay_message_id => Some((*actor, *status, text.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !relay_messages.is_empty(),
        "the imported relay message is projected into the durable transcript"
    );
    assert!(
        relay_messages
            .iter()
            .all(|(actor, _, _)| *actor == EventActor::System),
        "durable provenance stays System: {relay_messages:?}"
    );
    assert!(
        !relay_messages
            .iter()
            .any(|(_, status, _)| *status == MessageStatus::Queued),
        "an imported peer message is never left as human pending input: {relay_messages:?}"
    );
    assert!(
        !history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::PromptRecalled { message_id, .. } if *message_id == relay_message_id
        )),
        "a human recall must not retract imported peer input"
    );

    // Attribution survives the import: the provider sees who spoke.
    let prompts = seen.lock().unwrap().clone();
    assert!(
        prompts
            .iter()
            .any(|(prompt, _)| prompt.contains("the benchmark rerun finished")),
        "the peer message body reaches the provider: {prompts:?}"
    );
    assert!(
        prompts
            .iter()
            .any(|(prompt, _)| prompt.contains("peer-instance")),
        "imported author attribution survives the relay import: {prompts:?}"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn expired_connection_retry_is_not_starved_by_busy_maintenance() {
    let deadline = Instant::now();
    tokio::time::sleep(Duration::from_millis(5)).await;
    tokio::time::timeout(Duration::from_millis(100), async {
        loop {
            tokio::select! {
                biased;
                _ = wait_for_retry_deadline(Some(deadline)) => break,
                _ = std::future::ready(()) => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
    })
    .await
    .expect("expired retry must beat continuously ready maintenance");
}

#[tokio::test]
async fn shared_steer_batch_retries_and_targeted_recall_preserve_siblings() {
    let (control_tx, mut controls) = mpsc::channel(16);
    let (result_tx, _results) = mpsc::channel(16);
    let mut pending = VecDeque::new();
    for text in ["first", "second"] {
        pending.push_back(PendingSteer {
            wake: false,
            prompt: QueuedPrompt {
                message_id: Uuid::new_v4(),
                text: text.into(),
                actor: EventActor::User,
                attachments: vec![PathBuf::from(format!("{text}.png"))],
                output_schema: None,
                delivery: PromptDelivery::Steer,
                visible: true,
                interrupt_batch: true,
                batch: Vec::new(),
            },
            acknowledgement_id: Uuid::new_v4(),
            admission: SteerAdmission::pending(),
            state: PendingSteerState::RetryAtBoundary {
                error: "compacting".into(),
            },
            attempt_boundary: 0,
        });
    }
    retry_pending_steers(&control_tx, &result_tx, &mut pending, 1, false).await;
    let AgentTurnControl::Steer {
        text,
        attachments,
        admission: old_admission,
        ack: old_ack,
        ..
    } = controls.recv().await.unwrap()
    else {
        panic!("expected steer")
    };
    assert_eq!(
        text,
        "first

second"
    );
    assert_eq!(
        attachments,
        [PathBuf::from("first.png"), PathBuf::from("second.png")]
    );
    let old_attempt = pending[0].acknowledgement_id;
    assert_eq!(old_attempt, pending[1].acknowledgement_id);
    retry_pending_steers(&control_tx, &result_tx, &mut pending, 2, false).await;
    assert!(
        controls.try_recv().is_err(),
        "a shared attempt must not revoke itself"
    );
    let mut third = pending[1].prompt.clone();
    third.message_id = Uuid::new_v4();
    third.text = "third".into();
    third.attachments.clear();
    pending.push_back(PendingSteer {
        wake: false,
        prompt: third,
        acknowledgement_id: Uuid::new_v4(),
        admission: SteerAdmission::pending(),
        state: PendingSteerState::RetryAtBoundary {
            error: "new input".into(),
        },
        attempt_boundary: 2,
    });
    retry_pending_steers(&control_tx, &result_tx, &mut pending, 2, false).await;
    assert!(!old_admission.accept());
    let _ = old_ack.send(Err("rebatched".into()));
    let AgentTurnControl::Steer {
        text,
        admission: old_admission,
        ack: old_ack,
        ..
    } = controls.recv().await.unwrap()
    else {
        panic!("expected expanded batch")
    };
    assert_eq!(
        text,
        "first

second

third"
    );
    let old_attempt = pending[0].acknowledgement_id;
    assert!(
        pending
            .iter()
            .all(|steer| steer.acknowledgement_id == old_attempt)
    );
    let target = pending[0].prompt.message_id;
    let sibling = pending[1].prompt.message_id;
    let recalled = recall_withdrawable_steers(&mut pending, Some(target));
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].message_id, target);
    assert!(!old_admission.accept(), "recalled batch cannot be admitted");
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].prompt.message_id, sibling);
    assert_ne!(pending[0].acknowledgement_id, old_attempt);
    let _ = old_ack.send(Err("withdrawn".into()));
    retry_pending_steers(&control_tx, &result_tx, &mut pending, 3, false).await;
    let AgentTurnControl::Steer {
        text,
        attachments,
        admission,
        ..
    } = controls.recv().await.unwrap()
    else {
        panic!("expected sibling retry")
    };
    assert_eq!(
        text,
        "second

third"
    );
    assert_eq!(attachments, [PathBuf::from("second.png")]);
    assert!(admission.accept());
    assert!(recall_withdrawable_steers(&mut pending, None).is_empty());
}

// Turn watchdog regressions.
//
// The clock and budget semantics below are covered as unit tests on
// `TurnWatchdog` on purpose: a suspended host, a backwards wall clock, and a
// two-hour tool budget cannot be produced deterministically (or quickly)
// through the session actor, and driving them through a fake provider would
// only re-test the loop wiring that the two integration tests below already
// cover. The integration tests are reserved for behaviour that lives in the
// loop itself: publishing a visible stall status, and suspending the watchdog
// while a human owns the turn.

#[tokio::test(flavor = "current_thread")]
async fn a_suspended_host_gets_one_bounded_reconnection_grace() {
    for phase in [TurnPhase::AwaitingProvider, TurnPhase::Active] {
        for monotonic_includes_sleep in [false, true] {
            let mut watchdog = TurnWatchdog::new(phase);
            let sleep = Duration::from_secs(6 * 60 * 60);
            watchdog.last_output_wall = std::time::SystemTime::now() - sleep;
            watchdog.last_poll_wall = watchdog.last_output_wall;
            if monotonic_includes_sleep {
                watchdog.last_poll_mono = tokio::time::Instant::now() - sleep;
            }
            let before = tokio::time::Instant::now();
            assert!(
                matches!(watchdog.verdict(), WatchdogVerdict::Stalling(detail)
                if detail.contains("reconnection"))
            );
            let deadline = watchdog.wake_grace_until.unwrap();
            assert!(deadline >= before + TURN_WATCHDOG_WAKE_GRACE);
            assert!(deadline <= tokio::time::Instant::now() + TURN_WATCHDOG_WAKE_GRACE);
            for _ in 0..3 {
                assert_eq!(watchdog.verdict(), WatchdogVerdict::Healthy);
                assert_eq!(watchdog.wake_grace_until, Some(deadline));
            }
            // Expiring the grace does not erase the pre-sleep silence budget.
            watchdog.wake_grace_until = Some(tokio::time::Instant::now());
            assert!(matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)));
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn progress_and_cancellation_end_reconnection_grace() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.last_poll_wall = std::time::SystemTime::now() - Duration::from_secs(3600);
    assert!(matches!(watchdog.verdict(), WatchdogVerdict::Stalling(_)));
    assert!(watchdog.note_output());
    assert!(watchdog.wake_grace_until.is_none());
    assert_eq!(watchdog.verdict(), WatchdogVerdict::Healthy);

    for phase in [TurnPhase::Cancelling, TurnPhase::Draining] {
        watchdog.set_phase(phase);
        watchdog.last_poll_wall = std::time::SystemTime::now() - Duration::from_secs(3600);
        watchdog.last_output_wall = watchdog.last_poll_wall;
        assert!(matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)));
        assert!(watchdog.wake_grace_until.is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn quiet_model_escalates_visibility_without_failing_at_five_minutes() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.stall_timeout = Some(Duration::from_secs(20 * 60));
    watchdog.last_output_wall = std::time::SystemTime::now() - TURN_WATCHDOG_WARNING_AFTER;
    assert!(
        matches!(watchdog.verdict(), WatchdogVerdict::Stalling(detail)
        if detail.contains("waiting for provider") && !detail.contains("possibly stalled"))
    );
    assert_eq!(watchdog.verdict(), WatchdogVerdict::Healthy);

    watchdog.last_output_wall = std::time::SystemTime::now() - TURN_WATCHDOG_SUSPECT_AFTER;
    assert!(
        matches!(watchdog.verdict(), WatchdogVerdict::Stalling(detail)
        if detail.contains("possibly stalled"))
    );
    watchdog.last_output_wall = std::time::SystemTime::now() - Duration::from_secs(19 * 60);
    assert_eq!(watchdog.verdict(), WatchdogVerdict::Healthy);
    watchdog.last_output_wall = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
    assert!(matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)));
    assert!(watchdog.note_output());
    assert!(!watchdog.suspected);
    assert_eq!(watchdog.verdict(), WatchdogVerdict::Healthy);
}

#[tokio::test(flavor = "current_thread")]
async fn a_backwards_wall_clock_cannot_hide_a_stall() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.last_output_wall = std::time::SystemTime::now() + Duration::from_secs(60 * 60);
    watchdog.last_output_mono =
        tokio::time::Instant::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT - Duration::from_secs(1);
    assert!(matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn an_in_flight_tool_call_extends_the_active_budget_without_removing_it() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    assert_eq!(watchdog.budget(), Some(PROVIDER_ACTIVE_LIVENESS_TIMEOUT));

    watchdog.observe(
        &SessionEventKind::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            name: "bash".to_string(),
            input: json!({ "command": "cargo test" }),
            input_ref: None,
            parent_tool_call_id: None,
        },
        true,
    );
    assert_eq!(
        watchdog.budget(),
        Some(PROVIDER_ACTIVE_TOOL_LIVENESS_TIMEOUT),
        "a legitimately long tool call must not be killed at the stall budget"
    );

    // The larger budget is still a budget: a tool that died with the host
    // terminalizes rather than pinning the turn forever.
    watchdog.last_output_wall =
        std::time::SystemTime::now() - PROVIDER_ACTIVE_TOOL_LIVENESS_TIMEOUT;
    assert!(matches!(
        watchdog.verdict(),
        WatchdogVerdict::Expired(error) if error.contains("1 tool call(s) still running")
    ));

    watchdog.observe(
        &SessionEventKind::ToolCompleted {
            tool_call_id: "tool-1".to_string(),
            output: "done".to_string(),
            output_ref: None,
            is_error: false,
            input: None,
            input_ref: None,
            parent_tool_call_id: None,
        },
        true,
    );
    assert_eq!(watchdog.budget(), Some(PROVIDER_ACTIVE_LIVENESS_TIMEOUT));
}

#[tokio::test(flavor = "current_thread")]
async fn bookkeeping_traffic_cannot_keep_a_zombie_turn_alive() {
    let usage = SessionEventKind::UsageUpdated {
        provider_duration_ms: 1,
        turn_id: None,
        provider_context_reused: None,
        input_tokens: 10,
        output_tokens: 0,
        cached_input_tokens: 0,
        cache_creation_input_tokens: 0,
        total_tokens: 10,
        cost_microusd: None,
        cost_basis: String::new(),
        cost_usd: None,
        context_tokens: Some(10),
        context_window_tokens: Some(100),
    };
    assert!(!provider_event_is_progress(&usage));
    assert!(!provider_event_is_progress(
        &SessionEventKind::ContextWindowUpdated {
            context_tokens: 10,
            context_window_tokens: 100,
        }
    ));
    assert!(provider_event_is_progress(
        &SessionEventKind::ReasoningDelta {
            text: "thinking".to_string(),
        }
    ));

    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.last_output_wall = std::time::SystemTime::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT;
    assert!(
        !watchdog.observe(&usage, provider_event_is_progress(&usage)),
        "usage telemetry is not progress"
    );
    assert!(
        matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)),
        "a provider that only reports token counts is still stalled"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn provider_metadata_events_cannot_extend_the_liveness_timer() {
    let metadata = |kind: &str| SessionEventKind::ProviderEvent {
        provider: CodingProvider::Codex,
        kind: kind.to_string(),
        payload: json!({}),
    };
    for kind in [
        "network_retry",
        "network_recovered",
        "provider_retry",
        "background_task_live",
        "context_replay_projected",
        "action/generation_status",
    ] {
        assert!(
            !provider_event_is_progress(&metadata(kind)),
            "{kind} is provider metadata, not progress"
        );
    }
    // Streaming fragments and a real compaction boundary still count.
    assert!(provider_event_is_progress(&metadata("action/input_delta")));
    assert!(provider_event_is_progress(&metadata("action/preparing")));
    assert!(provider_event_is_progress(
        &SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: json!({ "status": "started" }),
        }
    ));

    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.last_output_wall = std::time::SystemTime::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT;
    let heartbeat = metadata("background_task_live");
    assert!(!watchdog.observe(&heartbeat, provider_event_is_progress(&heartbeat)));
    assert!(
        matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)),
        "a heartbeat cannot hold a stalled turn open"
    );
}

// A multi-pass compaction can productively exceed the turn stall budget.
// Only advancing, completed passes may refresh it; a stuck pass still expires.
#[tokio::test(flavor = "current_thread")]
async fn completed_compaction_passes_refresh_liveness_but_heartbeats_do_not() {
    let event = |payload| SessionEventKind::ProviderEvent {
        provider: CodingProvider::Codex,
        kind: "context_compaction".into(),
        payload,
    };
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    for completed in 1..=3 {
        watchdog.last_output_wall = std::time::SystemTime::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT;
        let pass = event(json!({
            "status": "progress", "completed_passes": completed, "total_passes": 3,
            "pass_duration_ms": 20_000,
        }));
        assert!(provider_event_is_progress(&pass));
        watchdog.observe(&pass, provider_event_is_progress(&pass));
        assert!(matches!(watchdog.verdict(), WatchdogVerdict::Healthy));
    }
    watchdog.last_output_wall = std::time::SystemTime::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT;
    for payload in [
        json!({"status": "progress"}),
        json!({"status": "progress", "completed_passes": 0, "total_passes": 3}),
        json!({"status": "progress", "completed_passes": 4, "total_passes": 3}),
        json!({"status": "heartbeat"}),
        json!({"status": "progress", "completed_passes": 3, "total_passes": 3}),
    ] {
        let heartbeat = event(payload);
        watchdog.observe(&heartbeat, provider_event_is_progress(&heartbeat));
        assert!(matches!(watchdog.verdict(), WatchdogVerdict::Expired(_)));
    }
}

struct NeverStoppingExecutor;

#[async_trait::async_trait]
impl AgentTurnExecutor for NeverStoppingExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        std::future::pending().await
    }

    async fn stop_session(&self, _session_id: Uuid) -> Result<()> {
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unstoppable_provider_cleanup_is_bounded_and_reported() {
    let executor: Arc<dyn AgentTurnExecutor> = Arc::new(NeverStoppingExecutor);
    let reason = tokio::time::timeout(
        TURN_WATCHDOG_STOP_TIMEOUT * 4,
        stop_session_bounded(&executor, Uuid::new_v4(), TURN_WATCHDOG_STOP_TIMEOUT),
    )
    .await
    .expect("cleanup cannot outlive its bound");
    let reason = reason.expect("a cleanup that never finishes is reportable");
    assert!(
        reason.contains("may still be running"),
        "the user learns processes may have survived: {reason}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_disabled_stall_policy_reports_idleness_without_failing_the_turn() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.stall_timeout = None;
    watchdog.last_output_wall = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    assert!(matches!(watchdog.verdict(), WatchdogVerdict::Stalling(_)));
    assert!(
        matches!(watchdog.verdict(), WatchdogVerdict::Healthy),
        "a stall is reported once per episode, not once per tick"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn provider_output_closes_a_reported_stall_episode_once() {
    let mut watchdog = TurnWatchdog::new(TurnPhase::Active);
    watchdog.last_output_wall = std::time::SystemTime::now() - PROVIDER_ACTIVE_LIVENESS_TIMEOUT / 2;
    assert!(matches!(watchdog.verdict(), WatchdogVerdict::Stalling(_)));
    assert!(
        watchdog.note_output(),
        "recovering from a reported stall must be publishable"
    );
    assert!(
        !watchdog.note_output(),
        "an unreported stall must not publish a recovery"
    );
}

/// A provider that starts normally and then goes silent: the shape of a worker
/// whose host went to sleep mid-turn.
struct ActiveThenSilentExecutor;

#[async_trait::async_trait]
impl AgentTurnExecutor for ActiveThenSilentExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        events
            .send(SessionEventKind::ReasoningDelta {
                text: "thinking".to_string(),
            })
            .await
            .unwrap();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_stall_is_visible_before_the_turn_fails() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("hang".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(ActiveThenSilentExecutor),
                actor_store,
            )
            .await
        }
    });

    let mut observed = Vec::new();
    loop {
        let event = tokio::time::timeout(PROVIDER_ACTIVE_LIVENESS_TIMEOUT * 3, event_rx.recv())
            .await
            .expect("the watchdog terminalizes a stalled turn")
            .expect("actor remains attached");
        let ready = matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        );
        observed.push(event.kind);
        if ready {
            break;
        }
    }
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    let stalled = observed
        .iter()
        .position(|kind| {
            matches!(
                kind,
                SessionEventKind::StatusChanged {
                    status: SessionStatus::Running,
                    detail: Some(detail),

                    ..
                } if detail.contains("no provider output")
                    && detail.contains("the model has not responded")
            )
        })
        .expect("a silent worker is reported before it is failed");
    let failed = observed
        .iter()
        .position(|kind| {
            matches!(
                kind,
                SessionEventKind::TurnCompleted {
                    error: Some(error),
                    ..
                } if error.contains("liveness timeout")
            )
        })
        .expect("the stalled turn reaches a terminal boundary");
    assert!(
        stalled < failed,
        "the stall status must precede the terminal failure"
    );
    scratch.discard().await;
}

struct InteractionThenHungExecutor;

#[async_trait::async_trait]
impl AgentTurnExecutor for InteractionThenHungExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        events
            .send(SessionEventKind::ProviderInteractionRequested {
                interaction_id: "interaction-1".to_string(),
                kind: "question".to_string(),
                title: "Which branch?".to_string(),
                detail: "The provider needs a human answer".to_string(),
                payload: json!({}),
            })
            .await
            .unwrap();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_pending_provider_interaction_suspends_the_watchdog() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = journal_path.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("ask me".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                Arc::new(InteractionThenHungExecutor),
                actor_store,
            )
            .await
        }
    });

    let mut observed = Vec::new();
    let deadline =
        tokio::time::Instant::now() + PROVIDER_ACTIVE_LIVENESS_TIMEOUT + Duration::from_secs(1);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some(event)) => observed.push(event.kind),
            Ok(None) => panic!("actor detached while a human owned the turn"),
            Err(_) => break,
        }
    }
    assert!(
        observed
            .iter()
            .any(|kind| matches!(kind, SessionEventKind::ProviderInteractionRequested { .. })),
        "the provider asked the human a question"
    );
    assert!(
        !observed
            .iter()
            .any(|kind| matches!(kind, SessionEventKind::TurnCompleted { error: Some(_), .. })),
        "a human sitting on a provider question is not a stalled worker"
    );

    // Answering hands the turn back to the provider, which re-arms the
    // watchdog so a worker that stays silent still terminalizes.
    command_tx
        .send(HostCommand::RespondToProviderInteraction {
            session_id,
            interaction_id: "interaction-1".to_string(),
            response: json!("main"),
            expected_request: None,
            acknowledgement: None,
        })
        .await
        .unwrap();
    let failed = tokio::time::timeout(PROVIDER_ACTIVE_LIVENESS_TIMEOUT * 3, async {
        loop {
            let Some(event) = event_rx.recv().await else {
                panic!("actor detached before terminalizing the stalled turn");
            };
            if matches!(
                &event.kind,
                SessionEventKind::TurnCompleted { error: Some(error), .. }
                    if error.contains("liveness timeout")
            ) {
                break;
            }
        }
    })
    .await;
    assert!(
        failed.is_ok(),
        "the watchdog resumes once the human answers"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[test]
fn retry_prompts_carry_prior_checkpoints_without_repeating_completed_work() {
    let checkpoint = |key: &str, state: serde_json::Value| crate::AutonomyCheckpoint {
        checkpoint_id: Uuid::new_v4(),
        job_id: Uuid::new_v4(),
        checkpoint_key: key.to_string(),
        session_id: None,
        goal_id: None,
        kind: "tool-result".to_string(),
        state,
        evidence: serde_json::json!({}),
        content_hash: "hash".to_string(),
        created_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let none = autonomy_retry_prompt("Deploy the service".to_string(), 2, &[]);
    assert!(none.starts_with("Deploy the service"));
    assert!(none.contains("attempt 2"), "{none}");
    assert!(none.contains("no checkpoints"), "{none}");

    let with = autonomy_retry_prompt(
        "Deploy the service".to_string(),
        3,
        &[
            checkpoint("build", serde_json::json!({"artifact": "svc-1.2.3"})),
            checkpoint("upload", serde_json::json!({"huge": "x".repeat(5_000)})),
        ],
    );
    assert!(with.contains("attempt 3"), "{with}");
    assert!(
        with.contains(
            "- build [tool-result] at 2023-11-14T22:13:20+00:00: {\"artifact\":\"svc-1.2.3\"}"
        ),
        "{with}"
    );
    assert!(with.contains("- upload [tool-result]"), "{with}");
    assert!(
        with.contains("…"),
        "long checkpoint state is truncated: {with}"
    );
    assert!(with.len() < 3_000, "{}", with.len());
}

/// Journals a subscription turn in the exact order the runtime writes it:
/// prompt admission (`InProgress`) before `TurnStarted`, the assistant reply,
/// then the prompt's terminal status, then `TurnCompleted`. An interrupted
/// turn writes `Failed` before its `TurnCompleted`.
fn subscription_turn_events(
    session_id: Uuid,
    sequence: &mut u64,
    prompt: &str,
    reply: Option<&str>,
) -> Vec<SessionEvent> {
    let message_id = Uuid::new_v4();
    let mut next = || {
        *sequence += 1;
        *sequence
    };
    let user = |status: MessageStatus, delivery: PromptDelivery| SessionEventKind::Message {
        message_id,
        actor: EventActor::User,
        text: prompt.to_string(),
        attachments: Vec::new(),
        status,
        delivery: Some(delivery),
    };
    let mut events = vec![
        SessionEvent::new(
            session_id,
            next(),
            user(MessageStatus::Queued, PromptDelivery::Steer),
        ),
        SessionEvent::new(
            session_id,
            next(),
            user(MessageStatus::InProgress, PromptDelivery::Queue),
        ),
        SessionEvent::new(
            session_id,
            next(),
            SessionEventKind::TurnStarted {
                message_id,
                provider: CodingProvider::Claude,
                model: Some("claude-fable-5-1".to_string()),
                effort: Some("medium".to_string()),
                fast: false,
                ultrafast: false,
            },
        ),
    ];
    match reply {
        Some(reply) => {
            events.push(SessionEvent::new(
                session_id,
                next(),
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::Assistant,
                    text: reply.to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ));
            events.push(SessionEvent::new(
                session_id,
                next(),
                user(MessageStatus::Complete, PromptDelivery::Queue),
            ));
            events.push(SessionEvent::new(
                session_id,
                next(),
                SessionEventKind::TurnCompleted {
                    message_id,
                    provider_session_id: None,
                    final_text: reply.to_string(),
                    error: None,
                },
            ));
        }
        None => {
            events.push(SessionEvent::new(
                session_id,
                next(),
                user(MessageStatus::Failed, PromptDelivery::Queue),
            ));
            events.push(SessionEvent::new(
                session_id,
                next(),
                SessionEventKind::TurnCompleted {
                    message_id,
                    provider_session_id: None,
                    final_text: String::new(),
                    error: Some("turn interrupted".to_string()),
                },
            ));
        }
    }
    events
}

#[test]
fn subscription_prompts_precede_their_replies_and_survive_interrupts() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let mut sequence = 0;
    let mut events = subscription_turn_events(
        session_id,
        &mut sequence,
        "first request",
        Some("first reply"),
    );
    events.extend(subscription_turn_events(
        session_id,
        &mut sequence,
        "this still looks wrong [Image 1]",
        None,
    ));
    events.extend(subscription_turn_events(
        session_id,
        &mut sequence,
        "the ui",
        Some("third reply"),
    ));

    assert_eq!(
        native_conversation(&events, CodingProvider::Claude).unwrap(),
        vec![
            ModelMessage::user("first request"),
            ModelMessage::assistant(Some("first reply".to_string()), None, None, Vec::new()),
            ModelMessage::user("this still looks wrong [Image 1]"),
            ModelMessage::user("the ui"),
            ModelMessage::assistant(Some("third reply".to_string()), None, None, Vec::new()),
        ]
    );
}

/// Manual probe: run the canonical projection over a real journal dump.
/// `BORG_PROBE_EVENTS=/path/to/events.jsonl cargo test -p borg-agent-runtime --lib -- probe_real_journal_projection --ignored --nocapture`
#[test]
#[ignore]
fn probe_real_journal_projection() {
    use borg_provider::provider::ModelMessage;
    let Ok(path) = std::env::var("BORG_PROBE_EVENTS") else {
        return;
    };
    let text = std::fs::read_to_string(&path).expect("read journal dump");
    let events = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<SessionEvent>(line).expect("journal event parses"))
        .collect::<Vec<_>>();
    eprintln!("PROBE events={}", events.len());
    let conversation = native_conversation(&events, CodingProvider::Claude).unwrap();
    eprintln!("PROBE projected messages={}", conversation.len());
    let tail = conversation.len().saturating_sub(16);
    let all = std::env::var("BORG_PROBE_ALL").is_ok();
    for (index, message) in conversation.iter().enumerate() {
        let is_dialogue = matches!(message, ModelMessage::User { .. })
            || matches!(message, ModelMessage::Assistant { tool_calls, content: Some(text), .. } if tool_calls.is_empty() && !text.trim().is_empty());
        if !(index >= tail || (all && is_dialogue)) {
            continue;
        }
        let (role, body) = match message {
            ModelMessage::User { content, .. } => ("user", content.as_str()),
            ModelMessage::System { content } => ("system", content.as_str()),
            ModelMessage::Assistant {
                content,
                tool_calls,
                ..
            } => (
                if tool_calls.is_empty() {
                    "assistant"
                } else {
                    "assistant+tools"
                },
                content.as_deref().unwrap_or(""),
            ),
            ModelMessage::Tool { content, .. } => ("tool", content.as_str()),
        };
        let preview = body.chars().take(96).collect::<String>().replace('\n', " ");
        eprintln!("PROBE {index:5} {role:16} {preview}");
    }
}

#[test]
fn interrupted_subscription_turn_keeps_its_delivered_output() {
    use borg_provider::provider::ModelMessage;

    let session_id = Uuid::new_v4();
    let interrupted = Uuid::new_v4();
    let next = Uuid::new_v4();
    let turn_started = |message_id| SessionEventKind::TurnStarted {
        message_id,
        provider: CodingProvider::Claude,
        model: Some("claude-fable-5-1".to_string()),
        effort: Some("medium".to_string()),
        fast: false,
        ultrafast: false,
    };
    let user = |message_id, text: &str, status, delivery| SessionEventKind::Message {
        message_id,
        actor: EventActor::User,
        text: text.to_string(),
        attachments: Vec::new(),
        status,
        delivery: Some(delivery),
    };
    // The real runtime order for a steer that the human interrupts with
    // Escape after the reply text and a tool call were already on screen.
    let kinds = vec![
        user(
            interrupted,
            "the ui still looks bad",
            MessageStatus::InProgress,
            PromptDelivery::Steer,
        ),
        turn_started(interrupted),
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "Short answers to both, then the UI.".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::ToolStarted {
            tool_call_id: "toolu_1".to_string(),
            name: "Bash".to_string(),
            input: serde_json::json!({"command": "pgrep -x UnrealEditor"}),
            input_ref: None,
            parent_tool_call_id: None,
        },
        SessionEventKind::UserStopChanged { engaged: true },
        user(
            interrupted,
            "the ui still looks bad",
            MessageStatus::Failed,
            PromptDelivery::Queue,
        ),
        SessionEventKind::TurnCompleted {
            message_id: interrupted,
            provider_session_id: None,
            final_text: String::new(),
            error: Some("turn interrupted".to_string()),
        },
        user(
            next,
            "why are you replying to my older messages?",
            MessageStatus::InProgress,
            PromptDelivery::Steer,
        ),
        turn_started(next),
    ];
    let events = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| SessionEvent::new(session_id, index as u64 + 1, kind))
        .collect::<Vec<_>>();

    let replay = native_conversation(&events, CodingProvider::Claude).unwrap();
    assert!(
        matches!(&replay[0], ModelMessage::User { content, .. } if content == "the ui still looks bad"),
        "{replay:?}"
    );
    assert!(
        matches!(replay.last(), Some(ModelMessage::User { content, .. }) if content == "why are you replying to my older messages?"),
        "{replay:?}"
    );
    let middle = &replay[1..replay.len() - 1];
    assert!(
        middle.iter().any(|message| matches!(message, ModelMessage::Assistant { content: Some(text), .. } if text == "Short answers to both, then the UI.")),
        "delivered reply dropped: {replay:?}"
    );
    assert!(
        middle.iter().any(|message| matches!(message, ModelMessage::Assistant { tool_calls, .. } if tool_calls.iter().any(|call| call.id == "toolu_1"))),
        "tool call dropped: {replay:?}"
    );
    assert!(
        middle.iter().any(|message| matches!(message, ModelMessage::Tool { tool_call_id, content, .. } if tool_call_id == "toolu_1" && content.contains("outcome unknown"))),
        "dangling tool call left open: {replay:?}"
    );
    assert_eq!(
        replay
            .iter()
            .filter(|message| matches!(message, ModelMessage::User { content, .. } if content == "the ui still looks bad"))
            .count(),
        1,
        "interrupted prompt must appear exactly once: {replay:?}"
    );
}

/// Manual probe: replicate the live turn-start path against a real store.
/// `BORG_PROBE_STORE=postgres://localhost/borg_sessions BORG_PROBE_SESSION=<uuid> \
///  cargo test -p borg-agent-runtime --lib -- probe_live_store_recovery_projection --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn probe_live_store_recovery_projection() {
    let (Ok(path), Ok(session)) = (
        std::env::var("BORG_PROBE_STORE"),
        std::env::var("BORG_PROBE_SESSION"),
    ) else {
        return;
    };
    let session_id: Uuid = session.parse().expect("session uuid");
    let store = PostgresSessionStore::connect_with_pool_size(&path, 2)
        .await
        .expect("open store");
    let recovery = store.recovery(session_id).await.expect("recovery");
    let events = &recovery.context_events;
    eprintln!(
        "PROBE context_events={} first_sequence={:?} last_sequence={:?}",
        events.len(),
        events.first().map(|event| event.sequence),
        events.last().map(|event| event.sequence)
    );
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for event in events {
        let kind = serde_json::to_value(&event.kind)
            .ok()
            .and_then(|value| {
                value
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        *kinds.entry(kind).or_default() += 1;
    }
    eprintln!("PROBE kinds={kinds:?}");
    let context = retained_conversation_context(events).expect("context");
    eprintln!("PROBE context_chars={}", context.chars().count());
    for (index, line) in context.lines().enumerate() {
        for needle in [
            "first i want you to read",
            "Understood — if you didn't",
            "Read the whole window",
            "we absolutely need to fix",
            "Agreed — this is a correctness",
            "Fixed, tested, installed",
            "ok all i was trying",
            "Short answers to both",
            "what the fuck you didnt",
        ] {
            if line.contains(needle) {
                eprintln!("PROBE frame {index:5}: {needle}");
            }
        }
    }
}

#[test]
fn collapsed_recovery_journal_still_places_prompts_before_their_replies() {
    use borg_provider::provider::ModelMessage;

    // The recovery view keeps only a prompt's terminal row, which lands after
    // the reply. The turn boundary must still anchor the prompt correctly.
    let session_id = Uuid::new_v4();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let turn_started = |message_id| SessionEventKind::TurnStarted {
        message_id,
        provider: CodingProvider::Claude,
        model: Some("claude-fable-5-1".to_string()),
        effort: Some("medium".to_string()),
        fast: false,
        ultrafast: false,
    };
    let message = |message_id, actor, text: &str, status| SessionEventKind::Message {
        message_id,
        actor,
        text: text.to_string(),
        attachments: Vec::new(),
        status,
        delivery: None,
    };
    let kinds = vec![
        turn_started(first),
        message(
            Uuid::new_v4(),
            EventActor::Assistant,
            "first reply",
            MessageStatus::Complete,
        ),
        message(
            first,
            EventActor::User,
            "first request",
            MessageStatus::Complete,
        ),
        SessionEventKind::TurnCompleted {
            message_id: first,
            provider_session_id: None,
            final_text: "first reply".to_string(),
            error: None,
        },
        turn_started(second),
        message(
            Uuid::new_v4(),
            EventActor::Assistant,
            "second reply",
            MessageStatus::Complete,
        ),
        message(
            second,
            EventActor::User,
            "second request",
            MessageStatus::Complete,
        ),
        SessionEventKind::TurnCompleted {
            message_id: second,
            provider_session_id: None,
            final_text: "second reply".to_string(),
            error: None,
        },
    ];
    let events = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| SessionEvent::new(session_id, index as u64 + 1, kind))
        .collect::<Vec<_>>();

    let replay = native_conversation(&events, CodingProvider::Claude).unwrap();
    assert_eq!(
        replay,
        vec![
            ModelMessage::user("first request"),
            ModelMessage::assistant(Some("first reply".into()), None, None, Vec::new()),
            ModelMessage::user("second request"),
            ModelMessage::assistant(Some("second reply".into()), None, None, Vec::new()),
        ],
        "{replay:?}"
    );
}

#[tokio::test]
async fn human_mid_turn_steers_keep_human_priority_and_frame_only_human_batches() {
    fn steer(text: &str, actor: EventActor) -> PendingSteer {
        PendingSteer {
            wake: false,
            prompt: QueuedPrompt {
                message_id: Uuid::new_v4(),
                text: text.into(),
                actor,
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
                visible: true,
                interrupt_batch: actor == EventActor::User,
                batch: Vec::new(),
            },
            acknowledgement_id: Uuid::new_v4(),
            admission: SteerAdmission::pending(),
            state: PendingSteerState::RetryAtBoundary {
                error: "boundary".into(),
            },
            attempt_boundary: 0,
        }
    }
    async fn dispatched(
        pending: &mut VecDeque<PendingSteer>,
        reply_prompt: bool,
    ) -> (String, bool) {
        let (control_tx, mut controls) = mpsc::channel(4);
        let (result_tx, _results) = mpsc::channel(4);
        retry_pending_steers(&control_tx, &result_tx, pending, 1, reply_prompt).await;
        let AgentTurnControl::Steer { text, human, .. } = controls.recv().await.unwrap() else {
            panic!("expected steer")
        };
        (text, human)
    }

    let human = "you dont have my saved world from before?";
    let mut pending = VecDeque::from([steer(human, EventActor::User)]);
    let (framed, human_priority) = dispatched(&mut pending, true).await;
    assert!(human_priority);
    assert_eq!(framed, super::frame_mid_turn_human_message(human));
    assert!(framed.ends_with(human), "the human's words stay verbatim");
    assert!(framed.contains("next visible response"));

    let mut pending = VecDeque::from([steer(human, EventActor::User)]);
    assert_eq!(
        dispatched(&mut pending, false).await,
        (human.to_string(), true),
        "bare human input retains human priority"
    );

    let team = "Team message from worker: build finished";
    let mut pending = VecDeque::from([steer(team, EventActor::System)]);
    assert_eq!(
        dispatched(&mut pending, true).await,
        (team.to_string(), false),
        "team input has neither human framing nor human priority"
    );

    let mut pending = VecDeque::from([
        steer(human, EventActor::User),
        steer(team, EventActor::System),
    ]);
    assert_eq!(
        dispatched(&mut pending, true).await,
        (format!("{human}\n\n{team}"), true),
        "a mixed batch retains human priority without framing team input as human"
    );
}

/// Takes one turn, records every steer the model is handed, and holds the turn
/// open until the test releases it.
struct BurstSteerExecutor {
    turn_started: Arc<Notify>,
    steers: Arc<Mutex<Vec<String>>>,
    steer_seen: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for BurstSteerExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turn_started.notify_one();
        let mut controls = controls.expect("active turn has controls");
        loop {
            tokio::select! {
                _ = self.release.notified() => break,
                control = controls.recv() => match control {
                    Some(AgentTurnControl::Steer {
                        text,
                        admission,
                        ack,
                        ..
                    }) => {
                        assert!(admission.accept());
                        self.steers.lock().unwrap().push(text);
                        let _ = ack.send(Ok(()));
                        self.steer_seen.notify_one();
                    }
                    Some(AgentTurnControl::Interrupt) | None => break,
                    Some(_) => {}
                },
            }
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: String::new(),
        })
    }
}

/// One instruction is routinely typed and sent as several messages a moment
/// apart. They must reach the model in one user message; one request per
/// message is what makes the model answer half of the instruction first and
/// then answer the rest as a separate request.
#[tokio::test]
async fn a_human_burst_reaches_the_model_as_one_steer() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let turn_started = Arc::new(Notify::new());
    let steers = Arc::new(Mutex::new(Vec::new()));
    let steer_seen = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let executor = Arc::new(BurstSteerExecutor {
        turn_started: Arc::clone(&turn_started),
        steers: Arc::clone(&steers),
        steer_seen: Arc::clone(&steer_seen),
        release: Arc::clone(&release),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    let prompt = |text: &str| HostCommand::Prompt {
        session_id,
        message_id: Uuid::new_v4(),
        text: text.to_string(),
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Steer,
    };
    command_tx.send(prompt("first")).await.unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("first turn starts");

    command_tx.send(prompt("check the logs")).await.unwrap();
    command_tx
        .send(prompt("and then restart it"))
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_seen.notified())
        .await
        .expect("the model is handed the burst");
    // Long enough for a second steer to arrive if the burst had been split.
    tokio::time::sleep(3 * super::HUMAN_INPUT_SETTLE).await;

    let steers = steers.lock().unwrap().clone();
    assert_eq!(
        steers.len(),
        1,
        "a burst must not be handed to the model one message at a time: {steers:?}"
    );
    assert!(steers[0].contains("check the logs"), "{}", steers[0]);
    assert!(steers[0].contains("and then restart it"), "{}", steers[0]);

    release.notify_waiters();
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

/// A turn that ends while a steer is still in flight must not strand the
/// message. The provider takes the steer, never acknowledges it (the ack
/// channel is dropped as the turn ends), and the session must promote the
/// still-uncommitted prompt into a brand new turn rather than parking it in
/// `pending_steers` forever while reporting `ready`.
struct TurnEndsWithSteerInFlightExecutor {
    turns: RecordedPromptTurns,
    first_started: Arc<Notify>,
    steer_taken: Arc<Notify>,
    second_started: Arc<Notify>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for TurnEndsWithSteerInFlightExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let attempt = {
            let mut turns = self.turns.lock().unwrap();
            turns.push((turn.prompt.clone(), turn.attachments.clone()));
            turns.len()
        };
        if attempt > 1 {
            // The promoted steer became its own turn: answer it.
            self.second_started.notify_one();
            return Ok(AgentTurnResult {
                provider_session_id: Some("provider-session".to_string()),
                final_text: "answered the promoted steer".to_string(),
            });
        }
        self.first_started.notify_one();
        let mut controls = controls.expect("the first turn is steerable");
        // Take the steer and end the turn without acknowledging it. Dropping
        // `ack` is exactly what a provider process does when its turn finishes
        // before the steer is merged.
        match tokio::time::timeout(EVENT_TIMEOUT, controls.recv()).await {
            Ok(Some(AgentTurnControl::Steer { ack, .. })) => {
                drop(ack);
                self.steer_taken.notify_one();
            }
            other => panic!("expected a steer on the first turn, got {other:?}"),
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "first turn ended".to_string(),
        })
    }
}

#[tokio::test]
async fn steer_in_flight_when_the_turn_ends_starts_a_new_turn() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let followup_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let turns: RecordedPromptTurns = Arc::new(Mutex::new(Vec::new()));
    let first_started = Arc::new(Notify::new());
    let steer_taken = Arc::new(Notify::new());
    let second_started = Arc::new(Notify::new());
    let executor = Arc::new(TurnEndsWithSteerInFlightExecutor {
        turns: Arc::clone(&turns),
        first_started: Arc::clone(&first_started),
        steer_taken: Arc::clone(&steer_taken),
        second_started: Arc::clone(&second_started),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "first".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, first_started.notified())
        .await
        .expect("the first turn starts");

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: followup_id,
            text: "typed while the turn was running".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, steer_taken.notified())
        .await
        .expect("the provider takes the steer");

    // The steer was never acknowledged, so it must be promoted into a new turn
    // instead of sitting in `pending_steers` while the session goes ready.
    tokio::time::timeout(EVENT_TIMEOUT, second_started.notified())
        .await
        .expect("an unacknowledged steer starts a new turn instead of being dropped");

    let recorded = turns.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "the promoted steer runs as its own turn");
    assert!(
        recorded[1].0.contains("typed while the turn was running"),
        "the new turn carries the steered text, got {:?}",
        recorded[1].0
    );

    // The promoted prompt keeps its original message id and reaches Complete,
    // so the UI shows one message answered rather than a duplicate or a
    // message stuck in flight.
    let mut completed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(500), event_rx.recv()).await
        else {
            continue;
        };
        if matches!(
            event.kind,
            SessionEventKind::Message {
                message_id,
                status: MessageStatus::Complete,
                ..
            } if message_id == followup_id
        ) {
            completed = true;
            break;
        }
    }
    assert!(
        completed,
        "the promoted steer must be answered under its original message id"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

/// Build a workspace directed at `recipient` and return its stores plus a
/// projection standing in for one long-running child session.
async fn team_delivery_fixture() -> (
    crate::session_store::postgres::testing::ScratchDatabase,
    Uuid,
    Arc<PostgresSessionStore>,
    Arc<dyn WorkspaceStore>,
    crate::SessionWorkspaceBinding,
    WorkspaceProjection,
) {
    let session_id = Uuid::new_v4();
    let (scratch, session_store) = crate::session_store::postgres::testing::session_store().await;
    let session_store = Arc::new(session_store);
    session_store.create_session(session_id).await.unwrap();
    let binding = session_store
        .workspace_binding(session_id)
        .await
        .unwrap()
        .unwrap();
    let workspace_store = session_store.workspace_store().await.unwrap().unwrap();
    let human_id = crate::local_human_participant_id("Human");
    workspace_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "test workspace",
            human_id,
            "Human",
            binding.participant_id,
            "Worker",
        )
        .await
        .unwrap();
    let projection = WorkspaceProjection::new(
        workspace_store.clone(),
        binding.workspace_id,
        binding.participant_id,
        human_id,
        0,
        0,
    );
    (
        scratch,
        session_id,
        session_store,
        workspace_store,
        binding,
        projection,
    )
}

/// Route one directed team message and return its id.
async fn append_team_message(
    workspace_store: &Arc<dyn WorkspaceStore>,
    binding: &crate::SessionWorkspaceBinding,
    text: &str,
    mode: crate::DeliveryMode,
) -> Uuid {
    let author = crate::local_human_participant_id("Human");
    let message_id = Uuid::new_v4();
    workspace_store
        .append(WorkspaceEvent {
            id: message_id,
            workspace_id: binding.workspace_id,
            sequence: 0,
            author_id: author,
            idempotency_key: format!("test-team-message:{message_id}"),
            created_at: chrono::Utc::now(),
            kind: WorkspaceEventKind::Message {
                message: crate::WorkspaceMessage {
                    id: message_id,
                    workspace_id: binding.workspace_id,
                    thread_id: None,
                    reply_to_message_id: None,
                    author_id: author,
                    body: crate::WorkspaceMessageBody {
                        text: text.to_string(),
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                    },
                    audience: crate::Audience::Direct {
                        participant: binding.participant_id,
                    },
                    created_at: chrono::Utc::now(),
                },
                mode,
            },
        })
        .await
        .unwrap();
    message_id
}

async fn unread_ids(
    workspace_store: &Arc<dyn WorkspaceStore>,
    binding: &crate::SessionWorkspaceBinding,
) -> Vec<Uuid> {
    workspace_store
        .pending_message_events(binding.workspace_id, binding.participant_id, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|(event, _)| match event.kind {
            WorkspaceEventKind::Message { message, .. } => Some(message.id),
            _ => None,
        })
        .collect()
}

async fn delivery_state(
    workspace_store: &Arc<dyn WorkspaceStore>,
    binding: &crate::SessionWorkspaceBinding,
    message_id: Uuid,
) -> crate::DeliveryState {
    workspace_store
        .message_deliveries(message_id)
        .await
        .unwrap()
        .into_iter()
        .find(|delivery| delivery.recipient_id == binding.participant_id)
        .expect("recipient delivery exists")
        .state
}

/// An inbox read/ack during goal work must not replay the same side request
/// from the child's local queue after completion or restart. This needs the
/// real delivery ledger: another recipient's ack must not discard our input.
#[tokio::test]
async fn acknowledged_queued_team_input_cannot_reopen_completed_work() {
    let (scratch, session_id, session_store, workspace_store, binding, projection) =
        team_delivery_fixture().await;
    let old = append_team_message(
        &workspace_store,
        &binding,
        "old assignment",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let fresh = append_team_message(
        &workspace_store,
        &binding,
        "new assignment",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let mut other = binding.clone();
    other.participant_id = crate::local_human_participant_id("Human");
    let other_ack = append_team_message(
        &workspace_store,
        &other,
        "other recipient",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    for (id, recipient) in [
        (old, binding.participant_id),
        (other_ack, other.participant_id),
    ] {
        for state in [
            crate::DeliveryState::Admitted,
            crate::DeliveryState::Acknowledged,
        ] {
            workspace_store
                .transition_message_delivery(binding.workspace_id, id, recipient, state, None)
                .await
                .unwrap();
        }
    }
    workspace_store
        .transition_message_delivery(
            binding.workspace_id,
            fresh,
            binding.participant_id,
            crate::DeliveryState::Admitted,
            None,
        )
        .await
        .unwrap();
    let note = |id, text: &str, actor| QueuedPrompt {
        message_id: id,
        text: text.into(),
        actor,
        attachments: vec![PathBuf::from(format!("{id}.png"))],
        output_schema: None,
        delivery: PromptDelivery::Queue,
        visible: true,
        interrupt_batch: actor == EventActor::User,
        batch: Vec::new(),
    };
    let human = note(Uuid::new_v4(), "human first", EventActor::User);
    let fresh_note = note(fresh, "new assignment", EventActor::System);
    let unknown = note(Uuid::new_v4(), "watch notification", EventActor::System);
    let mut pending = VecDeque::from([
        human.clone(),
        note(old, "old assignment", EventActor::System),
        fresh_note.clone(),
        note(other_ack, "other recipient", EventActor::System),
        unknown.clone(),
    ]);
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut journal =
        RuntimeSessionStore::new(store, Vec::new(), true).with_workspace_projection(projection);
    let (events, _receiver) = mpsc::channel(32);
    for prompt in &pending {
        record_prompt_status(
            &mut journal,
            &events,
            session_id,
            prompt,
            MessageStatus::Queued,
            PromptDelivery::Queue,
        )
        .await
        .unwrap();
    }
    coalesce_pending_team_notifications(&mut pending, &HashSet::new(), None);
    assert!(pending.iter().any(|p| p.batch.len() == 4));
    assert!(
        !settle_acknowledged_team_notifications(
            &mut journal,
            &events,
            session_id,
            binding.participant_id,
            workspace_store.as_ref(),
            &mut pending,
        )
        .await
        .unwrap(),
        "a human prompt is never inspected as team input"
    );
    assert_eq!(pop_next_pending_prompt(&mut pending, false).unwrap(), human);
    assert!(
        settle_acknowledged_team_notifications(
            &mut journal,
            &events,
            session_id,
            binding.participant_id,
            workspace_store.as_ref(),
            &mut pending,
        )
        .await
        .unwrap(),
        "settlement yields before admitting another queued batch"
    );
    assert_eq!(pending.len(), 3);
    assert!(!pending.iter().any(|p| p.message_id == old));
    assert_eq!(
        pending.iter().find(|p| p.message_id == fresh).unwrap(),
        &fresh_note
    );
    assert_eq!(
        pending
            .iter()
            .find(|p| p.message_id == unknown.message_id)
            .unwrap(),
        &unknown
    );
    assert!(pending.iter().any(|p| p.message_id == other_ack));
    assert_eq!(
        delivery_state(&workspace_store, &binding, old).await,
        crate::DeliveryState::Acknowledged
    );
    assert_eq!(
        delivery_state(&workspace_store, &binding, fresh).await,
        crate::DeliveryState::Admitted
    );
    // No provider turn was needed; terminal status is enough to prevent replay.
    let recovery = session_store.recovery(session_id).await.unwrap();
    let recovered = recover_prompts_on_resume(&recovery.queue_events);
    assert!(
        !recovered
            .iter()
            .flat_map(|p| p.batch_entries())
            .any(|e| e.message_id == old)
    );
    assert!(recovered.iter().any(|p| p.message_id == fresh));
    scratch.discard().await;
}

/// A busy child is steered mid-turn, so no `TurnCompleted` ever names the
/// team message. Team prompts are journaled as `System`, so gating admission
/// on `User` left the delivery pending forever and every later inbox read
/// replayed a build/freeze/lease instruction the worker had already carried
/// out. Only a coordinator restart used to clear it, so a long-running child
/// accumulated its whole history as unread.
#[tokio::test]
async fn an_accepted_steer_settles_a_long_running_child_team_delivery() {
    let (scratch, session_id, session_store, workspace_store, binding, projection) =
        team_delivery_fixture().await;
    let message_id = append_team_message(
        &workspace_store,
        &binding,
        "freeze the build",
        crate::DeliveryMode::Boundary,
    )
    .await;
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());

    assert_eq!(
        unread_ids(&workspace_store, &binding).await,
        vec![message_id]
    );

    // The provider accepted the steer but the model has not consumed it yet.
    // An unconsumed steer is not an admission.
    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                text: "freeze the build".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    assert_eq!(
        delivery_state(&workspace_store, &binding, message_id).await,
        crate::DeliveryState::Pending,
        "an unconsumed steer must not settle its delivery"
    );

    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                text: "freeze the build".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();

    projection.repair(store, session_id).await.unwrap();

    // Consumed: admitted, and gone from the unread inbox. Not acknowledged --
    // no turn boundary ever answered for it, and claiming otherwise would
    // overstate what happened.
    assert_eq!(
        delivery_state(&workspace_store, &binding, message_id).await,
        crate::DeliveryState::Admitted
    );
    assert!(
        unread_ids(&workspace_store, &binding).await.is_empty(),
        "a consumed steer must not replay as unread on a still-running child"
    );
    scratch.discard().await;
}

/// The queued path reached `TurnCompleted`, but `Pending -> Acknowledged` is
/// rejected by the store's monotonic transition table, and the rejection only
/// surfaced as a warn-level projection diagnostic. The delivery stayed pending.
#[tokio::test]
async fn a_completed_queued_team_turn_acknowledges_its_delivery() {
    let (scratch, session_id, session_store, workspace_store, binding, projection) =
        team_delivery_fixture().await;
    let message_id = append_team_message(
        &workspace_store,
        &binding,
        "take the deploy lease",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());

    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                text: "take the deploy lease".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    projection.repair(store.clone(), session_id).await.unwrap();
    assert_eq!(
        delivery_state(&workspace_store, &binding, message_id).await,
        crate::DeliveryState::Admitted
    );

    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: Some("provider-session".to_string()),
                final_text: "leased".to_string(),
                error: None,
            },
        ))
        .await
        .unwrap();
    projection.repair(store.clone(), session_id).await.unwrap();
    assert_eq!(
        delivery_state(&workspace_store, &binding, message_id).await,
        crate::DeliveryState::Acknowledged
    );
    assert!(unread_ids(&workspace_store, &binding).await.is_empty());

    // The rejected shortcut used to be swallowed into a diagnostic rather
    // than settling anything.
    assert!(!store.read(session_id).await.unwrap().iter().any(|event| {
        matches!(
            &event.kind,
            SessionEventKind::Error { message }
                if message.contains("invalid non-monotonic delivery transition")
        )
    }));

    // Replaying the whole transcript is how repair catches up; it must not
    // drag an acknowledged delivery back to admitted.
    for event in store.read(session_id).await.unwrap() {
        projection.project(&event).await.unwrap();
    }
    assert_eq!(
        delivery_state(&workspace_store, &binding, message_id).await,
        crate::DeliveryState::Acknowledged
    );
    scratch.discard().await;
}

#[tokio::test]
async fn projection_repair_settles_system_mail_from_a_direct_workspace() {
    let (scratch, session_id, session_store, workspace_store, binding, projection) =
        team_delivery_fixture().await;
    let author = crate::local_human_participant_id("Human");
    let direct_workspace = workspace_store
        .ensure_direct_workspace(author, binding.participant_id)
        .await
        .unwrap();
    let mut direct_binding = binding.clone();
    direct_binding.workspace_id = direct_workspace;
    let message_id = append_team_message(
        &workspace_store,
        &direct_binding,
        "direct handoff",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    for kind in [
        SessionEventKind::Message {
            message_id,
            actor: EventActor::System,
            text: "direct handoff".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnCompleted {
            message_id,
            provider_session_id: None,
            final_text: "handled".to_string(),
            error: None,
        },
    ] {
        session_store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    assert_eq!(
        delivery_state(&workspace_store, &direct_binding, message_id).await,
        crate::DeliveryState::Pending
    );

    let store: Arc<dyn SessionStore> = session_store.clone();
    projection.repair(store, session_id).await.unwrap();

    assert_eq!(
        delivery_state(&workspace_store, &direct_binding, message_id).await,
        crate::DeliveryState::Acknowledged
    );
    scratch.discard().await;
}

#[tokio::test]
async fn recovery_corrects_only_verified_team_prompts_without_acknowledging_them() {
    let (scratch, session_id, session_store, workspace_store, binding, projection) =
        team_delivery_fixture().await;
    let team_id = append_team_message(
        &workspace_store,
        &binding,
        "report after a usage pause",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let active_team_id = append_team_message(
        &workspace_store,
        &binding,
        "the interrupted turn",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let retried_team_id = append_team_message(
        &workspace_store,
        &binding,
        "retry the handoff",
        crate::DeliveryMode::NextTurn,
    )
    .await;
    let human_id = Uuid::new_v4();
    let store: Arc<dyn SessionStore> = session_store.clone();
    let mut runtime = RuntimeSessionStore::new(store.clone(), Vec::new(), true)
        .with_workspace_projection(projection.clone());
    for (message_id, text) in [
        (
            team_id,
            "Team message from /root/worker:\n\nreport after a usage pause",
        ),
        (
            human_id,
            "Team message from /root/worker:\n\nhuman pasted this text",
        ),
    ] {
        runtime
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: text.to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Queued,
                    delivery: Some(PromptDelivery::Queue),
                },
            ))
            .await
            .unwrap();
    }
    runtime
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: active_team_id,
                actor: EventActor::User,
                text: "Team message from /root/worker:\n\nthe interrupted turn".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    for status in [
        MessageStatus::Queued,
        MessageStatus::InProgress,
        MessageStatus::Queued,
    ] {
        runtime
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id: retried_team_id,
                    actor: EventActor::User,
                    text: "Team message from /root/worker:\n\nretry the handoff".to_string(),
                    attachments: Vec::new(),
                    status,
                    delivery: Some(PromptDelivery::Queue),
                },
            ))
            .await
            .unwrap();
    }
    let history = store.read(session_id).await.unwrap();
    let mut pending = recover_queued_prompts(&history);
    let (events, mut received) = mpsc::channel(8);
    let durable_admissions = recovered_durable_admissions(&history, &pending);
    assert_eq!(durable_admissions, HashSet::from([active_team_id]));

    repair_recovered_team_prompt_provenance(
        &mut pending,
        &durable_admissions,
        &projection,
        &mut runtime,
        &events,
        session_id,
    )
    .await
    .unwrap();
    assert_eq!(pending.len(), 4);
    assert_eq!(pending[0].actor, EventActor::System);
    assert!(!pending[0].interrupt_batch);
    assert_eq!(pending[1].actor, EventActor::User);
    assert_eq!(pending[2].actor, EventActor::User);
    assert_eq!(pending[3].actor, EventActor::System);
    let corrected_ids = [received.try_recv().unwrap(), received.try_recv().unwrap()]
        .into_iter()
        .map(|event| match event.kind {
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                status: MessageStatus::Queued,
                ..
            } => message_id,
            other => panic!("unexpected correction: {other:?}"),
        })
        .collect::<HashSet<_>>();
    assert_eq!(corrected_ids, HashSet::from([team_id, retried_team_id]));
    assert!(received.try_recv().is_err());
    assert_eq!(
        delivery_state(&workspace_store, &binding, team_id).await,
        crate::DeliveryState::Pending
    );
    let recovered = recover_queued_prompts(&store.read(session_id).await.unwrap());
    assert_eq!(recovered[0].actor, EventActor::System);
    assert_eq!(recovered[1].actor, EventActor::User);
    assert_eq!(recovered[2].actor, EventActor::User);
    assert_eq!(recovered[3].actor, EventActor::System);

    repair_recovered_team_prompt_provenance(
        &mut pending,
        &durable_admissions,
        &projection,
        &mut runtime,
        &events,
        session_id,
    )
    .await
    .unwrap();
    assert!(received.try_recv().is_err(), "repair is idempotent");
    scratch.discard().await;
}

/// The first turn starts a silent watcher and yields on it through the real
/// tool dispatcher. After that the session must stop calling the model even
/// though the goal is still active -- that is the whole point of the yield, and
/// a watch-level test cannot show it. A real prompt must then resume it.
struct YieldingExecutor {
    queued_reports: Option<mpsc::Sender<HostCommand>>,
    calls: Arc<AtomicUsize>,
    watch_id: Arc<Mutex<Option<Uuid>>>,
    yielded: Arc<Notify>,
    /// Stop the watcher right after yielding on it. A stopped watcher is
    /// cancelled, so it never flushes a final event: the only thing that can
    /// end the wait is the liveness re-check.
    stop_after_yield: bool,
    /// The watched command, so a test can arrange output to arrive later.
    command: &'static str,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for YieldingExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            turn.agent_tools
                .call(
                    "create_goal",
                    json!({"objective": "finish the sweep", "token_budget": null}),
                )
                .await
                .expect("the goal is created");
            // A watcher that prints nothing: the only way out is the explicit
            // resume, never a stray line of output.
            let started = turn
                .agent_tools
                .call(
                    "watch",
                    json!({"command": self.command, "label": "Sweep", "workdir": null}),
                )
                .await
                .expect("the watcher starts");
            let watch_id: Uuid =
                serde_json::from_value(started["watch_id"].clone()).expect("a watch id");
            *self.watch_id.lock().unwrap() = Some(watch_id);
            let waited = turn
                .agent_tools
                .call(
                    "await_watchers",
                    json!({"watch_ids": [watch_id], "reason": "every remaining step needs the sweep"}),
                )
                .await
                .expect("the yield is accepted");
            assert_eq!(waited["status"], "waiting", "{waited}");
            if let Some(commands) = &self.queued_reports {
                for index in 0..3 {
                    commands
                        .send(HostCommand::TeamPrompt {
                            session_id: turn.session_id,
                            message_id: Uuid::new_v4(),
                            text: format!("old queued report {index}"),
                            attachments: Vec::new(),
                            output_schema: None,
                            delivery: PromptDelivery::Queue,
                            wake: false,
                        })
                        .await
                        .unwrap();
                }
            }

            if self.stop_after_yield {
                let tools = turn.agent_tools.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let _ = tools
                        .call("stop_watcher", json!({"watch_id": watch_id}))
                        .await;
                });
            }
        }
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "waiting on the sweep".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .unwrap();
        self.yielded.notify_one();
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: "waiting on the sweep".to_string(),
        })
    }
}

#[tokio::test]
async fn an_explicit_watcher_yield_stops_automatic_goal_turns_until_real_input() {
    assert_watcher_yield_blocks_automatic_turns(false).await;
}

#[tokio::test]
async fn queued_team_reports_do_not_spend_turns_while_yielded() {
    assert_watcher_yield_blocks_automatic_turns(true).await;
}

async fn assert_watcher_yield_blocks_automatic_turns(queue_reports: bool) {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let calls = Arc::new(AtomicUsize::new(0));
    let yielded = Arc::new(Notify::new());
    let executor = Arc::new(YieldingExecutor {
        queued_reports: queue_reports.then(|| command_tx.clone()),
        calls: Arc::clone(&calls),
        watch_id: Arc::new(Mutex::new(None)),
        yielded: Arc::clone(&yielded),
        stop_after_yield: false,
        command: "sleep 30",
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root_path.join("session.lock");
        let cwd = root_path.clone();
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("run the sweep".to_string()),
                    capabilities: crate::SessionCapabilities {
                        watcher_yield: true,
                        ..Default::default()
                    },
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(20), yielded.notified())
        .await
        .expect("the first turn yields");

    // The goal is active and unbudgeted, so without the yield the session would
    // immediately issue continuation turns. It must stay quiet instead.
    let mut journalled_yield = false;
    let mut settled_reports = 0;
    let quiet = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = event_rx.recv().await {
            if let SessionEventKind::Message {
                actor: EventActor::System,
                status: MessageStatus::Complete,
                text,
                ..
            } = &event.kind
                && text.starts_with("old queued report")
            {
                settled_reports += 1;
            }

            if let SessionEventKind::ProviderEvent { kind, .. } = &event.kind
                && kind == "goal_yielded"
            {
                journalled_yield = true;
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "the session ended instead of waiting");
    assert!(journalled_yield, "the wait is journalled, never silent");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a held yield must not spend any further model turns"
    );

    if queue_reports {
        assert_eq!(
            settled_reports, 3,
            "queued reports remain durable without turns"
        );
        let late_report = Uuid::new_v4();
        command_tx
            .send(HostCommand::TeamPrompt {
                session_id,
                message_id: late_report,
                text: "report arriving after the yield parked".to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
                wake: false,
            })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event.kind, SessionEventKind::Message { message_id, status: MessageStatus::Complete, .. } if message_id == late_report) {
                    break;
                }
            }
        }).await.expect("the late report is recorded without waking");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // Real input resumes it.
    let wake = if queue_reports {
        HostCommand::TeamPrompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "explicit wake: new actionable result".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
            wake: false,
        }
    } else {
        HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "status?".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        }
    };
    command_tx.send(wake).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), yielded.notified())
        .await
        .expect("real input resumes the session");
    assert!(calls.load(Ordering::SeqCst) >= 2, "the prompt ran a turn");

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// Creates a goal, then answers every turn with text alone, the way a worker
/// told to stop replied "I'm stopped" to each continuation for hours.
struct TextOnlyGoalExecutor {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for TextOnlyGoalExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            turn.agent_tools
                .call(
                    "create_goal",
                    json!({"objective": "keep going until told to stop", "token_budget": null}),
                )
                .await
                .expect("the goal is created");
        }
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: "I'm stopped.".to_string(),
        })
    }
}

#[tokio::test]
async fn goal_continuations_that_call_no_tool_block_the_goal() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(TextOnlyGoalExecutor {
        calls: Arc::clone(&calls),
    });
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("start".to_string()),
                    capabilities: crate::SessionCapabilities::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = event_rx.recv().await {
            if let SessionEventKind::GoalUpdated { goal } = &event.kind
                && goal.status == GoalStatus::Blocked
            {
                break;
            }
        }
    })
    .await
    .expect("the goal is blocked");
    // Nothing more runs once the goal is blocked.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while event_rx.recv().await.is_some() {}
    })
    .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "the request turn and three idle continuations, then no more"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// A paused goal is still the director of its team. When an agent reports,
/// the root must wake to merge or re-evaluate that work rather than settle the
/// report silently until someone resumes the goal by hand.
#[tokio::test]
async fn a_team_report_wakes_a_root_without_an_active_goal() {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    tokio::spawn(async move { while event_rx.recv().await.is_some() {} });
    let seen = RecordedTurns::default();
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RecordingExecutor {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
    });
    let actor = tokio::spawn({
        let journal_path = root_path.join("session.lock");
        let cwd = root_path.clone();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("spawn the agents".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(20), called.notified())
        .await
        .expect("the first turn runs");
    command_tx
        .send(HostCommand::TeamPrompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "agent finished its branch".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
            wake: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), called.notified())
        .await
        .expect("the report wakes the root");
    assert_eq!(seen.lock().unwrap().len(), 2);

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// Stopping a watcher cancels it, so it never flushes a final event. Nothing
/// will ever arrive to resume the goal, and the session is parked in the idle
/// select where the outer loop's liveness check never runs. Without the
/// re-check inside the WatchesChanged arm this strands the goal forever.
#[tokio::test]
async fn a_stopped_silent_watcher_ends_the_yield_instead_of_stranding_the_goal() {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let calls = Arc::new(AtomicUsize::new(0));
    let yielded = Arc::new(Notify::new());
    let executor = Arc::new(YieldingExecutor {
        queued_reports: None,
        calls: Arc::clone(&calls),
        watch_id: Arc::new(Mutex::new(None)),
        yielded: Arc::clone(&yielded),
        stop_after_yield: true,
        command: "sleep 30",
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn({
        let journal_path = root_path.join("session.lock");
        let cwd = root_path.clone();
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("run the sweep".to_string()),
                    capabilities: crate::SessionCapabilities {
                        watcher_yield: true,
                        ..Default::default()
                    },
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    // First turn yields, then the watcher is stopped out from under it.
    tokio::time::timeout(Duration::from_secs(20), yielded.notified())
        .await
        .expect("the first turn yields");
    // No prompt, no watcher output: only the liveness re-check can resume this.
    tokio::time::timeout(Duration::from_secs(20), yielded.notified())
        .await
        .expect("a stopped watcher must release the goal, not strand it");
    assert!(calls.load(Ordering::SeqCst) >= 2);

    let mut resumed_cause = None;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await
    {
        if let SessionEventKind::ProviderEvent { kind, payload, .. } = &event.kind
            && kind == "goal_resumed"
        {
            resumed_cause = payload["cause"].as_str().map(str::to_string);
            break;
        }
    }
    // Either cause is correct and both prove the goal was released rather than
    // stranded: the stop announcement can reach the session before the watcher
    // task has finished marking itself not-running, in which case the ordinary
    // queued-event path clears the wait first. What must never happen is no
    // resume at all, which is what the timeout above pins.
    assert!(
        matches!(
            resumed_cause.as_deref(),
            Some("watchers_finished") | Some("input")
        ),
        "unexpected resume cause {resumed_cause:?}"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// Interrupting a session that is parked on a yield is a stop, and a stop has
/// to hold. Before this, the idle command match only honoured an interrupt when
/// a retry was pending; anything else fell to `Some(_) => continue`, so the
/// human's interrupt was swallowed and the current turn was not cancelled. A yield parks
/// the session indefinitely, which turns that narrow window into a real one:
/// watcher output would then start a model turn the human had just stopped.
/// A watcher that finishes on its own while the session is parked on a yield.
/// The liveness re-check in the `WatchesChanged` arm has to hand control back
/// to the outer loop; leaving the idle select with `None` is the session's
/// shutdown signal, so getting this wrong silently ends the session and drops
/// the watcher's final output instead of resuming the goal.
///
/// This is the completion branch rather than the stop branch on purpose.
/// Stopping a watcher kills a live process, and that teardown is slow enough
/// that the session almost always consumes the stop announcement before the
/// watcher is marked not-running. A natural exit has no process left to reap,
/// so `running = false` lands first and the re-check is what actually runs.
/// Multi-threaded for the same reason: a current-thread runtime serialises the
/// two tasks and hides the ordering this test is about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watcher_that_finishes_while_yielded_resumes_the_goal_without_ending_the_session() {
    let root = tempdir().unwrap();
    let root_path = root.path().to_path_buf();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let calls = Arc::new(AtomicUsize::new(0));
    let yielded = Arc::new(Notify::new());
    let executor = Arc::new(YieldingExecutor {
        queued_reports: None,
        calls: Arc::clone(&calls),
        watch_id: Arc::new(Mutex::new(None)),
        yielded: Arc::clone(&yielded),
        stop_after_yield: false,
        // Runs long enough to be a legal thing to wait on, then exits by
        // itself while the session is parked in the idle select.
        command: "sleep 2",
    });
    let actor_store = Arc::clone(&store);
    let mut actor = tokio::spawn({
        let journal_path = root_path.join("session.lock");
        let cwd = root_path.clone();
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: message_id,
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("run the sweep".to_string()),
                    capabilities: crate::SessionCapabilities {
                        watcher_yield: true,
                        ..Default::default()
                    },
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(20), yielded.notified())
        .await
        .expect("the first turn yields");

    // Nothing else is sent: the watcher exiting is the only thing that can
    // move this session, and it must resume the goal rather than end it.
    tokio::select! {
        resumed = tokio::time::timeout(Duration::from_secs(20), yielded.notified()) => {
            resumed.expect("a finished watcher must resume the goal");
        }
        actor_result = &mut actor => {
            panic!("the session exited instead of resuming the goal: {actor_result:?}");
        }
    }
    assert!(calls.load(Ordering::SeqCst) >= 2, "the goal kept working");
    assert!(
        !actor.is_finished(),
        "the session must still be running after the watcher finished"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

/// A completed compaction starts a new context generation, so the declarations
/// the previous generation recorded must not leak past the boundary -- and the
/// ones still in force must survive it. Both halves matter: leaking replays a
/// tool the model can no longer call, and losing them makes a resumed session
/// re-announce a catalog the model was already given.
///
/// This is the durability rule commit bb0dc16 established for the verbatim
/// tail, applied to declarations: read from the boundary event itself, because
/// a resumed session rebuilds from the boundary forward.
#[test]
fn declarations_cross_a_compaction_boundary_only_through_the_boundary_event() {
    use crate::prompt_context::{Declarations, InstructionSlot};

    fn tool(name: &str) -> borg_provider::provider::ModelToolDefinition {
        borg_provider::provider::ModelToolDefinition::new(
            name,
            "",
            serde_json::json!({"type": "object"}),
        )
        .unwrap()
    }

    let session = Uuid::new_v4();
    let before = Declarations::capture(
        [(InstructionSlot::Skills, "deploy".to_string())],
        &[tool("exec"), tool("retired_tool")],
    );
    let carried = Declarations::capture(
        [(InstructionSlot::Skills, "deploy".to_string())],
        &[tool("exec")],
    );

    let boundary = |payload: serde_json::Value| {
        vec![
            SessionEvent::new(
                session,
                1,
                SessionEventKind::ProviderEvent {
                    provider: CodingProvider::OpenRouter,
                    kind: "native_declaration_base".to_string(),
                    payload: serde_json::to_value(&before).unwrap(),
                },
            ),
            SessionEvent::new(
                session,
                2,
                SessionEventKind::ProviderEvent {
                    provider: CodingProvider::OpenRouter,
                    kind: "context_compaction".to_string(),
                    payload,
                },
            ),
        ]
    };

    // The boundary carries declarations: those are what survives, not the
    // pre-boundary base, even though its event is still in the slice.
    let events = boundary(serde_json::json!({
        "status": "completed",
        "summary": "earlier work",
        "native": true,
        "retained_declarations": &carried,
    }));
    assert_eq!(native_declarations(&events), Some(carried));

    // A boundary from before the field leaves no base at all, so the next turn
    // records a fresh one rather than inheriting a generation that has ended.
    let legacy = boundary(serde_json::json!({
        "status": "completed",
        "summary": "earlier work",
        "native": true,
    }));
    assert_eq!(native_declarations(&legacy), None);
}

struct DropNotify(Arc<Notify>);

impl Drop for DropNotify {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct SilentProviderExecutor {
    started: Arc<Notify>,
    dropped: Arc<Notify>,
    cleanup_calls: Arc<AtomicUsize>,
    saturated: Option<Arc<Notify>>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for SilentProviderExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let _dropped = DropNotify(Arc::clone(&self.dropped));
        self.started.notify_one();
        if let Some(saturated) = &self.saturated {
            let controls = _controls.as_ref().unwrap();
            while controls.len() < controls.max_capacity() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            saturated.notify_one();
        }
        std::future::pending().await
    }

    async fn stop_session(&self, _session_id: Uuid) -> Result<()> {
        self.cleanup_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[tokio::test]
async fn immediate_interrupt_cancels_a_silent_provider() {
    assert_immediate_interrupt(0).await;
}

#[tokio::test]
async fn immediate_interrupt_cancels_with_a_full_control_queue() {
    assert_immediate_interrupt(33).await;
}

async fn assert_immediate_interrupt(control_backlog: usize) {
    const ESCAPE_BOUND: Duration = Duration::from_millis(750);
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (priority_tx, priority_rx) = mpsc::channel(8);
    let interrupt = SessionInterrupt::default();
    let actor_interrupt = interrupt.clone();
    let writer = SessionWriterLease::acquire(&journal_path).unwrap();
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let cleanup_calls = Arc::new(AtomicUsize::new(0));
    let saturated = Arc::new(Notify::new());
    let executor = Arc::new(SilentProviderExecutor {
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
        cleanup_calls: Arc::clone(&cleanup_calls),
        saturated: (control_backlog > 0).then(|| Arc::clone(&saturated)),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_agent_session_with_priority_commands(
            root.path(),
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            priority_rx,
            actor_interrupt,
            event_tx,
            executor,
            actor_store,
            writer,
            Vec::new(),
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id,
            text: "run until interrupted".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, started.notified())
        .await
        .expect("the silent turn starts");

    if control_backlog > 0 {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            let full = saturated.notified();
            tokio::pin!(full);
            for i in 0..128 {
                let command = HostCommand::TeamPrompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: format!("pending steer {i}"),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                    wake: false,
                };
                tokio::select! {
                    biased;
                    _ = &mut full => return,
                    result = command_tx.send(command) => result.unwrap(),
                }
            }
            full.await;
        })
        .await
        .expect("the provider control queue is actually full");
    }

    let escape_at = std::time::Instant::now();
    interrupt.request();
    tokio::time::timeout(
        Duration::from_millis(250),
        priority_tx.send(HostCommand::Interrupt { session_id }),
    )
    .await
    .expect("Escape is not blocked by the command backlog")
    .unwrap();

    let dropped_promptly = tokio::time::timeout(Duration::from_millis(250), dropped.notified())
        .await
        .is_ok();
    let cancelled_after = escape_at.elapsed();

    let mut boundary_at = None;
    let mut saw_turn_completed = false;
    let mut saw_failed_prompt = false;
    while boundary_at.is_none() {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("a silent provider still reaches a terminal boundary")
            .expect("session remains open");
        match &event.kind {
            SessionEventKind::Message {
                message_id: event_message_id,
                status: MessageStatus::Failed,
                ..
            } if *event_message_id == message_id => saw_failed_prompt = true,
            SessionEventKind::TurnCompleted {
                message_id: event_message_id,
                error: Some(error),
                final_text,
                ..
            } if *event_message_id == message_id => {
                assert_eq!(error, "turn interrupted");
                assert!(
                    final_text.is_empty(),
                    "an interrupted silent turn has no final text to report"
                );
                saw_turn_completed = true;
                if control_backlog > 0 {
                    // Queued wakes may immediately open another turn instead of idling.
                    boundary_at = Some(std::time::Instant::now());
                }
            }
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                detail: Some(detail),
                ..
            } if detail == "Interrupted" => {
                assert!(
                    saw_turn_completed,
                    "Ready must still follow TurnCompleted: the terminal ordering \
                     is not what this test relaxes"
                );
                boundary_at = Some(std::time::Instant::now());
            }
            _ => {}
        }
    }
    let waited = boundary_at.expect("terminal boundary observed") - escape_at;

    assert!(
        saw_failed_prompt,
        "the interrupted prompt must still be marked failed"
    );
    assert_eq!(
        cleanup_calls.load(Ordering::Acquire),
        1,
        "provider cleanup still runs exactly once before the boundary"
    );

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
    eprintln!(
        "interrupt cancellation observed after {cancelled_after:?}; terminal after {waited:?}"
    );
    assert!(
        dropped_promptly,
        "the running turn must actually be dropped promptly"
    );
    assert!(
        waited < ESCAPE_BOUND,
        "a turn that produced nothing must not pay the cooperative grace before \
         reaching a terminal boundary: waited {waited:?}"
    );
}

/// The forwarder between the coordinator's broadcast and the actor's channel is
/// the one place child activity can be reordered or dropped.
///
/// Failure mode: the hop reorders activity against itself or loses it, so the
/// durable sequence the actor writes -- and every replay taken from that
/// journal -- differs from what the coordinator emitted, or a child's later
/// state is recorded before its earlier one.
async fn forwarding_coordinator(
    root: Uuid,
) -> (
    crate::session_store::postgres::testing::ScratchDatabase,
    SubagentCoordinator,
    Arc<crate::session_store::postgres::PostgresSessionStore>,
) {
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let launch = LaunchSession {
        request_id: root,
        cwd: PathBuf::from("/tmp"),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: None,
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: crate::PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        "/tmp",
        root,
        launch,
        1,
        Arc::new(HungProviderExecutor),
        store.clone(),
    )
    .unwrap();
    (scratch, coordinator, store)
}

#[tokio::test]
async fn forwarded_child_activity_keeps_the_coordinator_order() {
    let (activity_tx, activity_rx) = broadcast::channel(8);
    let (forwarded_tx, mut forwarded_rx) = mpsc::channel(8);
    let root = Uuid::new_v4();
    let (scratch, coordinator, _) = forwarding_coordinator(root).await;
    let forwarder = tokio::spawn(forward_child_activity(
        activity_rx,
        forwarded_tx,
        None,
        coordinator,
        root,
        HashMap::new(),
    ));
    let children: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
    for child in &children {
        activity_tx
            .send(SubagentActivity::Started {
                agent: watched_child(*child),
            })
            .unwrap();
    }
    for (index, child) in children.iter().enumerate() {
        let activity = forwarded_rx.recv().await.expect("every activity arrives");
        let SubagentActivity::Started { agent } = activity else {
            panic!("the activity has to survive the hop unchanged");
        };
        assert_eq!(agent.session_id, *child, "activity {index} kept its order");
    }
    // The coordinator going away ends the forwarder rather than leaving it
    // waiting on a source that can never speak again.
    drop(activity_tx);
    forwarder.await.unwrap();
    scratch.discard().await;
}

// Failure mode (seen live): one broadcast lag sent the forwarder into roster
// recovery, a descendant the store knew but the coordinator never tracked made
// every recovery page fail, and the retry loop never returned to live
// activity. Every child that then finished a resumed turn stayed Running in the
// parent journal and the TUI team panel.
#[tokio::test]
async fn child_activity_after_a_lag_survives_an_untracked_descendant() {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let (scratch, coordinator, store) = forwarding_coordinator(root).await;
    crate::SessionStore::create_session(store.as_ref(), root)
        .await
        .unwrap();
    store
        .register_child_session(root, Uuid::new_v4())
        .await
        .unwrap();
    let (activity_tx, activity_rx) = broadcast::channel(1);
    let (forwarded_tx, mut forwarded_rx) = mpsc::channel(8);
    for _ in 0..3 {
        activity_tx
            .send(SubagentActivity::Started {
                agent: watched_child(Uuid::new_v4()),
            })
            .unwrap();
    }
    let forwarder = tokio::spawn(forward_child_activity(
        activity_rx,
        forwarded_tx,
        None,
        coordinator,
        root,
        HashMap::new(),
    ));
    activity_tx
        .send(SubagentActivity::SessionEvent {
            parent_session_id: root,
            task_name: "/root/resumed".to_string(),
            event: SessionEvent::new(
                child,
                1,
                SessionEventKind::StatusChanged {
                    lifecycle: None,
                    status: SessionStatus::Ready,
                    detail: None,
                },
            ),
        })
        .unwrap();
    let ready = tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(activity) = forwarded_rx.recv().await {
            if let SubagentActivity::SessionEvent { event, .. } = activity
                && event.session_id == child
            {
                return event;
            }
        }
        panic!("forwarder ended before the child's completion arrived");
    })
    .await
    .expect("live child activity resumes after lag recovery");
    assert!(matches!(
        ready.kind,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            ..
        }
    ));
    drop(activity_tx);
    forwarder.await.unwrap();
    scratch.discard().await;
}

// Startup recovery used to replay only sixteen events per quiet child. With
// no periodic sweep left, the final report could then remain missing forever.
#[tokio::test]
async fn forwarded_quiet_child_recovery_drains_past_one_page_to_final_report() {
    quiet_child_recovery(false).await;
}

// A gap can fail before the coordinator knows the child. Keep its watermark,
// continue forwarding live activity, then repair without needing a successor.
#[tokio::test]
async fn forwarded_child_gap_failure_retries_while_live_activity_continues() {
    quiet_child_recovery(true).await;
}

async fn quiet_child_recovery(retry_gap: bool) {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let (scratch, coordinator, store) = forwarding_coordinator(root).await;
    store.create_session(root).await.unwrap();
    store.register_child_session(root, child).await.unwrap();
    for sequence in 0..40 {
        store
            .append(SessionEvent::new(
                child,
                0,
                SessionEventKind::Error {
                    message: format!("earlier event {sequence}"),
                },
            ))
            .await
            .unwrap();
    }
    let message_id = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::Assistant,
                text: "quiet final report".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    let ready = store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                lifecycle: Some(SubagentLifecycle::Ready),
                detail: None,
            },
        ))
        .await
        .unwrap();
    let mut agent = watched_child(child);
    agent.parent_session_id = root;
    agent.status = SubagentStatus::Ready;
    let registration = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Updated,
            agent,
            event: None,
        },
    );
    if !retry_gap {
        coordinator
            .restore_from_events(std::slice::from_ref(&registration))
            .await
            .unwrap();
        assert_eq!(
            coordinator
                .get(child)
                .await
                .unwrap()
                .source
                .unwrap()
                .child_sequence,
            ready.sequence
        );
    }
    let (activity_tx, activity_rx) = broadcast::channel(8);
    let (forwarded_tx, mut forwarded_rx) = mpsc::channel(8);
    let marker = Uuid::new_v4();
    if retry_gap {
        activity_tx
            .send(SubagentActivity::SessionEvent {
                parent_session_id: root,
                task_name: "/root/worker".into(),
                event: ready.clone(),
            })
            .unwrap();
        activity_tx
            .send(SubagentActivity::Started {
                agent: watched_child(marker),
            })
            .unwrap();
    }
    let forwarder = tokio::spawn(forward_child_activity(
        activity_rx,
        forwarded_tx,
        None,
        coordinator.clone(),
        root,
        HashMap::new(),
    ));
    if retry_gap {
        let live = tokio::time::timeout(EVENT_TIMEOUT, forwarded_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(live, SubagentActivity::Started { agent } if agent.session_id == marker));
        coordinator
            .restore_from_events(std::slice::from_ref(&registration))
            .await
            .unwrap();
    }
    let (sequences, saw_report) = tokio::time::timeout(EVENT_TIMEOUT, async {
        let mut sequences = Vec::new();
        let mut saw_report = false;
        while let Some(activity) = forwarded_rx.recv().await {
            if let SubagentActivity::SessionEvent { event, .. } = activity {
                saw_report |= matches!(event.kind, SessionEventKind::Message { message_id: id, .. } if id == message_id);
                sequences.push(event.sequence);
                if event.sequence == ready.sequence {
                    return (sequences, saw_report);
                }
            }
        }
        panic!("quiet child's final report was not recovered");
    }).await.expect("recovery drains quiet backlog without a later live event");
    assert!(saw_report);
    assert_eq!(sequences, (1..=ready.sequence).collect::<Vec<_>>());
    drop(activity_tx);
    forwarder.await.unwrap();
    scratch.discard().await;
}

// A nested actor receives its own child's lifecycle, never sibling or
// grandchild activity from the shared coordinator's broadcast.
#[tokio::test]
async fn forwarded_nested_child_activity_preserves_lifecycle_and_parent_boundary() {
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    let (activity_tx, activity_rx) = broadcast::channel(32);
    let (forwarded_tx, mut forwarded_rx) = mpsc::channel(16);
    let (scratch, coordinator, _) = forwarding_coordinator(parent).await;
    let forwarder = tokio::spawn(forward_child_activity(
        activity_rx,
        forwarded_tx,
        Some(parent),
        coordinator,
        parent,
        HashMap::new(),
    ));
    let mut agent = watched_child(child);
    agent.parent_session_id = parent;
    for status in [
        SubagentStatus::Running,
        SubagentStatus::Ready,
        SubagentStatus::Running,
        SubagentStatus::WaitingForApproval,
        SubagentStatus::Stopped,
        SubagentStatus::Failed,
    ] {
        let mut unrelated = agent.clone();
        unrelated.parent_session_id = child;
        activity_tx
            .send(SubagentActivity::Started { agent: unrelated })
            .unwrap();
        agent.status = status;
        activity_tx
            .send(SubagentActivity::SessionEvent {
                parent_session_id: parent,
                task_name: agent.task_name.clone(),
                event: SessionEvent::new(
                    child,
                    1,
                    SessionEventKind::StatusChanged {
                        lifecycle: None,
                        status: SessionStatus::Ready,
                        detail: None,
                    },
                ),
            })
            .unwrap();
        activity_tx
            .send(SubagentActivity::Completed {
                agent: agent.clone(),
            })
            .unwrap();
    }
    drop(activity_tx);
    let mut lives = Vec::new();
    while let Some(activity) = forwarded_rx.recv().await {
        match activity {
            SubagentActivity::SessionEvent {
                parent_session_id, ..
            } => assert_eq!(parent_session_id, parent),
            SubagentActivity::Completed { agent } => {
                assert_eq!(agent.parent_session_id, parent);
                lives.push(subject_life(agent.lifecycle()));
            }
            _ => panic!("out-of-role activity must not cross into the actor"),
        }
    }
    forwarder.await.unwrap();
    scratch.discard().await;
    assert_eq!(
        lives,
        vec![
            SubjectLife::Live,
            SubjectLife::Parked,
            SubjectLife::Live,
            SubjectLife::Parked,
            SubjectLife::Exited,
            SubjectLife::Exited
        ]
    );
}

fn watched_child(session_id: Uuid) -> crate::SubagentSnapshot {
    crate::SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id,
        parent_session_id: Uuid::new_v4(),
        task_name: "/root/worker".to_string(),
        status: crate::SubagentStatus::Running,
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/tmp"),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        detail: None,
        final_text: None,
        usage: Default::default(),
        interrupted_by: None,
    }
}

/// The watcher set for tests that drive `record_subagent_activity` directly.
fn test_watches(session_id: Uuid) -> crate::watch::Watches {
    let (events, _events_rx) = mpsc::channel(8);
    crate::watch::Watches::new(
        crate::native_process::ProcessManager::default(),
        events,
        session_id,
    )
}

/// Blocks its turn in `wait_agent`, the way an orchestrator waits on children.
struct WaitingParentExecutor {
    turn_started: Arc<Notify>,
    waited: Arc<std::sync::Mutex<Option<(Duration, serde_json::Value)>>>,
    wait_returned: Arc<Notify>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for WaitingParentExecutor {
    fn uses_native_harness(&self, _provider: CodingProvider) -> bool {
        true
    }

    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.turn_started.notify_one();
        let started = std::time::Instant::now();
        let result = turn
            .agent_tools
            .call("wait_agent", json!({ "timeout_ms": 1_800_000 }))
            .await?;
        *self.waited.lock().unwrap() = Some((started.elapsed(), result));
        self.wait_returned.notify_one();
        let mut controls = controls.expect("active turn has controls");
        while let Some(control) = controls.recv().await {
            match control {
                AgentTurnControl::Steer { admission, ack, .. } => {
                    assert!(admission.accept());
                    let _ = ack.send(Ok(()));
                }
                AgentTurnControl::Interrupt => break,
                _ => {}
            }
        }
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: String::new(),
        })
    }
}

#[tokio::test]
async fn a_human_steer_ends_a_blocking_wait_agent() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let turn_started = Arc::new(Notify::new());
    let wait_returned = Arc::new(Notify::new());
    let waited = Arc::new(std::sync::Mutex::new(None));
    let executor = Arc::new(WaitingParentExecutor {
        turn_started: Arc::clone(&turn_started),
        waited: Arc::clone(&waited),
        wait_returned: Arc::clone(&wait_returned),
    });
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::OpenRouter,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "wait for the team".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("turn starts");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "status?".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), wait_returned.notified())
        .await
        .expect("the steer ends the wait instead of waiting out the timeout");
    let (elapsed, result) = waited.lock().unwrap().take().unwrap();
    assert_eq!(result["reason"], "input_pending", "{result}");
    assert!(elapsed < Duration::from_secs(4));
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor).await;
    scratch.discard().await;
}

/// Runs each turn until it is interrupted.
struct InterruptibleExecutor {
    turn_started: Arc<Notify>,
    turn_dropped: Arc<Notify>,
    cleanup_started: Arc<Notify>,
    release_cleanup: Arc<Notify>,
    cleanup_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for InterruptibleExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let _drop = DropNotify(Arc::clone(&self.turn_dropped));
        self.turn_started.notify_one();
        let _ = controls;
        std::future::pending().await
    }

    async fn stop_session(&self, _session_id: Uuid) -> Result<()> {
        if self.cleanup_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            self.cleanup_started.notify_one();
            self.release_cleanup.notified().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn followup_after_interrupt_starts_another_turn() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(256);
    let turn_started = Arc::new(Notify::new());
    let turn_dropped = Arc::new(Notify::new());
    let cleanup_started = Arc::new(Notify::new());
    let release_cleanup = Arc::new(Notify::new());
    let executor = Arc::new(InterruptibleExecutor {
        turn_started: Arc::clone(&turn_started),
        turn_dropped: Arc::clone(&turn_dropped),
        cleanup_started: Arc::clone(&cleanup_started),
        release_cleanup: Arc::clone(&release_cleanup),
        cleanup_calls: AtomicUsize::new(0),
    });
    let actor_executor = Arc::clone(&executor);
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::OpenRouter,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                actor_executor,
                store,
            )
            .await
        }
    });
    let team_prompt = |text: &str| HostCommand::TeamPrompt {
        session_id,
        message_id: Uuid::new_v4(),
        text: text.to_string(),
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Steer,
        wake: false,
    };
    command_tx.send(team_prompt("first task")).await.unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("the first task runs");
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, cleanup_started.notified())
        .await
        .expect("interruption enters cleanup");
    tokio::time::timeout(Duration::from_secs(5), turn_dropped.notified())
        .await
        .expect("the old execute future is dropped before the follow-up");
    assert_eq!(executor.cleanup_calls.load(Ordering::Acquire), 1);
    command_tx
        .send(team_prompt("background wake"))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), turn_started.notified())
            .await
            .is_err(),
        "the follow-up cannot execute while cleanup is blocked"
    );
    release_cleanup.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("the interrupting parent's follow-up starts a turn");
    assert_eq!(executor.cleanup_calls.load(Ordering::Acquire), 1);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor).await;
    scratch.discard().await;
}

#[tokio::test]
async fn a_held_loop_step_interrupts_its_turn_and_names_the_step() {
    // A step that never returns holds the whole actor; only ending the turn
    // released it, after a human waited 24 minutes to press Escape.
    let step = ActorStep::default();
    let interrupt = SessionInterrupt::default();
    let turn = tokio::spawn(std::future::pending::<()>());
    interrupt.install(turn.abort_handle());
    step.state().running = Some(("child_activity", Instant::now()));
    tokio::time::timeout(
        EVENT_TIMEOUT,
        guard_actor_steps(
            Uuid::new_v4(),
            step.clone(),
            interrupt.clone(),
            Duration::from_millis(50),
            Duration::from_millis(10),
        ),
    )
    .await
    .expect("the guard ends a held step's turn");
    assert!(turn.await.unwrap_err().is_cancelled());
    assert!(interrupt.requested());
    assert!(
        interrupt.settle(),
        "a watchdog cancellation is internal recovery"
    );
    let stalled = step.state().stalled.take();
    assert!(stalled.is_some_and(|message| message.contains("`child_activity`")));
}

// A harness fault must continue the active goal; only a real stop may pause it.
// Exercise the actor and durable goal, not just the interrupt flag.
#[tokio::test]
async fn watchdog_recovery_continues_goals_but_human_stop_still_pauses() {
    for recoveries in [1, 3] {
        let root = tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::GoalUpdated {
                    goal: SessionGoal::new("Finish saved work".into(), None),
                },
            ))
            .await
            .unwrap();
        let (command_tx, command_rx) = mpsc::channel(8);
        let (_priority_tx, priority_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let interrupt = SessionInterrupt::default();
        let actor = tokio::spawn({
            let cwd = root.path().to_path_buf();
            let store = store.clone();
            let interrupt = interrupt.clone();
            let writer = SessionWriterLease::acquire(cwd.join("session.lock")).unwrap();
            async move {
                run_agent_session_with_priority_commands(
                    &cwd,
                    session_id,
                    LaunchSession {
                        request_id: Uuid::new_v4(),
                        cwd: cwd.clone(),
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: None,
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    priority_rx,
                    interrupt,
                    event_tx,
                    Arc::new(HungProviderExecutor),
                    store,
                    writer,
                    Vec::new(),
                )
                .await
            }
        });
        for attempt in 0..=recoveries {
            if attempt == 3 {
                break;
            }
            tokio::time::timeout(EVENT_TIMEOUT, async {
                while let Some(event) = event_rx.recv().await {
                    if matches!(event.kind, SessionEventKind::TurnStarted { .. }) {
                        return;
                    }
                }
                panic!("actor ended before continuation");
            })
            .await
            .expect("active goal starts or continues automatically");
            assert_eq!(
                store.state(session_id).await.unwrap().goal.unwrap().status,
                GoalStatus::Active
            );
            if attempt < recoveries {
                interrupt.request_recovery();
            }
        }
        if recoveries == 1 {
            interrupt.request();
        }
        let expected = if recoveries == 3 {
            GoalStatus::Blocked
        } else {
            GoalStatus::Paused
        };
        tokio::time::timeout(EVENT_TIMEOUT, async {
            while let Some(event) = event_rx.recv().await {
                if matches!(
                    event.kind,
                    SessionEventKind::StatusChanged {
                        status: SessionStatus::Ready,
                        ..
                    }
                ) && store.state(session_id).await.unwrap().goal.unwrap().status == expected
                {
                    return;
                }
            }
            panic!("actor ended without settling its goal");
        })
        .await
        .expect("human stop pauses; three failed recoveries report a blocker");
        let history = store.read(session_id).await.unwrap();
        if recoveries == 3 {
            assert!(
                !history.iter().any(|event| matches!(&event.kind,
                SessionEventKind::GoalUpdated { goal } if goal.status == GoalStatus::Paused)),
                "watchdog recovery must never fabricate a user pause"
            );
        }
        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, actor)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        scratch.discard().await;
    }
}

#[test]
fn watchdog_recovery_never_replaces_human_cancellation() {
    for human_first in [true, false] {
        for flush in [true, false] {
            let interrupt = SessionInterrupt::default();
            if !human_first {
                interrupt.request_recovery();
            }
            if flush {
                interrupt.request_pending_input();
            } else {
                interrupt.request();
            }
            if human_first {
                interrupt.request_recovery();
            }
            assert!(!interrupt.settle(), "human intent wins in either order");
        }
    }
}

#[tokio::test]
async fn stop_holds_waiting_internal_input_until_later_input() {
    // Escape must not reopen a turn for a report that was already waiting:
    // that restart compacted a large context the moment a human pressed it.
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let turn_started = Arc::new(Notify::new());
    let turn_dropped = Arc::new(Notify::new());
    let cleanup_started = Arc::new(Notify::new());
    let release_cleanup = Arc::new(Notify::new());
    let executor = Arc::new(InterruptibleExecutor {
        turn_started: Arc::clone(&turn_started),
        turn_dropped: Arc::clone(&turn_dropped),
        cleanup_started: Arc::clone(&cleanup_started),
        release_cleanup: Arc::clone(&release_cleanup),
        cleanup_calls: AtomicUsize::new(0),
    });
    let actor = tokio::spawn({
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::OpenRouter,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    let team_prompt =
        |message_id: Uuid, text: &str, delivery: PromptDelivery| HostCommand::TeamPrompt {
            session_id,
            message_id,
            text: text.to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery,
            wake: false,
        };
    command_tx
        .send(team_prompt(
            Uuid::new_v4(),
            "first task",
            PromptDelivery::Steer,
        ))
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("the first task runs");
    let waiting = Uuid::new_v4();
    command_tx
        .send(team_prompt(
            waiting,
            "waiting report",
            PromptDelivery::Queue,
        ))
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = event_rx.recv().await {
            if matches!(event.kind, SessionEventKind::Message {
                message_id,
                status: MessageStatus::Queued,
                ..
            } if message_id == waiting)
            {
                return;
            }
        }
    })
    .await
    .expect("the report waits behind the running turn");
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, cleanup_started.notified())
        .await
        .expect("interruption enters cleanup");
    release_cleanup.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, turn_dropped.notified())
        .await
        .expect("the stopped turn ends");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), turn_started.notified())
            .await
            .is_err(),
        "a report waiting at the stop does not open another turn"
    );
    command_tx
        .send(team_prompt(
            Uuid::new_v4(),
            "later wake",
            PromptDelivery::Steer,
        ))
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
        .await
        .expect("input sent after the stop starts a turn");
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor).await;
    scratch.discard().await;
}

#[tokio::test]
async fn escape_keeps_a_prompt_the_model_already_acted_on_delivered() {
    // Escape ending a long turn must not re-mark its opening prompt failed once
    // the model has acted on it: that resurfaced hours-old delivered messages
    // as if they had never been sent. Before any output, failed still means
    // the prompt can be sent again.
    for (emit_output, expected) in [
        (true, MessageStatus::Complete),
        (false, MessageStatus::Failed),
    ] {
        let root = tempdir().unwrap();
        let journal_path = root.path().join("session.lock");
        let session_id = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(session_id).await.unwrap();
        let (command_tx, command_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let turn_started = Arc::new(Notify::new());
        let executor = Arc::new(HoldingSteerExecutor {
            turns: Arc::new(Mutex::new(Vec::new())),
            turn_started: Arc::clone(&turn_started),
            steer_seen: Arc::new(Notify::new()),
            native: true,
            emit_output,
        });
        let actor_store = Arc::clone(&store);
        let actor = tokio::spawn(async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                actor_store,
            )
            .await
        });
        let prompt_id = Uuid::new_v4();
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id: prompt_id,
                text: "first".to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Steer,
            })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, turn_started.notified())
            .await
            .expect("turn starts");
        if emit_output {
            tokio::time::timeout(EVENT_TIMEOUT, async {
                while let Some(event) = event_rx.recv().await {
                    if matches!(
                        &event.kind,
                        SessionEventKind::MessageDelta { delta, .. } if !delta.is_empty()
                    ) || matches!(
                        &event.kind,
                        SessionEventKind::Message { actor: EventActor::Assistant, text, .. }
                            if !text.is_empty()
                    ) {
                        break;
                    }
                }
            })
            .await
            .expect("model output is recorded before Escape");
        }
        command_tx
            .send(HostCommand::Interrupt { session_id })
            .await
            .unwrap();
        let status = tokio::time::timeout(EVENT_TIMEOUT, async {
            let mut status = None;
            while let Some(event) = event_rx.recv().await {
                match event.kind {
                    SessionEventKind::Message {
                        message_id,
                        status: next,
                        ..
                    } if message_id == prompt_id => status = Some(next),
                    SessionEventKind::TurnCompleted { message_id, .. }
                        if message_id == prompt_id =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            status
        })
        .await
        .expect("interrupted turn completes");
        assert_eq!(status, Some(expected), "emit_output={emit_output}");
        command_tx
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), actor).await;
        scratch.discard().await;
    }
}

/// Hits an hour-long usage limit on one provider and succeeds on any other.
struct LimitedProviderExecutor {
    limited: CodingProvider,
    runs: Arc<Mutex<Vec<CodingProvider>>>,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for LimitedProviderExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        self.runs.lock().unwrap().push(turn.provider);
        if turn.provider == self.limited {
            return Err(anyhow::anyhow!(
                "You've hit your usage limit. Provider-reported retry delay: 3600 seconds."
            ));
        }
        Ok(AgentTurnResult {
            provider_session_id: Some("provider-session".to_string()),
            final_text: "finished on the fallback route".to_string(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_usage_limit_continues_the_turn_on_the_next_fallback_route() {
    assert_usage_limit_fallback(CodingProvider::Codex, CodingProvider::Claude).await;
    assert_usage_limit_fallback(CodingProvider::Claude, CodingProvider::Codex).await;
}

async fn assert_usage_limit_fallback(first: CodingProvider, next: CodingProvider) {
    // With a chain configured, an hour-long limit on the first route must not
    // stop the session: the same turn continues on the next route at once.
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let runs = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(LimitedProviderExecutor {
        limited: first,
        runs: Arc::clone(&runs),
    });
    let capabilities = crate::SessionCapabilities {
        model_fallback: vec![
            crate::ModelRoute::parse(first.catalog_backend()).unwrap(),
            crate::ModelRoute::parse(next.catalog_backend()).unwrap(),
        ],
        ..Default::default()
    };
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: first,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("finish this task".to_string()),
                    capabilities,
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    let mut fell_back = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = event_rx.recv().await {
            match event.kind {
                SessionEventKind::ProviderEvent { kind, .. } if kind == "model_fallback" => {
                    fell_back = true;
                }
                SessionEventKind::TurnCompleted { error: None, .. } => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn finishes on the fallback route without waiting for the reset");
    assert!(fell_back, "the switch is journaled");
    assert_eq!(*runs.lock().unwrap(), vec![first, next]);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[test]
fn team_broadcast_recovery_tracks_only_unfinished_receipts() {
    let session = Uuid::new_v4();
    let sent = Uuid::new_v4();
    let complete = Uuid::new_v4();
    let recipient_ids = vec![Uuid::new_v4(), Uuid::new_v4()];
    let event = |sequence, message_id, acknowledged| {
        SessionEvent::new(
            session,
            sequence,
            SessionEventKind::TeamBroadcastUpdated {
                message_id,
                text: "check in".into(),
                recipient_ids: recipient_ids.clone(),
                acknowledged,
                steered: false,
            },
        )
    };
    let mut steer = event(5, Uuid::new_v4(), 0);
    if let SessionEventKind::TeamBroadcastUpdated { steered, .. } = &mut steer.kind {
        *steered = true;
    }
    let pending = recover_team_broadcasts(&[
        event(1, sent, 0),
        event(2, complete, 0),
        event(3, sent, 1),
        event(4, complete, 2),
        steer,
    ]);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[&sent].acknowledged, 1);
    assert_eq!(pending[&sent].recipient_ids, recipient_ids);
}

#[test]
fn team_ack_count_excludes_queued_historical_members_and_admitted_recipients() {
    let [acknowledged, admitted, historical] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let delivery = |recipient_id, state| crate::RecipientDelivery {
        workspace_id: Uuid::nil(),
        sequence: 1,
        recipient_id,
        mode: crate::DeliveryMode::NextTurn,
        state,
        attempts: 0,
        last_attempt: None,
    };
    let deliveries = vec![
        delivery(acknowledged, crate::DeliveryState::Acknowledged),
        delivery(admitted, crate::DeliveryState::Admitted),
        delivery(historical, crate::DeliveryState::Acknowledged),
    ];
    assert_eq!(
        acknowledged_team_recipients(&[acknowledged, admitted], &deliveries),
        1
    );
}

#[tokio::test]
async fn native_context_checkpoint_requires_exact_replay() {
    use borg_provider::provider::ModelMessage;
    let provider = CodingProvider::OpenRouter;
    let prefix = crate::NativeRequestPrefix {
        provider,
        model: "test".into(),
        system_prompt: "system".into(),
        tools: Vec::new(),
        prompt_cache_key: "cache".into(),
    };
    let message = ModelMessage::assistant(Some("settled".into()), None, None, Vec::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    crate::native_harness::record_context_checkpoint(
        &tx,
        provider,
        &prefix,
        &[
            ModelMessage::System {
                content: "system".into(),
            },
            message.clone(),
        ],
        Some(189_910),
    )
    .await
    .unwrap();
    let id = Uuid::new_v4();
    let mut events = vec![
        SessionEvent::new(
            id,
            1,
            SessionEventKind::ProviderEvent {
                provider,
                kind: "native_request_prefix".into(),
                payload: serde_json::to_value(&prefix).unwrap(),
            },
        ),
        SessionEvent::new(
            id,
            2,
            SessionEventKind::ProviderEvent {
                provider,
                kind: "native_model_message".into(),
                payload: serde_json::to_value(&message).unwrap(),
            },
        ),
        SessionEvent::new(id, 3, rx.recv().await.unwrap()),
    ];
    assert_eq!(
        events[2].kind.persistence(),
        crate::session_store::EventPersistence::Durable
    );
    assert!(events[2].kind.is_context_relevant());
    assert_eq!(
        restored_native_context_tokens(&events, provider),
        Some(189_910)
    );
    events.push(SessionEvent::new(
        id,
        4,
        SessionEventKind::ProviderEvent {
            provider,
            kind: "native_model_message".into(),
            payload: serde_json::to_value(ModelMessage::user("changed replay")).unwrap(),
        },
    ));
    assert!(restored_native_context_tokens(&events, provider).unwrap() > 189_910);
    events[1].kind = SessionEventKind::ProviderEvent {
        provider,
        kind: "native_model_message".into(),
        payload: serde_json::to_value(ModelMessage::assistant(
            Some("rewritten".into()),
            None,
            None,
            Vec::new(),
        ))
        .unwrap(),
    };
    assert_eq!(restored_native_context_tokens(&events, provider), None);
    events.pop();
    events.push(SessionEvent::new(id, 4, SessionEventKind::ContextCleared));
    assert_eq!(restored_native_context_tokens(&events, provider), None);
    events.truncate(2);
    assert_eq!(restored_native_context_tokens(&events, provider), None);
}

#[tokio::test]
async fn native_context_checkpoint_reaches_resumed_turn_after_interruption() {
    let root = tempdir().unwrap();
    let journal_path = root.path().join("session.lock");
    let session_id = Uuid::new_v4();
    let previous_id = Uuid::new_v4();
    let next_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let prefix = crate::NativeRequestPrefix {
        provider: CodingProvider::Codex,
        model: "test".into(),
        system_prompt: "system".into(),
        tools: vec![borg_provider::provider::ModelToolDefinition {
            name: "read_file".into(),
            description: "read".into(),
            input_schema: serde_json::from_str(
                r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
            )
            .unwrap(),
        }],
        prompt_cache_key: "cache".into(),
    };
    use borg_provider::provider::ModelMessage;
    let mut body = ModelMessage::assistant(
        None,
        None,
        None,
        vec![borg_provider::provider::ModelToolCall::function(
            "call".into(),
            "read_file".into(),
            "{}".into(),
        )],
    );
    if let ModelMessage::Assistant { provider_state, .. } = &mut body {
        *provider_state = Some(borg_core::ModelProviderState::OpenAiResponses {
            output: vec![
                serde_json::from_str(
                    r#"{"type":"reasoning","encrypted_content":"opaque","summary":[]}"#,
                )
                .unwrap(),
            ],
            account_identity: None,
            request_model: None,
            request_effort: None,
            effective_effort: None,
        });
    }
    let suffix = ModelMessage::Tool {
        tool_call_id: "call".into(),
        content: "trailing result".repeat(100),
        attachments: Vec::new(),
    };
    let suffix_tokens =
        crate::native_harness::estimated_messages_tokens(std::slice::from_ref(&suffix));
    let (tx, mut rx) = mpsc::channel(2);
    crate::native_harness::record_context_checkpoint(
        &tx,
        CodingProvider::Codex,
        &prefix,
        &[
            ModelMessage::System {
                content: "system".into(),
            },
            body.clone(),
        ],
        Some(189_910),
    )
    .await
    .unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("test".into()),
            effort: Some("max".into()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::TurnStarted {
            message_id: previous_id,
            provider: CodingProvider::Codex,
            model: Some("test".into()),
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "native_request_prefix".into(),
            payload: serde_json::to_value(prefix).unwrap(),
        },
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "native_model_message".into(),
            payload: serde_json::to_value(body).unwrap(),
        },
        rx.recv().await.unwrap(),
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "native_model_message".into(),
            payload: serde_json::to_value(suffix).unwrap(),
        },
        SessionEventKind::TurnCompleted {
            message_id: previous_id,
            provider_session_id: None,
            final_text: String::new(),
            error: Some("turn interrupted".into()),
        },
        SessionEventKind::StatusChanged {
            lifecycle: None,
            status: SessionStatus::Ready,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let expected = restored_native_context_tokens(
        &store.recovery(session_id).await.unwrap().context_events,
        CodingProvider::Codex,
    )
    .unwrap();
    assert_eq!(expected, 189_910 + suffix_tokens);
    struct Capture {
        seen: Arc<Mutex<Vec<Option<u64>>>>,
        called: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for Capture {
        fn uses_native_harness(&self, _provider: CodingProvider) -> bool {
            true
        }

        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            self.seen
                .lock()
                .unwrap()
                .push(turn.prior_native_context_tokens);
            let usage = borg_provider::ProviderCallUsage {
                context_tokens: Some(190_000),
                context_window_tokens: Some(272_000),
                ..Default::default()
            };
            events
                .send(native_usage_event(&usage, Some(turn.message_id)))
                .await
                .unwrap();
            events
                .send(SessionEventKind::ContextWindowUpdated {
                    context_tokens: 287_909,
                    context_window_tokens: 272_000,
                })
                .await
                .unwrap();
            self.called.notify_one();
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "done".into(),
            })
        }
    }

    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(Capture {
        seen: Arc::clone(&seen),
        called: Arc::clone(&called),
    });
    let actor_store = Arc::clone(&store);
    let actor = tokio::spawn(async move {
        run_session_actor(
            &journal_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("test".to_string()),
                effort: Some("max".to_string()),
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                name: None,
                initial_prompt: None,
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: next_id,
            text: "continue after restart".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("resumed turn starts without compaction");
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: Uuid::new_v4(),
            text: "continue again".into(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .unwrap();
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();

    assert_eq!(*seen.lock().unwrap(), vec![Some(expected), Some(190_000)]);
    scratch.discard().await;
}

#[tokio::test]
async fn workspace_plan_rejects_stale_replacement_and_unassigns_without_deleting() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let binding = store.workspace_binding(session_id).await.unwrap().unwrap();
    let work_store = store.workspace_store().await.unwrap().unwrap();
    let actor = Uuid::new_v4();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "test",
            Uuid::new_v4(),
            "human",
            actor,
            "custom agent",
        )
        .await
        .unwrap();
    let mut plan = SessionWorkPlan {
        session_id,
        actor_id: actor,
        store: Arc::clone(&work_store),
        workspace_id: binding.workspace_id,
        participant_id: actor,
        observed_revision: None,
    };
    let (events, mut received) = mpsc::channel(32);
    let first = apply_model_todo_request(
        &mut journal,
        &events,
        session_id,
        &mut plan,
        SessionTodoToolRequest::Update {
            items: vec![TodoItemUpdate {
                id: None,
                content: "first".into(),
                status: PlanItemStatus::Pending,
            }],
            expected_revision: None,
        },
    )
    .await
    .unwrap();
    let director = Uuid::new_v4();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "test",
            Uuid::new_v4(),
            "human",
            director,
            "director",
        )
        .await
        .unwrap();
    let director_snapshot = work_store
        .work_items(binding.workspace_id, director, Some(director))
        .await
        .unwrap();
    work_store
        .update_work_plan(
            binding.workspace_id,
            director,
            director,
            "unrelated-director-work".into(),
            director_snapshot.revision,
            vec![crate::WorkPlanUpdate {
                id: None,
                content: "director only".into(),
                status: crate::WorkStatus::Pending,
            }],
        )
        .await
        .unwrap();
    assert_eq!(plan.snapshot().await.unwrap().revision, first.revision);
    let before_refresh = store.state(session_id).await.unwrap().latest_sequence;
    let mut refresh = WorkPlanRefresh::default();
    refresh.start(&journal, &plan, None);
    while refresh.is_pending() {
        let kind = refresh.next().await.unwrap();
        refresh
            .apply(kind, &mut journal, &events, &plan)
            .await
            .unwrap();
    }
    assert_eq!(
        store.state(session_id).await.unwrap().latest_sequence,
        before_refresh
    );
    // An unchanged revision must not reread session projections, migration
    // flags, or work payloads. Locks make any regression block deterministically
    // rather than relying on timing or shared server query counters.
    let authority = store.postgres_authority().expect("postgres test store");
    let mut locked = authority.pool.begin().await.unwrap();
    sqlx::query("lock table sessions, session_workspace_bindings, workspace_plan_migrations, workspace_work_items in access exclusive mode")
        .execute(&mut *locked).await.unwrap();
    for _ in 0..72 {
        refresh.start(&journal, &plan, None);
        let kind = tokio::time::timeout(Duration::from_secs(1), refresh.next())
            .await
            .expect("unchanged plan does not load projections")
            .unwrap();
        assert!(kind.is_none());
    }
    locked.rollback().await.unwrap();

    let assigned = work_store
        .update_work_plan(
            binding.workspace_id,
            director,
            actor,
            "director-add".into(),
            first.revision,
            vec![
                crate::WorkPlanUpdate {
                    id: Some(first.items[0].id),
                    content: "first".into(),
                    status: crate::WorkStatus::Pending,
                },
                crate::WorkPlanUpdate {
                    id: None,
                    content: "first".into(),
                    status: crate::WorkStatus::Blocked,
                },
            ],
        )
        .await
        .unwrap();
    assert!(
        apply_model_todo_request(
            &mut journal,
            &events,
            session_id,
            &mut plan,
            SessionTodoToolRequest::Update {
                items: Vec::new(),
                expected_revision: None
            }
        )
        .await
        .is_err()
    );
    assert_eq!(plan.snapshot().await.unwrap().items.len(), 2);
    let refreshed = apply_model_todo_request(
        &mut journal,
        &events,
        session_id,
        &mut plan,
        SessionTodoToolRequest::Get,
    )
    .await
    .unwrap();
    assert_eq!(refreshed.revision, assigned.revision);
    assert_eq!(refreshed.items[0].content, refreshed.items[1].content);
    assert_ne!(refreshed.items[0].id, refreshed.items[1].id);
    let same_titles = refreshed
        .items
        .iter()
        .map(|item| TodoItemUpdate {
            id: Some(item.id),
            content: item.content.clone(),
            status: item.status,
        })
        .collect();
    let retained = apply_model_todo_request(
        &mut journal,
        &events,
        session_id,
        &mut plan,
        SessionTodoToolRequest::Update {
            items: same_titles,
            expected_revision: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(retained.items.len(), 2);

    apply_model_todo_request(
        &mut journal,
        &events,
        session_id,
        &mut plan,
        SessionTodoToolRequest::Update {
            items: Vec::new(),
            expected_revision: None,
        },
    )
    .await
    .unwrap();
    assert!(plan.snapshot().await.unwrap().items.is_empty());
    let all = work_store
        .work_items(binding.workspace_id, actor, None)
        .await
        .unwrap();
    assert_eq!(all.items.len(), 3);
    assert_eq!(
        all.items
            .iter()
            .filter(|item| item.work.assignee_id.is_none())
            .count(),
        2
    );
    assert_eq!(
        all.items
            .iter()
            .filter(|item| item.work.assignee_id == Some(director))
            .count(),
        1
    );
    let state = store.state(session_id).await.unwrap();
    assert_eq!(state.plan_participant_id, Some(actor));
    assert!(state.todos.is_empty());
    while let Ok(event) = received.try_recv() {
        assert!(!matches!(event.kind, SessionEventKind::PlanUpdated { .. }));
        assert!(store.action(session_id, event.id).await.unwrap().is_none());
    }
    scratch.discard().await;
}

#[test]
fn projected_plans_survive_context_clear_and_reject_legacy_or_stale_replay() {
    let session_id = Uuid::new_v4();
    let participant_id = Uuid::new_v4();
    let item = PlanItem {
        id: Uuid::new_v4(),
        content: "shared".into(),
        status: PlanItemStatus::AwaitingReview,
    };
    let event = |sequence, kind| SessionEvent::new(session_id, sequence, kind);
    let mut state = SessionState::reduce(&[
        event(
            1,
            SessionEventKind::PlanProjected {
                participant_id,
                items: vec![item.clone()],
                workspace_revision: 10,
            },
        ),
        event(2, SessionEventKind::ContextCleared),
        event(3, SessionEventKind::PlanUpdated { items: Vec::new() }),
        event(
            4,
            SessionEventKind::PlanProjected {
                participant_id,
                items: Vec::new(),
                workspace_revision: 9,
            },
        ),
    ])
    .unwrap();
    assert_eq!(state.todos, vec![item]);
    assert_eq!(state.plan_participant_id, Some(participant_id));
    assert_eq!(state.plan_workspace_revision, Some(10));
    let replacement = Uuid::new_v4();
    state
        .apply(&event(
            5,
            SessionEventKind::PlanProjected {
                participant_id: replacement,
                items: Vec::new(),
                workspace_revision: 2,
            },
        ))
        .unwrap();
    assert_eq!(state.plan_participant_id, Some(replacement));
    assert_eq!(state.plan_workspace_revision, Some(2));
    assert!(state.todos.is_empty());
    let child = Uuid::new_v4();
    state
        .apply(&event(
            6,
            SessionEventKind::AgentPlanProjected {
                session_id: child,
                participant_id,
                items: Vec::new(),
                workspace_revision: 9,
            },
        ))
        .unwrap();
    state
        .apply(&event(
            7,
            SessionEventKind::AgentPlanProjected {
                session_id: child,
                participant_id: replacement,
                items: Vec::new(),
                workspace_revision: 2,
            },
        ))
        .unwrap();
    assert_eq!(state.agent_plans[&child].participant_id, replacement);
    assert_eq!(state.agent_plans[&child].workspace_revision, 2);
    assert!(
        !SessionEventKind::PlanProjected {
            participant_id,
            items: Vec::new(),
            workspace_revision: 10
        }
        .is_fork_inheritable()
    );
}

#[tokio::test]
async fn private_workspace_plan_migrates_once_and_refreshes_while_idle_across_restart() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let participant_id = Uuid::new_v4();
    let (scratch, store, _) = runtime_store(session_id).await;
    let item = PlanItem {
        id: Uuid::new_v4(),
        content: "legacy task".into(),
        status: PlanItemStatus::Pending,
    };
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().into(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::PlanUpdated { items: vec![item] },
        SessionEventKind::ContextCleared,
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let binding = store.workspace_binding(session_id).await.unwrap().unwrap();
    assert_ne!(participant_id, binding.participant_id);
    for first in [true, false] {
        let (commands, command_rx) = mpsc::channel(8);
        let (events, mut event_rx) = mpsc::channel(64);
        let mut capabilities = crate::SessionCapabilities {
            multiplayer: false,
            shared_work: false,
            ..Default::default()
        };
        if first {
            capabilities.runtime_workspace_identity = Some(crate::RuntimeWorkspaceIdentity {
                human_participant_id: Uuid::new_v4(),
                human_display_name: "human".into(),
                agent_participant_id: Some(participant_id),
                agent_display_name: None,
                workspace_name: None,
            });
        }
        let launch = LaunchSession {
            request_id: Uuid::new_v4(),
            cwd: root.path().into(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: Some(false),
            ultrafast: None,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            name: None,
            initial_prompt: None,
            capabilities,
            subagent_concurrency_limit: None,
            extension_skill_roots: Vec::new(),
            team_policy: None,
        };
        let actor_store = Arc::clone(&store);
        let lock = root.path().join("session.lock");
        let actor = tokio::spawn(async move {
            run_session_actor(
                &lock,
                session_id,
                launch,
                command_rx,
                events,
                Arc::new(LocalAgentTurnExecutor::default()),
                actor_store,
            )
            .await
        });
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = event_rx.recv().await.expect("actor ready event");
                if matches!(
                    event.kind,
                    SessionEventKind::StatusChanged {
                        status: SessionStatus::Ready,
                        ..
                    }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let state = store.state(session_id).await.unwrap();
        assert_eq!(state.plan_participant_id, Some(participant_id));
        assert_eq!(state.todos.len(), 1);
        let work_store = store.workspace_store().await.unwrap().unwrap();
        let snapshot = work_store
            .work_items(binding.workspace_id, participant_id, Some(participant_id))
            .await
            .unwrap();
        assert_eq!(snapshot.items.len(), 1);
        let status = if first {
            crate::WorkStatus::Blocked
        } else {
            crate::WorkStatus::AwaitingReview
        };
        work_store
            .update_work_plan(
                binding.workspace_id,
                participant_id,
                participant_id,
                Uuid::new_v4().to_string(),
                snapshot.revision,
                vec![crate::WorkPlanUpdate {
                    id: Some(snapshot.items[0].work.id),
                    content: "legacy task".into(),
                    status,
                }],
            )
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = event_rx.recv().await.expect("idle projection refresh");
                if matches!(&event.kind, SessionEventKind::PlanProjected { items, .. } if items.len()==1 && items[0].status==status) { break; }
            }
        }).await.unwrap();
        commands
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        let all = work_store
            .work_items(binding.workspace_id, participant_id, None)
            .await
            .unwrap();
        assert_eq!(all.items.len(), 1);
    }
    scratch.discard().await;
}

#[tokio::test]
async fn stopped_child_todo_edits_use_saved_participant_and_leave_director_plan_unchanged() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let binding = store.workspace_binding(session_id).await.unwrap().unwrap();
    let work_store = store.workspace_store().await.unwrap().unwrap();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "team",
            Uuid::new_v4(),
            "human",
            binding.participant_id,
            "director",
        )
        .await
        .unwrap();
    let child = Uuid::new_v4();
    let bound_child = Uuid::new_v4();
    let actual_child = Uuid::new_v4();
    store
        .create_session_in_workspace_as(child, binding.workspace_id, bound_child)
        .await
        .unwrap();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "team",
            Uuid::new_v4(),
            "human",
            actual_child,
            "child",
        )
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::PlanProjected {
                participant_id: actual_child,
                items: Vec::new(),
                workspace_revision: 0,
            },
        ))
        .await
        .unwrap();
    let mut plan = SessionWorkPlan {
        session_id,
        actor_id: binding.participant_id,
        store: Arc::clone(&work_store),
        workspace_id: binding.workspace_id,
        participant_id: binding.participant_id,
        observed_revision: None,
    };
    let (events, _received) = mpsc::channel(32);
    apply_todo_action(
        &mut journal,
        &events,
        session_id,
        &mut plan,
        TodoAction::Add {
            content: "director work".into(),
        },
    )
    .await
    .unwrap();
    apply_agent_todo_action(
        &mut journal,
        &events,
        session_id,
        &plan,
        child,
        TodoAction::Add {
            content: "child work".into(),
        },
    )
    .await
    .unwrap();
    let state = store.state(session_id).await.unwrap();
    assert_eq!(state.todos.len(), 1);
    assert_eq!(state.todos[0].content, "director work");
    let child_projection = &state.agent_plans[&child];
    assert_eq!(child_projection.participant_id, actual_child);
    assert_eq!(child_projection.items.len(), 1);
    assert!(
        work_store
            .work_items(
                binding.workspace_id,
                binding.participant_id,
                Some(bound_child)
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let recovered = SessionState::reduce(&store.read(session_id).await.unwrap()).unwrap();
    assert_eq!(recovered.agent_plans, state.agent_plans);
    let fork = Uuid::new_v4();
    store
        .fork_before(session_id, fork, state.latest_sequence + 1)
        .await
        .unwrap();
    let fork_state = store.state(fork).await.unwrap();
    assert!(fork_state.plan_participant_id.is_none());
    assert!(fork_state.plan_workspace_revision.is_none());
    assert!(fork_state.agent_plans.is_empty());
    assert!(fork_state.todos.is_empty());
    let fork_binding = store.workspace_binding(fork).await.unwrap().unwrap();
    assert_ne!(fork_binding.participant_id, binding.participant_id);
    assert!(
        work_store
            .work_items(
                binding.workspace_id,
                binding.participant_id,
                Some(fork_binding.participant_id)
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(plan.snapshot().await.unwrap().items.len(), 1);
    assert_eq!(store.state(session_id).await.unwrap().todos, state.todos);

    apply_agent_todo_action(
        &mut journal,
        &events,
        session_id,
        &plan,
        child,
        TodoAction::Clear,
    )
    .await
    .unwrap();
    let all = work_store
        .work_items(binding.workspace_id, binding.participant_id, None)
        .await
        .unwrap();
    assert_eq!(all.items.len(), 2);
    assert_eq!(
        all.items
            .iter()
            .filter(|item| item.work.assignee_id == Some(binding.participant_id))
            .count(),
        1
    );
    assert_eq!(
        all.items
            .iter()
            .filter(|item| item.work.assignee_id.is_none())
            .count(),
        1
    );
    let foreign = Uuid::new_v4();
    store.create_session(foreign).await.unwrap();
    assert!(
        apply_agent_todo_action(
            &mut journal,
            &events,
            session_id,
            &plan,
            foreign,
            TodoAction::Clear
        )
        .await
        .is_err()
    );
    scratch.discard().await;
}

#[tokio::test]
async fn stopped_legacy_child_plan_migrates_before_director_edit_without_fork_copy() {
    let root_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(root_id).await;
    let binding = store.workspace_binding(root_id).await.unwrap().unwrap();
    let child = Uuid::new_v4();
    let participant = Uuid::new_v4();
    store
        .create_session_in_workspace_as(child, binding.workspace_id, participant)
        .await
        .unwrap();
    let work_store = store.workspace_store().await.unwrap().unwrap();
    for (id, name) in [(binding.participant_id, "director"), (participant, "child")] {
        work_store
            .ensure_execution_workspace(
                binding.workspace_id,
                "team",
                Uuid::new_v4(),
                "human",
                id,
                name,
            )
            .await
            .unwrap();
    }
    let legacy_id = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::PlanUpdated {
                items: vec![PlanItem {
                    id: legacy_id,
                    content: "legacy child".into(),
                    status: PlanItemStatus::Pending,
                }],
            },
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::ContextCleared,
        ))
        .await
        .unwrap();
    let fork = Uuid::new_v4();
    store.fork_before(child, fork, 3).await.unwrap();
    assert!(
        local_legacy_plan(store.as_ref(), fork)
            .await
            .unwrap()
            .is_empty()
    );
    let plan = SessionWorkPlan {
        session_id: root_id,
        actor_id: binding.participant_id,
        store: Arc::clone(&work_store),
        workspace_id: binding.workspace_id,
        participant_id: binding.participant_id,
        observed_revision: None,
    };
    let (events, _received) = mpsc::channel(16);
    apply_agent_todo_action(
        &mut journal,
        &events,
        root_id,
        &plan,
        child,
        TodoAction::SetStatus {
            id: legacy_id,
            status: PlanItemStatus::AwaitingReview,
        },
    )
    .await
    .unwrap();
    let state = store.state(root_id).await.unwrap();
    assert_eq!(state.agent_plans[&child].participant_id, participant);
    assert_eq!(
        state.agent_plans[&child].items[0].status,
        PlanItemStatus::AwaitingReview
    );
    let retried = work_store
        .ensure_legacy_plan_migrated(
            binding.workspace_id,
            participant,
            participant,
            child,
            local_legacy_plan(store.as_ref(), child).await.unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(retried.items.len(), 1);
    assert_eq!(
        retried.items[0].work.status,
        crate::WorkStatus::AwaitingReview
    );
    scratch.discard().await;
}

#[tokio::test]
async fn viewer_resume_projects_work_without_granting_write_or_losing_deferred_legacy_plan() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store, _) = runtime_store(session_id).await;
    let binding = store.workspace_binding(session_id).await.unwrap().unwrap();
    let work_store = store.workspace_store().await.unwrap().unwrap();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "read only",
            Uuid::new_v4(),
            "human",
            binding.participant_id,
            "viewer",
        )
        .await
        .unwrap();
    let initial = work_store
        .work_items(
            binding.workspace_id,
            binding.participant_id,
            Some(binding.participant_id),
        )
        .await
        .unwrap();
    work_store
        .update_work_plan(
            binding.workspace_id,
            binding.participant_id,
            binding.participant_id,
            "canonical".into(),
            initial.revision,
            vec![crate::WorkPlanUpdate {
                id: None,
                content: "canonical assigned task".into(),
                status: crate::WorkStatus::Pending,
            }],
        )
        .await
        .unwrap();
    let legacy = PlanItem {
        id: Uuid::new_v4(),
        content: "unmigrated legacy task".into(),
        status: PlanItemStatus::Pending,
    };
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: root.path().into(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::PlanUpdated {
            items: vec![legacy.clone()],
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    work_store
        .upsert_relay_roster_entry(
            binding.workspace_id,
            work_store
                .participant(binding.participant_id)
                .await
                .unwrap()
                .unwrap(),
            crate::WorkspaceRole::Viewer,
        )
        .await
        .unwrap();
    let (commands, command_rx) = mpsc::channel(8);
    let (events, mut event_rx) = mpsc::channel(64);
    let capabilities = crate::SessionCapabilities {
        multiplayer: false,
        shared_work: false,
        ..Default::default()
    };
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().into(),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities,
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let actor_store = Arc::clone(&store);
    let lock = root.path().join("viewer.lock");
    let actor = tokio::spawn(async move {
        run_session_actor(
            &lock,
            session_id,
            launch,
            command_rx,
            events,
            Arc::new(LocalAgentTurnExecutor::default()),
            actor_store,
        )
        .await
    });
    let notice = tokio::time::timeout(EVENT_TIMEOUT, async {
        let mut notice = false;
        loop {
            let event = event_rx.recv().await.expect("viewer actor remains available");
            if matches!(&event.kind, SessionEventKind::Error { message } if message.contains("read-only")) { notice = true; }
            if matches!(event.kind, SessionEventKind::StatusChanged { status: SessionStatus::Ready, .. }) { return notice; }
        }
    }).await.unwrap();
    assert!(notice);
    assert_eq!(
        store.state(session_id).await.unwrap().todos[0].content,
        "canonical assigned task"
    );
    commands
        .send(HostCommand::Todo {
            session_id,
            action: TodoAction::Add {
                content: "forbidden".into(),
            },
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let event = event_rx.recv().await.expect("rejected command does not stop actor");
            if matches!(&event.kind, SessionEventKind::Error { message } if message.contains("Todo update rejected")) { break; }
        }
    }).await.unwrap();
    let roster = work_store
        .workspace_roster(binding.workspace_id, binding.participant_id)
        .await
        .unwrap();
    assert_eq!(
        roster
            .iter()
            .find(|entry| entry.participant.id == binding.participant_id)
            .unwrap()
            .role,
        crate::WorkspaceRole::Viewer
    );
    assert!(
        !work_store
            .legacy_plan_migrated(binding.workspace_id, binding.participant_id, session_id)
            .await
            .unwrap()
    );
    commands
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert_eq!(
        local_legacy_plan(store.as_ref(), session_id).await.unwrap(),
        vec![legacy]
    );
    let director = Uuid::new_v4();
    work_store
        .ensure_execution_workspace(
            binding.workspace_id,
            "read only",
            Uuid::new_v4(),
            "human",
            director,
            "director",
        )
        .await
        .unwrap();
    let migrated = work_store
        .ensure_legacy_plan_migrated(
            binding.workspace_id,
            director,
            binding.participant_id,
            session_id,
            local_legacy_plan(store.as_ref(), session_id).await.unwrap(),
        )
        .await
        .unwrap();
    assert!(
        migrated
            .items
            .iter()
            .any(|item| item.work.title == "unmigrated legacy task")
    );
    assert!(
        migrated
            .items
            .iter()
            .any(|item| item.work.title == "canonical assigned task")
    );
    scratch.discard().await;
}

/// Compaction is one provider call with none of the turn-level resilience
/// around it. A gateway answering with an empty upstream response is already
/// classified `ConnectionLost` and retried transparently on a normal turn, yet
/// it aborted the whole fold sequence and failed the user's turn. Retry the
/// fold, bounded, and only for causes a repeat can fix.
struct FlakyCompactionExecutor {
    calls: Arc<AtomicUsize>,
    kind: Option<borg_provider::provider::ProviderErrorKind>,
    failures_before_success: usize,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for FlakyCompactionExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: String::new(),
        })
    }

    async fn compact_retained_context(&self, _turn: AgentTurn) -> Result<AgentCompaction> {
        let attempt = self.calls.fetch_add(1, Ordering::AcqRel);
        if let Some(kind) = self.kind {
            return Err(anyhow::Error::new(
                borg_provider::provider::ProviderStreamError {
                    kind,
                    message: "openrouter streaming response failed: provider rejected the \
                          request: Provider returned an empty response"
                        .to_string(),
                },
            ));
        }
        if attempt < self.failures_before_success {
            return Err(anyhow::Error::new(
                borg_provider::provider::ProviderStreamError {
                    kind: borg_provider::provider::ProviderErrorKind::ConnectionLost,
                    message: "openrouter streaming response failed: provider rejected the \
                          request: Provider returned an empty response"
                        .to_string(),
                },
            ));
        }
        Ok(AgentCompaction {
            summary: "recovered summary".to_string(),
            usage: ProviderCallUsage::default(),
            provider_session_id: None,
        })
    }
}

/// Drive one compaction fold against `executor`, building the launch, MCP
/// server and dispatcher the real call site passes.
async fn compaction_fold_with_executor(
    executor: Arc<dyn AgentTurnExecutor>,
) -> Result<AgentCompaction> {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let cwd = root.path().to_path_buf();
    let dispatcher = crate::AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(&cwd),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        cwd.clone(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd,
        provider: CodingProvider::Codex,
        model: Some("test-model".to_string()),
        effort: Some("medium".to_string()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        name: None,
        initial_prompt: None,
        capabilities: Default::default(),
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let agent_mcp_server = borg_provider::mcp::ExternalMcpServer {
        name: "test".to_string(),
        command: "test".to_string(),
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        allowed_tools: Vec::new(),
    };
    run_compaction_fold_with_retry(
        &executor,
        session_id,
        &launch,
        &agent_mcp_server,
        &dispatcher,
        "summarise the conversation".to_string(),
    )
    .await
}

#[tokio::test]
async fn a_transient_compaction_failure_is_retried_instead_of_failing_the_turn() {
    let executor = Arc::new(FlakyCompactionExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
        kind: None,
        failures_before_success: 1,
    });
    let calls = Arc::clone(&executor.calls);
    let compaction = compaction_fold_with_executor(executor).await.unwrap();
    assert_eq!(compaction.summary, "recovered summary");
    assert_eq!(calls.load(Ordering::Acquire), 2, "the blip cost one retry");
}

#[tokio::test]
async fn compaction_stops_retrying_once_its_attempts_are_spent() {
    let executor = Arc::new(FlakyCompactionExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
        kind: None,
        failures_before_success: usize::MAX,
    });
    let calls = Arc::clone(&executor.calls);
    let error = compaction_fold_with_executor(executor).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("empty response"),
        "the real cause has to survive to the user: {error:#}"
    );
    assert_eq!(
        calls.load(Ordering::Acquire),
        COMPACTION_RETRY_MAX_ATTEMPTS,
        "a compaction that never recovers must not retry forever"
    );
}

#[tokio::test]
async fn a_fatal_compaction_failure_is_not_retried() {
    let executor = Arc::new(FlakyCompactionExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
        kind: Some(borg_provider::provider::ProviderErrorKind::Fatal),
        failures_before_success: 0,
    });
    let calls = Arc::clone(&executor.calls);
    compaction_fold_with_executor(executor).await.unwrap_err();
    assert_eq!(
        calls.load(Ordering::Acquire),
        1,
        "an auth failure must reach the user on the first attempt, not after a backoff"
    );
}

// Session-keyed, one-shot barriers leave parallel actor tests independent.
type RefreshBarrier = (Uuid, Arc<Notify>, Arc<Notify>);
static WORK_PLAN_REFRESH_BARRIERS: Mutex<Vec<RefreshBarrier>> = Mutex::new(Vec::new());

pub(super) async fn pause_work_plan_refresh(session_id: Uuid) {
    let barrier = {
        let mut barriers = WORK_PLAN_REFRESH_BARRIERS.lock().unwrap();
        barriers
            .iter()
            .position(|(id, _, _)| *id == session_id)
            .map(|index| barriers.remove(index))
    };
    if let Some((_, entered, release)) = barrier {
        entered.notify_one();
        release.notified().await;
    }
}

// A compiler check cannot pin scheduling: a real actor must journal provider
// output and serve human commands while its maintenance collector is blocked.
#[tokio::test]
async fn blocked_plan_collector_does_not_block_provider_or_stop() {
    blocked_plan_collector_actor(false).await;
}

// A maintenance snapshot collected before a direct plan update must not append
// an older projection after that update, even when the collector finishes later.
#[tokio::test]
async fn delayed_plan_collection_cannot_overwrite_direct_plan_update() {
    blocked_plan_collector_actor(true).await;
}

async fn blocked_plan_collector_actor(update_plan: bool) {
    struct MarkerExecutor(Arc<Notify>);
    #[async_trait::async_trait]
    impl AgentTurnExecutor for MarkerExecutor {
        async fn execute(
            &self,
            _turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            self.0.notified().await;
            for kind in ["native_model_message", "native_model_request"] {
                events
                    .send(SessionEventKind::ProviderEvent {
                        provider: CodingProvider::Codex,
                        kind: kind.into(),
                        payload: json!({"maintenance_test_marker": true}),
                    })
                    .await
                    .unwrap();
            }
            std::future::pending().await
        }
    }
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, postgres) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(postgres);
    store.create_session(session_id).await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    WORK_PLAN_REFRESH_BARRIERS
        .lock()
        .unwrap()
        .push((session_id, entered.clone(), release.clone()));
    let provider_release = Arc::new(Notify::new());
    let (commands, command_rx) = mpsc::channel(8);
    let (events, mut event_rx) = mpsc::channel(256);
    let capabilities = crate::SessionCapabilities {
        subagents: false,
        multiplayer: false,
        ..Default::default()
    };
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: Some("maintenance must not block this turn".into()),
        capabilities,
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let actor_store = store.clone();
    let lock = root.path().join("maintenance.lock");
    let executor = Arc::new(MarkerExecutor(provider_release.clone()));
    let actor = tokio::spawn(async move {
        run_session_actor(
            &lock,
            session_id,
            launch,
            command_rx,
            events,
            executor,
            actor_store,
        )
        .await
    });
    tokio::time::timeout(EVENT_TIMEOUT, entered.notified())
        .await
        .expect("real maintenance collector reaches its barrier");
    provider_release.notify_one();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        let mut markers = HashSet::new();
        while markers.len() < 2 {
            let event = event_rx.recv().await.expect("actor remains available");
            if let SessionEventKind::ProviderEvent { kind, payload, .. } = event.kind
                && payload.get("maintenance_test_marker") == Some(&json!(true))
            {
                markers.insert(kind);
            }
        }
    })
    .await
    .expect("provider output is delivered before releasing maintenance");
    let journal = store.events_after(session_id, 0, 512).await.unwrap();
    assert_eq!(
        journal
            .iter()
            .filter(|event| matches!(&event.kind,
        SessionEventKind::ProviderEvent { payload, .. }
            if payload.get("maintenance_test_marker") == Some(&json!(true))))
            .count(),
        2
    );

    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let event = event_rx.recv().await.expect("watchdog remains available");
            if matches!(&event.kind, SessionEventKind::StatusChanged { detail: Some(detail), .. }
                if detail.contains("; waiting for provider;"))
            {
                break;
            }
        }
    })
    .await
    .expect("watchdog warning is served while maintenance is blocked");

    if update_plan {
        commands
            .send(HostCommand::Todo {
                session_id,
                action: TodoAction::Add {
                    content: "newer direct plan".into(),
                },
            })
            .await
            .unwrap();
        let (revision, sequence) = tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = event_rx.recv().await.expect("direct plan update is served");
                if let SessionEventKind::PlanProjected {
                    items,
                    workspace_revision,
                    ..
                } = event.kind
                    && items.iter().any(|item| item.content == "newer direct plan")
                {
                    break (workspace_revision, event.sequence);
                }
            }
        })
        .await
        .expect("human plan update is served while collector is blocked");
        let next_entered = Arc::new(Notify::new());
        let next_release = Arc::new(Notify::new());
        WORK_PLAN_REFRESH_BARRIERS.lock().unwrap().push((
            session_id,
            next_entered.clone(),
            next_release.clone(),
        ));
        release.notify_one();
        // A second collection proves the stale completion was consumed.
        commands
            .send(HostCommand::Interrupt { session_id })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = event_rx
                    .recv()
                    .await
                    .expect("interrupted actor remains available");
                if matches!(
                    event.kind,
                    SessionEventKind::StatusChanged {
                        status: SessionStatus::Ready,
                        ..
                    }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, next_entered.notified())
            .await
            .expect("stale collector was consumed and a fresh collection started");
        let later = store.events_after(session_id, sequence, 512).await.unwrap();
        assert!(!later.iter().any(|event| matches!(&event.kind,
            SessionEventKind::PlanProjected { workspace_revision, .. } if *workspace_revision < revision)));
        let state = store.state(session_id).await.unwrap();
        assert_eq!(state.plan_workspace_revision, Some(revision));
        assert_eq!(state.todos[0].content, "newer direct plan");
        next_release.notify_one();
    }
    // In the first case maintenance remains blocked even through Stop.
    commands
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, actor)
        .await
        .expect("Stop is not queued behind the collector")
        .unwrap()
        .unwrap();
    scratch.discard().await;
}

// Non-descendant does not mean external: canonical owners and logical authority
// determine the durable receipt role, even without a live subagent coordinator.
#[tokio::test]
async fn receipt_roles_distinguish_director_sibling_and_external_after_promotion() {
    use crate::AgentMessageSenderRole as Role;
    let (scratch, recipient, sessions, workspace, binding, _) = team_delivery_fixture().await;
    let root = Uuid::new_v4();
    let sibling = Uuid::new_v4();
    let external = Uuid::new_v4();
    sessions.create_session(root).await.unwrap();
    sessions.create_session(sibling).await.unwrap();
    sessions
        .register_child_session(root, recipient)
        .await
        .unwrap();
    sessions
        .register_child_session(root, sibling)
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let collector = tokio::spawn(collect_agent_message_receipts(
        workspace.clone(),
        sessions.clone(),
        recipient,
        binding.participant_id,
        None,
        HashSet::new(),
        tx,
    ));
    let private_workspace = Uuid::new_v4();
    for (index, (sender, expected)) in [
        (root, Role::Director),
        (sibling, Role::Agent),
        (external, Role::Peer),
        (root, Role::Agent),
        (sibling, Role::Director),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 3 {
            sessions
                .append(SessionEvent::new(
                    root,
                    0,
                    SessionEventKind::TeamDirectorChanged {
                        director: crate::TeamDirector {
                            session_id: sibling,
                            path: "/root/sibling".into(),
                            epoch: 1,
                        },
                    },
                ))
                .await
                .unwrap();
        }
        let id = Uuid::new_v4();
        workspace
            .import_relay_message(
                crate::WorkspaceMessage {
                    id,
                    workspace_id: private_workspace,
                    author_id: sender,
                    thread_id: None,
                    reply_to_message_id: None,
                    body: crate::WorkspaceMessageBody {
                        text: "report".into(),
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                    },
                    audience: crate::Audience::Direct {
                        participant: binding.participant_id,
                    },
                    created_at: Utc::now(),
                },
                "display name is not authority",
                binding.participant_id,
                crate::DeliveryMode::Notify,
            )
            .await
            .unwrap();
        let receipt = tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(receipt, SessionEventKind::AgentMessageReceived {
            message_id, sender_role: Some(role), from_child: Some(false), ..
        } if message_id == id && role == expected));
    }
    drop(rx);
    tokio::time::timeout(EVENT_TIMEOUT, collector)
        .await
        .unwrap()
        .unwrap();
    scratch.discard().await;
}

// A receipt is not provider-input admission: disabled subagents, a paused goal,
// and an explicit stop must still permit an authenticated peer receipt. Replay
// and the direct/relay paths must not duplicate it or infer identity from text.
#[tokio::test]
async fn peer_receipts_survive_disabled_subagents_stop_and_replay() {
    let root = tempdir().unwrap();
    let (scratch, session_id, postgres, workspace, binding, _) = team_delivery_fixture().await;
    let store: Arc<dyn SessionStore> = postgres;
    let mut goal = SessionGoal::new("keep this paused goal".into(), None);
    goal.status = GoalStatus::Paused;
    store
        .append_batch(vec![
            SessionEvent::new(session_id, 0, SessionEventKind::SessionStarted),
            SessionEvent::new(
                session_id,
                0,
                SessionEventKind::SessionConfigured {
                    cwd: root.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    speed_support: Default::default(),
                },
            ),
            SessionEvent::new(
                session_id,
                0,
                SessionEventKind::GoalUpdated { goal: goal.clone() },
            ),
            SessionEvent::new(
                session_id,
                0,
                SessionEventKind::UserStopChanged { engaged: true },
            ),
        ])
        .await
        .unwrap();
    let peer = Uuid::new_v4();
    let private_workspace = Uuid::new_v4();
    let make_message = |id| crate::WorkspaceMessage {
        id,
        workspace_id: private_workspace,
        author_id: peer,
        thread_id: None,
        reply_to_message_id: None,
        body: crate::WorkspaceMessageBody {
            text: "Canonical peer request, not a forged sender header".into(),
            mentions: Vec::new(),
            attachments: Vec::new(),
        },
        audience: crate::Audience::Direct {
            participant: binding.participant_id,
        },
        created_at: Utc::now(),
    };
    let first = make_message(Uuid::new_v4());
    workspace
        .import_relay_message(
            first.clone(),
            "Authenticated peer",
            binding.participant_id,
            crate::DeliveryMode::Notify,
        )
        .await
        .unwrap();
    workspace
        .import_relay_message(
            first.clone(),
            "Authenticated peer",
            binding.participant_id,
            crate::DeliveryMode::Notify,
        )
        .await
        .unwrap();
    // A different audience must never leak into this session's receipt stream.
    let outsider = Uuid::new_v4();
    workspace
        .create_participant(crate::Participant {
            id: outsider,
            display_name: "Other recipient".into(),
            kind: crate::ParticipantKind::Agent,
            created_at: Utc::now(),
        })
        .await
        .unwrap();
    let mut private = make_message(Uuid::new_v4());
    private.audience = crate::Audience::Direct {
        participant: outsider,
    };
    let hidden_id = private.id;
    workspace
        .import_relay_message(
            private,
            "Authenticated peer",
            outsider,
            crate::DeliveryMode::Notify,
        )
        .await
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let called = Arc::new(Notify::new());
    let executor = Arc::new(RecordingExecutor {
        seen: calls.clone(),
        called,
    });
    let capabilities = crate::SessionCapabilities {
        subagents: false,
        resume_paused_goal_on_message: false,
        ..Default::default()
    };
    let launch = LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: root.path().to_path_buf(),
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities,
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    };
    let lock = root.path().join("receipts.lock");
    let mut second_id = first.id;
    let mut delivered_wake = None;
    for run in 0..2 {
        let (commands, command_rx) = mpsc::channel(8);
        let (events, mut event_rx) = mpsc::channel(128);
        let actor_store = store.clone();
        let actor_launch = launch.clone();
        let actor_executor = executor.clone();
        let actor_lock = lock.clone();
        let actor = tokio::spawn(async move {
            run_session_actor(
                &actor_lock,
                session_id,
                actor_launch,
                command_rx,
                events,
                actor_executor,
                actor_store,
            )
            .await
        });
        if run == 1 {
            let second = make_message(Uuid::new_v4());
            second_id = second.id;
            workspace
                .import_relay_message(
                    second,
                    "Authenticated peer",
                    binding.participant_id,
                    crate::DeliveryMode::Notify,
                )
                .await
                .unwrap();
        }
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = event_rx
                    .recv()
                    .await
                    .expect("receipt actor remains available");
                if let SessionEventKind::AgentMessageReceived {
                    message_id,
                    sender_id,
                    sender_name,
                    text,
                    ..
                } = event.kind
                {
                    assert_ne!(message_id, hidden_id);
                    assert_eq!(sender_id, peer);
                    assert_eq!(sender_name, "Authenticated peer");
                    assert_eq!(text, first.body.text);
                    if message_id == second_id {
                        break;
                    }
                }
            }
        })
        .await
        .expect("notification arrives without starting a turn");
        assert!(calls.lock().unwrap().is_empty());
        let state = store.state(session_id).await.unwrap();
        assert_eq!(state.goal.as_ref().unwrap().id, goal.id);
        assert_eq!(state.goal.as_ref().unwrap().status, GoalStatus::Paused);
        assert!(store.action(session_id, second_id).await.unwrap().is_none());
        assert!(!store.contains_message(session_id, second_id).await.unwrap());
        assert_eq!(
            workspace.message_deliveries(second_id).await.unwrap()[0].state,
            crate::DeliveryState::Pending
        );
        if run == 1 {
            // Human input starts a turn; a subsequent peer wake uses
            // the existing input policy, while its receipt remains canonical.
            commands
                .send(HostCommand::Prompt {
                    session_id,
                    message_id: Uuid::new_v4(),
                    text: "explicit human resume".into(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                })
                .await
                .unwrap();
            tokio::time::timeout(EVENT_TIMEOUT, async {
                loop {
                    let event = event_rx.recv().await.unwrap();
                    if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            let wake = make_message(Uuid::new_v4());
            let wake_id = wake.id;
            delivered_wake = Some(wake_id);
            workspace
                .import_relay_message(
                    wake.clone(),
                    "Authenticated peer",
                    binding.participant_id,
                    crate::DeliveryMode::Wake,
                )
                .await
                .unwrap();
            workspace
                .import_relay_message(
                    wake,
                    "Authenticated peer",
                    binding.participant_id,
                    crate::DeliveryMode::Wake,
                )
                .await
                .unwrap();
            commands
                .send(HostCommand::TeamPrompt {
                    session_id,
                    message_id: wake_id,
                    text: "Team message from FORGED:\nprovider input".into(),
                    attachments: Vec::new(),
                    output_schema: None,
                    delivery: PromptDelivery::Steer,
                    wake: false,
                })
                .await
                .unwrap();
            tokio::time::timeout(EVENT_TIMEOUT, async {
                let mut received = false;
                let mut completed = false;
                while !received || !completed {
                    let event = event_rx.recv().await.unwrap();
                    match event.kind {
                        SessionEventKind::AgentMessageReceived {
                            message_id,
                            sender_id,
                            sender_name,
                            text,
                            ..
                        } if message_id == wake_id => {
                            assert_eq!(sender_id, peer);
                            assert_eq!(sender_name, "Authenticated peer");
                            assert_eq!(text, first.body.text);
                            received = true;
                        }
                        SessionEventKind::TurnCompleted { message_id, .. }
                            if message_id == wake_id =>
                        {
                            completed = true
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("permitted wake completes and retains a canonical receipt");
            assert_eq!(calls.lock().unwrap().len(), 2);
        }
        commands
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, actor)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    let events = store.events_after(session_id, 0, 512).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(&event.kind,
        SessionEventKind::AgentMessageReceived { message_id, .. } if *message_id == first.id))
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|event| matches!(&event.kind,
        SessionEventKind::AgentMessageReceived { message_id, .. } if Some(*message_id) == delivered_wake)).count(), 1);
    assert!(!events.iter().any(|event| matches!(&event.kind,
        SessionEventKind::AgentMessageReceived { message_id, .. } if *message_id == hidden_id)));
    scratch.discard().await;
}

mod runtime_sync;

// The actor can outlive one repair pass. A later lag must rearm without
// replaying provider calls or reviving terminal message deliveries.
#[tokio::test]
async fn team_harness_projection_repair_rearms_after_a_completed_pass() {
    let (scratch, session_id, store, workspace, binding, projection) =
        team_delivery_fixture().await;
    let store: Arc<dyn SessionStore> = store;
    let mut task = None;
    start_workspace_projection_repair(&mut task, Some(&projection), &store, session_id);
    tokio::time::timeout(EVENT_TIMEOUT, task.as_mut().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(task.as_ref().unwrap().is_finished());
    let message_id = append_team_message(
        &workspace,
        &binding,
        "later delivery",
        crate::DeliveryMode::Boundary,
    )
    .await;
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::System,
                text: "later delivery".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    assert_eq!(
        workspace.message_deliveries(message_id).await.unwrap()[0].state,
        crate::DeliveryState::Pending
    );
    start_workspace_projection_repair(&mut task, Some(&projection), &store, session_id);
    tokio::time::timeout(EVENT_TIMEOUT, task.as_mut().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        workspace.message_deliveries(message_id).await.unwrap()[0].state,
        crate::DeliveryState::Admitted
    );
    let recalled = append_team_message(
        &workspace,
        &binding,
        "recalled",
        crate::DeliveryMode::Boundary,
    )
    .await;
    workspace
        .transition_message_delivery(
            binding.workspace_id,
            recalled,
            binding.participant_id,
            crate::DeliveryState::Recalled,
            None,
        )
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: recalled,
                actor: EventActor::System,
                text: "recalled".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    start_workspace_projection_repair(&mut task, Some(&projection), &store, session_id);
    tokio::time::timeout(EVENT_TIMEOUT, task.as_mut().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        workspace.message_deliveries(recalled).await.unwrap()[0].state,
        crate::DeliveryState::Recalled
    );
    scratch.discard().await;
}

#[test]
fn native_context_edit_replaces_replay_and_keeps_later_tool_results() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let provider_event = |sequence, kind: &str, payload: serde_json::Value| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: kind.to_string(),
                payload,
            },
        )
    };
    let native = |sequence, message: ModelMessage| {
        provider_event(
            sequence,
            "native_model_message",
            serde_json::to_value(message).unwrap(),
        )
    };
    let call = |id: &str| {
        ModelMessage::assistant(
            None,
            None,
            None,
            vec![ModelToolCall::function(
                id.to_string(),
                "read_file".to_string(),
                "{}".to_string(),
            )],
        )
    };
    let result = |id: &str| ModelMessage::Tool {
        tool_call_id: id.to_string(),
        content: format!("{id} done"),
        attachments: Vec::new(),
    };
    let edited = vec![ModelMessage::user("kept summary"), call("two")];
    let mut events = vec![
        native(1, ModelMessage::user("original prompt")),
        native(2, call("one")),
        native(3, result("one")),
        provider_event(4, "native_tool_round_completed", json!({ "round": 1 })),
        native(5, call("two")),
        // Accepted while batch "two" was in flight: its call is part of the edit.
        provider_event(
            6,
            NATIVE_CONTEXT_EDIT_EVENT,
            json!({ "system_prompt": "edited system", "messages": edited }),
        ),
        native(7, result("two")),
        provider_event(8, "native_tool_round_completed", json!({ "round": 2 })),
    ];

    let replay = native_conversation(&events, CodingProvider::OpenRouter).unwrap();
    let mut expected = edited.clone();
    expected.push(result("two"));
    assert_eq!(
        serde_json::to_value(&replay).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        native_system_override(events.iter()).as_deref(),
        Some("edited system")
    );

    events.push(SessionEvent::new(
        session_id,
        9,
        SessionEventKind::ContextCleared,
    ));
    assert_eq!(native_system_override(events.iter()), None);
}

#[tokio::test]
async fn context_edit_system_prompt_survives_compaction_recovery_and_fork() {
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let mut journal = RuntimeSessionStore::new(Arc::clone(&store), Vec::new(), true);
    for kind in [
        SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "work".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Queued,
            delivery: Some(PromptDelivery::Queue),
        },
        SessionEventKind::TurnStarted {
            message_id,
            provider: CodingProvider::OpenRouter,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
        },
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::OpenRouter,
            kind: NATIVE_CONTEXT_EDIT_EVENT.to_string(),
            payload: json!({
                "system_prompt": "edited system",
                "messages": [borg_provider::provider::ModelMessage::user("kept")],
            }),
        },
        // Edits happen inside a turn; a later history-only one keeps the
        // custom system prompt.
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::OpenRouter,
            kind: NATIVE_CONTEXT_EDIT_EVENT.to_string(),
            payload: json!({
                "messages": [borg_provider::provider::ModelMessage::user("kept again")],
            }),
        },
        SessionEventKind::TurnCompleted {
            message_id,
            provider_session_id: None,
            final_text: String::new(),
            error: None,
        },
        // Written by a compaction path that has no override of its own.
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::OpenRouter,
            kind: "context_compaction".to_string(),
            payload: json!({
                "status": "completed",
                "summary": "earlier work",
                "retained_system_override": null,
            }),
        },
    ] {
        journal
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    let recovered = store.recovery(session_id).await.unwrap().context_events;
    assert!(
        matches!(recovered.first().map(|event| &event.kind),
            Some(SessionEventKind::ProviderEvent { kind, .. }) if kind == "context_compaction"),
        "recovery must begin at the compaction boundary"
    );
    assert!(
        !recovered.iter().any(|event| matches!(&event.kind,
            SessionEventKind::ProviderEvent { kind, .. } if kind == NATIVE_CONTEXT_EDIT_EVENT)),
        "recovery resumes after the last turn completed before the boundary, so \
         only the boundary can carry the override"
    );
    assert_eq!(
        native_system_override(recovered.iter()).as_deref(),
        Some("edited system")
    );

    let fork = Uuid::new_v4();
    let latest = store.state(session_id).await.unwrap().latest_sequence;
    store
        .fork_before(session_id, fork, latest + 1)
        .await
        .unwrap();
    let forked = store.recovery(fork).await.unwrap().context_events;
    assert_eq!(
        native_system_override(forked.iter()).as_deref(),
        Some("edited system")
    );
    scratch.discard().await;
}

#[test]
fn prefix_context_edits_keep_results_journaled_after_the_tool_snapshot() {
    use borg_provider::provider::{ModelMessage, ModelToolCall};

    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let provider_event = |sequence, kind: &str, payload: serde_json::Value| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: kind.to_string(),
                payload,
            },
        )
    };
    let native = |sequence, message: ModelMessage| {
        provider_event(
            sequence,
            "native_model_message",
            serde_json::to_value(message).unwrap(),
        )
    };
    let call = |id: &str| {
        ModelMessage::assistant(
            None,
            None,
            None,
            vec![ModelToolCall::function(
                id.to_string(),
                "exec".to_string(),
                "{}".to_string(),
            )],
        )
    };
    let result = |id: &str| ModelMessage::Tool {
        tool_call_id: id.to_string(),
        content: format!("{id} ran"),
        attachments: Vec::new(),
    };
    let reply =
        |text: &str| ModelMessage::assistant(Some(text.to_string()), None, None, Vec::new());
    let events = vec![
        native(1, ModelMessage::user("original prompt")),
        native(2, call("one")),
        native(3, result("one")),
        provider_event(4, "native_tool_round_completed", json!({ "round": 1 })),
        native(5, call("two")),
        // Journaled before the edit marker but after the tool took its
        // snapshot of the three-message editable prefix.
        native(6, result("two")),
        provider_event(
            7,
            NATIVE_CONTEXT_EDIT_EVENT,
            json!({
                "system_prompt": "first system",
                "messages": [ModelMessage::user("summary")],
                "preserve_tail_from": 3,
            }),
        ),
        // A second edit in the same batch is anchored on the previous staged
        // prefix, one message long.
        provider_event(
            8,
            NATIVE_CONTEXT_EDIT_EVENT,
            json!({
                "system_prompt": "second system",
                "messages": [ModelMessage::user("rewritten"), reply("noted")],
                "preserve_tail_from": 1,
            }),
        ),
        provider_event(9, "native_tool_round_completed", json!({ "round": 2 })),
        native(10, reply("done")),
        SessionEvent::new(
            session_id,
            11,
            SessionEventKind::TurnCompleted {
                message_id,
                provider_session_id: None,
                final_text: "done".to_string(),
                error: None,
            },
        ),
    ];

    let replay = native_conversation(&events, CodingProvider::OpenRouter).unwrap();
    let expected = vec![
        ModelMessage::user("rewritten"),
        reply("noted"),
        call("two"),
        result("two"),
        reply("done"),
    ];
    // Exact equality also proves no call is replayed twice and no result is
    // synthesized as "outcome unknown", so nothing is executed again.
    assert_eq!(
        serde_json::to_value(&replay).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        native_system_override(events.iter()).as_deref(),
        Some("second system")
    );
}

#[test]
fn history_only_context_edits_keep_the_prior_system_prompt() {
    let session_id = Uuid::new_v4();
    let event = |sequence, kind: &str, payload: serde_json::Value| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::OpenRouter,
                kind: kind.to_string(),
                payload,
            },
        )
    };
    let history_only = |sequence| {
        event(
            sequence,
            NATIVE_CONTEXT_EDIT_EVENT,
            json!({ "messages": [], "preserve_tail_from": 0 }),
        )
    };
    let mut events = vec![history_only(1)];
    assert_eq!(native_system_override(events.iter()), None);

    events.push(event(
        2,
        NATIVE_CONTEXT_EDIT_EVENT,
        json!({ "system_prompt": "custom", "messages": [] }),
    ));
    events.push(history_only(3));
    assert_eq!(
        native_system_override(events.iter()).as_deref(),
        Some("custom")
    );

    // Recovery from a completed compaction sees only the boundary.
    let boundary = event(
        4,
        "context_compaction",
        json!({ "status": "completed", "summary": "s", "retained_system_override": "custom" }),
    );
    assert_eq!(
        native_system_override(std::iter::once(&boundary)).as_deref(),
        Some("custom")
    );
}

// A later goal must not inherit the previous model rounds when one native
// tool loop changes goals before emitting its final billing aggregate.
#[test]
fn native_goal_rounds_do_not_charge_the_final_goal_twice() {
    let turn = Uuid::new_v4();
    let mut ledger = HashMap::new();
    let round = |total| SessionEventKind::ProviderEvent {
        provider: CodingProvider::Codex,
        kind: "native_goal_usage".into(),
        payload: serde_json::json!({"turn_id": turn, "total_tokens": total}),
    };
    assert!(!provider_event_is_progress(&round(100)));
    let first_goal = goal_token_usage(&round(100), &mut ledger).unwrap();
    let second_goal = goal_token_usage(&round(250), &mut ledger).unwrap();
    assert_eq!((first_goal, second_goal), (100, 150));
    assert_eq!(goal_token_usage(&round(250), &mut ledger), Some(0));
    assert_eq!(goal_token_usage(&round(200), &mut ledger), Some(0));
    let mut aggregate = SessionEventKind::UsageUpdated {
        provider_duration_ms: 0,
        turn_id: Some(turn),
        provider_context_reused: None,
        input_tokens: 20,
        cached_input_tokens: 200,
        cache_creation_input_tokens: 30,
        output_tokens: 50,
        total_tokens: 300,
        cost_microusd: None,
        cost_basis: String::new(),
        cost_usd: None,
        context_tokens: None,
        context_window_tokens: None,
    };
    assert_eq!(goal_token_usage(&aggregate, &mut ledger), Some(50));
    assert!(ledger.is_empty());
    // Non-native routes retain their original aggregate-token accounting.
    if let SessionEventKind::UsageUpdated { turn_id, .. } = &mut aggregate {
        *turn_id = None;
    }
    assert_eq!(goal_token_usage(&aggregate, &mut ledger), Some(300));
}

// Escape may abort generation after the actor has already begun awaiting its
// result. It must still use the interrupt lifecycle, not report a task failure.
#[tokio::test(flavor = "current_thread")]
async fn interrupt_during_completion_wait_preserves_the_next_turn() {
    struct InterruptingExecutor {
        interrupt: SessionInterrupt,
        starts: mpsc::Sender<Uuid>,
        first: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for InterruptingExecutor {
        async fn execute(
            &self,
            turn: AgentTurn,
            _events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            self.starts.send(turn.message_id).await.unwrap();
            if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.interrupt.request();
                std::future::pending::<()>().await;
            }
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "finished".into(),
            })
        }
    }
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let original = Uuid::new_v4();
    let fresh = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (_priority_tx, priority_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let (starts, mut started) = mpsc::channel(8);
    let interrupt = SessionInterrupt::default();
    let actor = tokio::spawn({
        let root = root.path().to_path_buf();
        let store = Arc::clone(&store);
        let interrupt = interrupt.clone();
        async move {
            let writer = SessionWriterLease::acquire(root.join("session.lock")).unwrap();
            run_agent_session_with_priority_commands(
                &root,
                session_id,
                LaunchSession {
                    request_id: original,
                    cwd: root.clone(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: Some("original task".into()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                priority_rx,
                interrupt.clone(),
                event_tx,
                Arc::new(InterruptingExecutor {
                    interrupt,
                    starts,
                    first: std::sync::atomic::AtomicBool::new(true),
                }),
                store,
                writer,
                Vec::new(),
            )
            .await
        }
    });
    next_turn_completion(&mut event_rx, "Escape settles the cancelled task").await;
    let completion = store.read(session_id).await.unwrap().into_iter().find(|event| matches!(event.kind, SessionEventKind::TurnCompleted { message_id, .. } if message_id == original)).unwrap().kind;
    assert!(matches!(completion, SessionEventKind::TurnCompleted {
        message_id, error: Some(ref error), ..
    } if message_id == original && error == "turn interrupted"));
    assert_eq!(started.recv().await, Some(original));
    command_tx
        .send(HostCommand::Prompt {
            session_id,
            message_id: fresh,
            text: "fresh task".into(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(EVENT_TIMEOUT, started.recv())
            .await
            .unwrap(),
        Some(fresh)
    );
    next_turn_completion(&mut event_rx, "new task completes after Escape").await;
    let completion = store.read(session_id).await.unwrap().into_iter().find(|event| matches!(event.kind, SessionEventKind::TurnCompleted { message_id, .. } if message_id == fresh)).unwrap().kind;
    assert!(matches!(completion, SessionEventKind::TurnCompleted {
        message_id, error: None, ..
    } if message_id == fresh));
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    assert!(!interrupt.requested());
    assert!(
        !store
            .read(session_id)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::Error { .. })),
        "Escape must not be journaled as a provider failure"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn immediate_interrupt_aborts_generation_and_fences_a_replacement_turn() {
    let interrupt = SessionInterrupt::default();
    let mut acknowledged = interrupt.subscribe();
    let turn = tokio::spawn(std::future::pending::<()>());
    interrupt.install(turn.abort_handle());
    interrupt.request();
    tokio::time::timeout(Duration::from_millis(250), acknowledged.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), turn)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );

    let replacement = tokio::spawn(std::future::pending::<()>());
    interrupt.install(replacement.abort_handle());
    assert!(
        tokio::time::timeout(Duration::from_millis(250), replacement)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    interrupt.settle();
    assert!(!interrupt.requested());
}

// Protects journal settlement and provider-admission races; a compile check cannot
// prove that recall/replacement replay never delivers both original and edit.
#[tokio::test]
async fn recall_replacement_preserves_attachments_and_replays_only_replacement() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
    let (events, mut receiver) = mpsc::channel(32);
    let original = Uuid::new_v4();
    let replacement_id = Uuid::new_v4();
    let image = PathBuf::from("original.png");
    let added = PathBuf::from("added.png");
    let mut pending = VecDeque::new();
    queue_pending_prompt(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        &mut HashSet::new(),
        original,
        "original".into(),
        vec![image.clone()],
        Some(json!({"type": "object"})),
    )
    .await
    .unwrap();
    let replacement = crate::PromptRecallReplacement {
        originals: vec![original],
        known_attachment_originals: Vec::new(),
        message_id: replacement_id,
        text: "edited".into(),
        attachments: vec![image.clone(), added.clone(), added.clone()],
        delivery: PromptDelivery::Queue,
    };
    let mut deferred = VecDeque::new();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        None,
        &mut deferred,
        replacement.clone(),
    )
    .await
    .unwrap();
    assert!(pending.is_empty());
    assert!(
        matches!(deferred.pop_front(), Some(HostCommand::Prompt { message_id, attachments, output_schema, .. })
        if message_id == replacement_id && attachments == vec![image, added] && output_schema == Some(json!({"type": "object"})))
    );
    assert!(
        matches!(store.prompt_event(session_id, original, "prompt_replacement_committed").await.unwrap().unwrap().kind,
        SessionEventKind::PromptReplacementCommitted { message_id, .. } if message_id == original)
    );
    assert!(matches!(
        store
            .prompt_event(session_id, replacement_id, "prompt_replacement_resolved")
            .await
            .unwrap()
            .unwrap()
            .kind,
        SessionEventKind::PromptReplacementResolved { sent: true, .. }
    ));
    let history = store.read(session_id).await.unwrap();
    let replay = recover_queued_prompts(&history);
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].message_id, replacement_id);
    let count = history.len();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        None,
        &mut deferred,
        replacement,
    )
    .await
    .unwrap();
    assert!(deferred.is_empty());
    assert_eq!(store.read(session_id).await.unwrap().len(), count);
    let mut outcomes = 0;
    while let Ok(event) = receiver.try_recv() {
        if matches!(event.kind, SessionEventKind::PromptReplacementResolved { message_id, sent: true, originals_consumed: false } if message_id == replacement_id)
        {
            outcomes += 1;
        }
    }
    assert_eq!(outcomes, 2, "retry must replay its durable resolution");
}

#[tokio::test]
async fn recall_replacement_consumed_unchanged_is_noop_but_edit_steers() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let original = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: original,
                actor: EventActor::User,
                text: "original".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
    let (events, _receiver) = mpsc::channel(32);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    for (text, sent) in [("original", false), ("edited", true)] {
        let message_id = Uuid::new_v4();
        resolve_prompt_replacement(
            &mut journal,
            &events,
            session_id,
            &mut pending,
            None,
            &mut deferred,
            crate::PromptRecallReplacement {
                originals: vec![original],
                known_attachment_originals: Vec::new(),
                message_id,
                text: text.into(),
                attachments: Vec::new(),
                delivery: PromptDelivery::Steer,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(&store.read(session_id).await.unwrap().last().unwrap().kind,
            SessionEventKind::PromptReplacementResolved { sent: actual, originals_consumed: true, .. } if *actual == sent)
        );
        if sent {
            assert!(matches!(
                deferred.pop_front(),
                Some(HostCommand::Prompt {
                    delivery: PromptDelivery::Steer,
                    ..
                })
            ));
        } else {
            assert!(deferred.is_empty());
        }
    }
}

#[tokio::test]
async fn recall_replacement_withdraws_held_steer_before_provider_claim() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let original = Uuid::new_v4();
    let replacement_id = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: original,
                actor: EventActor::User,
                text: "held".into(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
    let (events, _receiver) = mpsc::channel(32);
    let admission = SteerAdmission::pending();
    let mut steers = VecDeque::from([PendingSteer {
        wake: false,
        prompt: QueuedPrompt {
            message_id: original,
            text: "held".into(),
            actor: EventActor::User,
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Steer,
            visible: true,
            interrupt_batch: true,
            batch: Vec::new(),
        },
        acknowledgement_id: Uuid::new_v4(),
        admission: admission.clone(),
        state: PendingSteerState::AwaitingAcknowledgement,
        attempt_boundary: 0,
    }]);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        Some(&mut steers),
        &mut deferred,
        crate::PromptRecallReplacement {
            originals: vec![original],
            known_attachment_originals: Vec::new(),
            message_id: replacement_id,
            text: "held".into(),
            attachments: Vec::new(),
            delivery: PromptDelivery::Steer,
        },
    )
    .await
    .unwrap();
    assert!(steers.is_empty());
    assert!(
        !admission.recall(),
        "withdrawal admission must already be claimed by recall"
    );
    assert!(
        matches!(deferred.pop_front(), Some(HostCommand::Prompt { message_id, .. }) if message_id == replacement_id)
    );
    let history = store.read(session_id).await.unwrap();
    assert!(history.iter().any(|event| matches!(event.kind, SessionEventKind::PromptRecalled { message_id, .. } if message_id == original)));
    assert!(matches!(
        history.last().unwrap().kind,
        SessionEventKind::PromptReplacementResolved {
            sent: true,
            originals_consumed: false,
            ..
        }
    ));
}

#[tokio::test]
async fn recall_replacement_empty_originals_rejects_without_accessing_session() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    // Deliberately no create_session: any durable admission would fail.
    let session_id = Uuid::new_v4();
    let mut journal = RuntimeSessionStore::new(store, Vec::new(), true);
    let (events, mut receiver) = mpsc::channel(4);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        None,
        &mut deferred,
        crate::PromptRecallReplacement {
            originals: Vec::new(),
            known_attachment_originals: Vec::new(),
            message_id: Uuid::new_v4(),
            text: "invalid".into(),
            attachments: Vec::new(),
            delivery: PromptDelivery::Queue,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        receiver.recv().await.unwrap().kind,
        SessionEventKind::PromptReplacementResolved {
            sent: false,
            originals_consumed: false,
            ..
        }
    ));
    assert!(pending.is_empty() && deferred.is_empty());
}

#[tokio::test]
async fn replacement_outcome_is_not_message_admission() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: PathBuf::from("/tmp"),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }

    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::PromptReplacementResolved {
                message_id,
                sent: false,
                originals_consumed: true,
            },
        ))
        .await
        .unwrap();
    assert!(
        !store
            .contains_message(session_id, message_id)
            .await
            .unwrap()
    );
    let admitted = store
        .admit_prompt(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "new".into(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    assert!(matches!(admitted.kind, SessionEventKind::Message { .. }));
    assert!(
        store
            .contains_message(session_id, message_id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn replacement_recovers_legacy_recall_without_decoding_unrelated_history() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    let original = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: original,
                actor: EventActor::User,
                text: "original".into(),
                attachments: Vec::new(),
                status: MessageStatus::Queued,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::PromptRecalled {
                message_id: original,
                text: "original".into(),
                attachments: Vec::new(),
            },
        ))
        .await
        .unwrap();
    sqlx::query("update session_events set message_id = null where session_id = $1 and event_kind = 'prompt_recalled'")
        .bind(session_id).execute(store.pool()).await.unwrap();
    assert!(
        store
            .prompt_event(session_id, original, "prompt_recalled")
            .await
            .unwrap()
            .is_none()
    );
    let unrelated = store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::PromptRecallResolved {
                message_id: Uuid::new_v4(),
                recalled: false,
            },
        ))
        .await
        .unwrap();
    // A full-read regression fails here even in a tiny fixture.
    sqlx::query("update session_events set event_json = '{}'::jsonb where session_id = $1 and sequence = $2")
        .bind(session_id).bind(unrelated.sequence as i64).execute(store.pool()).await.unwrap();
    assert!(store.read(session_id).await.is_err());
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let mut journal = RuntimeSessionStore::new(store, Vec::new(), true);
    let (events, mut receiver) = mpsc::channel(8);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        None,
        &mut deferred,
        crate::PromptRecallReplacement {
            originals: vec![original],
            known_attachment_originals: Vec::new(),
            message_id: Uuid::new_v4(),
            text: "original".into(),
            attachments: Vec::new(),
            delivery: PromptDelivery::Queue,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        deferred.pop_front(),
        Some(HostCommand::Prompt { .. })
    ));
    let mut resolved = false;
    while let Ok(event) = receiver.try_recv() {
        resolved |= matches!(
            event.kind,
            SessionEventKind::PromptReplacementResolved {
                sent: true,
                originals_consumed: false,
                ..
            }
        );
    }
    assert!(resolved);
}

#[tokio::test]
async fn replacement_restart_with_new_id_does_not_repeat_last_accepted_edit() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    let original = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: original,
                actor: EventActor::User,
                text: "O".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    let (events, _receiver) = mpsc::channel(32);
    for (text, sent) in [("A", true), ("A", false), ("B", true), ("B", false)] {
        // New runtime and submission ID simulate lost asynchronous composer snapshot.
        let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
        let mut pending = VecDeque::new();
        let mut deferred = VecDeque::new();
        let message_id = Uuid::new_v4();
        resolve_prompt_replacement(
            &mut journal,
            &events,
            session_id,
            &mut pending,
            None,
            &mut deferred,
            crate::PromptRecallReplacement {
                originals: vec![original],
                known_attachment_originals: Vec::new(),
                message_id,
                text: text.into(),
                attachments: vec![PathBuf::from("new.png")],
                delivery: PromptDelivery::Queue,
            },
        )
        .await
        .unwrap();
        assert_eq!(deferred.len(), usize::from(sent));
        let outcome = store
            .prompt_event(session_id, message_id, "prompt_replacement_resolved")
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome.kind, SessionEventKind::PromptReplacementResolved { sent: actual, originals_consumed: true, .. } if actual == sent)
        );
        let claim = store
            .prompt_event(session_id, original, "prompt_replacement_committed")
            .await
            .unwrap()
            .unwrap();
        if sent {
            assert!(
                matches!(claim.kind, SessionEventKind::PromptReplacementCommitted { replacement_id, .. } if replacement_id == message_id)
            );
        } else {
            assert!(
                matches!(claim.kind, SessionEventKind::PromptReplacementCommitted { replacement_id, .. } if replacement_id != message_id)
            );
        }
    }
}

#[tokio::test]
async fn replacement_acknowledged_attachment_can_be_removed_and_queue_is_preserved() {
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let session_id = Uuid::new_v4();
    let original = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: original,
                actor: EventActor::User,
                text: "original".into(),
                attachments: vec![PathBuf::from("removed.png")],
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();
    let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
    let (events, _receiver) = mpsc::channel(8);
    let mut pending = VecDeque::new();
    let mut deferred = VecDeque::new();
    let message_id = Uuid::new_v4();
    resolve_prompt_replacement(
        &mut journal,
        &events,
        session_id,
        &mut pending,
        None,
        &mut deferred,
        crate::PromptRecallReplacement {
            originals: vec![original],
            known_attachment_originals: vec![original],
            message_id,
            text: "original".into(),
            attachments: Vec::new(),
            delivery: PromptDelivery::Queue,
        },
    )
    .await
    .unwrap();
    assert!(matches!(deferred.pop_front(), Some(HostCommand::Prompt {
        delivery: PromptDelivery::Queue, attachments, ..
    }) if attachments.is_empty()));
    assert!(
        matches!(store.prompt_event(session_id, message_id, "message").await.unwrap().unwrap().kind,
        SessionEventKind::Message { delivery: Some(PromptDelivery::Queue), attachments, .. } if attachments.is_empty())
    );
}

#[tokio::test]
async fn approval_request_revision_is_exact_and_stale_check_does_not_consume_pending() {
    let session_id = Uuid::new_v4();
    let (scratch, _store, mut journal) = runtime_store(session_id).await;
    let request = journal
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::ApprovalRequested {
                approval_id: "current".into(),
                title: "tool".into(),
                detail: "input".into(),
                command: None,
            },
        ))
        .await
        .unwrap();
    let (sender, mut receiver) = oneshot::channel();
    let pending = PendingApproval {
        id: "current".into(),
        response: Some(sender),
    };
    assert!(!approval_request_matches(
        &journal,
        Some(Uuid::new_v4()),
        false
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    journal.context_events.clear();
    assert!(
        approval_request_matches(&journal, Some(request.id), false),
        "context eviction must not revoke pending request identity"
    );
    let reused = journal
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::ApprovalRequested {
                approval_id: "current".into(),
                title: "replacement request".into(),
                detail: "input".into(),
                command: None,
            },
        ))
        .await
        .unwrap();
    assert!(!approval_request_matches(&journal, Some(request.id), false));
    assert!(approval_request_matches(&journal, Some(reused.id), false));
    pending
        .response
        .unwrap()
        .send(crate::ApprovalDecision::AllowOnce)
        .unwrap();
    assert_eq!(receiver.await.unwrap(), crate::ApprovalDecision::AllowOnce);
    scratch.discard().await;
}

#[tokio::test]
async fn approval_actor_receipt_completes_once_across_clones() {
    let (ack, receiver) = crate::ApprovalAcknowledgement::channel();
    let clone = ack.clone();
    assert!(ack.is_waiting());
    ack.complete(Err("stale request".into()));
    clone.complete(Ok(()));
    assert!(!ack.is_waiting());
    assert_eq!(receiver.await.unwrap(), Err("stale request".into()));
}

// Reverting forks the session with its active goal. Opening the reverted
// session must not spend a provider turn on goal work by itself; the user's
// next message starts the next turn.
#[tokio::test]
async fn reverted_session_waits_for_a_message_before_continuing_its_goal() {
    let root = tempfile::tempdir().unwrap();
    let parent = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(parent).await;
    for event in [
        SessionEvent::new(parent, 0, SessionEventKind::SessionStarted),
        SessionEvent::new(
            parent,
            0,
            SessionEventKind::SessionConfigured {
                cwd: root.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ),
        SessionEvent::new(
            parent,
            0,
            SessionEventKind::GoalUpdated {
                goal: SessionGoal::new("Keep going".to_string(), None),
            },
        ),
    ] {
        journal.append(event).await.unwrap();
    }
    drop(journal);
    let latest = store.state(parent).await.unwrap().latest_sequence;
    let fork = Uuid::new_v4();
    store.fork_before(parent, fork, latest + 1).await.unwrap();

    let seen = RecordedTurns::default();
    let called = Arc::new(Notify::new());
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let executor = Arc::new(RecordingExecutor {
            seen: Arc::clone(&seen),
            called: Arc::clone(&called),
        });
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                fork,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the reverted session settles");
        let Some(event) = event else {
            panic!("actor exited: {:?}", actor.await);
        };
        assert!(
            !matches!(event.kind, SessionEventKind::TurnStarted { .. }),
            "reverting must not start goal work on its own"
        );
        if matches!(
            event.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        ) {
            break;
        }
    }
    assert!(seen.lock().unwrap().is_empty());

    command_tx
        .send(HostCommand::Prompt {
            session_id: fork,
            message_id: Uuid::new_v4(),
            text: "carry on from here".to_string(),
            attachments: Vec::new(),
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, called.notified())
        .await
        .expect("the user's message starts the next turn");
    actor.abort();
    scratch.discard().await;
}

// A stale tool catalog/physical ancestor must not retain control after a human
// handoff, and replay must not quietly crown the physical host again. Exercise
// the real journaled slash action and existing child actors, not a role label.
#[tokio::test]
async fn promote_moves_live_authority_and_restores_without_moving_session_state() {
    for stopped_target in [false, true] {
        let directory = tempdir().unwrap();
        let root = Uuid::new_v4();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        store.create_session(root).await.unwrap();
        let launch = LaunchSession {
            request_id: Uuid::new_v4(),
            cwd: directory.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-6.1-sol".into()),
            effort: Some("high".into()),
            fast: Some(false),
            ultrafast: None,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            name: None,
            initial_prompt: None,
            capabilities: crate::SessionCapabilities {
                multiplayer: false,
                provider_capabilities: test_provider_capabilities(),
                ..Default::default()
            },
            subagent_concurrency_limit: None,
            extension_skill_roots: Vec::new(),
            team_policy: None,
        };
        store
            .append(SessionEvent::new(
                root,
                0,
                SessionEventKind::EffectiveCapabilitiesUpdated {
                    capabilities: launch.capabilities.effective(),
                },
            ))
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let executor: Arc<dyn AgentTurnExecutor> = Arc::new(RecordingExecutor {
            seen: seen.clone(),
            called: Arc::new(Notify::new()),
        });
        let team = SubagentCoordinator::new_with_store_and_executor(
            directory.path(),
            root,
            launch.clone(),
            4,
            executor.clone(),
            store.clone(),
        )
        .unwrap();
        let mut activity = team.subscribe();
        let sibling = team
            .ensure_sidecar("sibling", CodingProvider::Codex, launch.model.clone(), None)
            .await
            .unwrap();
        let successor: crate::SubagentSnapshot = serde_json::from_value(
            team.call_tool_as(
                sibling.session_id,
                "spawn_agent",
                json!({"task_name":"successor", "message":"Remember this existing conversation."}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                if team.get(successor.session_id).await.unwrap().status
                    == crate::SubagentStatus::Ready
                    && team.get(sibling.session_id).await.unwrap().status
                        == crate::SubagentStatus::Ready
                {
                    break;
                }
                activity.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        if stopped_target {
            let mut goal = SessionGoal::new("Keep this existing goal paused".into(), None);
            goal.status = GoalStatus::Paused;
            store
                .append(SessionEvent::new(
                    successor.session_id,
                    0,
                    SessionEventKind::GoalUpdated { goal },
                ))
                .await
                .unwrap();
            team.stop(&successor.task_name).await.unwrap();
            tokio::time::timeout(EVENT_TIMEOUT, async {
                while team.get(successor.session_id).await.unwrap().status
                    != crate::SubagentStatus::Stopped
                {
                    activity.recv().await.unwrap();
                }
            })
            .await
            .unwrap();
        }
        let executions_before_promotion = seen.lock().unwrap().len();
        for id in [successor.session_id, sibling.session_id] {
            store
                .append(SessionEvent::new(
                    root,
                    0,
                    SessionEventKind::SubagentActivity {
                        activity: SubagentActivityKind::Updated,
                        agent: team.get(id).await.unwrap(),
                        event: None,
                    },
                ))
                .await
                .unwrap();
        }
        let mut journal = RuntimeSessionStore::new(store.clone(), Vec::new(), true);
        let (events, mut received) = mpsc::channel(32);
        apply_subagent_action(
            &mut journal,
            &events,
            root,
            None,
            SubagentAction::Promote {
                request_id: Uuid::new_v4(),
                target: successor.task_name.clone(),
                expected_epoch: 0,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(
                received.recv().await.unwrap().kind,
                SessionEventKind::SubagentControl {
                    outcome: crate::SubagentControlOutcome::Failed { .. },
                    ..
                }
            ),
            "unavailable team controls must refuse, not panic the host"
        );
        // Epoch zero clients retain the original physical-root default.
        assert_eq!(team.director().session_id, root);
        for target in ["/root/missing".to_string(), Uuid::new_v4().to_string()] {
            apply_subagent_action(
                &mut journal,
                &events,
                root,
                Some(&team),
                SubagentAction::Promote {
                    request_id: Uuid::new_v4(),
                    target,
                    expected_epoch: 0,
                },
            )
            .await
            .unwrap();
            assert_eq!(team.director().epoch, 0);
            assert!(matches!(
                received.recv().await.unwrap().kind,
                SessionEventKind::SubagentControl {
                    outcome: crate::SubagentControlOutcome::Failed { .. },
                    ..
                }
            ));
        }
        // Restricted eligibility is persisted, not inferred from model or permission mode.
        let mut restricted = launch.capabilities.effective();
        restricted.director_eligible = false;
        store
            .append(SessionEvent::new(
                sibling.session_id,
                0,
                SessionEventKind::EffectiveCapabilitiesUpdated {
                    capabilities: restricted,
                },
            ))
            .await
            .unwrap();
        assert!(team.prepare_promotion(&sibling.task_name, 0).await.is_err());
        store
            .append(SessionEvent::new(
                sibling.session_id,
                0,
                SessionEventKind::EffectiveCapabilitiesUpdated {
                    capabilities: launch.capabilities.effective(),
                },
            ))
            .await
            .unwrap();
        let dispatcher = |actor| {
            crate::AgentToolDispatcher::new(
                SessionGoalTools::disconnected(),
                SessionTodoTools::disconnected(),
                Some(team.clone()),
                crate::LspService::new(directory.path()),
                launch.provider,
                actor,
                true,
                None,
                None,
                directory.path().to_path_buf(),
                None,
                None,
                Some(store.clone()),
                Vec::new(),
                None,
                crate::native_process::ProcessManager::default(),
                PermissionMode::Manual,
            )
        };
        let old_dispatcher = dispatcher(root);
        let promoted_dispatcher = dispatcher(successor.session_id);
        let has_consult = |dispatcher: &crate::AgentToolDispatcher| {
            dispatcher
                .specs()
                .iter()
                .any(|spec| spec["name"] == "consult_model")
        };
        assert!(has_consult(&old_dispatcher));
        assert!(!has_consult(&promoted_dispatcher));
        assert!(
            promoted_dispatcher
                .subscription_mcp_specs(false)
                .iter()
                .any(|spec| spec["name"] == "consult_model"),
            "the actual cached MCP tools/list must already include the future director's tools"
        );
        // Measure only the handoff, before later tests deliberately change the roster.
        let before = store.state(successor.session_id).await.unwrap();
        let sibling_before = store.state(sibling.session_id).await.unwrap();
        apply_subagent_action(
            &mut journal,
            &events,
            root,
            Some(&team),
            SubagentAction::Promote {
                request_id: Uuid::new_v4(),
                target: successor.task_name.clone(),
                expected_epoch: 0,
            },
        )
        .await
        .unwrap();
        // As director the successor now projects its teammates' plans; that
        // refresh is asynchronous and the only thing promotion may add.
        let added: Vec<_> = store
            .events_after(successor.session_id, before.latest_sequence, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .filter(|kind| {
                !matches!(kind, SessionEventKind::AgentPlanProjected { session_id, .. }
                    if *session_id != successor.session_id)
            })
            .collect();
        assert!(
            added.is_empty(),
            "promotion must not rewrite the successor journal: {added:?}"
        );
        assert!(!has_consult(&old_dispatcher));
        assert!(has_consult(&promoted_dispatcher));
        assert_eq!(
            promoted_dispatcher.parent_session_id().await,
            Some(sibling.session_id),
            "provider/access physical-parent attribution must not move with authority"
        );
        assert_eq!(old_dispatcher.parent_session_id().await, None);
        assert_eq!(
            seen.lock().unwrap().len(),
            executions_before_promotion,
            "promotion must not start a model request"
        );
        let denied = old_dispatcher
            .call("consult_peer", json!({"prompt":"old catalog call"}))
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("authority"));
        assert!(team.require_director(root).is_err());
        team.require_director(successor.session_id).unwrap();
        assert_eq!(team.director().epoch, 1);
        loop {
            match received.recv().await.unwrap().kind {
                SessionEventKind::TeamDirectorChanged { .. } => break,
                SessionEventKind::SubagentActivity { .. } => (),
                event => panic!("unexpected handoff event: {event:?}"),
            }
        }
        assert!(matches!(
            received.recv().await.unwrap().kind,
            SessionEventKind::SubagentControl {
                outcome: crate::SubagentControlOutcome::Director { .. },
                ..
            }
        ));
        assert!(
            team.prepare_promotion(&sibling.task_name, 0).await.is_err(),
            "stale epoch must not replace a newer handoff"
        );
        assert_eq!(
            team.prepare_promotion(&successor.task_name, 1)
                .await
                .unwrap(),
            team.director(),
            "already-director is a no-op"
        );
        // Real execution as the old ancestor fails, while the new director controls a sibling.
        let forbidden = team
            .call_tool_as(
                root,
                "interrupt_agent",
                json!({"target": successor.task_name}),
            )
            .await
            .unwrap_err();
        assert!(forbidden.to_string().contains("director"));
        let forbidden = team
            .call_tool_as(
                root,
                "configure_agent",
                json!({"target": successor.task_name, "effort": "medium"}),
            )
            .await
            .unwrap_err();
        assert!(forbidden.to_string().contains("director"));
        let forbidden = team
            .call_tool_as(
                root,
                "control_agent_goal",
                json!({"target": successor.task_name, "goal_action": {"type":"clear"}}),
            )
            .await
            .unwrap_err();
        assert!(forbidden.to_string().contains("director"));
        assert!(
            team.call_tool_as(
                sibling.session_id,
                "interrupt_agent",
                json!({"target": successor.task_name})
            )
            .await
            .is_err(),
            "an ordinary physical parent cannot interrupt the new director"
        );
        assert!(
            team.call_tool_as(
                sibling.session_id,
                "control_agent_goal",
                json!({"target": successor.task_name, "goal_action":{"type":"clear"}})
            )
            .await
            .is_err()
        );
        assert!(
            team.call_tool_as(
                root,
                "interrupt_agent",
                json!({"target": sibling.task_name})
            )
            .await
            .is_err(),
            "the demoted physical root must not retain umbrella team authority"
        );
        let owned: crate::SubagentSnapshot = serde_json::from_value(
            team.call_tool_as(
                sibling.session_id,
                "spawn_agent",
                json!({"task_name":"owned", "message":"Ordinary worker-owned child."}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        team.call_tool_as(
            sibling.session_id,
            "control_agent_goal",
            json!({"target": owned.task_name, "goal_action":{"type":"clear"}}),
        )
        .await
        .unwrap();
        team.call_tool_as(
            sibling.session_id,
            "interrupt_agent",
            json!({"target": owned.task_name}),
        )
        .await
        .unwrap();
        let observed = team
            .call_tool_as(successor.session_id, "wait_agent", json!({"timeout_ms": 1}))
            .await
            .unwrap();
        assert!(
            observed["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|agent| agent["session_id"] == sibling.session_id.to_string()),
            "a promoted director must observe the existing team, not only physical children"
        );
        team.call_tool_as(
            successor.session_id,
            "configure_agent",
            json!({"target": sibling.task_name, "effort": "medium"}),
        )
        .await
        .unwrap();
        assert_eq!(
            store
                .state(sibling.session_id)
                .await
                .unwrap()
                .configuration
                .unwrap()
                .effort
                .as_deref(),
            Some("medium")
        );
        team.stop(&sibling.task_name).await.unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, async {
            while team.get(sibling.session_id).await.unwrap().status
                != crate::SubagentStatus::Stopped
            {
                activity.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(
            team.prepare_promotion(&sibling.task_name, 1).await.is_ok(),
            "regular stopped agents remain eligible"
        );
        store
            .append(SessionEvent::new(
                sibling.session_id,
                0,
                SessionEventKind::StatusChanged {
                    lifecycle: None,
                    status: SessionStatus::Failed,
                    detail: Some("failed eligibility fixture".into()),
                },
            ))
            .await
            .unwrap();
        assert!(
            team.prepare_promotion(&sibling.task_name, 1).await.is_err(),
            "failed agents remain ineligible"
        );
        let (host_commands, mut host_rx) = mpsc::channel(4);
        team.attach_root_commands(host_commands);
        apply_subagent_action(
            &mut journal,
            &events,
            root,
            Some(&team),
            SubagentAction::Stop {
                request_id: Uuid::new_v4(),
                target: "/root".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            received.recv().await.unwrap().kind,
            SessionEventKind::SubagentControl {
                outcome: crate::SubagentControlOutcome::Accepted { .. },
                ..
            }
        ));
        assert!(
            matches!(host_rx.recv().await, Some(HostCommand::Interrupt { session_id }) if session_id == root),
            "ordinary host-member stop must not send team exit"
        );
        assert_eq!(
            team.get(successor.session_id).await.unwrap().status,
            if stopped_target {
                crate::SubagentStatus::Stopped
            } else {
                crate::SubagentStatus::Ready
            }
        );
        let after = store.state(successor.session_id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&before.configuration).unwrap(),
            serde_json::to_value(&after.configuration).unwrap()
        );
        assert_eq!(before.provider_session_id, after.provider_session_id);
        assert_eq!(before.context_generation, after.context_generation);
        assert_eq!(
            serde_json::to_value(&before.goal).unwrap(),
            serde_json::to_value(&after.goal).unwrap()
        );
        assert_eq!(before.todos, after.todos);

        assert_eq!(
            sibling_before
                .configuration
                .as_ref()
                .unwrap()
                .permission_mode,
            after.configuration.as_ref().unwrap().permission_mode
        );
        assert!(team.role_prompt(root).contains("ordinary team member"));
        assert!(
            team.role_prompt(successor.session_id)
                .contains("user-facing voice")
        );
        // Rebuild from canonical recovery: pointer and authority survive an owner restart.
        let recovery = store.recovery(root).await.unwrap();
        assert!(
            recovery
                .subagent_events
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::TeamDirectorChanged { .. }))
        );
        team.stop_all().await;
        let restored = SubagentCoordinator::new_with_store_and_executor(
            directory.path(),
            root,
            launch,
            4,
            executor,
            store.clone(),
        )
        .unwrap();
        restored
            .restore_from_events(&recovery.subagent_events)
            .await
            .unwrap();
        assert_eq!(restored.director(), team.director());
        restored.require_director(successor.session_id).unwrap();
        assert!(restored.require_director(root).is_err());
        assert_eq!(
            restored
                .prepare_promotion("/root", 1)
                .await
                .unwrap()
                .session_id,
            root,
            "the physical host remains eligible for a later human promotion"
        );
        scratch.discard().await;
    }
}

// A run of plain provider output commits as one transaction. Writes and
// streaming deltas recorded in between must still land in the journal and reach
// live delivery in exactly the order they were recorded.
#[tokio::test]
async fn deferred_provider_run_keeps_journal_and_delivery_order() {
    let session_id = Uuid::new_v4();
    let (scratch, store, mut journal) = runtime_store(session_id).await;
    let (events, mut receiver) = mpsc::channel(64);
    let usage = |n: u64| SessionEventKind::ProviderEvent {
        provider: CodingProvider::Claude,
        kind: "native_model_usage".into(),
        payload: serde_json::json!({ "probe": n }),
    };
    let status = SessionEventKind::StatusChanged {
        status: SessionStatus::Running,
        lifecycle: Some(SubagentLifecycle::Running),
        detail: Some("probe".into()),
    };
    assert!(batchable_provider_event(&usage(1)));
    journal.defer(&events, SessionEvent::new(session_id, 0, usage(1)));
    journal.defer(&events, SessionEvent::new(session_id, 0, usage(2)));
    record(&mut journal, &events, session_id, status)
        .await
        .unwrap();
    journal.defer(&events, SessionEvent::new(session_id, 0, usage(3)));
    record_provider_event(
        SessionEventKind::MessageDelta {
            message_id: Uuid::new_v4(),
            delta: "streamed".into(),
        },
        &mut VecDeque::new(),
        &mut HashMap::new(),
        &mut journal,
        &events,
        session_id,
    )
    .await
    .unwrap();
    journal.defer(&events, SessionEvent::new(session_id, 0, usage(4)));
    journal.flush_deferred().await.unwrap();
    drop(events);

    let label = |event: &SessionEvent| match &event.kind {
        SessionEventKind::ProviderEvent { kind, payload, .. } if kind == "native_model_usage" => {
            Some(format!("usage {}", payload["probe"]))
        }
        SessionEventKind::StatusChanged { .. } => Some("status".to_string()),
        // The live store hands the delta back as the streamed message snapshot.
        SessionEventKind::Message {
            actor: EventActor::Assistant,
            ..
        } => Some("delta".to_string()),
        _ => None,
    };
    let mut delivered = Vec::new();
    while let Some(event) = receiver.recv().await {
        delivered.extend(label(&event));
    }
    assert_eq!(
        delivered,
        [
            "usage 1", "usage 2", "status", "usage 3", "delta", "usage 4"
        ]
    );
    let journaled = store
        .read(session_id)
        .await
        .unwrap()
        .iter()
        .filter_map(label)
        .collect::<Vec<_>>();
    assert_eq!(journaled, delivered);
    drop((store, journal));
    scratch.discard().await;
}

// A session left idle past its prompt cache deadline compacts once, so the next
// turn does not re-read the whole context uncached.
#[tokio::test(flavor = "current_thread")]
async fn idle_session_compacts_once_before_its_prompt_cache_expires() {
    struct IdleExecutor(AtomicUsize);

    #[async_trait::async_trait]
    impl AgentTurnExecutor for IdleExecutor {
        fn uses_native_harness(&self, _: CodingProvider) -> bool {
            true
        }

        fn idle_compaction(
            &self,
            _: CodingProvider,
            _: &str,
            _: Option<&str>,
        ) -> Option<crate::agent::IdleCompaction> {
            Some(crate::agent::IdleCompaction {
                after: Duration::from_millis(200),
                min_context_tokens: 1_000,
            })
        }

        async fn execute(
            &self,
            _: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            events
                .send(SessionEventKind::UsageUpdated {
                    provider_duration_ms: 1,
                    turn_id: None,
                    provider_context_reused: None,
                    input_tokens: 5_000,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                    total_tokens: 5_010,
                    cost_microusd: None,
                    cost_basis: String::new(),
                    cost_usd: None,
                    context_tokens: Some(5_000),
                    context_window_tokens: Some(1_000_000),
                })
                .await?;
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "done".into(),
            })
        }

        async fn compact_native(
            &self,
            _: crate::ModelAccessContext,
            _: CodingProvider,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: bool,
            _: Vec<borg_provider::provider::ModelMessage>,
            _: Option<u64>,
            _: Option<mpsc::UnboundedSender<crate::NativeCompactionProgress>>,
        ) -> Result<crate::AgentCompaction> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(crate::AgentCompaction {
                summary: "summary".into(),
                usage: ProviderCallUsage::default(),
                provider_session_id: None,
            })
        }
    }

    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let executor = Arc::new(IdleExecutor(AtomicUsize::new(0)));
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        let executor = Arc::clone(&executor);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Claude,
                    model: Some("claude-test".into()),
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("do the work".into()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    loop {
        let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("the idle session compacts")
            .expect("session remains attached");
        if let SessionEventKind::ProviderEvent { kind, payload, .. } = event.kind
            && kind == "context_compaction"
            && payload["status"] == "completed"
        {
            assert_eq!(payload["trigger"], "cache_expiry");
            break;
        }
    }
    // Long past a second deadline: one attempt per idle stretch.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(executor.0.load(Ordering::Acquire), 1);
    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

// A carried active-goal appendix must not outlive a pause during a long turn.
// Read through the actor channel on every request, without changing authority.
#[tokio::test]
async fn live_request_context_refetches_goal_state_without_resuming() {
    let directory = tempfile::tempdir().unwrap();
    let (requests, mut receiver) = mpsc::channel::<SessionGoalToolCall>(1);
    let goals = SessionGoalTools { requests };
    let responder = tokio::spawn(async move {
        let mut goal = SessionGoal::new("unfinished task".into(), None);
        for status in [
            Some(GoalStatus::Active),
            Some(GoalStatus::Paused),
            Some(GoalStatus::Blocked),
            Some(GoalStatus::Complete),
            None,
        ] {
            let call = receiver.recv().await.unwrap();
            assert_eq!(call.request, SessionGoalToolRequest::Get);
            let current = status.map(|status| {
                goal.status = status;
                goal.clone()
            });
            call.response
                .send(Ok(SessionGoalToolResponse {
                    goal: current,
                    remaining_tokens: None,
                }))
                .unwrap();
        }
    });
    let dispatcher = crate::subagents::AgentToolDispatcher::new(
        goals,
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        Uuid::new_v4(),
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        crate::PermissionMode::FullAccess,
    );
    for status in ["active", "paused", "blocked", "complete", "none"] {
        let prompt = dispatcher.subagent_count_prompt().await;
        assert!(prompt.contains(&format!("Live goal state: {status}")));
        if matches!(status, "paused" | "blocked") {
            assert!(prompt.contains("explicit human resume authorization"));
        }
    }
    responder.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn work_plan_wait_has_no_idle_timer_and_filters_other_workspaces() {
    let workspace = Uuid::new_v4();
    let (changes, receiver) = broadcast::channel(8);
    let mut receiver = Some(receiver);
    let waiting = next_work_plan_change(&mut receiver, workspace);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    tokio::time::advance(Duration::from_secs(3600)).await;
    assert!(futures::poll!(&mut waiting).is_pending());
    changes.send(Uuid::new_v4()).unwrap();
    assert!(futures::poll!(&mut waiting).is_pending());
    changes.send(workspace).unwrap();
    assert!(futures::poll!(&mut waiting).is_ready());
}

#[tokio::test]
async fn interrupted_native_image_steer_is_replayed_once() {
    use borg_provider::provider::ModelMessage;

    let directory = tempdir().unwrap();
    let path = directory.path().join("scene.png");
    image::DynamicImage::new_rgba8(2, 2).save(&path).unwrap();
    let image_message = crate::native_harness::native_user_message(
        directory.path(),
        "inspect this frame",
        std::slice::from_ref(&path),
    )
    .await
    .unwrap();
    for already_recorded in [true, false] {
        let session_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let mut kinds = vec![
            SessionEventKind::TurnStarted {
                message_id: turn_id,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
            },
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".into(),
                payload: serde_json::to_value(ModelMessage::user("inspect the scene")).unwrap(),
            },
        ];
        if already_recorded {
            kinds.push(SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "native_model_message".into(),
                payload: serde_json::to_value(&image_message).unwrap(),
            });
        }
        kinds.extend([
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "inspect this frame".into(),
                attachments: vec![path.clone()],
                status: MessageStatus::Complete,
                delivery: None,
            },
            SessionEventKind::TurnCompleted {
                message_id: turn_id,
                provider_session_id: None,
                final_text: String::new(),
                error: Some("turn interrupted".into()),
            },
        ]);
        let events = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| SessionEvent::new(session_id, i as u64 + 1, kind))
            .collect::<Vec<_>>();
        let replay = native_conversation_with_historical_images(
            &events,
            CodingProvider::Codex,
            directory.path(),
        )
        .await
        .unwrap();
        assert_eq!(
            replay,
            vec![
                ModelMessage::user("inspect the scene"),
                image_message.clone()
            ],
            "interrupted recovery must retain an image input once, whether or not its native message was recorded"
        );
    }
}

#[tokio::test]
async fn pending_input_cancellation_keeps_recovery_before_delivery_without_a_plain_stop() {
    let session_id = Uuid::new_v4();
    let interrupt = SessionInterrupt::default();
    let turn = tokio::spawn(std::future::pending::<()>());
    interrupt.install(turn.abort_handle());
    let (_normal_tx, normal_rx) = mpsc::channel(1);
    let (priority_tx, priority_rx) = mpsc::channel(2);
    let mut inbox = HostCommandInbox::new(
        normal_rx,
        Some((priority_rx, interrupt.clone())),
        session_id,
    );
    interrupt.request_pending_input();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), turn)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    assert!(
        inbox.try_recv_priority().is_none(),
        "a pending-input flush must not synthesize a goal-pausing stop"
    );
    priority_tx
        .try_send(HostCommand::RecoverPendingInput {
            session_id,
            prompts: Vec::new(),
        })
        .unwrap();
    priority_tx
        .try_send(HostCommand::FlushPendingInput { session_id })
        .unwrap();
    assert!(matches!(
        inbox.try_recv_priority(),
        Some(HostCommand::RecoverPendingInput { .. })
    ));
    assert!(matches!(
        inbox.try_recv_priority(),
        Some(HostCommand::FlushPendingInput { .. })
    ));
    interrupt.settle();
    let replacement = tokio::spawn(async {});
    interrupt.install(replacement.abort_handle());
    assert!(
        replacement.await.is_ok(),
        "the consumed flush must not abort its replacement turn"
    );
}

struct PrivateInputExecutor {
    first_party: bool,
    saved: bool,
}
#[async_trait::async_trait]
impl AgentTurnExecutor for PrivateInputExecutor {
    async fn execute(
        &self,
        turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        mut controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        if self.first_party {
            let receipt = turn.agent_tools.call("request_secret", json!({"provider":"anthropic","reason":"Integration test","timeout_seconds":10})).await?;
            assert_eq!(
                receipt["status"],
                if self.saved { "saved" } else { "declined" }
            );
            assert!(!receipt.to_string().contains("private-test-value"));
            assert!(
                controls.as_mut().unwrap().try_recv().is_err(),
                "first-party secret answers must never go to a provider control channel"
            );
        } else {
            events
                .send(SessionEventKind::ProviderInteractionRequested {
                    interaction_id: "provider-private".into(),
                    kind: "question".into(),
                    title: "Private input".into(),
                    detail: "Test only".into(),
                    payload: json!({"questions":[{"id":"password","isSecret":true}]}),
                })
                .await?;
            match controls.as_mut().unwrap().recv().await {
                Some(AgentTurnControl::ProviderInteractionResponse { response, .. }) => assert_eq!(
                    response["answers"]["password"]["answers"][0],
                    "private-test-value"
                ),
                _ => panic!("expected transient provider response"),
            }
        }
        Ok(AgentTurnResult {
            provider_session_id: None,
            final_text: "Private interaction complete".into(),
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn private_interactions_keep_raw_answers_out_of_durable_history() {
    // A child process owns its credential environment; no test or developer
    // session can accidentally read or overwrite real provider credentials.
    if std::env::var_os("BORG_PRIVATE_INPUT_TEST_CHILD").is_none() {
        let home = tempdir().unwrap();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session::tests::private_interactions_keep_raw_answers_out_of_durable_history",
                "--nocapture",
            ])
            .env("BORG_HOME", home.path())
            .env("BORG_PRIVATE_INPUT_TEST_CHILD", "1")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let credentials = home.path().join("credentials.json");
        assert!(
            std::fs::read_to_string(&credentials)
                .unwrap()
                .contains("private-test-value")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(credentials).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        return;
    }
    for (first_party, saved) in [(false, false), (true, false), (true, true)] {
        let root = tempdir().unwrap();
        let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
        let store: Arc<dyn SessionStore> = Arc::new(store);
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.unwrap();
        let (commands, command_rx) = mpsc::channel(8);
        let (event_tx, mut events) = mpsc::channel(64);
        let actor = tokio::spawn({
            let root_path = root.path().to_path_buf();
            let store = store.clone();
            async move {
                run_session_actor(
                    &root_path.join("session.lock"),
                    session_id,
                    LaunchSession {
                        request_id: Uuid::new_v4(),
                        cwd: root_path.clone(),
                        provider: CodingProvider::Codex,
                        model: None,
                        effort: None,
                        fast: Some(false),
                        ultrafast: None,
                        response_language: crate::ResponseLanguage::Auto,
                        permission_mode: PermissionMode::Manual,
                        name: None,
                        initial_prompt: Some("Request private input".into()),
                        capabilities: Default::default(),
                        subagent_concurrency_limit: None,
                        extension_skill_roots: Vec::new(),
                        team_policy: None,
                    },
                    command_rx,
                    event_tx,
                    Arc::new(PrivateInputExecutor { first_party, saved }),
                    store,
                )
                .await
            }
        });
        let id = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = events.recv().await.unwrap();
                if let SessionEventKind::ProviderInteractionRequested { interaction_id, .. } =
                    event.kind
                {
                    break interaction_id;
                }
            }
        })
        .await
        .unwrap();
        commands
            .send(HostCommand::RespondToProviderInteraction {
                session_id,
                interaction_id: id,
                response: if saved {
                    json!({"answers":{"api_key":{"answers":["private-test-value"]}}})
                } else if first_party {
                    json!({"answers":{}})
                } else {
                    json!({"answers":{"password":{"answers":["private-test-value"]}}})
                },
                expected_request: None,
                acknowledgement: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = events.recv().await.unwrap();
                if let SessionEventKind::TurnCompleted { error, .. } = event.kind {
                    assert!(error.is_none(), "{error:?}");
                    break;
                }
            }
        })
        .await
        .unwrap();
        let durable = store.read(session_id).await.unwrap();
        assert!(
            !serde_json::to_string(&durable)
                .unwrap()
                .contains("private-test-value")
        );
        assert!(durable.iter().any(|event| matches!(&event.kind, SessionEventKind::ProviderInteractionResolved { response, .. } if response["redacted"] == true || response["status"] == "declined" || response["status"] == "saved")));
        commands
            .send(HostCommand::Stop { session_id })
            .await
            .unwrap();
        actor.await.unwrap().unwrap();
        scratch.discard().await;
    }
}

// Switching to Go must choose native replay before constructing the next turn,
// not keep the CLI executor that was bound when this session first started.
#[tokio::test]
async fn model_switch_rebinds_the_live_executor_before_replaying_context() {
    struct SwitchingExecutor {
        native: bool,
        seen: mpsc::UnboundedSender<(bool, AgentTurn)>,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for SwitchingExecutor {
        async fn for_session(
            &self,
            _: Uuid,
            _: &dyn SessionStore,
            model: Option<&str>,
        ) -> Result<Option<Arc<dyn AgentTurnExecutor>>> {
            Ok(Some(Arc::new(Self {
                native: model.is_some_and(borg_provider::provider::opencode_model::is_go_model),
                seen: self.seen.clone(),
            })))
        }
        fn uses_native_harness(&self, _: CodingProvider) -> bool {
            self.native
        }
        async fn execute(
            &self,
            turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            self.seen.send((self.native, turn)).unwrap();
            events
                .send(SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::Assistant,
                    text: "first reply".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                })
                .await
                .unwrap();
            Ok(AgentTurnResult {
                provider_session_id: Some("old-cli-thread".into()),
                final_text: "first reply".into(),
            })
        }
    }
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let (commands, command_rx) = mpsc::channel(8);
    let (events, mut event_rx) = mpsc::channel(128);
    let (seen, mut turns) = mpsc::unbounded_channel();
    let actor = tokio::spawn({
        let store = store.clone();
        let cwd = root.path().to_path_buf();
        async move {
            run_session_actor(
                &cwd.join("session.lock"),
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd: cwd.clone(),
                    provider: CodingProvider::OpenCode,
                    model: Some("opencode/legacy".into()),
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::Manual,
                    name: None,
                    initial_prompt: None,
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                events,
                Arc::new(SwitchingExecutor {
                    native: false,
                    seen,
                }),
                store,
            )
            .await
        }
    });
    for (index, text) in ["preserve my original request", "continue on Go"]
        .into_iter()
        .enumerate()
    {
        if index == 1 {
            commands
                .send(HostCommand::Configure {
                    session_id,
                    action: crate::SessionConfigAction::SetModel {
                        model: "opencode-go/deepseek-v4.1-flash".into(),
                    },
                })
                .await
                .unwrap();
        }
        let message_id = Uuid::new_v4();
        commands
            .send(HostCommand::Prompt {
                session_id,
                message_id,
                text: text.into(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .unwrap();
        loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let SessionEventKind::TurnCompleted {
                message_id: id,
                error,
                ..
            } = event.kind
                && id == message_id
            {
                assert!(error.is_none(), "{error:?}");
                break;
            }
        }
    }
    let (native, _) = turns.recv().await.unwrap();
    assert!(!native);
    let (native, turn) = turns.recv().await.unwrap();
    assert!(native, "model switch must rebind before admission");
    assert!(
        turn.provider_session_id.is_none(),
        "never reuse the old CLI thread"
    );
    assert_eq!(turn.prompt, "continue on Go");
    let replay = serde_json::to_string(&turn.conversation).unwrap();
    assert!(replay.contains("preserve my original request"), "{replay}");
    assert!(replay.contains("first reply"), "{replay}");
    commands
        .send(HostCommand::Stop { session_id })
        .await
        .unwrap();
    actor.await.unwrap().unwrap();
    scratch.discard().await;
}

#[test]
fn estimated_post_compaction_context_tokens_counts_summary_and_retained_tail() {
    let session_id = Uuid::new_v4();
    let summary = "Checkpoint summary ".repeat(40);
    let tail = vec![borg_provider::provider::ModelMessage::user(
        "Recent retained request ".repeat(20),
    )];
    let events = vec![SessionEvent {
        id: Uuid::new_v4(),
        session_id,
        sequence: 1,
        created_at: chrono::Utc::now(),
        kind: SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: serde_json::json!({
                "status": "completed",
                "native": true,
                "summary": summary,
                COMPACTION_RETAINED_TAIL_FIELD: tail,
            }),
        },
    }];
    let tokens = estimated_post_compaction_context_tokens(&events, CodingProvider::Codex);
    assert!(
        tokens > 0,
        "post-compaction context tokens must count the summary and retained tail, got {tokens}"
    );
}

/// Streams tool events at a steady rate until cancelled, like a busy model.
struct SteadyExecutor {
    aborted_at: Arc<Mutex<Option<std::time::Instant>>>,
    sent: Arc<std::sync::atomic::AtomicU64>,
    interval: Duration,
}

#[async_trait::async_trait]
impl AgentTurnExecutor for SteadyExecutor {
    async fn execute(
        &self,
        _turn: AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<AgentTurnControl>>,
    ) -> Result<AgentTurnResult> {
        let _marker = AbortMarker(Arc::clone(&self.aborted_at));
        let mut index = 0u64;
        loop {
            index += 1;
            for kind in [
                SessionEventKind::ToolStarted {
                    tool_call_id: format!("steady-{index}"),
                    name: "exec_command".into(),
                    input: serde_json::json!({"cmd": "echo"}),
                    input_ref: None,
                    parent_tool_call_id: None,
                },
                SessionEventKind::ToolCompleted {
                    tool_call_id: format!("steady-{index}"),
                    output: "ok".into(),
                    output_ref: None,
                    is_error: false,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: None,
                },
            ] {
                events.send(kind).await.ok();
                self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            tokio::time::sleep(self.interval).await;
        }
    }
}

/// Escape must not wait for the turn's backlog to commit one event at a time.
///
/// The model stopped within 0.2s, but with every journal commit slowed to
/// 250ms the observer saw the turn end 33s later: the drain after an interrupt
/// committed each of ~128 buffered events alone. On a loaded host commits took
/// over a second, so a stop took minutes. The tail now commits as one run, so
/// the wait is a few commits whatever the backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn escape_does_not_commit_the_turn_backlog_one_event_at_a_time() {
    let commit_ms = 200;
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    for statement in [
        format!(
            "create function probe_commit_delay() returns trigger language plpgsql as $$ begin \
             if current_setting('probe.slept', true) is distinct from txid_current()::text then \
             perform set_config('probe.slept', txid_current()::text, true); \
             perform pg_sleep({commit_ms} / 1000.0); end if; return null; end $$"
        ),
        "create constraint trigger probe_commit_delay after insert on session_events \
         deferrable initially deferred for each row execute function probe_commit_delay()"
            .to_string(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(store.pool())
            .await
            .unwrap();
    }
    let store: Arc<dyn SessionStore> = Arc::new(store);
    store.create_session(session_id).await.unwrap();
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel::<SessionEvent>(1024);
    let completed_at = Arc::new(Mutex::new(None::<std::time::Instant>));
    let observer = tokio::spawn({
        let completed_at = Arc::clone(&completed_at);
        async move {
            while let Some(event) = event_rx.recv().await {
                if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
                    completed_at
                        .lock()
                        .unwrap()
                        .get_or_insert_with(std::time::Instant::now);
                }
            }
        }
    });
    let aborted_at = Arc::new(Mutex::new(None));
    let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let executor = Arc::new(SteadyExecutor {
        aborted_at: Arc::clone(&aborted_at),
        sent: Arc::clone(&sent),
        interval: Duration::from_millis(20),
    });
    let actor = tokio::spawn({
        let journal_path = root.path().join("session.lock");
        let cwd = root.path().to_path_buf();
        let store = Arc::clone(&store);
        async move {
            run_session_actor(
                &journal_path,
                session_id,
                LaunchSession {
                    request_id: Uuid::new_v4(),
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: Some(false),
                    ultrafast: None,
                    response_language: crate::ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    name: None,
                    initial_prompt: Some("stream".to_string()),
                    capabilities: Default::default(),
                    subagent_concurrency_limit: None,
                    extension_skill_roots: Vec::new(),
                    team_policy: None,
                },
                command_rx,
                event_tx,
                executor,
                store,
            )
            .await
        }
    });
    // Fill the provider channel: the actor commits slower than this streams.
    while sent.load(std::sync::atomic::Ordering::Relaxed) < 200 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requested = std::time::Instant::now();
    command_tx
        .send(HostCommand::Interrupt { session_id })
        .await
        .unwrap();
    let deadline = requested + Duration::from_secs(120);
    while completed_at.lock().unwrap().is_none() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let completed = completed_at
        .lock()
        .unwrap()
        .map(|at| at.duration_since(requested))
        .expect("the interrupted turn ends");
    command_tx.send(HostCommand::Stop { session_id }).await.ok();
    let _ = tokio::time::timeout(Duration::from_secs(30), actor).await;
    observer.abort();
    // A few commits; the per-event drain took over a hundred.
    assert!(
        completed < Duration::from_secs(5),
        "the turn ended {completed:?} after Escape with {commit_ms}ms commits"
    );
    scratch.discard().await;
}

// Streaming reasoning deltas and periodic snapshots must not trigger one
// Postgres live-state commit per token; they must deliver live immediately,
// coalesce store writes, and still archive the exact full text at completion.
#[tokio::test]
async fn streaming_reasoning_deltas_coalesce_live_store_writes_and_archive_full_text() {
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let reasoning_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let expected_reasoning: String = (0..200).map(|i| format!("tok{i} ")).collect();

    struct BurstReasoningExecutor {
        reasoning_id: Uuid,
        message_id: Uuid,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutor for BurstReasoningExecutor {
        async fn execute(
            &self,
            _turn: AgentTurn,
            events: mpsc::Sender<SessionEventKind>,
            _controls: Option<mpsc::Receiver<AgentTurnControl>>,
        ) -> Result<AgentTurnResult> {
            events
                .send(SessionEventKind::ReasoningBlockStarted {
                    reasoning_id: self.reasoning_id,
                })
                .await
                .unwrap();
            let mut acc = String::new();
            for i in 0..200 {
                let chunk = format!("tok{i} ");
                acc.push_str(&chunk);
                events
                    .send(SessionEventKind::ReasoningBlockDelta {
                        reasoning_id: self.reasoning_id,
                        delta: chunk,
                    })
                    .await
                    .unwrap();
                if i % 5 == 0 {
                    events
                        .send(SessionEventKind::ReasoningBlockSnapshot {
                            reasoning_id: self.reasoning_id,
                            text: acc.clone(),
                        })
                        .await
                        .unwrap();
                }
            }
            events
                .send(SessionEventKind::ReasoningBlockCompleted {
                    reasoning_id: self.reasoning_id,
                })
                .await
                .unwrap();
            events
                .send(SessionEventKind::MessageDelta {
                    message_id: self.message_id,
                    delta: "done".into(),
                })
                .await
                .unwrap();
            events
                .send(SessionEventKind::Message {
                    message_id: self.message_id,
                    actor: EventActor::Assistant,
                    text: "done".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                })
                .await
                .unwrap();
            Ok(AgentTurnResult {
                provider_session_id: None,
                final_text: "done".into(),
            })
        }
    }

    let (command_tx, command_rx) = mpsc::channel(16);
    let (event_tx, mut event_rx) = mpsc::channel(512);
    let executor = Arc::new(BurstReasoningExecutor {
        reasoning_id,
        message_id,
    });
    let lock_dir = tempfile::tempdir().unwrap();
    let lock_path = lock_dir.path().join("session.lock");
    let actor_store: Arc<dyn SessionStore> = Arc::new(store.clone());
    let actor = tokio::spawn(async move {
        run_session_actor(
            &lock_path,
            session_id,
            LaunchSession {
                request_id: Uuid::new_v4(),
                cwd: std::env::temp_dir(),
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: Some(false),
                ultrafast: None,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                name: None,
                initial_prompt: Some("think".to_string()),
                capabilities: Default::default(),
                subagent_concurrency_limit: None,
                extension_skill_roots: Vec::new(),
                team_policy: None,
            },
            command_rx,
            event_tx,
            executor,
            actor_store,
        )
        .await
    });

    let mut live_reasoning = String::new();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = event_rx.recv().await {
            if let SessionEventKind::ReasoningBlockDelta {
                reasoning_id: id,
                ref delta,
            } = event.kind
                && id == reasoning_id
            {
                live_reasoning.push_str(delta);
            }
            if matches!(event.kind, SessionEventKind::TurnCompleted { .. }) {
                break;
            }
        }
    })
    .await
    .expect("turn completes");

    assert_eq!(live_reasoning, expected_reasoning);
    let live_revision: i64 = sqlx::query_scalar("select live_revision from sessions where id = $1")
        .bind(session_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
    // 200 deltas + 40 snapshots used to produce ~240 live_revision bumps;
    // coalescing keeps Postgres live writes to a handful (start + anchor + tail).
    assert!(
        live_revision < 20,
        "expected coalesced live_revision < 20 for 200 deltas + 40 snapshots, got {live_revision}"
    );
    let archived = store
        .read(session_id)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event.kind {
            SessionEventKind::ProviderEvent { kind, payload, .. }
                if kind == "reasoning_snapshot" && payload["complete"] == true =>
            {
                payload["text"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .expect("completed reasoning snapshot archived");
    assert_eq!(archived, expected_reasoning);

    command_tx.send(HostCommand::Stop { session_id }).await.ok();
    let _ = tokio::time::timeout(EVENT_TIMEOUT, actor).await;
    scratch.discard().await;
}
