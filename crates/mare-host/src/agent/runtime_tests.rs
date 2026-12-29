//! Unit tests for `agent/runtime.rs`.

use super::*;

#[test]
fn child_end_outcome_failed_populates_error_fields() {
    let out = ChildEndOutcome::failed("child crashed".into());
    assert!(!out.ok);
    assert_eq!(out.status, AgentStatus::Failed);
    assert_eq!(out.status_str, "failed");
    assert_eq!(out.error.as_ref().map(|e| e.message.as_str()), Some("child crashed"));
    assert_eq!(out.error.as_ref().map(|e| e.code.as_str()), Some("error"));
    assert_eq!(out.error_kind.as_deref(), Some("error"));
}

#[test]
fn child_end_guard_marks_registry_failed_and_emits_end_on_panic() {
    let registry = AgentRegistry::default();
    let (res_tx, res_rx) = watch::channel(None);
    let (steer_tx, _steer_rx) = mpsc::channel(1);
    let resv = registry.reserve_name(Some("worker-panic")).unwrap();
    registry.insert(
        resv,
        crate::agent_registry::AgentEntry {
            info: crate::agent_registry::AgentInfo {
                subagent_id: "child-panic-1".into(),
                agent_type: None,
                name: Some("worker-panic".into()),
                label: Some("worker".into()),
                run_id: Some("run-1".into()),
                seq: Some(1),
                task: Some("test panic unwind".into()),
                parent_session_id: Some("parent-1".into()),
                status: AgentStatus::Running,
                started_at_ms: 1,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            parent_session_epoch: Some("ep-1".into()),
            result_rx: res_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer: steer_tx,
            transcript_cmd: None,
            has_session_file: false,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: None,
            resuming: false,
        },
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let meta = ChildEndMeta {
        child_id: 7,
        session_id: "child-panic-1".into(),
        agent_id: "agent-7".into(),
        agent_type: None,
        name: Some("worker-panic".into()),
        label: Some("worker".into()),
        run_id: Some("run-1".into()),
        seq: Some(1),
        parent_session: Some(("parent-1".into(), "ep-1".into())),
    };
    let guard = ChildEndGuard::new(registry.clone(), None, Some(ev_tx), meta);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = guard;
        let _tx = res_tx;
        panic!("simulated child thread panic");
    }));
    assert!(panicked.is_err());

    let entries = registry.list();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, AgentStatus::Failed, "registry must not stay Running after child panic");
    assert!(
        entries[0].error.as_ref().is_some_and(|e| e.message.contains("panicked")),
        "expected panic error recorded on registry entry: {:?}",
        entries[0].error
    );
    match ev_rx.try_recv().expect("expected ChildEvent::End emitted on panic unwind") {
        ChildEvent::End(end) => {
            assert_eq!(end.subagent_id, "child-panic-1");
            assert!(!end.ok);
            assert_eq!(end.status, "failed");
            assert!(end.error.as_ref().is_some_and(|e| e.message.contains("panicked")));
        }
        _ => panic!("expected ChildEvent::End"),
    }
    assert!(ev_rx.try_recv().is_err(), "panic unwind must emit ChildEvent::End exactly once");
}

#[test]
fn child_end_guard_finish_emits_once_and_disarms_drop() {
    let registry = AgentRegistry::default();
    let (_res_tx, res_rx) = watch::channel(None);
    let (steer_tx, _steer_rx) = mpsc::channel(1);
    let resv = registry.reserve_name(None).unwrap();
    registry.insert(
        resv,
        crate::agent_registry::AgentEntry {
            info: crate::agent_registry::AgentInfo {
                subagent_id: "child-ok-1".into(),
                agent_type: None,
                name: None,
                label: None,
                run_id: None,
                seq: None,
                task: None,
                parent_session_id: None,
                status: AgentStatus::Running,
                started_at_ms: 1,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            parent_session_epoch: None,
            result_rx: res_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer: steer_tx,
            transcript_cmd: None,
            has_session_file: false,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: None,
            resuming: false,
        },
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let meta = ChildEndMeta {
        child_id: 8,
        session_id: "child-ok-1".into(),
        agent_id: "agent-8".into(),
        agent_type: None,
        name: None,
        label: None,
        run_id: None,
        seq: None,
        parent_session: None,
    };
    let guard = ChildEndGuard::new(registry.clone(), None, Some(ev_tx), meta);
    guard.finish(ChildEndOutcome {
        ok: true,
        status: AgentStatus::Completed,
        status_str: "completed",
        text: Some("done".into()),
        error: None,
        error_kind: None,
        usage: None,
        truncated: true,
        stop_reason: Some("length".into()),
        snapshot: EndSnapshot::default(),
    });

    let entries = registry.list();
    assert_eq!(entries[0].status, AgentStatus::Completed);
    assert!(matches!(
        ev_rx.try_recv().ok(),
        Some(ChildEvent::End(end))
            if end.ok
                && end.status == "completed"
                && end.truncated
                && end.stop_reason.as_deref() == Some("length")
    ));
    assert!(ev_rx.try_recv().is_err(), "disarmed guard must not emit a duplicate ChildEvent::End");
}

#[tokio::test]
async fn forward_child_events_delivers_progress_when_handle_channel_is_full_or_closed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Case 1: bounded ev_tx is full (capacity 1, never drained) — progress must still flow.
            let k1 = mare_kernel::Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let cursor1 = k1.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let (ev_tx1, _ev_rx1) = mpsc::channel(1);
            let (prog_tx1, mut prog_rx1) = mpsc::unbounded_channel();
            let task1 = tokio::task::spawn_local(forward_child_events(
                cursor1,
                ev_tx1,
                Some(prog_tx1),
                "child-full".into(),
                Some(("p1".into(), "ep1".into())),
            ));
            for i in 0..4 {
                k1.emit_json("step/started", serde_json::json!({ "n": i })).await;
                k1.emit_json("status/changed", serde_json::json!({ "phase": "running", "n": i })).await;
            }
            let mut seen_full = 0;
            for _ in 0..4 {
                let ev = tokio::time::timeout(std::time::Duration::from_secs(2), prog_rx1.recv())
                    .await
                    .expect("progress must not stall when ev_tx is full")
                    .expect("progress channel must stay open");
                if matches!(ev, ChildEvent::Progress { .. }) {
                    seen_full += 1;
                }
            }
            assert_eq!(seen_full, 4);
            task1.abort();

            // Case 2: ev_rx is dropped (Closed) — progress must still flow.
            let k2 = mare_kernel::Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let cursor2 = k2.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let (ev_tx2, ev_rx2) = mpsc::channel(1);
            drop(ev_rx2);
            let (prog_tx2, mut prog_rx2) = mpsc::unbounded_channel();
            let task2 = tokio::task::spawn_local(forward_child_events(
                cursor2,
                ev_tx2,
                Some(prog_tx2),
                "child-closed".into(),
                Some(("p1".into(), "ep1".into())),
            ));
            k2.emit_json("step/started", serde_json::json!({ "n": 0 })).await;
            k2.emit_json("status/changed", serde_json::json!({ "phase": "running", "n": 1 })).await;
            k2.emit_json("status/changed", serde_json::json!({ "phase": "idle", "n": 2 })).await;
            let mut seen_closed = 0;
            for _ in 0..2 {
                let ev = tokio::time::timeout(std::time::Duration::from_secs(2), prog_rx2.recv())
                    .await
                    .expect("progress must continue after ev_rx is dropped")
                    .expect("progress channel must stay open");
                if matches!(ev, ChildEvent::Progress { .. }) {
                    seen_closed += 1;
                }
            }
            assert_eq!(seen_closed, 2);
            task2.abort();
        })
        .await;
}

#[tokio::test]
async fn run_child_host_releases_kernel_and_lua_vm_on_all_exit_paths() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let run_case = |label: &str,
                            script: serde_json::Value,
                            model: &str,
                            pre_cancel: bool,
                            cancel_after_ms: Option<u64>| {
                let label = label.to_string();
                let model = model.to_string();
                async move {
                    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
                    let dir = std::env::temp_dir().join(format!("mare-child-drop-{label}-{ts}"));
                    std::fs::create_dir_all(&dir).unwrap();
                    let sid = format!("child-drop-{label}-{ts}");
                    let registry = AgentRegistry::default();
                    let (_res_tx, res_rx) = watch::channel(None);
                    let (steer_tx, steer_rx) = mpsc::channel(4);
                    let (_tcmd_tx, tcmd_rx) = mpsc::unbounded_channel();
                    let (ev_tx, mut ev_rx) = mpsc::channel(64);
                    let resv = registry.reserve_name(Some(&label)).unwrap();
                    let cancel = CancellationToken::new();
                    if pre_cancel {
                        cancel.cancel();
                    }
                    let drain_ev = tokio::task::spawn_local({
                        let c = cancel.clone();
                        let cancel_on_event = cancel_after_ms.is_some();
                        async move {
                            let mut cancelled = false;
                            while ev_rx.recv().await.is_some() {
                                if cancel_on_event && !cancelled {
                                    cancelled = true;
                                    c.cancel();
                                }
                            }
                        }
                    });
                    registry.insert(
                        resv,
                        crate::agent_registry::AgentEntry {
                            info: crate::agent_registry::AgentInfo {
                                subagent_id: sid.clone(),
                                agent_type: None,
                                name: Some(label.clone()),
                                label: Some(label.clone()),
                                run_id: None,
                                seq: None,
                                task: None,
                                parent_session_id: None,
                                status: AgentStatus::Running,
                                started_at_ms: 1,
                                ended_at_ms: None,
                                error: None,
                                error_kind: None,
                            },
                            parent_session_epoch: None,
                            result_rx: res_rx,
                            cancel: cancel.clone(),
                            cancel_scope: None,
                            inherits_parent_preset: false,
                            steer: steer_tx,
                            transcript_cmd: None,
                            has_session_file: false,
                            retained_messages: None,
                            final_status: None,
                            collected: false,
                            resume_spec: None,
                            resuming: false,
                        },
                    );
                    let config = serde_json::json!({
                        "model": model,
                        "plugins": {
                            "permissions": { "enabled": false },
                            "onboarding": { "plugins": false },
                            "provider-faux": { "script_json": script.to_string() }
                        }
                    });
                    let (res, _snapshot) = run_child_host(ChildHostArgs {
                        prompt: "say hi".into(),
                        cwd: dir.clone(),
                        trust: super::super::ChildTrust {
                            project_trusted: false,
                            trust_arg: None,
                            trust_source: None,
                            approve_mcps: false,
                        },
                        spec: serde_json::json!({}),
                        config,
                        history_model: None,
                        history_effort: None,
                        parent_policy: None,
                        carried: mare_shared::carry::Carried::default(),
                        scope: crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap(),
                        parent_net_approver: None,
                        parent_snapshot: None,
                        inherited_projection: mare_binding::projection::InheritedProjection::default(),
                        transcript: None,
                        origin: serde_json::json!({ "type": "subagent" }),
                        shares_rules: false,
                        inherits_parent_preset: false,
                        cancel,
                        ev_tx,
                        steer_rx,
                        transcript_cmd_rx: tcmd_rx,
                        approvals: None,
                        registry,
                        child_id: 1,
                        session_id: sid.clone(),
                        parent_session: None,
                    })
                    .await;
                    drop(drain_ev);
                    tokio::task::yield_now().await;
                    let pair = take_child_host_weak(&sid);
                    let _ = std::fs::remove_dir_all(&dir);
                    (res, pair)
                }
            };

            // 1. Completed subagent releases Host and Kernel/Lua VM.
            let (res_ok, pair_ok) =
                run_case("completed", serde_json::json!([{ "text": "done" }]), "faux/echo", false, None).await;
            assert!(res_ok.is_ok(), "completed child failed: {res_ok:?}");
            let (wh_ok, wk_ok) = pair_ok.expect("completed child weak refs missing");
            assert_eq!(wh_ok.strong_count(), 0, "Host leaked on completed child");
            assert_eq!(wk_ok.strong_count(), 0, "Kernel/Lua VM leaked on completed child");

            // 2. Failed subagent turn releases Host and Kernel/Lua VM.
            let (res_err, pair_err) =
                run_case("failed", serde_json::json!([{ "error": "simulated failure" }]), "faux/echo", false, None)
                    .await;
            assert!(res_err.is_ok() || res_err.is_err());
            let (wh_err, wk_err) = pair_err.expect("failed child weak refs missing");
            assert_eq!(wh_err.strong_count(), 0, "Host leaked on failed child");
            assert_eq!(wk_err.strong_count(), 0, "Kernel/Lua VM leaked on failed child");

            // 3. Cancelled mid-turn subagent releases Host and Kernel/Lua VM.
            let (res_can, pair_can) = run_case(
                "cancelled",
                serde_json::json!([{ "text": "slow", "delay_ms": 5000 }]),
                "faux/echo",
                false,
                Some(150),
            )
            .await;
            assert!(matches!(res_can, Err(super::super::ChildError::Cancelled)), "{res_can:?}");
            let (wh_can, wk_can) = pair_can.expect("cancelled child weak refs missing");
            assert_eq!(wh_can.strong_count(), 0, "Host leaked on cancelled child");
            assert_eq!(wk_can.strong_count(), 0, "Kernel/Lua VM leaked on cancelled child");

            // 4. Early teardown guard path releases Host and Kernel/Lua VM without run completion.
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-child-early-drop-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();
            let early_host = Host::new_child(
                HostOptions {
                    cwd: dir.clone(),
                    mode: mare_shared::ui::Mode::Child,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false }, "onboarding": { "plugins": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                },
                None,
                mare_shared::carry::Carried::default(),
                crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap(),
                None,
                None,
                format!("early-drop-{ts}"),
            )
            .await
            .unwrap();
            let wh_early = std::sync::Arc::downgrade(&early_host);
            let wk_early = early_host.kernel.weak();
            {
                let _guard = ChildHostTeardownGuard { host: &early_host, done: false };
                early_host.shutdown().await;
            }
            drop(early_host);
            tokio::task::yield_now().await;
            assert_eq!(wh_early.strong_count(), 0, "Host leaked on early drop guard");
            assert_eq!(wk_early.strong_count(), 0, "Kernel/Lua VM leaked on early drop guard");
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}
