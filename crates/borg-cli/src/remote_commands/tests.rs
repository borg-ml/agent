use super::*;
use borg_provider::provider::ClaudeRateLimitWindow;
use borg_remote::session_store::postgres::PostgresSessionStore;
use std::io::Read as _;
use std::time::{Duration, Instant};
use tempfile::tempdir;
#[cfg(unix)]
use tokio::io::AsyncReadExt;

// A process that survives an atomic update must be able to launch a session
// host; type checking cannot catch Linux's ` (deleted)` current_exe value.
#[cfg(target_os = "linux")]
#[test]
fn detached_host_uses_replacement_after_atomic_update() {
    let directory = tempdir().unwrap();
    let installed = directory.path().join("borg");
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &installed).unwrap();
    let deleted = PathBuf::from(format!("{} (deleted)", installed.display()));

    let replacement = detached_host_executable(&deleted).unwrap();
    assert_eq!(replacement, installed);
    assert!(
        std::process::Command::new(replacement)
            .arg("--help")
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::remove_file(&installed).unwrap();
    let live = detached_host_executable(&deleted).unwrap();
    assert_eq!(live, PathBuf::from("/proc/self/exe"));
    assert!(
        std::process::Command::new(live)
            .arg("--help")
            .output()
            .unwrap()
            .status
            .success()
    );
}

// The child must distinguish a bare launch from an explicit provider choice,
// otherwise it cannot apply the user's saved model preference.
#[test]
fn detached_host_preserves_implicit_provider_selection() {
    let mut args = LocalAgentCliArgs::resume(None);
    let mut command = TokioCommand::new("borg");
    append_session_host_arguments(&mut command, &args, true).unwrap();
    assert!(!command.as_std().get_args().any(|arg| arg == "--provider"));

    args.provider = Some(crate::cli::RemoteProviderArg::Codex);
    let mut command = TokioCommand::new("borg");
    append_session_host_arguments(&mut command, &args, true).unwrap();
    let forwarded: Vec<_> = command.as_std().get_args().collect();
    assert!(
        forwarded
            .windows(2)
            .any(|pair| pair == ["--provider", "codex"])
    );
}

#[test]
fn force_quit_does_not_wait_for_runtime_teardown() {
    const CHILD: &str = "BORG_TEST_FORCE_QUIT_CHILD";
    const FORCE_QUIT_SESSION: &str = "6f5c1a8e-3b2d-4c7a-9e1f-2a4b6c8d0e12";
    if std::env::var_os(CHILD).is_some() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (started, ready) = std::sync::mpsc::channel();
        runtime.spawn_blocking(move || {
            started.send(()).expect("started");
            std::thread::sleep(Duration::from_secs(60));
        });
        ready.recv().expect("blocking task started");
        force_quit(
            &mut None,
            &AtomicBool::new(false),
            Some(Uuid::parse_str(FORCE_QUIT_SESSION).expect("session id")),
        );
    }

    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "remote_commands::tests::force_quit_does_not_wait_for_runtime_teardown",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start force-quit child");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            assert_eq!(status.code(), Some(130));
            let mut stdout = String::new();
            child
                .stdout
                .take()
                .expect("child stdout")
                .read_to_string(&mut stdout)
                .expect("read child stdout");
            assert!(
                stdout.contains(&format!("borg resume {FORCE_QUIT_SESSION}")),
                "forced exit must print the resume command: {stdout:?}"
            );
            break;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill stuck child");
            child.wait().expect("reap stuck child");
            panic!("force quit waited for runtime teardown");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn tool_click_behavior_accepts_fullscreen_and_inline_modes() {
    assert_eq!(
        parse_tool_click_behavior("fullscreen"),
        Some(ToolClickBehavior::Fullscreen)
    );
    assert_eq!(
        parse_tool_click_behavior("inline"),
        Some(ToolClickBehavior::Inline)
    );
    assert_eq!(parse_tool_click_behavior("sideways"), None);
}

#[tokio::test]
async fn directory_options_respects_the_configured_recent_limit() {
    let directory = tempdir().expect("session directory");
    let current = directory.path().join("current");
    fs::create_dir(&current).unwrap();
    let mut recent_paths = Vec::new();
    for index in 0..7 {
        let path = directory.path().join(format!("recent-{index}"));
        fs::create_dir(&path).unwrap();
        recent_paths.push(path);
    }
    let missing = directory.path().join("missing");
    let (_scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    for cwd in
        recent_paths
            .iter()
            .cloned()
            .chain([current.clone(), missing, recent_paths[0].clone()])
    {
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.unwrap();
        for event in [
            SessionEvent::new(session_id, 1, SessionEventKind::SessionStarted),
            SessionEvent::new(
                session_id,
                2,
                SessionEventKind::SessionConfigured {
                    cwd,
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    speed_support: Default::default(),
                },
            ),
            SessionEvent::new(
                session_id,
                3,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "real resumable work".to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ),
        ] {
            store.append(event).await.unwrap();
        }
    }

    let options = directory_options(&store, &current, 5).await.unwrap();
    let recent: Vec<_> = options
        .iter()
        .filter(|option| option.recent)
        .map(|option| option.path.clone())
        .collect();
    assert_eq!(recent.len(), 5);
    assert_eq!(recent.iter().cloned().collect::<HashSet<_>>().len(), 5);
    assert!(recent.iter().all(|path| recent_paths.contains(path)));
    assert!(!recent.contains(&current));

    let hidden = directory_options(&store, &current, 0).await.unwrap();
    assert!(hidden.iter().all(|option| !option.recent));
}

#[tokio::test]
async fn goal_dispatch_does_not_wait_for_a_full_command_queue() {
    let session_id = Uuid::new_v4();
    let (sender, mut receiver) = mpsc::channel(1);
    sender
        .send(HostCommand::Goal {
            session_id,
            action: GoalAction::Pause,
        })
        .await
        .expect("seed command queue");

    assert!(dispatch_host_command_without_blocking(
        &sender,
        HostCommand::Goal {
            session_id,
            action: GoalAction::Resume,
        },
    ));
    assert!(matches!(
        receiver.recv().await,
        Some(HostCommand::Goal {
            session_id: received_session,
            action: GoalAction::Pause,
        }) if received_session == session_id
    ));
    assert!(matches!(
        receiver.recv().await,
        Some(HostCommand::Goal {
            session_id: received_session,
            action: GoalAction::Resume,
        }) if received_session == session_id
    ));
}

#[tokio::test]
async fn prompt_dispatch_does_not_block_input_while_the_journal_is_blocked() {
    let directory = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    store
        .create_session(session_id)
        .await
        .expect("create session");
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: directory.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: None,
            effort: None,
            fast: false,
            ultrafast: false,
            response_language: ResponseLanguage::Auto,
            permission_mode: PermissionMode::FullAccess,
            speed_support: Default::default(),
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .expect("initialize session journal");
    }

    // Block durable appends the way real contention does -- an exclusive lock
    // on the event table -- rather than by taking any one backend's writer
    // lock. What is under test is the input path, not the database.
    let mut blocked = store.pool().begin().await.expect("writer transaction");
    sqlx::query("lock table session_events in share mode")
        .execute(&mut *blocked)
        .await
        .expect("hold the journal against appends");

    let (commands_tx, mut commands_rx) = mpsc::channel(1);
    let durable_store: Arc<dyn SessionStore> = store.clone();
    let (operations, mut completions, dispatcher) =
        spawn_ui_interaction_dispatcher(durable_store, commands_tx.clone());
    let text = "keep typing while persistence waits".to_string();
    let command = HostCommand::Prompt {
        session_id,
        message_id,
        text: text.clone(),
        attachments: Vec::new(),
        output_schema: None,
        delivery: PromptDelivery::Queue,
    };
    let submission = UiPromptSubmission {
        journal_session_id: session_id,
        target: None,
        message_id,
        text: text.clone(),
        rejected_text: text.clone(),
        attachments: Vec::new(),
        delivery: PromptDelivery::Queue,
        command: Some(command),
        kind: PromptSubmissionKind::Queue,
        started_idle_turn: false,
    };
    let mut pending_prompt_ids = HashSet::new();

    let started = Instant::now();
    dispatch_ui_prompt(&operations, &mut pending_prompt_ids, submission).expect("enqueue prompt");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the input path waited on durable prompt admission"
    );
    assert_eq!(pending_prompt_ids, HashSet::from([message_id]));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), commands_rx.recv())
            .await
            .is_err(),
        "the prompt reached the actor before its journal write completed"
    );
    assert!(dispatch_host_command_without_blocking(
        &commands_tx,
        HostCommand::Interrupt { session_id },
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(100), commands_rx.recv())
            .await
            .expect("urgent interrupt waited behind prompt persistence"),
        Some(HostCommand::Interrupt {
            session_id: interrupted,
        }) if interrupted == session_id
    ));

    blocked.rollback().await.expect("release the journal");
    let routed = tokio::time::timeout(Duration::from_secs(5), commands_rx.recv())
        .await
        .expect("prompt was not routed after the journal was released")
        .expect("command channel closed");
    assert!(matches!(
        routed,
        HostCommand::Prompt {
            session_id: routed_session,
            message_id: routed_message,
            ..
        } if routed_session == session_id && routed_message == message_id
    ));
    let completion = tokio::time::timeout(Duration::from_secs(5), completions.recv())
        .await
        .expect("prompt completion timed out");
    assert!(matches!(
        completion,
        Some(UiInteractionCompletion::Prompt {
            submission,
            outcome: UiPromptOutcome::Routed,
        }) if submission.message_id == message_id
    ));
    assert_eq!(
        store
            .state(session_id)
            .await
            .expect("durable projection")
            .latest_prompt
            .as_deref(),
        Some(text.as_str())
    );

    drop(operations);
    tokio::time::timeout(Duration::from_secs(5), dispatcher)
        .await
        .expect("dispatcher did not drain")
        .expect("dispatcher task panicked");
    scratch.discard().await;
}

/// A second launcher for a session that already has an owner must stand down,
/// and must not wait on a busy journal to discover that.
///
/// The journal is held against writers for the duration, the way a working
/// host holds it. Readers are deliberately left free: the contract is that a
/// losing launcher exits promptly without stopping the winner, not that it
/// never reads. A launcher that waited on the writer would hang here rather
/// than fail, so the timeout is the assertion.
#[tokio::test]
#[cfg(unix)]
async fn competing_detached_host_exits_without_waiting_for_the_journal_or_stopping_owner() {
    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    store.create_session(session_id).await.unwrap();
    let lock_path = root.path().join(format!("{session_id}.lock"));
    let writer = SessionWriterLease::try_acquire(&lock_path)
        .unwrap()
        .unwrap();
    let mut args = LocalAgentCliArgs::resume(Some(session_id));
    args.session_host = Some(session_id);
    args.local_only = true;
    // Connected before the journal is locked, and the order is the point.
    // Opening a store runs schema bootstrap and then a stranded-live-state
    // sweep whose `select ... for update` takes ROW SHARE on `sessions`, which
    // conflicts with the exclusive lock taken below. Connecting after the lock
    // blocked here in setup -- outside the timeout that is this test's only
    // assertion -- so the suite hung instead of failing. What is under test is
    // the launcher, and it still runs entirely under the lock.
    let competitor: Arc<dyn SessionStore> = Arc::new(
        PostgresSessionStore::connect_with_pool_size(&scratch.url, 2)
            .await
            .unwrap(),
    );

    let mut blocked = store.pool().begin().await.unwrap();
    sqlx::query("lock table sessions in exclusive mode")
        .execute(&mut *blocked)
        .await
        .unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        run_local_agent_session(
            &args,
            None,
            None,
            Some(root.path()),
            Arc::new(TuiCrashContext::default()),
            None,
            Some(competitor),
        ),
    )
    .await
    .expect("competing host blocked on journal maintenance")
    .expect("competing host must exit successfully");
    assert!(result.is_none());
    assert!(
        SessionWriterLease::try_acquire(&lock_path)
            .unwrap()
            .is_none(),
        "the losing launcher must leave the owner's lease intact"
    );
    blocked.rollback().await.unwrap();
    drop(writer);
    scratch.discard().await;
}

#[test]
fn relaunching_the_same_session_carries_the_unsent_composer_draft() {
    let session = Uuid::new_v4();
    let draft = Some(("half typed".to_string(), vec![PathBuf::from("/tmp/a.png")]));
    let explicit = Some(("detached".to_string(), Vec::new()));
    assert_eq!(
        relaunch_prompt(None, draft.clone(), session, session),
        draft.clone()
    );
    assert_eq!(
        relaunch_prompt(explicit.clone(), draft.clone(), session, session),
        explicit
    );
    assert_eq!(relaunch_prompt(None, draft, Uuid::new_v4(), session), None);
}

#[test]
fn resume_retries_transient_store_faults_but_not_permanent_errors() {
    assert!(local_resume_error_is_retryable(&anyhow::anyhow!(
        "pool timed out while waiting for an open connection"
    )));
    assert!(local_resume_error_is_retryable(&anyhow::anyhow!(
        "error returned from database: no space left on device"
    )));
    assert!(!local_resume_error_is_retryable(&anyhow::anyhow!(
        "recorded project directory no longer exists"
    )));
}

/// A detached host that stops in order to come straight back -- an unsent
/// composer draft reopening the session, or a resume landing on the id it is
/// already driving -- used to reclaim the row on the way out and then fail
/// startup on the way back in, reporting `does not exist` for a session it had
/// deleted itself moments earlier.
///
/// Drives the real sequence rather than the predicate: shut down, apply
/// whatever the policy says, then ask the startup gate the question a relaunch
/// asks. A true exit must still reclaim the row, so this pins the fix without
/// turning the discard off.
#[tokio::test]
async fn a_detached_host_coming_back_keeps_the_row_startup_demands() {
    async fn stop_then_start(
        store: &PostgresSessionStore,
        session_id: Uuid,
        user_requested_exit: bool,
        relaunches_same_session: bool,
    ) -> Result<Uuid> {
        if should_discard_empty_session(
            LocalSessionAccess::Owned,
            false,
            true,
            false,
            user_requested_exit,
            relaunches_same_session,
        ) {
            store
                .discard_empty_session(session_id)
                .await
                .expect("discard empty session");
        }
        session_id_if_present(store, session_id).await
    }

    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;

    // Reopening after a detach: the draft is what brings the session back, and
    // it is also why the session is still empty.
    let reopened = Uuid::new_v4();
    store.create_session(reopened).await.expect("create");
    assert_eq!(
        stop_then_start(&store, reopened, false, true)
            .await
            .expect("a reopened session must survive its own shutdown"),
        reopened,
    );

    // A resume that lands on the session already being driven takes a
    // different branch to the same relaunch, so it must be held to the same
    // rule.
    let resumed_in_place = Uuid::new_v4();
    store
        .create_session(resumed_in_place)
        .await
        .expect("create");
    assert_eq!(
        stop_then_start(&store, resumed_in_place, false, true)
            .await
            .expect("resuming the current session must survive its own shutdown"),
        resumed_in_place,
    );

    // Stopping without the user ending it is a handoff or a retry, and both
    // come back to this id.
    let handed_off = Uuid::new_v4();
    store.create_session(handed_off).await.expect("create");
    assert_eq!(
        stop_then_start(&store, handed_off, false, false)
            .await
            .expect("a host that did not exit must leave the row alone"),
        handed_off,
    );

    // The user actually ending an empty session still reclaims the row: this
    // fix must not turn the discard into a leak.
    let finished = Uuid::new_v4();
    store.create_session(finished).await.expect("create");
    let error = stop_then_start(&store, finished, true, false)
        .await
        .expect_err("an ended empty session is still disposable");
    assert!(
        error.to_string().contains("does not exist"),
        "unexpected error: {error:#}"
    );
    assert!(
        !store.contains_session(finished).await.expect("contains"),
        "the ended session should have been reclaimed"
    );
    scratch.discard().await;
}

#[cfg(unix)]
#[tokio::test]
async fn detached_host_waits_past_notice_interval_without_replacing_live_child() {
    let mut child = TokioCommand::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn slow host");
    let pid = child.id();
    let started = tokio::time::Instant::now();
    let mut notices = 0;
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for_detached_session_host(
            &mut child,
            || {
                if started.elapsed() < Duration::from_millis(50) {
                    anyhow::bail!("transient owner metadata read failure");
                }
                Ok(started.elapsed() >= Duration::from_millis(100))
            },
            |_| notices += 1,
            Duration::from_millis(10),
            &mut None,
        ),
    )
    .await
    .expect("host became ready")
    .expect("slow startup must not terminate attachment");
    assert!(notices > 0, "slow startup must be visible");
    assert_eq!(child.id(), pid);
    assert!(child.try_wait().expect("check child").is_none());
    child.kill().await.expect("clean up host");
}

#[cfg(unix)]
#[tokio::test]
async fn detached_host_death_requires_a_surviving_owner() {
    let mut child = TokioCommand::new("sh")
        .args(["-c", "exit 17"])
        .spawn()
        .expect("spawn failing host");
    child.wait().await.expect("wait for host exit");
    let error = wait_for_detached_session_host(
        &mut child,
        || Ok(false),
        |_| panic!("dead host must not keep waiting"),
        Duration::from_millis(10),
        &mut None,
    )
    .await
    .expect_err("stale socket must not hide child exit");
    assert!(error.to_string().contains("17"));
    let result = wait_for_detached_session_host(
        &mut child,
        || Ok(true),
        |_| panic!("surviving owner is already ready"),
        Duration::from_millis(10),
        &mut None,
    )
    .await
    .expect("attach to the winner of a concurrent startup");
    assert!(matches!(result, DetachedHostWait::Ready));
}

#[test]
fn resume_retry_delay_is_capped_to_avoid_a_reconnect_storm() {
    let mut delay = LOCAL_RESUME_RETRY_INITIAL_DELAY;
    for _ in 0..8 {
        delay = next_local_resume_retry_delay(delay);
    }
    assert_eq!(delay, LOCAL_RESUME_RETRY_MAX_DELAY);
}

#[test]
fn interaction_fast_path_does_not_wait_for_transcript_reflow() {
    assert!(should_schedule_interaction_frame(true, true, true));
    assert!(!should_schedule_interaction_frame(true, false, true));
    assert!(!should_schedule_interaction_frame(false, true, true));
    assert!(!should_schedule_interaction_frame(true, true, false));
}

#[test]
fn tool_start_gets_a_visible_frame_even_when_completion_is_already_queued() {
    let tool_started = SessionEventKind::ToolStarted {
        tool_call_id: "tool-1".to_string(),
        name: "command_execution".to_string(),
        input: serde_json::json!({"command": "true"}),
        input_ref: None,
        parent_tool_call_id: None,
    };

    assert!(session_event_needs_immediate_frame(&tool_started));
}

#[test]
fn first_tool_argument_token_gets_an_immediate_generating_frame() {
    let generating = SessionEventKind::ProviderEvent {
        provider: CodingProvider::Codex,
        kind: "action/preparing".to_string(),
        payload: serde_json::json!({"label": "", "tool_call_id": null}),
    };

    assert!(session_event_needs_immediate_frame(&generating));
}

#[test]
fn streaming_tool_updates_coalesce_instead_of_forcing_a_full_frame() {
    let updated = SessionEventKind::ToolUpdated {
        tool_call_id: "tool-1".to_string(),
        name: "command_execution".to_string(),
        input: serde_json::json!({"command": "true"}),
    };

    assert!(!session_event_needs_immediate_frame(&updated));
}

#[test]
fn status_is_an_alias_for_usage() {
    assert_eq!(parse_usage_command("/usage"), Some(Ok(None)));
    assert_eq!(parse_usage_command("/status"), Some(Ok(None)));
    assert_eq!(
        parse_usage_command("/usage gemini"),
        Some(Ok(Some(CodingProvider::Gemini)))
    );
    assert_eq!(
        parse_usage_command("/status Claude"),
        Some(Ok(Some(CodingProvider::Claude)))
    );
    assert_eq!(
        parse_usage_command("/usage gpt"),
        Some(Ok(Some(CodingProvider::Codex)))
    );
    assert!(matches!(parse_usage_command("/status extra"), Some(Err(_))));
    assert_eq!(parse_usage_command("/usages"), None);
    assert_eq!(
        parse_usage_reset_command("/usage reset"),
        Some(UsageResetCommand::Prepare {
            lane: None,
            account: None,
        })
    );
    assert_eq!(
        parse_usage_reset_command("/usage reset confirm"),
        Some(UsageResetCommand::Confirm)
    );
    assert_eq!(
        parse_usage_reset_command("/usage reset cancel"),
        Some(UsageResetCommand::Cancel)
    );
    assert_eq!(
        parse_usage_reset_command("/usage reset gpt work"),
        Some(UsageResetCommand::Prepare {
            lane: Some(borg_provider::subscriptions::Lane::Codex),
            account: Some("work".to_string()),
        })
    );
    assert_eq!(
        parse_usage_reset_command("/usage reset claude thesdd"),
        Some(UsageResetCommand::Prepare {
            lane: Some(borg_provider::subscriptions::Lane::Claude),
            account: Some("thesdd".to_string()),
        })
    );
    assert_eq!(
        parse_usage_reset_command("/usage reset gemini"),
        Some(UsageResetCommand::Prepare {
            lane: Some(borg_provider::subscriptions::Lane::Gemini),
            account: None,
        })
    );
}

#[cfg(unix)]
fn short_socket_tempdir() -> tempfile::TempDir {
    let temp_root = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.to_string_lossy().len() <= 32)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    tempfile::Builder::new()
        .prefix("borg-session-")
        .tempdir_in(temp_root)
        .expect("short Unix socket test directory")
}

#[test]
fn pending_revert_forks_after_stop_or_actor_disconnect() {
    let mut pending = Some(42);
    assert_eq!(
        take_revert_ready_to_fork(&mut pending, SessionStatus::Running, false),
        None
    );
    assert_eq!(pending, Some(42));
    assert_eq!(
        take_revert_ready_to_fork(&mut pending, SessionStatus::Stopped, false),
        Some(42)
    );
    assert_eq!(pending, None);

    let mut disconnected = Some(84);
    assert_eq!(
        take_revert_ready_to_fork(&mut disconnected, SessionStatus::Running, true),
        Some(84),
        "a lost final status event must not strand a requested revert"
    );
    assert_eq!(disconnected, None);
}

#[test]
fn active_rewind_stops_automatically_instead_of_being_rejected() {
    for status in [
        SessionStatus::Starting,
        SessionStatus::Ready,
        SessionStatus::Running,
        SessionStatus::WaitingForApproval,
        SessionStatus::Completed,
        SessionStatus::Failed,
    ] {
        assert_eq!(
            revert_start_mode(LocalSessionAccess::Owned, status),
            RevertStartMode::StopThenFork
        );
    }
    assert_eq!(
        revert_start_mode(LocalSessionAccess::Owned, SessionStatus::Stopped),
        RevertStartMode::ForkNow
    );
}

#[test]
fn persistent_sidecar_aliases_keep_their_durable_lane_identity() {
    assert!(matches!(
        persistent_sidecar_command("/peer claude review this"),
        Some(Ok((
            PersistentSidecar::Claude,
            PersistentSidecarIntent::Prompt(ref prompt)
        ))) if prompt == "review this"
    ));
    assert!(matches!(
        persistent_sidecar_command("/peer gpt clear"),
        Some(Ok((PersistentSidecar::Gpt, PersistentSidecarIntent::Clear)))
    ));
    assert!(matches!(
        persistent_sidecar_command("/peer gpt new gpt-5.6-luna@max"),
        Some(Ok((
            PersistentSidecar::Gpt,
            PersistentSidecarIntent::Rotate {
                model: Some(ref model),
                effort: Some(ref effort),
            }
        ))) if model == "gpt-5.6-luna" && effort == "max"
    ));
    assert!(matches!(
        persistent_sidecar_command("/peer claude rotate @max"),
        Some(Ok((
            PersistentSidecar::Claude,
            PersistentSidecarIntent::Rotate {
                model: None,
                effort: Some(ref effort),
            }
        ))) if effort == "max"
    ));
    assert!(matches!(
        persistent_sidecar_command("/peer claude"),
        Some(Ok((
            PersistentSidecar::Claude,
            PersistentSidecarIntent::Ensure
        )))
    ));
    assert!(persistent_sidecar_command("/peer").is_some_and(|result| result.is_err()));
    assert!(
        persistent_sidecar_command("/peer claudette review").is_some_and(|result| result.is_err())
    );
    assert!(persistent_sidecar_command("/peered review").is_none());
}

#[test]
fn diff_expansion_command_accepts_policies_and_legacy_switches() {
    assert_eq!(
        parse_diff_expansion("expanded"),
        Some(DiffExpansionPolicy::Expanded)
    );
    assert_eq!(
        parse_diff_expansion("until-next-action"),
        Some(DiffExpansionPolicy::UntilNextAction)
    );
    assert_eq!(
        parse_diff_expansion("until_next_action"),
        Some(DiffExpansionPolicy::UntilNextAction)
    );
    assert_eq!(
        parse_diff_expansion("off"),
        Some(DiffExpansionPolicy::Collapsed)
    );
    assert_eq!(parse_diff_expansion("sometimes"), None);
}

#[test]
fn director_command_extracts_text_without_matching_longer_commands() {
    assert_eq!(
        director_prompt_command("/director review the focused child").and_then(Result::ok),
        Some("review the focused child".to_string())
    );
    assert!(director_prompt_command("/director").is_some_and(|result| result.is_err()));
    assert!(director_prompt_command("/directorate review").is_none());
    assert_eq!(
        director_prompt_delivery(true, CodingProvider::Codex, true, None),
        PromptDelivery::Steer
    );
    assert_eq!(
        director_prompt_delivery(false, CodingProvider::Codex, true, None),
        PromptDelivery::Steer
    );
    let session_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let command = director_prompt_host_command(
        session_id,
        None,
        message_id,
        "send this to the root".to_string(),
        vec![PathBuf::from("brief.png")],
        PromptDelivery::Steer,
    );
    assert!(matches!(
        command,
        HostCommand::Prompt {
            session_id: actual_session_id,
            message_id: actual_message_id,
            text,
            attachments,
            delivery: PromptDelivery::Steer,
            ..
        } if actual_session_id == session_id
            && actual_message_id == message_id
            && text == "send this to the root"
            && attachments == vec![PathBuf::from("brief.png")]
    ));
}

#[test]
fn extension_commands_accept_objects_and_wrap_text_arguments() {
    let commands = vec![borg_remote::ExtensionApiCommand {
        extension_id: "docs".to_string(),
        name: "review".to_string(),
        scope: borg_remote::ExtensionApiScope::Project,
        workflow: "review".to_string(),
        description: "Review the change".to_string(),
        effect: borg_remote::ExtensionEffectClass::Idempotent,
    }];

    assert_eq!(
        extension_command_request("/ext:docs:review {\"kind\":\"quick\"}", &commands).unwrap(),
        Some((
            "extcmd__docs__review".to_string(),
            serde_json::json!({"kind": "quick"}),
        ))
    );
    assert_eq!(
        extension_command_request("/ext:docs:review inspect staged", &commands)
            .unwrap()
            .map(|(_, arguments)| arguments),
        Some(serde_json::json!({"arguments": "inspect staged"}))
    );
    assert!(extension_command_request("/ext:docs:review {not-json}", &commands).is_err());
}

#[test]
fn terminal_admission_is_released_by_a_terminal_failed_prompt() {
    let message_id = Uuid::new_v4();
    assert_eq!(
        committed_prompt_id(&SessionEventKind::Message {
            message_id,
            actor: EventActor::User,
            text: "preserve this request".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Failed,
            delivery: Some(PromptDelivery::Queue),
        }),
        Some(message_id)
    );
}

#[test]
fn consultation_aliases_route_through_the_primary_model() {
    assert_eq!(
        normalize_consultation_command("/claude review this"),
        "/ask claude review this"
    );
    assert_eq!(
        normalize_consultation_command("/gpt compare these approaches"),
        "/ask gpt compare these approaches"
    );
    assert_eq!(
        normalize_consultation_command("/codex check the design"),
        "/ask gpt-6.1-sol@xhigh check the design"
    );
    assert_eq!(
        normalize_consultation_command("/ask claude review"),
        "/ask claude review"
    );
    assert_eq!(
        normalize_consultation_command("/peer claude review"),
        "/peer claude review"
    );
    assert_eq!(normalize_consultation_command("/claudette"), "/claudette");
    assert_eq!(
        idle_input("/claude review this").1,
        "/ask claude review this"
    );
    assert_eq!(
        running_input("/gpt compare this", CodingProvider::Claude, true, None).1,
        "/ask gpt compare this"
    );
}

#[test]
fn persistent_sidecar_prompt_is_ensured_then_sent_to_the_same_child() {
    let session_id = Uuid::new_v4();
    let commands = persistent_sidecar_commands(
        session_id,
        PersistentSidecar::Claude,
        &PersistentSidecarIntent::Prompt("review the design".to_string()),
        Uuid::nil(),
        &[],
        PromptDelivery::Steer,
    );
    assert_eq!(commands.len(), 2);
    assert!(matches!(
        &commands[0],
        HostCommand::Subagent {
            action: SubagentAction::Ensure {
                task_name,
                provider: CodingProvider::Claude,
                model: Some(model),
                effort: Some(effort),
                ..
            },
            ..
        } if task_name == "claude" && model == borg_provider::claude_product_model() && effort == "high"
    ));
    assert!(matches!(
        &commands[1],
        HostCommand::Subagent {
            action: SubagentAction::Prompt {
                target,
                text,
                delivery: PromptDelivery::Steer,
                ..
            },
            ..
        } if target == "/root/claude" && text == "review the design"
    ));
}

#[test]
fn persistent_sidecar_rotation_uses_the_requested_model_and_effort() {
    let commands = persistent_sidecar_commands(
        Uuid::new_v4(),
        PersistentSidecar::Gpt,
        &PersistentSidecarIntent::Rotate {
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("max".to_string()),
        },
        Uuid::nil(),
        &[],
        PromptDelivery::Queue,
    );
    assert!(matches!(
        &commands[..],
        [HostCommand::Subagent {
            action: SubagentAction::Rotate {
                task_name,
                provider: CodingProvider::Codex,
                model: Some(model),
                effort: Some(effort),
                ..
            },
            ..
        }] if task_name == "gpt" && model == "gpt-5.6-luna" && effort == "max"
    ));
}

#[test]
fn older_history_pages_end_immediately_before_the_loaded_tail() {
    assert_eq!(older_tui_history_after(1), None);
    assert_eq!(older_tui_history_after(513), Some(0));
    assert_eq!(older_tui_history_limit(513, 0), 512);
    assert_eq!(older_tui_history_after(2_000), Some(1_487));
    assert_eq!(older_tui_history_limit(2_000, 1_487), 512);
    assert_eq!(1_487 + RICH_TUI_HISTORY_PAGE_SIZE as u64, 1_999);
    assert_eq!(older_tui_history_after(37), Some(0));
    assert_eq!(older_tui_history_limit(37, 0), 36);
}

#[tokio::test]
async fn older_history_pages_preserve_prompt_admission_order() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let mut sequences = Vec::new();
    for (message_id, status) in [
        (first, MessageStatus::Queued),
        (second, MessageStatus::Queued),
        (second, MessageStatus::Complete),
        (first, MessageStatus::Complete),
    ] {
        let event = store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: message_id.to_string(),
                    attachments: Vec::new(),
                    status,
                    delivery: Some(PromptDelivery::Steer),
                },
            ))
            .await
            .unwrap();
        sequences.push(event.sequence);
    }
    let page = older_tui_history(&store, session_id, sequences[3] + 1)
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        sequences
    );
    scratch.discard().await;
}

// Cleanup removes legacy journal rows without renumbering the remaining
// events. An empty numbered window is not the beginning of the conversation.
#[tokio::test]
async fn older_history_pages_cross_cleaned_up_sequence_gaps() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session = Uuid::new_v4();
    store.create_session(session).await.unwrap();
    let mut before = 0;
    for _ in 0..RICH_TUI_HISTORY_PAGE_SIZE * 2 + 2 {
        before = store
            .append(SessionEvent::new(
                session,
                0,
                SessionEventKind::Error {
                    message: "saved row".into(),
                },
            ))
            .await
            .unwrap()
            .sequence;
    }
    sqlx::query(
        "delete from session_events where session_id = $1 and sequence > 1 and sequence < $2",
    )
    .bind(session)
    .bind(before as i64)
    .execute(store.pool())
    .await
    .unwrap();
    for page in [
        older_tui_history(&store, session, before).await.unwrap(),
        older_child_history(&store, session, before).await.unwrap(),
    ] {
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].sequence, 1);
    }
    scratch.discard().await;
}

#[test]
fn streamed_durable_rows_stay_ahead_of_resumed_live_snapshots() {
    let session = Uuid::new_v4();
    let message = |sequence, text: &str| {
        SessionEvent::new(
            session,
            sequence,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: text.to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        )
    };
    let mut history = vec![message(1, "durable prefix"), message(0, "live snapshot")];
    remember_streamed_history_event(&mut history, &message(2, "newest reply"));
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 0]
    );
    history.retain(|event| event.sequence > 0);
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message { text, .. } if text == "newest reply"
    )));
}

#[test]
fn older_history_pages_merge_around_a_checkpoint_without_duplicate_rows() {
    let session_id = Uuid::new_v4();
    let checkpoint = SessionEvent::new(
        session_id,
        3,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: serde_json::json!({
                "status": "completed",
                "summary": "durable resume summary"
            }),
        },
    );
    let middle = SessionEvent::new(session_id, 50, SessionEventKind::ReasoningCompleted);
    let tail = SessionEvent::new(session_id, 100, SessionEventKind::ReasoningCompleted);
    let mut history = vec![checkpoint, tail.clone()];

    merge_tui_history_page(&mut history, vec![middle, tail]);

    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![3, 50, 100]
    );
}

#[tokio::test]
async fn first_resume_frame_keeps_latest_updates_from_a_long_autonomous_turn() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "keep working until the goal is complete".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    for _ in 0..REPLAY_STRESS_EVENT_COUNT {
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::ReasoningCompleted,
            ))
            .await
            .unwrap();
    }
    let latest = store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "latest autonomous update".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();

    let history = recent_tui_history(&store, session_id, latest.sequence)
        .await
        .unwrap();

    assert!(history.events.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message { actor: EventActor::User, text, .. }
            if text == "keep working until the goal is complete"
    )));
    assert!(history.events.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message { actor: EventActor::Assistant, text, .. }
            if text == "latest autonomous update"
    )));
    scratch.discard().await;
}

/// The sibling test above ends the stream on the last reply, so the bounded
/// tail scan reaches the conversation by construction. Real autonomous turns
/// end in subagent and tool traffic instead: the reported session held 4,400
/// non-message events after its last reply, so the scan window contained no
/// message at all and resume opened on a prompt from hours earlier. Only a
/// conversation end parked behind a longer-than-scan-limit tail reproduces
/// that, which is what this builds.
#[tokio::test]
async fn first_resume_frame_reaches_a_conversation_end_buried_behind_a_long_event_tail() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "recovered request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    let reply = store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "the patch remains staged".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    for _ in 0..(REPLAY_STRESS_EVENT_COUNT * 2) {
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::ReasoningCompleted,
            ))
            .await
            .unwrap();
    }

    let latest_sequence = store.state(session_id).await.unwrap().latest_sequence;
    let history = recent_tui_history(&store, session_id, latest_sequence)
        .await
        .unwrap();

    let messages = history
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::Message { actor, text, .. } => Some((*actor, text.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        messages,
        vec![
            (EventActor::User, "recovered request"),
            (EventActor::Assistant, "the patch remains staged"),
        ],
        "the first frame must end on the last reply, not on the prompt that opened the turn"
    );
    assert!(
        history
            .events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence),
        "spliced conversation rows must stay in sequence order"
    );
    assert_eq!(
        history.page_before,
        latest_sequence - RICH_TUI_HISTORY_PAGE_SIZE as u64 + 1
    );
    assert_eq!(history.events.len(), RICH_TUI_HISTORY_PAGE_SIZE + 2);
    assert!(
        history
            .events
            .iter()
            .any(|event| event.sequence == reply.sequence)
    );
    let mut events = history.events;
    let mut before = history.page_before;
    while before > 1 {
        let older = older_tui_history(&store, session_id, before).await.unwrap();
        before = older.first().unwrap().sequence;
        merge_tui_history_page(&mut events, older);
    }
    assert_eq!(
        events.len() as u64,
        latest_sequence,
        "lazy paging must retain every saved event"
    );
    scratch.discard().await;
}

/// The conversation splice reads a fork's own rows, which are numbered from
/// `inherited + 1` and therefore already live in the fork's logical sequence
/// space. This pins that: a fork must reach its own conversation end behind a
/// long local tail, the spliced rows must sit above the inherited prefix, and
/// the frame must still be ordered and page correctly. Without the explicit
/// bound the splice would depend on where a fork's rows happen to start.
#[tokio::test]
async fn first_resume_frame_reaches_a_forked_conversation_end_in_logical_sequence_space() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let parent_id = Uuid::new_v4();
    store.create_session(parent_id).await.unwrap();
    for text in ["inherited prompt", "inherited reply"] {
        let actor = if text == "inherited prompt" {
            EventActor::User
        } else {
            EventActor::Assistant
        };
        store
            .append(SessionEvent::new(
                parent_id,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor,
                    text: text.to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))
            .await
            .unwrap();
    }
    let fork_id = Uuid::new_v4();
    let fork = store.fork_before(parent_id, fork_id, 3).await.unwrap();
    assert!(fork.inherited_event_count > 0);
    store
        .append(SessionEvent::new(
            fork_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "forked prompt".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    let forked_reply = store
        .append(SessionEvent::new(
            fork_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "forked reply".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    for _ in 0..(REPLAY_STRESS_EVENT_COUNT * 2) {
        store
            .append(SessionEvent::new(
                fork_id,
                0,
                SessionEventKind::ReasoningCompleted,
            ))
            .await
            .unwrap();
    }

    let spliced = store.recent_messages(fork_id, 8).await.unwrap();
    assert!(
        spliced
            .iter()
            .all(|event| event.sequence > fork.inherited_event_count
                && event.session_id == fork_id),
        "the splice must stay inside the rows the fork authored itself"
    );
    assert_eq!(
        spliced
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        spliced
            .iter()
            .map(|event| event.sequence)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
        "spliced rows must be ordered and unique in logical sequence space"
    );

    let latest_sequence = store.state(fork_id).await.unwrap().latest_sequence;
    let history = recent_tui_history(&store, fork_id, latest_sequence)
        .await
        .unwrap();
    assert!(
        history.events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::Message { actor: EventActor::Assistant, text, .. }
                if text == "forked reply"
        )),
        "a fork must reach its own conversation end on the first frame"
    );
    assert!(
        history
            .events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
    assert_eq!(
        history.page_before,
        latest_sequence - RICH_TUI_HISTORY_PAGE_SIZE as u64 + 1
    );
    assert!(history.events.len() <= RICH_TUI_HISTORY_PAGE_SIZE + 8);
    assert!(
        history
            .events
            .iter()
            .any(|event| event.sequence == forked_reply.sequence)
    );
    scratch.discard().await;
}

#[test]
fn extensions_view_keeps_a_rejected_reload_visible() {
    let catalog = crate::extensions::ExtensionCatalog {
        revision: "0123456789abcdef".to_string(),
        load_order: Vec::new(),
        extensions: Vec::new(),
        diagnostics: Vec::new(),
    };

    let summary = live_extension_summary(
        &catalog,
        Some("1 diagnostic rejected the reload; first: unknown field"),
    );

    assert!(summary.contains("No Blu extensions installed."));
    assert!(summary.contains(
            "Last reload rejected; the running revision is unchanged: 1 diagnostic rejected the reload; first: unknown field"
        ));
    assert!(summary.contains("revision 0123456789ab"));
}

#[tokio::test]
async fn resume_replays_completed_compaction_and_all_intervening_events() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: serde_json::json!({"status": "started"}),
        },
        SessionEventKind::ProviderEvent {
            provider: CodingProvider::Codex,
            kind: "context_compaction".to_string(),
            payload: serde_json::json!({
                "status": "completed",
                "summary": "durable resume summary"
            }),
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    for _ in 0..=REPLAY_STRESS_EVENT_COUNT {
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::UsageUpdated {
                    provider_duration_ms: 0,
                    turn_id: None,
                    provider_context_reused: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cost_usd: None,
                    cost_microusd: None,
                    cost_basis: String::new(),
                    context_tokens: None,
                    context_window_tokens: None,
                },
            ))
            .await
            .unwrap();
    }
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "context_compaction".to_string(),
                payload: serde_json::json!({"status": "started"}),
            },
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "current request".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();

    let latest_sequence = store.state(session_id).await.unwrap().latest_sequence;
    let history = complete_tui_history(&store, session_id, latest_sequence)
        .await
        .unwrap();

    assert_eq!(history.page_before, history.events[0].sequence);
    assert!(
        history
            .events
            .iter()
            .any(|event| event.kind.is_completed_context_compaction())
    );
    assert_eq!(history.events.len() as u64, latest_sequence);
    scratch.discard().await;
}

#[test]
fn history_reprojection_uses_delivered_durable_and_live_projection() {
    let session_id = Uuid::new_v4();
    let ready = SessionState {
        latest_sequence: 4,
        status: Some(SessionStatus::Ready),
        ..SessionState::default()
    };
    let stale_store_snapshot = ready.clone();
    let mut delivered = DeliveredSessionProjection::new(ready);

    delivered
        .observe(&SessionEvent::new(
            session_id,
            0,
            SessionEventKind::ContextWindowUpdated {
                context_tokens: 80,
                context_window_tokens: 100,
            },
        ))
        .unwrap();
    assert_eq!(delivered.state().latest_sequence, 4);
    assert_eq!(delivered.state().usage.context_tokens, Some(80));
    assert_eq!(delivered.state().usage.context_window_tokens, Some(100));

    delivered
        .observe(&SessionEvent::new(
            session_id,
            5,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Running,
                detail: None,
            },
        ))
        .unwrap();

    assert_eq!(stale_store_snapshot.status, Some(SessionStatus::Ready));
    assert_eq!(delivered.state().latest_sequence, 5);
    assert_eq!(delivered.state().status, Some(SessionStatus::Running));
}

#[tokio::test]
async fn delivered_projection_repairs_durable_workflow_events_missing_from_live_stream() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .unwrap();
    let initial = store.state(session_id).await.unwrap();
    let message_id = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id,
                actor: EventActor::User,
                text: "resumed steer".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::InProgress,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    let workflow_id = Uuid::new_v4();
    for kind in [
        SessionEventKind::BluWorkflowStarted {
            workflow_id,
            source_hash: "hash".to_string(),
            name: "health".to_string(),
        },
        SessionEventKind::BluWorkflowCallRequested {
            workflow_id,
            call_id: 1,
            operation: "history".to_string(),
            request: serde_json::json!({}),
        },
    ] {
        store
            .append(SessionEvent::new(session_id, 0, kind))
            .await
            .unwrap();
    }
    let final_event = store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Running,
                detail: None,
            },
        ))
        .await
        .unwrap();
    let mut delivered = DeliveredSessionProjection::new(initial);
    let final_sequence = final_event.sequence;

    let repaired = load_projection_gap(
        Arc::new(store),
        delivered.state().latest_sequence,
        final_event,
    )
    .await
    .unwrap();
    for event in &repaired {
        delivered.observe(event).unwrap();
    }

    assert!(repaired.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message {
            message_id: repaired_id,
            actor: EventActor::User,
            status: MessageStatus::InProgress,
            delivery: Some(PromptDelivery::Steer),
            ..
        } if *repaired_id == message_id
    )));
    assert_eq!(delivered.state().latest_sequence, final_sequence);
    assert_eq!(delivered.state().status, Some(SessionStatus::Running));
    scratch.discard().await;
}

#[test]
fn initial_subagent_state_uses_only_the_loaded_root_tail() {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let now = Utc::now();
    let snapshot = SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child,
        parent_session_id: root,
        task_name: "/root/worker".to_string(),
        status: borg_remote::SubagentStatus::Ready,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: None,
        usage: borg_remote::SubagentUsage::default(),
        interrupted_by: None,
    };
    let events = vec![
        SessionEvent::new(root, 1, SessionEventKind::SessionStarted),
        SessionEvent::new(
            root,
            2,
            SessionEventKind::SubagentActivity {
                activity: borg_remote::SubagentActivityKind::Completed,
                agent: snapshot,
                event: None,
            },
        ),
    ];

    let (team_history, team_snapshots) = subagent_state_from_history(&events);

    assert_eq!(team_history.len(), 1);
    assert_eq!(team_snapshots.len(), 1);
    assert_eq!(team_snapshots[0].session_id, child);
}

#[test]
fn resumed_roster_never_claims_an_unowned_child_is_running() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let now = Utc::now();
    let mut snapshot = SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child,
        parent_session_id: root,
        task_name: "/root/worker".to_string(),
        status: SubagentStatus::Running,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: None,
        usage: borg_remote::SubagentUsage::default(),
        interrupted_by: None,
    };

    reconcile_dormant_subagent_snapshot(directory.path(), &mut snapshot);
    assert_eq!(snapshot.status, SubagentStatus::Ready);
    assert!(
        snapshot
            .detail
            .as_deref()
            .unwrap()
            .contains("follow up to wake")
    );

    let child_path = directory
        .path()
        .join("subagents")
        .join(format!("{child}.lock"));
    let _writer = SessionWriterLease::try_acquire(&child_path)
        .unwrap()
        .expect("test owns child");
    snapshot.status = SubagentStatus::Running;
    snapshot.detail = None;
    reconcile_dormant_subagent_snapshot(directory.path(), &mut snapshot);
    assert_eq!(snapshot.status, SubagentStatus::Running);
}

#[tokio::test]
async fn resumed_roster_prefers_the_child_terminal_ledger_over_a_stale_parent_mirror() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let now = Utc::now();
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    store.create_session(child).await.unwrap();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Stopped,
                detail: Some("crash cleanup completed".to_string()),
            },
        ))
        .await
        .unwrap();
    let mut snapshots = vec![SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child,
        parent_session_id: root,
        task_name: "/root/worker".to_string(),
        status: SubagentStatus::Running,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: Some("turn phase: provider active".to_string()),
        final_text: None,
        usage: borg_remote::SubagentUsage::default(),
        interrupted_by: None,
    }];

    reconcile_subagent_snapshots(&store, directory.path(), &mut snapshots).await;

    assert_eq!(snapshots[0].status, SubagentStatus::Stopped);
    assert_eq!(
        snapshots[0].detail.as_deref(),
        Some("crash cleanup completed")
    );
    scratch.discard().await;
}

#[tokio::test]
async fn child_history_excludes_fork_inherited_director_events() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    store.create_session(parent).await.expect("parent");
    store
        .append(SessionEvent::new(
            parent,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .expect("director event");
    store.fork_before(parent, child, 2).await.expect("fork");
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::Error {
                message: "child authored event".to_string(),
            },
        ))
        .await
        .expect("child event");

    let history = child_authored_history(&store, child)
        .await
        .expect("authored history");
    assert_eq!(history.len(), 1);
    assert!(matches!(
        history[0].kind,
        SessionEventKind::Error { ref message } if message == "child authored event"
    ));
    scratch.discard().await;
}

#[test]
fn reinstalling_the_remote_host_restarts_it_on_the_new_binary() {
    assert_eq!(
        host_service_systemctl_commands(),
        [
            &["--user", "daemon-reload"][..],
            &["--user", "reset-failed", "borg-remote.service"][..],
            &["--user", "enable", "borg-remote.service"][..],
            &["--user", "restart", "borg-remote.service"][..],
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_remote_host_service_is_fail_closed_and_sandboxed() {
    let config = HostConfig {
        server: "https://borg.example".to_string(),
        host_id: Uuid::new_v4(),
        host_token: "secret".to_string(),
        relay_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        revocation_epoch: 0,
        direct_listener: None,
        name: "isolated".to_string(),
        roots: vec![PathBuf::from("/workspace")],
        execution_profile: HostExecutionProfile::IsolatedHosted,
        resource_limits: Default::default(),
        host_token_expires_at: None,
        mirror_local_sessions: false,
        trusted_devices: Vec::new(),
    };
    let unit = host_service_unit(
        Path::new("/usr/local/bin/borg"),
        Path::new("/home/borg/.borg/remote/host.json"),
        &config,
        "/usr/bin:/bin",
        &["203.0.113.10/32".to_string(), "127.0.0.53".to_string()],
    )
    .expect("isolated service unit");

    for directive in [
        "NoNewPrivileges=true",
        "PrivateDevices=true",
        "ProtectSystem=strict",
        "CapabilityBoundingSet=",
        "CPUQuota=400%",
        "MemoryMax=8589934592",
        "TasksMax=512",
        "IPAddressDeny=any",
        "IPAddressAllow=203.0.113.10/32",
        "ReadWritePaths=\"/workspace\"",
        "BORG_HOST_EXECUTION_PROFILE=isolated_hosted",
        "BORG_HOST_ISOLATION_ATTESTATION=systemd-user-sandbox-v1",
    ] {
        assert!(unit.contains(directive), "missing {directive} in {unit}");
    }
}

#[test]
fn trusted_remote_host_service_keeps_legacy_unit_small() {
    let config = HostConfig {
        server: "https://borg.example".to_string(),
        host_id: Uuid::new_v4(),
        host_token: "secret".to_string(),
        relay_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        revocation_epoch: 0,
        direct_listener: None,
        name: "trusted".to_string(),
        roots: vec![PathBuf::from("/workspace")],
        execution_profile: HostExecutionProfile::TrustedUser,
        resource_limits: Default::default(),
        host_token_expires_at: None,
        mirror_local_sessions: false,
        trusted_devices: Vec::new(),
    };
    let unit = host_service_unit(
        Path::new("/usr/local/bin/borg"),
        Path::new("/home/borg/.borg/remote/host.json"),
        &config,
        "/usr/bin:/bin",
        &[],
    )
    .expect("trusted service unit");
    assert!(!unit.contains("IPAddressDeny=any"));
    assert!(!unit.contains("NoNewPrivileges=true"));
    assert!(unit.contains("ExecStart=\"/usr/local/bin/borg\""));
    for directive in [
        "StartLimitIntervalSec=0",
        "Type=notify",
        "NotifyAccess=all",
        "Restart=always",
        "WatchdogSec=90",
        "WatchdogSignal=SIGKILL",
        "LimitCORE=0",
    ] {
        assert!(unit.contains(directive), "missing {directive} in {unit}");
    }
}

#[test]
fn isolated_remote_host_service_requires_network_allowlist() {
    let config = HostConfig {
        server: "https://borg.example".to_string(),
        host_id: Uuid::new_v4(),
        host_token: "secret".to_string(),
        relay_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        revocation_epoch: 0,
        direct_listener: None,
        name: "isolated".to_string(),
        roots: vec![PathBuf::from("/workspace")],
        execution_profile: HostExecutionProfile::IsolatedHosted,
        resource_limits: Default::default(),
        host_token_expires_at: None,
        mirror_local_sessions: false,
        trusted_devices: Vec::new(),
    };
    assert!(
        host_service_unit(
            Path::new("/usr/local/bin/borg"),
            Path::new("/home/borg/.borg/remote/host.json"),
            &config,
            "/usr/bin:/bin",
            &[],
        )
        .is_err()
    );
}

#[test]
fn isolated_remote_host_network_allowlist_rejects_default_routes() {
    assert!(parse_isolated_allowed_networks("0.0.0.0/0").is_err());
    assert!(parse_isolated_allowed_networks("::/0").is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_remote_host_service_passes_systemd_unit_validation() {
    let config = HostConfig {
        server: "https://borg.example".to_string(),
        host_id: Uuid::new_v4(),
        host_token: "secret".to_string(),
        relay_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        revocation_epoch: 0,
        direct_listener: None,
        name: "isolated".to_string(),
        roots: vec![PathBuf::from("/workspace")],
        execution_profile: HostExecutionProfile::IsolatedHosted,
        resource_limits: Default::default(),
        host_token_expires_at: None,
        mirror_local_sessions: false,
        trusted_devices: Vec::new(),
    };
    let executable = std::env::current_exe().expect("current test executable");
    let unit = host_service_unit(
        &executable,
        Path::new("/home/borg/.borg/remote/host.json"),
        &config,
        "/usr/bin:/bin",
        &["203.0.113.10/32".to_string(), "127.0.0.53".to_string()],
    )
    .expect("isolated service unit");
    let root = tempdir().expect("unit tempdir");
    let path = root.path().join("borg-remote.service");
    fs::write(&path, unit).expect("write unit");

    let output = std::process::Command::new("systemd-analyze")
        .arg("verify")
        .arg(&path)
        .output()
        .expect("systemd-analyze");
    assert!(
        output.status.success(),
        "systemd unit rejected: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn team_history_restores_every_agent_and_child_approval() {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let now = Utc::now();
    let mut agent = SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child,
        parent_session_id: root,
        task_name: "/root/worker".to_string(),
        status: borg_remote::SubagentStatus::Running,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".to_string()),
        effort: Some("low".to_string()),
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: None,
        usage: borg_remote::SubagentUsage::default(),
        interrupted_by: None,
    };
    let approval_id = "approval-1".to_string();
    let approval = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: borg_remote::SubagentActivityKind::Updated,
            agent: agent.clone(),
            event: Some(Box::new(SessionEvent::new(
                child,
                1,
                SessionEventKind::ApprovalRequested {
                    approval_id: approval_id.clone(),
                    title: "Run tests?".to_string(),
                    detail: String::new(),
                    command: None,
                },
            ))),
        },
    );
    agent.status = borg_remote::SubagentStatus::Ready;
    let completed = SessionEvent::new(
        root,
        2,
        SessionEventKind::SubagentActivity {
            activity: borg_remote::SubagentActivityKind::Completed,
            agent: agent.clone(),
            event: None,
        },
    );

    let restored = latest_subagent_snapshots(&[approval.clone(), completed]);
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].session_id, child);
    assert_eq!(restored[0].status, borg_remote::SubagentStatus::Ready);
    assert_eq!(
        child_pending_approval_ids(&[approval]),
        HashMap::from([(child, approval_id)])
    );
}

#[test]
fn provider_user_input_response_uses_question_ids() {
    let payload = serde_json::json!({
        "questions": [{
            "id": "scope",
            "header": "Scope",
            "question": "Which scope?",
            "options": [{"label": "Workspace", "description": "Current workspace"}]
        }]
    });

    assert_eq!(
        provider_interaction_response("user_input", &payload, "Workspace").unwrap(),
        serde_json::json!({
            "answers": {
                "scope": { "answers": ["Workspace"] }
            }
        })
    );
}

#[test]
fn provider_user_input_response_requires_all_multiple_answers() {
    let payload = serde_json::json!({
        "questions": [
            {"id": "scope", "header": "Scope", "question": "Which scope?"},
            {"id": "mode", "header": "Mode", "question": "Which mode?"}
        ]
    });

    let response = provider_interaction_response(
        "user_input",
        &payload,
        r#"{"scope":"Workspace","mode":["Fast","Safe"]}"#,
    )
    .unwrap();
    assert_eq!(
        response,
        serde_json::json!({
            "answers": {
                "scope": { "answers": ["Workspace"] },
                "mode": { "answers": ["Fast", "Safe"] }
            }
        })
    );
    assert!(
        provider_interaction_response("user_input", &payload, r#"{"scope":"Workspace"}"#)
            .unwrap_err()
            .to_string()
            .contains("mode")
    );
}

#[test]
fn provider_mcp_elicitation_accepts_structured_content_and_cancellation() {
    let payload = serde_json::json!({
        "requestedSchema": {
            "type": "object",
            "properties": {"region": {"type": "string"}}
        }
    });

    assert_eq!(
        provider_interaction_response("mcp_elicitation", &payload, r#"{"region":"eu"}"#).unwrap(),
        serde_json::json!({
            "action": "accept",
            "content": {"region": "eu"}
        })
    );
    assert_eq!(
        provider_interaction_response("mcp_elicitation", &payload, "/cancel").unwrap(),
        serde_json::json!({"action": "cancel"})
    );
}

#[test]
fn active_message_delivery_respects_provider_capability_and_explicit_override() {
    assert_eq!(
        running_input("plain", CodingProvider::Codex, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("plain", CodingProvider::Codex, false, None).0,
        PromptDelivery::Queue
    );
    assert_eq!(
        running_input("/queue later", CodingProvider::Codex, true, None).0,
        PromptDelivery::Queue
    );
    assert_eq!(
        running_input("/steer now", CodingProvider::Codex, false, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("plain", CodingProvider::OpenRouter, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("/steer now", CodingProvider::OpenAiCompatible, false, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("plain", CodingProvider::Claude, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("/steer now", CodingProvider::Claude, false, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("/steer now", CodingProvider::Gemini, false, None),
        (PromptDelivery::Steer, "now".into())
    );
    assert_eq!(
        running_input("plain", CodingProvider::Gemini, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("plain", CodingProvider::Gemini, false, None).0,
        PromptDelivery::Queue
    );
    // An `opencode-go` model runs on Borg own harness, so its active turn takes
    // a steer; every other OpenCode model stays on the CLI route, which cannot.
    assert_eq!(
        running_input(
            "plain",
            CodingProvider::OpenCode,
            true,
            Some("opencode-go/deepseek-v4.1-flash")
        )
        .0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input(
            "/steer now",
            CodingProvider::OpenCode,
            false,
            Some("opencode-go/glm-5.3")
        )
        .0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input(
            "plain",
            CodingProvider::OpenCode,
            true,
            Some("opencode/gpt-5-nano")
        )
        .0,
        PromptDelivery::Queue
    );
    assert_eq!(
        running_input("plain", CodingProvider::OpenCode, true, None).0,
        PromptDelivery::Queue
    );
}

#[test]
fn compaction_does_not_change_active_input_delivery() {
    assert_eq!(
        running_input("usage details", CodingProvider::Codex, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("usage details", CodingProvider::Claude, true, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("/steer now", CodingProvider::Codex, false, None).0,
        PromptDelivery::Steer
    );
    assert_eq!(
        running_input("/queue later", CodingProvider::Codex, true, None).0,
        PromptDelivery::Queue
    );
}

#[test]
fn session_switch_distinguishes_owner_shutdown_from_viewer_detach() {
    assert!(
        LocalSessionAccess::Owned
            .switch(SessionStatus::Ready, true)
            .unwrap_err()
            .to_string()
            .contains("Background jobs")
    );
    assert_eq!(
        LocalSessionAccess::Attached
            .switch(SessionStatus::Ready, true)
            .unwrap(),
        SessionSwitch::DetachViewer
    );
    assert_eq!(
        LocalSessionAccess::Attached
            .switch(SessionStatus::Running, false)
            .unwrap(),
        SessionSwitch::DetachViewer
    );
    assert_eq!(
        LocalSessionAccess::Owned
            .switch(SessionStatus::Ready, false)
            .unwrap(),
        SessionSwitch::StopOwnedSession
    );
    assert!(
        LocalSessionAccess::Owned
            .switch(SessionStatus::Running, false)
            .unwrap_err()
            .to_string()
            .contains("Interrupt the current turn")
    );
}

#[tokio::test]
#[cfg(unix)]
async fn owner_shutdown_hands_active_turn_to_an_attached_viewer() {
    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let journal_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let presence_path = borg_remote::session_control_presence_socket_path(root.path(), session_id);
    let writer = SessionWriterLease::try_acquire(&journal_path)
        .unwrap()
        .unwrap();
    let (commands, _received) = mpsc::channel(1);
    let server =
        LocalSessionControlServer::start(socket_path, session_id, &writer, commands).unwrap();

    assert!(!owner_shutdown_should_handoff_to_viewer(
        LocalSessionAccess::Owned,
        SessionStatus::Running,
        false,
        false,
        Some(&server),
    ));
    let mut presence = tokio::net::UnixStream::connect(presence_path)
        .await
        .unwrap();
    let mut acknowledgement = [0_u8; 1];
    presence.read_exact(&mut acknowledgement).await.unwrap();
    assert!(owner_shutdown_should_handoff_to_viewer(
        LocalSessionAccess::Owned,
        SessionStatus::Running,
        false,
        false,
        Some(&server),
    ));
    assert!(owner_shutdown_should_handoff_to_viewer(
        LocalSessionAccess::Owned,
        SessionStatus::Ready,
        false,
        true,
        Some(&server),
    ));
    assert!(!owner_shutdown_should_handoff_to_viewer(
        LocalSessionAccess::Attached,
        SessionStatus::Running,
        false,
        false,
        Some(&server),
    ));
}

#[test]
fn obsolete_owner_handoff_waits_for_a_safe_turn_boundary() {
    assert!(stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Ready),
            ..Default::default()
        },
        false
    ));
    assert!(stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Stopped),
            ..Default::default()
        },
        false
    ));
    assert!(!stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Starting),
            ..Default::default()
        },
        false
    ));
    assert!(!stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Running),
            ..Default::default()
        },
        false
    ));
    assert!(!stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::WaitingForApproval),
            ..Default::default()
        },
        false
    ));
    assert!(!stale_local_owner_can_handoff(
        &SessionState::default(),
        false
    ));

    assert!(!stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Ready),
            ..Default::default()
        },
        true
    ));
    assert!(!stale_local_owner_can_handoff(
        &SessionState {
            status: Some(SessionStatus::Stopped),
            ..Default::default()
        },
        true
    ));

    let rejection = |reason: &str| {
        SessionEvent::new(
            Uuid::new_v4(),
            0,
            SessionEventKind::Error {
                message: format!(
                    "The active session owner is not accepting commands yet: session owner rejected command: {reason}"
                ),
            },
        )
    };
    for database in ["workspace", "autonomy"] {
        let mut event = rejection(&format!(
            "{database} database schema version 12 was written by a newer Borg; expected 11"
        ));
        assert!(local_owner_rejected_newer_schema(&event));
        event.sequence = 42;
        assert!(!local_owner_rejected_newer_schema(&event));
    }
    for reason in [
        "permission denied",
        "session writer is active but its local control channel is unavailable",
        "workspace database schema version 11 was written by a newer Borg; expected 11",
        "workspace database schema version 12 cannot be migrated in place",
    ] {
        assert!(!local_owner_rejected_newer_schema(&rejection(reason)));
    }
    let mut unrelated =
        rejection("workspace database schema version 12 was written by a newer Borg; expected 11");
    if let SessionEventKind::Error { message } = &mut unrelated.kind {
        *message =
            "workspace database schema version 12 was written by a newer Borg; expected 11".into();
    }
    assert!(!local_owner_rejected_newer_schema(&unrelated));
}

#[test]
fn owned_resume_presents_stopped_state_as_ready_while_rehydrating() {
    let state = SessionState {
        latest_sequence: 10_000,
        status: Some(SessionStatus::Stopped),
        status_detail: Some("process exited".to_string()),
        ..SessionState::default()
    };

    let displayed = resume_display_state(state.clone(), LocalSessionAccess::Owned, true);
    assert_eq!(displayed.status, Some(SessionStatus::Ready));
    assert_eq!(displayed.status_detail, None);
    assert_eq!(displayed.latest_sequence, state.latest_sequence);

    assert_eq!(
        resume_display_state(state.clone(), LocalSessionAccess::Attached, true).status,
        Some(SessionStatus::Stopped)
    );
    assert_eq!(
        resume_display_state(state, LocalSessionAccess::Owned, false).status,
        Some(SessionStatus::Stopped)
    );
}

#[tokio::test]
#[cfg(unix)]
async fn obsolete_owner_handoff_refuses_a_current_owner_without_sending_stop() {
    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let journal_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let writer = SessionWriterLease::try_acquire(&journal_path)
        .unwrap()
        .unwrap();
    let (commands, mut received) = mpsc::channel(1);
    let _server =
        LocalSessionControlServer::start(socket_path.clone(), session_id, &writer, commands)
            .unwrap();
    let error = stop_stale_local_owner_and_acquire(&journal_path, &socket_path, session_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not verified obsolete"));
    assert!(
        received.try_recv().is_err(),
        "a current owner must not receive Stop"
    );
    assert!(
        SessionWriterLease::try_acquire(&journal_path)
            .unwrap()
            .is_none()
    );
    drop(writer);
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn wedged_obsolete_owner_is_force_terminated_after_the_handoff_grace_period() {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use std::thread;

    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let lock_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let mut owner = Command::new("flock")
        .args([
            "--exclusive",
            "--no-fork",
            lock_path.to_str().unwrap(),
            "sleep",
            "30",
        ])
        .spawn()
        .expect("flock is required for the Linux owner recovery test");
    for _ in 0..100 {
        if SessionWriterLease::try_acquire(&lock_path)
            .unwrap()
            .is_none()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        SessionWriterLease::try_acquire(&lock_path)
            .unwrap()
            .is_none()
    );

    let read_executable_identity = || {
        let executable = std::fs::File::open(format!("/proc/{}/exe", owner.id())).unwrap();
        let metadata = executable.metadata().unwrap();
        format!(
            "{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec()
        )
    };
    let mut executable_identity = read_executable_identity();
    loop {
        thread::sleep(Duration::from_millis(10));
        let next_identity = read_executable_identity();
        if next_identity == executable_identity {
            break;
        }
        executable_identity = next_identity;
    }
    std::fs::write(
        root.path().join(format!("{session_id}.control.owner.json")),
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "pid": owner.id(),
            "executable_identity": executable_identity,
        }))
        .unwrap(),
    )
    .unwrap();
    // Keep the endpoint present but unusable: the owner cannot acknowledge
    // Stop, so recovery must use the verified PID/lock fence after the grace
    // period rather than returning the old lease error.
    std::fs::write(&socket_path, b"not a Unix socket").unwrap();

    let replacement = stop_stale_local_owner_and_acquire(&lock_path, &socket_path, session_id)
        .await
        .unwrap();
    owner.wait().unwrap();
    drop(replacement);
    assert!(
        SessionWriterLease::try_acquire(&lock_path)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn obsolete_owner_handoff_uses_a_free_lease_when_its_socket_is_gone() {
    let root = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let journal_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let writer = SessionWriterLease::try_acquire(&journal_path)
        .unwrap()
        .unwrap();
    drop(writer);

    // A crashed owner can leave no usable control endpoint. The released OS
    // lock is sufficient evidence that the next resume may take ownership.
    let replacement = stop_stale_local_owner_and_acquire(&journal_path, &socket_path, session_id)
        .await
        .unwrap();
    drop(replacement);
}

#[tokio::test]
#[cfg(unix)]
async fn obsolete_owner_handoff_refuses_an_unverified_owner_after_its_socket_disappears() {
    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let journal_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let writer = SessionWriterLease::try_acquire(&journal_path)
        .unwrap()
        .unwrap();

    let error = stop_stale_local_owner_and_acquire(&journal_path, &socket_path, session_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not verified obsolete"));
    assert!(
        SessionWriterLease::try_acquire(&journal_path)
            .unwrap()
            .is_none()
    );
    drop(writer);
    let replacement = stop_stale_local_owner_and_acquire(&journal_path, &socket_path, session_id)
        .await
        .unwrap();
    drop(replacement);
}

#[tokio::test]
#[cfg(unix)]
async fn obsolete_owner_handoff_refuses_an_unverified_owner_after_connection_refused() {
    let root = short_socket_tempdir();
    let session_id = Uuid::new_v4();
    let lock_path = root.path().join(format!("{session_id}.lock"));
    let socket_path = session_control_socket_path(root.path(), session_id);
    let writer = SessionWriterLease::try_acquire(&lock_path)
        .unwrap()
        .unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    drop(listener);
    assert_eq!(
        std::os::unix::net::UnixStream::connect(&socket_path)
            .unwrap_err()
            .kind(),
        io::ErrorKind::ConnectionRefused
    );

    let error = stop_stale_local_owner_and_acquire(&lock_path, &socket_path, session_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not verified obsolete"));
    assert!(
        SessionWriterLease::try_acquire(&lock_path)
            .unwrap()
            .is_none()
    );
    drop(writer);
    let replacement = stop_stale_local_owner_and_acquire(&lock_path, &socket_path, session_id)
        .await
        .unwrap();
    drop(replacement);
}

#[test]
fn active_session_survives_terminal_hangup_but_idle_session_stops() {
    assert!(should_detach_on_terminal_loss(
        SessionStatus::Running,
        false,
        false
    ));
    assert!(!should_detach_on_terminal_loss(
        SessionStatus::Ready,
        false,
        false
    ));
    assert!(should_detach_on_terminal_hangup(
        "SIGHUP",
        SessionStatus::Running,
        false,
        false
    ));
    assert!(should_detach_on_terminal_hangup(
        "SIGHUP",
        SessionStatus::WaitingForApproval,
        false,
        false
    ));
    assert!(!should_detach_on_terminal_hangup(
        "SIGHUP",
        SessionStatus::Ready,
        false,
        false
    ));
    assert!(!should_detach_on_terminal_hangup(
        "SIGTERM",
        SessionStatus::Running,
        true,
        false
    ));
    assert!(should_detach_on_terminal_hangup(
        "SIGHUP",
        SessionStatus::Ready,
        true,
        false
    ));
    assert!(should_detach_on_terminal_loss(
        SessionStatus::Ready,
        false,
        true
    ));
    assert!(should_detach_on_terminal_hangup(
        "SIGHUP",
        SessionStatus::Ready,
        false,
        true
    ));
    assert!(!should_detach_on_terminal_hangup(
        "SIGTERM",
        SessionStatus::Ready,
        false,
        true
    ));
}

#[test]
fn tui_frame_interval_preserves_supported_high_refresh_and_caps_extremes() {
    assert_eq!(
        tui_frame_interval(165),
        std::time::Duration::from_nanos(6_060_606)
    );
    assert_eq!(tui_frame_interval(1), tui_frame_interval(MIN_TUI_FPS));
    assert_eq!(tui_frame_interval(1_000), tui_frame_interval(MAX_TUI_FPS));
}

#[test]
fn expensive_draws_leave_time_for_input_and_animation_events() {
    assert_eq!(
        responsive_tui_frame_interval(165, 120, std::time::Duration::from_millis(5), false, false),
        std::time::Duration::from_millis(15)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(40), false, false),
        std::time::Duration::from_millis(120)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::ZERO, false, false),
        tui_frame_interval(60)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(40), true, false),
        std::time::Duration::from_millis(40)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(500), false, false),
        MAX_RENDER_BACKOFF_INTERVAL
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(500), false, false),
        MAX_RENDER_BACKOFF_INTERVAL
    );
}

#[test]
fn streamed_text_paints_at_the_configured_rate_and_keeps_the_draw_cost_budget() {
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(1), false, true),
        tui_frame_interval(120)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(10), false, true),
        std::time::Duration::from_millis(20)
    );
    assert_eq!(
        responsive_tui_frame_interval(60, 120, std::time::Duration::from_millis(3), false, true),
        tui_frame_interval(120)
    );
    assert_eq!(
        responsive_tui_frame_interval(165, 165, std::time::Duration::ZERO, false, true),
        tui_frame_interval(165)
    );
    // The configured rate governs in both directions. A reader who lowers it
    // below the idle rate is no longer silently raised to a hardcoded floor.
    assert_eq!(
        responsive_tui_frame_interval(30, 30, std::time::Duration::ZERO, false, true),
        tui_frame_interval(30)
    );
    assert_eq!(
        responsive_tui_frame_interval(165, 30, std::time::Duration::ZERO, false, true),
        tui_frame_interval(30)
    );
    assert!(session_event_contains_stream_text(
        &SessionEventKind::MessageDelta {
            message_id: Uuid::new_v4(),
            delta: "x".into(),
        }
    ));
    assert!(session_event_contains_stream_text(
        &SessionEventKind::ReasoningTextDelta { delta: "x".into() }
    ));
}

#[test]
fn a_new_stream_burst_wakes_the_paint_timer_once_after_an_idle_gap() {
    let now = tokio::time::Instant::now();
    assert!(should_wake_stream_burst(None, now));
    assert!(!should_wake_stream_burst(
        Some(now),
        now + STREAM_BURST_IDLE_GAP - std::time::Duration::from_millis(1)
    ));
    assert!(should_wake_stream_burst(
        Some(now),
        now + STREAM_BURST_IDLE_GAP
    ));
}

#[test]
fn terminal_animation_ticks_separate_active_and_idle_rates() {
    assert_eq!(IDLE_FRAME_INTERVAL, std::time::Duration::from_millis(100));
    assert!(terminal_needs_activity_tick(SessionStatus::Starting));
    assert!(terminal_needs_activity_tick(SessionStatus::Running));
    assert!(!terminal_needs_activity_tick(SessionStatus::Ready));
    assert!(terminal_needs_idle_tick(true, false));
    assert!(terminal_needs_idle_tick(false, true));
    assert!(!terminal_needs_idle_tick(false, false));
}

#[tokio::test]
async fn resume_target_resolves_saved_session_and_skips_current_for_last() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    let previous = Uuid::new_v4();
    for session_id in [previous, current] {
        let events = [
            SessionEvent::new(session_id, 1, SessionEventKind::SessionStarted),
            SessionEvent::new(
                session_id,
                2,
                SessionEventKind::SessionConfigured {
                    cwd: dir.path().to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    speed_support: Default::default(),
                },
            ),
            SessionEvent::new(
                session_id,
                3,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "real resumable work".to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ),
        ];
        store.create_session(session_id).await.unwrap();
        for event in events {
            store.append(event).await.unwrap();
        }
    }

    assert_eq!(
        resolve_resume_target(dir.path(), &store, current, &previous.to_string())
            .await
            .unwrap(),
        previous
    );
    assert_eq!(
        resolve_resume_target(dir.path(), &store, current, "--last")
            .await
            .unwrap(),
        previous
    );
    assert!(
        resolve_resume_target(dir.path(), &store, current, &current.to_string())
            .await
            .is_err()
    );
    scratch.discard().await;
}

#[tokio::test]
async fn resume_switch_rejects_remote_owned_session_before_stopping_current() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    let target = Uuid::new_v4();
    store.create_session(current).await.unwrap();
    store.create_session(target).await.unwrap();
    store
        .persist_host_launch_metadata(target, &serde_json::json!({ "source": "remote" }))
        .await
        .unwrap();

    let error = resolve_resume_switch(
        dir.path(),
        &store,
        current,
        &target.to_string(),
        LocalSessionAccess::Owned,
        SessionStatus::Stopped,
        false,
    )
    .await
    .expect_err("remote-owned sessions must not tear down the active TUI");
    assert!(error.to_string().contains("background Borg remote host"));
    scratch.discard().await;
}

/// A session must always know which model it is talking to. Leaving the model
/// unset let the provider CLI pick one silently, and the status bar then had
/// nothing to show -- the user sent a message without knowing what answered it.
#[test]
fn implicit_codex_backup_is_sol_6_xhigh_but_explicit_provider_keeps_its_defaults() {
    assert_eq!(
        automatic_codex_backup_profile(CodingProvider::Codex, false),
        Some(("gpt-6-sol", "xhigh"))
    );
    assert_eq!(
        automatic_codex_backup_profile(CodingProvider::Codex, true),
        None
    );
    assert_eq!(
        automatic_codex_backup_profile(CodingProvider::Claude, false),
        None
    );
}

#[test]
fn every_defaultable_provider_pins_a_model_for_a_fresh_session() {
    assert_eq!(
        default_model_for_provider(CodingProvider::Claude).as_deref(),
        Some("claude-opus-5-5"),
        "a Claude session must default to Opus 5.5"
    );
    assert_eq!(
        borg_provider::claude_default_effort(),
        "medium",
        "and pair it with the medium reasoning default"
    );
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::Kimi,
        CodingProvider::Glm,
        CodingProvider::OpenRouter,
    ] {
        assert!(
            default_model_for_provider(provider).is_some_and(|model| !model.trim().is_empty()),
            "{provider:?} must default to a concrete model"
        );
    }
    // OpenCode is the one deferral: it resolves its model from the running
    // OpenCode server, so a static catalog guess here would be wrong.
    assert_eq!(default_model_for_provider(CodingProvider::OpenCode), None);
}

/// Ordering follows the latest *conversation* activity, not the latest durable
/// write. The trailing `StatusChanged { Ready }` below is host bookkeeping with
/// no user work behind it, so the session holding a newer real message wins.
#[tokio::test]
async fn recent_sessions_are_ordered_by_latest_conversation_activity() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let recently_active = Uuid::new_v4();
    let recent_message = Uuid::new_v4();
    let now = Utc::now();

    async fn write_events(
        store: &PostgresSessionStore,
        cwd: &Path,
        session_id: Uuid,
        events: Vec<(chrono::DateTime<Utc>, SessionEventKind)>,
    ) {
        let started_at = events.first().map_or_else(Utc::now, |(created_at, _)| {
            *created_at - chrono::TimeDelta::nanoseconds(2)
        });
        let records = [
            (started_at, SessionEventKind::SessionStarted),
            (
                started_at + chrono::TimeDelta::nanoseconds(1),
                SessionEventKind::SessionConfigured {
                    cwd: cwd.to_path_buf(),
                    provider: CodingProvider::Codex,
                    model: None,
                    effort: None,
                    fast: false,
                    ultrafast: false,
                    response_language: ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    speed_support: Default::default(),
                },
            ),
        ]
        .into_iter()
        .chain(events)
        .enumerate()
        .map(|(index, (created_at, kind))| SessionEvent {
            id: Uuid::new_v4(),
            session_id,
            sequence: index as u64 + 1,
            created_at,
            kind,
        })
        .collect::<Vec<_>>();
        store.create_session(session_id).await.unwrap();
        for event in records {
            store.append(event).await.unwrap();
        }
    }
    write_events(
        &store,
        dir.path(),
        recently_active,
        vec![
            (
                now - chrono::TimeDelta::minutes(5),
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "older prompt".to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ),
            (
                now,
                SessionEventKind::StatusChanged {
                    lifecycle: None,
                    status: SessionStatus::Ready,
                    detail: None,
                },
            ),
        ],
    )
    .await;
    write_events(
        &store,
        dir.path(),
        recent_message,
        vec![(
            now - chrono::TimeDelta::minutes(1),
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "newer message but older session activity".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        )],
    )
    .await;

    assert_eq!(
        recent_session_ids(dir.path(), &store).await.unwrap(),
        vec![recent_message, recently_active]
    );
    scratch.discard().await;
}

/// A crash or shutdown sweep stamps `StatusChanged { Stopped }` across every
/// session it reaps in one pass, and the provider-admission probe writes
/// `ProviderCapabilitiesUpdated` into every session it can see. Both are host
/// bookkeeping. Counting them as activity buried the session the user was
/// actually working in under a wall of untouched sessions that all claimed the
/// same recent timestamp -- which is exactly the session they reopen Borg to
/// find.
#[tokio::test]
async fn host_bookkeeping_does_not_outrank_the_session_the_user_worked_in() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let worked_in = Uuid::new_v4();
    let idle_one = Uuid::new_v4();
    let idle_two = Uuid::new_v4();
    let now = Utc::now();

    async fn write(
        store: &PostgresSessionStore,
        cwd: &Path,
        session_id: Uuid,
        events: Vec<(chrono::DateTime<Utc>, SessionEventKind)>,
    ) {
        let first = events.first().map_or_else(Utc::now, |(at, _)| *at);
        let records = [
            (
                first - chrono::TimeDelta::seconds(2),
                SessionEventKind::SessionStarted,
            ),
            (
                first - chrono::TimeDelta::seconds(1),
                SessionEventKind::SessionConfigured {
                    cwd: cwd.to_path_buf(),
                    provider: CodingProvider::Claude,
                    model: Some("claude-opus-5".to_string()),
                    effort: Some("medium".to_string()),
                    fast: false,
                    ultrafast: false,
                    response_language: ResponseLanguage::Auto,
                    permission_mode: PermissionMode::FullAccess,
                    speed_support: Default::default(),
                },
            ),
        ]
        .into_iter()
        .chain(events)
        .enumerate()
        .map(|(index, (created_at, kind))| SessionEvent {
            id: Uuid::new_v4(),
            session_id,
            sequence: index as u64 + 1,
            created_at,
            kind,
        })
        .collect::<Vec<_>>();
        store.create_session(session_id).await.unwrap();
        for event in records {
            store.append(event).await.unwrap();
        }
    }

    // The session the user actually worked in, an hour ago.
    write(
        &store,
        dir.path(),
        worked_in,
        vec![(
            now - chrono::TimeDelta::hours(1),
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "the work I came back for".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        )],
    )
    .await;

    // Two sessions untouched for days, then swept and probed seconds ago.
    for idle in [idle_one, idle_two] {
        write(
            &store,
            dir.path(),
            idle,
            vec![
                (
                    now - chrono::TimeDelta::days(3),
                    SessionEventKind::Message {
                        message_id: Uuid::new_v4(),
                        actor: EventActor::User,
                        text: "stale work".to_string(),
                        attachments: Vec::new(),
                        status: MessageStatus::Complete,
                        delivery: None,
                    },
                ),
                (
                    now - chrono::TimeDelta::seconds(20),
                    SessionEventKind::ProviderCapabilitiesUpdated {
                        providers: Vec::new(),
                    },
                ),
                (
                    now - chrono::TimeDelta::seconds(10),
                    SessionEventKind::StatusChanged {
                        lifecycle: None,
                        status: SessionStatus::Stopped,
                        detail: None,
                    },
                ),
            ],
        )
        .await;
    }

    let ordered = recent_session_ids(dir.path(), &store).await.unwrap();
    assert_eq!(
        ordered.first(),
        Some(&worked_in),
        "a shutdown sweep and a capability probe must not outrank real work"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn resume_picker_titles_and_previews_sessions_from_the_latest_response() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    let target = Uuid::new_v4();
    store.create_session(current).await.unwrap();
    store.create_session(target).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: dir.path().to_path_buf(),
            provider: CodingProvider::Codex,
            model: Some("gpt-resume-filter".to_string()),
            effort: Some("high".to_string()),
            fast: false,
            ultrafast: false,
            response_language: ResponseLanguage::Auto,
            permission_mode: PermissionMode::FullAccess,
            speed_support: Default::default(),
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::User,
            text: "First setup request".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::User,
            text: "Latest **formatted** request".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: "Latest **formatted** response".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
    ] {
        store
            .append(SessionEvent::new(target, 0, kind))
            .await
            .unwrap();
    }

    let activity_before_title = store.state(target).await.unwrap().activity_at;
    for (title, generated) in [
        ("First setup request", false),
        ("Concise persisted title", true),
    ] {
        store
            .append(SessionEvent::new(
                target,
                0,
                SessionEventKind::SessionTitled {
                    title: title.to_string(),
                    generated,
                    usage_tokens: generated.then_some(19),
                    model: None,
                },
            ))
            .await
            .unwrap();
    }
    let state = store.state(target).await.unwrap();
    assert_eq!(state.title.as_deref(), Some("Concise persisted title"));
    assert_eq!(state.title_usage_tokens, Some(19));
    assert_eq!(state.activity_at, activity_before_title);

    let options = recent_session_options(dir.path(), &store, current, dir.path(), 8)
        .await
        .unwrap();
    let target = options
        .iter()
        .find(|option| option.id == target)
        .expect("target session should be resumable");

    assert!(target.label.contains("Concise persisted title"));
    assert!(!target.label.contains("Latest formatted response"));
    assert!(!target.label.contains("gpt-resume-filter"));
    assert!(!target.label.contains("First setup request"));
    assert!(target.preview.starts_with("Latest **formatted** response"));
    assert!(target.preview.contains("**Model:** `gpt-resume-filter`"));
    assert!(
        target
            .preview
            .contains("**Title model:** `gpt-6-luna@low` · 19 tokens")
    );
    assert!(target.preview.contains("Latest prompt:"));
    assert!(target.preview.contains("Latest formatted request"));
    scratch.discard().await;
}

#[tokio::test]
async fn resume_discovery_ignores_launch_only_probe_sessions() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let probe = Uuid::new_v4();
    let real = Uuid::new_v4();
    for session_id in [probe, real] {
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: dir.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("low".to_string()),
                fast: false,
                ultrafast: false,
                response_language: ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                speed_support: Default::default(),
            },
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Ready,
                detail: None,
            },
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Stopped,
                detail: None,
            },
            SessionEventKind::ProviderCapabilitiesUpdated {
                providers: Vec::new(),
            },
            SessionEventKind::EffectiveCapabilitiesUpdated {
                capabilities: borg_remote::EffectiveCapabilities {
                    director_eligible: true,
                    active: Vec::new(),
                    inactive: Vec::new(),
                },
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
    }
    store
        .append(SessionEvent::new(
            real,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "real user work".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Queue),
            },
        ))
        .await
        .unwrap();

    let sessions = recent_session_ids(dir.path(), &store).await.unwrap();
    assert_eq!(sessions, vec![real]);
    assert!(
        store.contains_session(probe).await.unwrap(),
        "filtering the resume surface must not destructively delete stored sessions"
    );
    scratch.discard().await;
}

#[tokio::test]
async fn continue_selects_the_latest_non_empty_session_in_the_current_directory() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let local = Uuid::new_v4();
    let other = Uuid::new_v4();
    for (session_id, cwd) in [
        (local, dir.path().to_path_buf()),
        (other, dir.path().join("other-project")),
    ] {
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd,
                provider: CodingProvider::Codex,
                model: None,
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                speed_support: Default::default(),
            },
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "resumable work".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
    }

    assert_eq!(
        latest_session_id_in_directory(dir.path(), &store, dir.path())
            .await
            .unwrap(),
        Some(local)
    );
    scratch.discard().await;
}

#[tokio::test]
async fn resume_picker_prioritizes_current_directory_and_keeps_global_choices() {
    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    let local = Uuid::new_v4();
    let global = Uuid::new_v4();
    for session_id in [current, local, global] {
        store.create_session(session_id).await.unwrap();
    }
    for (session_id, cwd, prompt) in [
        (local, dir.path().to_path_buf(), "local session"),
        (global, dir.path().join("another-project"), "global session"),
    ] {
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd,
                provider: CodingProvider::Codex,
                model: Some("gpt-5.6-sol".to_string()),
                effort: Some("high".to_string()),
                fast: false,
                ultrafast: false,
                response_language: ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                speed_support: Default::default(),
            },
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: prompt.to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
    }

    let options = recent_session_options(dir.path(), &store, current, dir.path(), 8)
        .await
        .unwrap();

    assert_eq!(
        options
            .iter()
            .map(|option| (option.id, option.current_directory))
            .collect::<Vec<_>>(),
        [(local, true), (global, false)]
    );
    scratch.discard().await;
}

#[tokio::test]
async fn resume_picker_loads_older_sessions_in_recent_first_order() {
    const SESSION_COUNT: usize = 12;

    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    store.create_session(current).await.unwrap();
    let mut session_ids = Vec::with_capacity(SESSION_COUNT);
    for index in 0..SESSION_COUNT {
        let session_id = Uuid::new_v4();
        session_ids.push(session_id);
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: dir.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some(format!("picker-model-{index}")),
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                speed_support: Default::default(),
            },
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: format!("picker session {index}"),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
    }

    let options = recent_session_options(
        dir.path(),
        &store,
        current,
        dir.path(),
        RESUME_PICKER_SESSION_LIMIT,
    )
    .await
    .unwrap();

    assert_eq!(options.len(), SESSION_COUNT);
    assert_eq!(
        options.iter().map(|option| option.id).collect::<Vec<_>>(),
        session_ids.into_iter().rev().collect::<Vec<_>>()
    );
    scratch.discard().await;
}

#[tokio::test]
#[ignore = "explicit session-picker p95 performance gate"]
async fn recent_session_picker_p95_gate() {
    const SESSION_COUNT: usize = 109;
    const SAMPLES: usize = 100;

    let dir = tempdir().expect("session directory");
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let current = Uuid::new_v4();
    store.create_session(current).await.unwrap();
    for index in 0..SESSION_COUNT {
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: dir.path().to_path_buf(),
                provider: CodingProvider::Codex,
                model: Some("performance-fixture".to_string()),
                effort: None,
                fast: false,
                ultrafast: false,
                response_language: ResponseLanguage::Auto,
                permission_mode: PermissionMode::FullAccess,
                speed_support: Default::default(),
            },
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: format!("performance fixture prompt {index}"),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ] {
            store
                .append(SessionEvent::new(session_id, 0, kind))
                .await
                .unwrap();
        }
    }

    assert_eq!(
        recent_session_options(
            dir.path(),
            &store,
            current,
            dir.path(),
            RESUME_PICKER_SESSION_LIMIT,
        )
        .await
        .unwrap()
        .len(),
        SESSION_COUNT
    );
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let started = Instant::now();
        let options = recent_session_options(
            dir.path(),
            &store,
            current,
            dir.path(),
            RESUME_PICKER_SESSION_LIMIT,
        )
        .await
        .unwrap();
        assert_eq!(options.len(), SESSION_COUNT);
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    let p95 = samples[(samples.len() * 95).div_ceil(100).saturating_sub(1)];
    eprintln!("session picker p95: {p95:?}");
    assert!(
        p95 < Duration::from_millis(50),
        "session picker p95 exceeded 50 ms: {p95:?}"
    );
    scratch.discard().await;
}

#[test]
fn resume_instructions_end_with_copyable_command() {
    let session_id = Uuid::nil();
    let instructions = resume_instructions(session_id, true);

    assert!(instructions.contains("Close the other Borg process"));
    assert_eq!(
        instructions.lines().last(),
        Some("borg resume 00000000-0000-0000-0000-000000000000")
    );
}

#[test]
fn ephemeral_exit_never_advertises_an_unresumable_session() {
    assert!(!should_print_exit_resume(true, None, true, false));
    assert!(should_print_exit_resume(true, None, false, false));
    assert!(!should_print_exit_resume(
        true,
        Some(Uuid::new_v4()),
        false,
        false
    ));
    assert!(!should_print_exit_resume(false, None, false, false));
    // A session discarded as empty is gone, so advertising a resume line would
    // hand the user a command that cannot resolve.
    assert!(!should_print_exit_resume(true, None, false, true));
}

#[test]
fn tui_crash_resume_output_is_only_the_two_requested_lines() {
    let session_id = Uuid::nil();
    let instructions = resume_instructions(session_id, false);

    assert_eq!(
        instructions,
        "Copy and paste the line below to resume:\nborg resume 00000000-0000-0000-0000-000000000000"
    );
    assert_eq!(instructions.lines().count(), 2);
    assert!(!instructions.contains("BORG"));
    assert!(!instructions.contains('\x1b'));
}

#[test]
fn redirected_output_never_enters_rich_terminal_mode() {
    assert!(rich_terminal_can_prompt(true, true, false));
    assert!(!rich_terminal_can_prompt(true, false, false));
    assert!(!rich_terminal_can_prompt(true, true, true));
}

#[test]
fn usage_screen_keeps_account_limits_and_session_usage_distinct() {
    let session = SessionUsage {
        calls: 2,
        input_tokens: 12_345,
        output_tokens: 678,
        cached_input_tokens: 1_234,
        cache_creation_input_tokens: 56,
        total_tokens: 14_313,
        ..SessionUsage::default()
    };
    let limits = CodexAccountRateLimits {
        plan_type: Some("pro".to_string()),
        primary: Some(CodexRateLimitWindow {
            used_percent: 48,
            window_duration_mins: 10_080,
            resets_at: None,
        }),
        secondary: None,
        banked_resets: Some(borg_provider::banked_resets::BankedResetSummary {
            available_count: 1,
            usable_count: 1,
            next_expires_at: None,
            resets: vec![borg_provider::banked_resets::BankedReset {
                id: "credit-1".to_string(),
                program: borg_provider::banked_resets::BankedResetProgram::CodexRateLimitCredit,
                label: "Full reset (Weekly + 5-hour)".to_string(),
                resets_left: 1,
                expires_at: None,
                clears: vec!["5-hour".to_string(), "Weekly".to_string()],
                usable_now: true,
                reason: None,
            }],
        }),
    };

    let limits = AccountRateLimits::Codex(limits);
    let summary = format_usage_summary(CodingProvider::Codex, &session, Some(&limits), None);
    assert!(summary.contains("Account limits · Codex"));
    assert!(summary.contains("Weekly"));
    assert!(summary.contains("[██████████░░░░░░░░░░] 52% left"));
    assert!(summary.contains("Session\n"));
    assert!(summary.contains("Uncached input   12,345"));
    assert!(summary.contains("Cache writes     56"));
    assert!(summary.contains("Processed tokens 14,313"));
    assert!(summary.contains("Banked resets    1 available"));
    assert!(summary.contains("Full reset (Weekly + 5-hour)"));
    assert!(summary.contains("/usage reset"));
    assert!(summary.contains("Account allowance is reported separately"));
    assert!(!summary.contains("Session ·"));

    let generic = format_usage_summary(
        CodingProvider::OpenRouter,
        &SessionUsage::default(),
        None,
        None,
    );
    assert!(generic.contains("Account limits · OpenRouter"));
    assert!(generic.contains("not exposed by OpenRouter"));
    assert!(!generic.contains("Codex"));
    assert!(generic.contains("No provider token usage was reported"));
    assert!(!generic.contains("Calls            0"));

    let claude = AccountRateLimits::Claude(ClaudeAccountRateLimits {
        subscription_type: Some("pro".to_string()),
        rate_limits_available: true,
        windows: vec![ClaudeRateLimitWindow {
            label: "5-hour".to_string(),
            used_percent: 100,
            resets_at: None,
            global: true,
        }],
        extra_usage_available: false,
        last_known_at: None,
        banked_resets: None,
    });
    let claude_summary = format_usage_summary(
        CodingProvider::Claude,
        &SessionUsage::default(),
        Some(&claude),
        None,
    );
    assert!(claude_summary.contains("Account limits · Claude"));
    assert!(claude_summary.contains("[░░░░░░░░░░░░░░░░░░░░] 0% left"));

    // A key-billed plan reports its own windows, so the screen shows them
    // rather than claiming the provider exposes nothing.
    let opencode = AccountRateLimits::Host(borg_remote::ProviderUsage {
        availability: borg_remote::ProviderUsageAvailability::Available,
        windows: vec![
            borg_remote::ProviderUsageWindow {
                label: "Rolling".to_string(),
                used_percent: 42,
                resets_at: None,
                global: true,
            },
            borg_remote::ProviderUsageWindow {
                label: "Weekly".to_string(),
                used_percent: 26,
                resets_at: None,
                global: true,
            },
            borg_remote::ProviderUsageWindow {
                label: "Monthly".to_string(),
                used_percent: 13,
                resets_at: None,
                global: true,
            },
        ],
        detail: None,
        plan: None,
        banked_reset_count: 0,
        banked_resets: Vec::new(),
    });
    let opencode_summary = format_usage_summary(
        CodingProvider::OpenCode,
        &SessionUsage::default(),
        Some(&opencode),
        None,
    );
    assert!(opencode_summary.contains("Account limits · OpenCode"));
    for window in ["Rolling", "Weekly", "Monthly"] {
        assert!(opencode_summary.contains(window), "{opencode_summary}");
    }
    assert!(opencode_summary.contains("58% left"), "{opencode_summary}");
    assert!(!opencode_summary.contains("not exposed by"));

    // A plan that publishes no quota says so, instead of the provider-level
    // "not exposed" line that hid which plans actually answer.
    let no_quota = AccountRateLimits::Host(borg_remote::ProviderUsage {
        availability: borg_remote::ProviderUsageAvailability::Unknown,
        windows: Vec::new(),
        detail: Some("this plan reports no quota; turns rotate between its logins".to_string()),
        plan: None,
        banked_reset_count: 0,
        banked_resets: Vec::new(),
    });
    let glm_summary = format_usage_summary(
        CodingProvider::Glm,
        &SessionUsage::default(),
        Some(&no_quota),
        None,
    );
    assert!(
        glm_summary.contains("this plan reports no quota"),
        "{glm_summary}"
    );
}

/// Run against a database copy: opening the store may apply schema updates.
#[tokio::test]
#[ignore = "explicit real-session resume performance benchmark"]
async fn resume_hydration_replays_the_complete_saved_journal() {
    let path = std::env::var_os("BORG_RESUME_BENCH_DB")
        .expect("set BORG_RESUME_BENCH_DB to a database copy");
    let session =
        std::env::var_os("BORG_RESUME_BENCH_SESSION").expect("set BORG_RESUME_BENCH_SESSION");
    let path = PathBuf::from(path);
    let session_id: Uuid = session
        .to_string_lossy()
        .parse()
        .expect("BORG_RESUME_BENCH_SESSION must be a session uuid");
    let sessions_dir = path.parent().expect("sessions directory").to_path_buf();
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let events = store
        .state(session_id)
        .await
        .expect("state")
        .latest_sequence;

    let bootstrap_started = Instant::now();
    let bootstrap = complete_tui_history(&store, session_id, events)
        .await
        .expect("bootstrap history");
    eprintln!(
        "initial history bootstrap: {:?}, {} events",
        bootstrap_started.elapsed(),
        bootstrap.events.len()
    );

    let team_started = Instant::now();
    let (team_history, snapshots, child_histories) =
        load_subagent_thread_state(&store, &sessions_dir, session_id)
            .await
            .expect("team state");
    let team_elapsed = team_started.elapsed();

    let queue_started = Instant::now();
    let queue = store
        .recovery_parts(session_id, borg_remote::RecoveryParts::QUEUE)
        .await
        .expect("queue recovery")
        .queue_events;
    let queue_elapsed = queue_started.elapsed();

    assert_eq!(bootstrap.events.len() as u64, events);
    assert!(
        bootstrap.events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::Message {
                actor: EventActor::Assistant,
                ..
            }
        )),
        "the first frame must reach the conversation, not just the event tail"
    );
    assert_eq!(
        latest_subagent_snapshots(&team_history).len(),
        snapshots.len()
    );
    assert!(
        child_histories.values().all(|events| events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)),
        "child transcripts must stay bounded"
    );
    eprintln!(
        "session {session_id} ({events} events, {} subagents): team hydration {team_elapsed:?}; queue hydration {queue_elapsed:?} ({} queue events)",
        snapshots.len(),
        queue.len(),
    );
    scratch.discard().await;
}

#[test]
fn detached_host_tracks_session_switch_and_revert_without_replaying_launch_prompt() {
    let initial = Uuid::new_v4();
    let resumed = Uuid::new_v4();
    let reverted = Uuid::new_v4();
    assert_eq!(
        detached_host_target(Some(initial), Some(initial), true),
        Some((initial, true))
    );
    for selected in [resumed, reverted] {
        assert_eq!(
            detached_host_target(Some(initial), Some(selected), true),
            Some((selected, false))
        );
    }
    assert_eq!(
        detached_host_target(Some(initial), Some(initial), false),
        Some((initial, false))
    );
    assert_eq!(detached_host_target(None, Some(resumed), true), None);
}

#[test]
fn explicit_provider_model_choice_preserves_unlisted_model_ids() {
    assert_eq!(
        super::provider_model_choice("codex gpt-5.6-terra"),
        Some((CodingProvider::Codex, "gpt-5.6-terra".to_string()))
    );
    assert_eq!(
        super::provider_model_choice("claude experimental-model"),
        Some((CodingProvider::Claude, "experimental-model".to_string()))
    );
    assert_eq!(super::provider_model_choice("codex "), None);
    assert_eq!(super::provider_model_choice("unknown model"), None);
}

#[tokio::test]
async fn coalesced_snapshot_flood_still_bounds_receiver_work() {
    let session = Uuid::new_v4();
    let count = LIVE_EVENT_QUEUE_LIMIT * 2;
    let (tx, mut rx) = mpsc::channel(count);
    for tokens in 0..count {
        tx.try_send(SessionEvent::new(
            session,
            0,
            SessionEventKind::ContextWindowUpdated {
                context_tokens: tokens as u64,
                context_window_tokens: count as u64,
            },
        ))
        .unwrap();
    }
    let mut queued = LiveEventQueue::default();
    pull_ready_session_events(&mut queued, &mut rx);
    assert!(
        rx.len() >= LIVE_EVENT_QUEUE_LIMIT,
        "coalescing must not defeat the receiver work budget"
    );
    let mut last = 0;
    while !rx.is_empty() || !queued.is_empty() {
        pull_ready_session_events(&mut queued, &mut rx);
        while let Some(event) = queued.pop_front() {
            if let SessionEventKind::ContextWindowUpdated { context_tokens, .. } = event.kind {
                last = context_tokens;
            }
        }
    }
    assert_eq!(
        last,
        (count - 1) as u64,
        "latest state must still reach the view"
    );
}

#[tokio::test]
async fn stream_drain_preserves_burst_order_and_yields_without_losing_events() {
    let session_id = Uuid::new_v4();
    let (tx, mut rx) = mpsc::channel(4_096);
    let make = |sequence| {
        SessionEvent::new(
            session_id,
            sequence,
            SessionEventKind::ReasoningTextDelta {
                delta: format!("{sequence} "),
            },
        )
    };
    let mut repaired = LiveEventQueue::default();
    repaired.extend_front(vec![make(1), make(2)]);
    for sequence in 3..=4_098 {
        tx.try_send(make(sequence)).unwrap();
    }
    drop(tx);
    let started = Instant::now();
    let mut seen = Vec::new();
    let mut bursts = 0;
    loop {
        let first = if let Some(event) = repaired.pop_front() {
            Some(event)
        } else {
            rx.recv().await
        };
        let Some(first) = first else { break };
        let burst_started = Instant::now();
        seen.push(first.sequence);
        let mut drained = 1;
        while let Some(event) =
            next_ready_session_event(&mut repaired, &mut rx, burst_started, drained)
        {
            seen.push(event.sequence);
            drained += 1;
        }
        assert!(drained <= 256, "a flood must yield to input and paint");
        bursts += 1;
    }
    assert_eq!(seen, (1..=4_098).collect::<Vec<_>>());
    assert!(bursts >= 17);
    eprintln!(
        "drained {} ordered events in {:?} across {bursts} bursts",
        seen.len(),
        started.elapsed()
    );

    let mut repaired = LiveEventQueue::default();
    repaired.extend_front(vec![make(1)]);
    assert!(
        next_ready_session_event(
            &mut repaired,
            &mut rx,
            Instant::now() - Duration::from_millis(3),
            1
        )
        .is_none()
    );
    assert_eq!(
        repaired.pop_front().unwrap().sequence,
        1,
        "time budget must not consume the next event"
    );
}

#[test]
fn speed_commands_select_the_explicit_host_configuration_action() {
    for command in ["/ultrafast", "/ultrafast on", "/fast ultrafast"] {
        assert!(matches!(
            parse_speed_action(command),
            Some(SessionConfigAction::SetUltrafast { enabled: true })
        ));
    }
    assert!(matches!(
        parse_speed_action("/ultrafast off"),
        Some(SessionConfigAction::SetUltrafast { enabled: false })
    ));
    for (command, enabled) in [("/fast on", true), ("/fast off", false)] {
        assert!(
            matches!(parse_speed_action(command), Some(SessionConfigAction::SetFast { enabled: actual }) if actual == enabled)
        );
    }
    assert!(parse_speed_action("/ultrafast maybe").is_none());
}

#[test]
fn speed_selection_targets_the_focused_child_without_changing_the_director() {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    for (action, fast, ultrafast) in [
        (
            SessionConfigAction::SetFast { enabled: true },
            Some(true),
            None,
        ),
        (
            SessionConfigAction::SetFast { enabled: false },
            Some(false),
            None,
        ),
        (
            SessionConfigAction::SetUltrafast { enabled: true },
            None,
            Some(true),
        ),
    ] {
        assert!(matches!(
            configuration_selection_command(root, None, action.clone()),
            HostCommand::Configure { session_id, .. } if session_id == root
        ));
        assert!(matches!(
            configuration_selection_command(root, Some(child), action),
            HostCommand::Subagent { session_id, action: SubagentAction::Configure {
                target, fast: actual_fast, ultrafast: actual_ultrafast,
                provider: None, model: None, effort: None, ..
            }} if session_id == root && target == child.to_string()
                && actual_fast == fast && actual_ultrafast == ultrafast
        ));
    }
}

#[test]
fn attached_revert_forks_without_stopping_or_waiting_for_the_live_owner() {
    // An attached viewer does not own cancellation. A historical-prefix fork
    // must not depend on stopping another viewer's live session.
    for status in [
        SessionStatus::Starting,
        SessionStatus::Ready,
        SessionStatus::Running,
        SessionStatus::WaitingForApproval,
        SessionStatus::Completed,
        SessionStatus::Failed,
        SessionStatus::Stopped,
    ] {
        assert_eq!(
            revert_start_mode(LocalSessionAccess::Attached, status),
            RevertStartMode::ForkNow
        );
    }
}

/// An attached viewer hands `latest_sequence` to its live forwarder, which
/// redelivers every later row. Rows committed while the bootstrap queries run
/// must therefore stay out of the seeded transcript, or they render twice and
/// the transcript runs ahead of the seeded status.
#[tokio::test]
async fn resume_bootstrap_stops_at_the_live_cursor() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let message = |actor, text: &str| SessionEventKind::Message {
        message_id: Uuid::new_v4(),
        actor,
        text: text.to_string(),
        attachments: Vec::new(),
        status: MessageStatus::Complete,
        delivery: None,
    };
    store
        .append(SessionEvent::new(
            session_id,
            0,
            message(EventActor::User, "prompt"),
        ))
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            message(EventActor::Assistant, "seen"),
        ))
        .await
        .unwrap();
    for _ in 0..=RICH_TUI_HISTORY_PAGE_SIZE {
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::ReasoningCompleted,
            ))
            .await
            .unwrap();
    }
    let cursor = store.state(session_id).await.unwrap().latest_sequence;
    for _ in 0..8 {
        store
            .append(SessionEvent::new(
                session_id,
                0,
                message(EventActor::Assistant, "after"),
            ))
            .await
            .unwrap();
    }

    let history = recent_tui_history(&store, session_id, cursor)
        .await
        .unwrap();

    assert!(history.events.iter().all(|event| event.sequence <= cursor));
    assert!(history.events.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::Message { text, .. } if text == "seen"
    )));
    scratch.discard().await;
}

// A Ready status alone must not let the idle TTL stop autonomous work.
// These durable wait states can outlast the five-minute host grace period.
#[test]
fn detached_host_remains_alive_for_autonomy_prompts_processes_watches_and_viewers() {
    let mut state = SessionState {
        status: Some(SessionStatus::Ready),
        ..Default::default()
    };
    assert!(session_host_is_idle(&state, false, false));
    assert!(passive_owner_stop_is_safe(
        SessionStatus::Ready,
        &state,
        false
    ));
    assert!(!passive_owner_stop_is_safe(
        SessionStatus::Ready,
        &state,
        true
    ));
    assert!(!session_host_is_idle(&state, true, false));
    assert!(!session_host_is_idle(&state, false, true));
    state.active_processes.insert(Uuid::new_v4());
    assert!(!session_host_is_idle(&state, false, false));
    assert!(!stale_local_owner_can_handoff(&state, false));
    assert!(!passive_owner_stop_is_safe(
        SessionStatus::Ready,
        &state,
        false
    ));
    state.active_processes.clear();
    state.watches.push(borg_remote::WatchSummary {
        watch_id: Uuid::new_v4(),
        label: "background work".into(),
        command: "long-running command".into(),
        running: true,
        started_at: Utc::now(),
        last_event_at: None,
        event_count: 0,
    });
    assert!(!session_host_is_idle(&state, false, false));
    assert!(!stale_local_owner_can_handoff(&state, false));
    assert!(!passive_owner_stop_is_safe(
        SessionStatus::Ready,
        &state,
        false
    ));
    state.watches[0].running = false;
    assert!(session_host_is_idle(&state, false, false));
    state.goal = Some(SessionGoal::new("autonomous work".into(), None));
    assert!(!session_host_is_idle(&state, false, false));
    for status in [
        GoalStatus::Paused,
        GoalStatus::Blocked,
        GoalStatus::Complete,
    ] {
        state.goal.as_mut().unwrap().status = status;
        assert!(session_host_is_idle(&state, false, false));
    }
    state.pending_approval_id = Some("approval".into());
    assert!(!session_host_is_idle(&state, false, false));
    state.pending_approval_id = None;
    state.pending_provider_interaction_id = Some("question".into());
    assert!(!session_host_is_idle(&state, false, false));
    state.pending_provider_interaction_id = None;
    for status in [
        SessionStatus::Starting,
        SessionStatus::Running,
        SessionStatus::WaitingForApproval,
    ] {
        state.status = Some(status);
        assert!(!session_host_is_idle(&state, false, false));
        assert!(!passive_owner_stop_is_safe(status, &state, false));
    }
}

// A missed child completion must not retain a detached host forever, while
// real child work must still veto its timeout. Exercise the production TTL
// decision against child journals rather than just a presentation predicate.
#[tokio::test]
async fn detached_host_timeout_reconciles_stale_child_mirrors_and_preserves_work() {
    let (scratch, store) = borg_remote::session_store::postgres::testing::session_store().await;
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let now = Utc::now();
    store.create_session(root).await.unwrap();
    store.create_session(child).await.unwrap();
    let root_state = SessionState {
        status: Some(SessionStatus::Ready),
        ..Default::default()
    };
    store
        .append(SessionEvent::new(
            root,
            0,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Ready,
                detail: None,
            },
        ))
        .await
        .unwrap();
    let snapshot = SubagentSnapshot {
        lifecycle: None,
        source: None,
        desktop: false,
        session_id: child,
        parent_session_id: root,
        task_name: "/root/worker".into(),
        status: SubagentStatus::Running,
        provider: CodingProvider::Codex,
        model: None,
        effort: None,
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: None,
        usage: Default::default(),
        interrupted_by: None,
    };
    store
        .append(SessionEvent::new(
            root,
            0,
            SessionEventKind::SubagentActivity {
                activity: borg_remote::SubagentActivityKind::Updated,
                agent: snapshot,
                event: None,
            },
        ))
        .await
        .unwrap();
    for status in [
        SessionStatus::Running,
        SessionStatus::WaitingForApproval,
        SessionStatus::Ready,
    ] {
        store
            .append(SessionEvent::new(
                child,
                0,
                SessionEventKind::StatusChanged {
                    lifecycle: None,
                    status,
                    detail: None,
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            local_subagents_are_idle(&store, root).await.unwrap(),
            status == SessionStatus::Ready
        );
        let mut idle_since = Some(tokio::time::Instant::now() - SESSION_HOST_IDLE_TTL);
        assert_eq!(
            session_host_idle_timeout(&store, root, &root_state, false, false, &mut idle_since)
                .await
                .unwrap(),
            status == SessionStatus::Ready,
        );
        assert_eq!(idle_since.is_none(), status != SessionStatus::Ready);
    }
    let process_id = Uuid::new_v4();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::RuntimeProcessStarted {
                process_id,
                pid: 123,
                command: "test child process".into(),
                cwd: PathBuf::from("/workspace"),
                tool_call_id: None,
            },
        ))
        .await
        .unwrap();
    assert!(!local_subagents_are_idle(&store, root).await.unwrap());
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::RuntimeProcessCompleted {
                process_id,
                pid: 123,
                status: borg_remote::RuntimeProcessStatus::Exited,
                exit_code: Some(0),
                timed_out: false,
                stdout: String::new(),
                stderr: String::new(),
                stdout_omitted_bytes: 0,
                stderr_omitted_bytes: 0,
                error: None,
                changes: Vec::new(),
            },
        ))
        .await
        .unwrap();
    assert!(local_subagents_are_idle(&store, root).await.unwrap());
    let mut watch = borg_remote::WatchSummary {
        watch_id: Uuid::new_v4(),
        label: "child wait".into(),
        command: "test child watch".into(),
        running: true,
        started_at: now,
        last_event_at: None,
        event_count: 0,
    };
    for running in [true, false] {
        watch.running = running;
        store
            .append(SessionEvent::new(
                child,
                0,
                SessionEventKind::WatchesChanged {
                    watches: vec![watch.clone()],
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            local_subagents_are_idle(&store, root).await.unwrap(),
            !running
        );
    }
    for (prompt, viewer) in [(true, false), (false, true)] {
        let mut idle_since = Some(tokio::time::Instant::now() - SESSION_HOST_IDLE_TTL);
        assert!(
            !session_host_idle_timeout(&store, root, &root_state, prompt, viewer, &mut idle_since)
                .await
                .unwrap()
        );
        assert!(idle_since.is_none());
    }
    let mut idle_since = None;
    assert!(
        !session_host_idle_timeout(&store, root, &root_state, false, false, &mut idle_since)
            .await
            .unwrap()
    );
    assert!(
        idle_since.is_some(),
        "an idle host retains its reconnect grace period"
    );
    // The root can start work while the CLI is awaiting the child ledger.
    store
        .append(SessionEvent::new(
            root,
            0,
            SessionEventKind::StatusChanged {
                lifecycle: None,
                status: SessionStatus::Running,
                detail: None,
            },
        ))
        .await
        .unwrap();
    idle_since = Some(tokio::time::Instant::now() - SESSION_HOST_IDLE_TTL);
    assert!(
        !session_host_idle_timeout(&store, root, &root_state, false, false, &mut idle_since)
            .await
            .unwrap()
    );
    assert!(idle_since.is_none());
    scratch.discard().await;
}

#[test]
fn focused_child_model_and_effort_edits_never_configure_the_director() {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    assert!(matches!(
        model_selection_command(root, Some(child), CodingProvider::Claude, CodingProvider::Codex, "gpt-6-luna".into()),
        HostCommand::Subagent { session_id, action: SubagentAction::Configure {
            target, provider: Some(CodingProvider::Codex), model: Some(model), ..
        }} if session_id == root && target == child.to_string() && model == "gpt-6-luna"
    ));
    assert!(matches!(
        configuration_selection_command(root, Some(child), SessionConfigAction::SetEffort { effort: "xhigh".into() }),
        HostCommand::Subagent { session_id, action: SubagentAction::Configure { target, effort: Some(effort), .. }}
            if session_id == root && target == child.to_string() && effort == "xhigh"
    ));
    assert!(matches!(
        model_selection_command(root, None, CodingProvider::Claude, CodingProvider::Codex, "gpt-6-luna".into()),
        HostCommand::Configure { session_id, action: SessionConfigAction::SetProvider { provider: CodingProvider::Codex, .. }} if session_id == root
    ));
}
