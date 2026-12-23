use super::ceiling::ToolCeiling;
use super::fork::{
    PendingSnapshotGuard, SnapCleanupGuard, call_session_with_options, cancel_signal, is_fork_cancelled,
};
use super::resume::resume_prepared;
use super::resume_narrowing::narrow_resume_spec_from_opts;
use super::start::{StartCallerSnapshot, start_prepared};
use super::*;
use crate::agent_registry::{AgentEntry, AgentInfo, AgentStatus};
use mare_shared::lua::lua_to_json;
use mlua::ObjectLike;
use std::{
    future::Future,
    task::{Context, Poll, Waker},
};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

#[test]
fn discovered_tool_authorization_is_exact_source_bound_and_cloned_for_nested_agents() {
    let source = "mcp:cold|approved-config".to_owned();
    let other_source = "mcp:cold|different-config".to_owned();
    let name = "mcp__cold__echo";
    let ceiling = ToolCeiling {
        names: Some(std::collections::HashSet::from(["tool_search".to_owned()])),
        sources: std::collections::HashSet::from([source.clone()]),
        discovery_names: Some(std::collections::HashSet::from([name.to_owned()])),
        denied: Default::default(),
        discovered: std::sync::Arc::default(),
    };

    assert!(ceiling.allows_discovered(name, Some(&source)));
    assert!(!ceiling.allows_discovered(name, Some(&other_source)));
    assert!(!ceiling.allows_discovered("mcp__cold__other", Some(&source)));

    let nested = ceiling.clone();
    assert!(nested.allows_name(name));
    assert!(!nested.allows(name, None));
    assert!(nested.allows(name, Some(&source)));
    assert!(!nested.allows(name, Some(&other_source)));
    assert!(!nested.allows("mcp__cold__other", Some(&source)));

    let rehydrated = ToolCeiling {
        names: Some(std::collections::HashSet::from(["tool_search".to_owned(), name.to_owned()])),
        sources: std::collections::HashSet::from([source.clone(), other_source.clone()]),
        discovery_names: None,
        denied: Default::default(),
        discovered: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::from([(
            name.to_owned(),
            source.clone(),
        )]))),
    };
    assert!(rehydrated.allows(name, Some(&source)));
    assert!(!rehydrated.allows(name, Some(&other_source)));
}

fn assert_pending(future: std::pin::Pin<&mut impl Future>) {
    assert!(matches!(future.poll(&mut Context::from_waker(Waker::noop())), Poll::Pending));
}

async fn cancelled_wait_preserves_result(outcome: Option<Result<serde_json::Value, String>>) {
    let lua = Lua::new();
    let (tx, rx) = watch::channel(None);
    let (_events_tx, events) = mpsc::channel(1);
    let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
    let cancel = CancellationToken::new();
    let handle = lua
        .create_userdata(AgentHandle {
            id: "child-1".into(),
            info: AgentInfo {
                subagent_id: "child-1".into(),
                agent_type: None,
                name: None,
                label: None,
                run_id: None,
                seq: None,
                task: None,
                parent_session_id: None,
                status: AgentStatus::Running,
                started_at_ms: 0,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            events: AsyncMutex::new(events),
            result: rx,
            cancel: cancel.clone(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer,
        })
        .unwrap();
    let mut first = Box::pin(handle.call_async_method::<Value>("wait", ()));
    let mut second = Box::pin(handle.call_async_method::<Value>("wait", ()));
    assert_pending(first.as_mut());
    assert_pending(second.as_mut());
    drop(first);
    // Cancellation only drops this wait; the child and the second waiter remain live.
    assert!(!cancel.is_cancelled());
    assert_pending(second.as_mut());
    let expected = outcome.clone().unwrap_or_else(|| Err("agent task dropped".into()));
    match outcome {
        Some(result) => {
            tx.send(Some(result.map_err(ChildError::Failed))).unwrap();
        }
        None => drop(tx),
    }
    let result = second.await;
    let repeated = handle.call_async_method::<Value>("wait", ()).await;
    for actual in [result, repeated] {
        match &expected {
            Ok(value) => assert_eq!(lua_to_json(&lua, actual.unwrap()).unwrap(), *value),
            Err(error) => assert!(actual.unwrap_err().to_string().contains(error)),
        }
    }
}

#[tokio::test]
async fn cancelled_agent_wait_preserves_completion() {
    cancelled_wait_preserves_result(Some(Ok(serde_json::json!({"text": "finished"})))).await;
}

#[tokio::test]
async fn cancelled_agent_wait_preserves_error() {
    cancelled_wait_preserves_result(Some(Err("child failed".into()))).await;
}

#[tokio::test]
async fn cancelled_agent_wait_preserves_sender_drop() {
    cancelled_wait_preserves_result(None).await;
}

#[tokio::test]
async fn mare_subagent_large_history_identity_and_timeout_validation() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    lua.globals().set("mare", mare.clone()).unwrap();
    lua.set_app_data(crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap());
    install(&lua, &mare).unwrap();

    let reg = lua.app_data_ref::<AgentRegistry>().unwrap().clone();
    // Big child (> 10,000 JSON nodes across messages)
    let res = reg.reserve_name(Some("big-child")).unwrap();
    let (res_tx, res_rx) = watch::channel(None);
    let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
    reg.insert(
        res,
        AgentEntry {
            info: AgentInfo {
                subagent_id: "big-session-id".into(),
                agent_type: None,
                name: Some("big-child".into()),
                label: None,
                run_id: None,
                seq: None,
                task: None,
                parent_session_id: None,
                status: AgentStatus::Running,
                started_at_ms: 0,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            parent_session_epoch: None,
            result_rx: res_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer,
            transcript_cmd: None,
            has_session_file: false,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: None,
            resuming: false,
        },
    );
    let big_msgs: Vec<serde_json::Value> =
        (0..2_500).map(|i| serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": i }] })).collect();
    reg.mark_finished("big-session-id", AgentStatus::Completed, None, None);
    res_tx.send(Some(Ok(serde_json::json!({ "text": "big-ok", "messages": big_msgs, "usage": null })))).unwrap();

    // Bindings are only visible to their owning session, never by a numeric alias.
    {
        let bindings = lua.app_data_ref::<ChildBindings>().unwrap();
        let mut g = bindings.0.lock().unwrap();
        let b = serde_json::json!({
            "subagent_id": "big-session-id",
            "parent_session_id": "parent-1",
            "parent_session_epoch": "gen-1"
        });
        g.by_subagent.insert("big-session-id".into(), b);
    }

    // Running child for zero-timeout check
    let run_res = reg.reserve_name(Some("slow-child")).unwrap();
    let (_run_tx, run_rx) = watch::channel(None);
    let (run_steer, _run_steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
    reg.insert(
        run_res,
        AgentEntry {
            info: AgentInfo {
                subagent_id: "slow-session-id".into(),
                agent_type: None,
                name: Some("slow-child".into()),
                label: None,
                run_id: None,
                seq: None,
                task: None,
                parent_session_id: None,
                status: AgentStatus::Running,
                started_at_ms: 0,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            parent_session_epoch: None,
            result_rx: run_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer: run_steer,
            transcript_cmd: None,
            has_session_file: false,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: None,
            resuming: false,
        },
    );

    let (msg_len, usage_nil, id_by_str, id_by_num, zero_to, neg_err): (usize, bool, bool, bool, bool, String) = lua
        .load(
            r#"
            local w = mare.subagent.wait("big-child")
            assert(w.text == "big-ok")
            local by_s = mare.subagent.identity("big-session-id")
            local numeric_ok = pcall(mare.subagent.identity, 7)
            local z = mare.subagent.wait("slow-child", { timeout_ms = 0 })
            local ok_neg, err_neg = pcall(mare.subagent.wait, "big-child", { timeout_ms = -1 })
            assert(not ok_neg)
            return #w.messages, w.usage == nil, by_s == nil, not numeric_ok, z.timed_out, tostring(err_neg)
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_eq!(msg_len, 2_500);
    assert!(usage_nil);
    assert!(id_by_str && id_by_num, "bindings cannot be inspected without an owning session");
    assert!(zero_to);
    assert!(neg_err.contains("timeout_ms"), "{neg_err}");
}

#[tokio::test]
async fn mare_subagent_start_emits_structured_error_codes_in_deterministic_order() {
    let setup = |config: serde_json::Value| {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        lua.set_app_data(crate::agent_tree::Scope::root(&config).unwrap());
        install(&lua, &mare).unwrap();
        lua
    };
    let call_code = |lua: &Lua, expr: &str| {
        let lua = lua.clone();
        let expr = expr.to_owned();
        async move {
            lua.load(format!(
                r#"
                local ok, err = pcall(function() return {expr} end)
                assert(not ok, "expected refusal for: {expr}")
                assert(type(err) == "table", "expected structured mare.Error table, got: " .. type(err) .. " (" .. tostring(err) .. ")")
                return err.code, tostring(err)
                "#
            ))
            .eval_async::<(String, String)>()
            .await
            .unwrap()
        }
    };

    // Surface exposes `start` and not `spawn`.
    let lua = setup(serde_json::json!({ "agents": { "max_active": 0 } }));
    let (has_start, has_spawn): (bool, bool) =
        lua.load("return type(mare.subagent.start) == 'function', mare.subagent.spawn ~= nil").eval().unwrap();
    assert!(has_start && !has_spawn);

    // Argument validation runs before capacity/tree checks and returns `invalid_arguments`.
    for expr in [
        "mare.subagent.start()",
        "mare.subagent.start('bad')",
        "mare.subagent.start({})",
        "mare.subagent.start({ prompt = 123 })",
        "mare.subagent.start({ prompt = 'hi', tools = 'read' })",
        "mare.subagent.start({ prompt = 'hi', tools = { 1 } })",
        "mare.subagent.start({ prompt = 'hi', name = 42 })",
        "mare.subagent.start({ prompt = 'hi', output_schema = { type = 123 } })",
        "mare.subagent.start({ prompt = 'hi', fork = 0 })",
        "mare.subagent.start({ prompt = 'hi', fork = 'all', messages = {} })",
    ] {
        let (code, text) = call_code(&lua, expr).await;
        assert_eq!(code, "invalid_arguments", "{expr}: {text}");
    }

    // Capacity limit returns `subagent.limit_reached`.
    let (cap_code, cap_text) = call_code(&lua, "mare.subagent.start({ prompt = 'over-cap' })").await;
    assert_eq!(cap_code, "subagent.limit_reached", "{cap_text}");

    // Depth limit returns `subagent.limit_reached`.
    let depth_lua = setup(serde_json::json!({ "agents": { "max_active": 4, "max_depth": 0 } }));
    let (depth_code, depth_text) = call_code(&depth_lua, "mare.subagent.start({ prompt = 'too-deep' })").await;
    assert_eq!(depth_code, "subagent.limit_reached", "{depth_text}");

    // Duplicate name returns `subagent.duplicate_name` and takes precedence over capacity limits.
    let dup_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
    let reg = dup_lua.app_data_ref::<AgentRegistry>().unwrap().clone();
    let _held = reg.reserve_name(Some("worker")).unwrap();
    let (dup_code, dup_text) = call_code(&dup_lua, "mare.subagent.start({ prompt = 'hi', name = 'worker' })").await;
    assert_eq!(dup_code, "subagent.duplicate_name", "{dup_text}");

    let dup_over_cap = setup(serde_json::json!({ "agents": { "max_active": 0 } }));
    let cap_reg = dup_over_cap.app_data_ref::<AgentRegistry>().unwrap().clone();
    let _held_cap = cap_reg.reserve_name(Some("worker")).unwrap();
    let (dup_cap_code, dup_cap_text) =
        call_code(&dup_over_cap, "mare.subagent.start({ prompt = 'hi', name = 'worker' })").await;
    assert_eq!(dup_cap_code, "subagent.duplicate_name", "{dup_cap_text}");

    // Closed/draining tree returns `subagent.tree_closed`, while invalid arguments still win first.
    let closed_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
    {
        let scope = closed_lua.app_data_ref::<SessionScope>().unwrap();
        scope.0.lock().unwrap().draining = true;
    }
    let (drain_code, drain_text) = call_code(&closed_lua, "mare.subagent.start({ prompt = 'while-draining' })").await;
    assert_eq!(drain_code, "subagent.tree_closed", "{drain_text}");
    let (inv_first, inv_text) = call_code(&closed_lua, "mare.subagent.start({})").await;
    assert_eq!(inv_first, "invalid_arguments", "{inv_text}");

    let cancelled_lua = setup(serde_json::json!({ "agents": { "max_active": 4 } }));
    {
        let scope = cancelled_lua.app_data_ref::<SessionScope>().unwrap();
        scope.0.lock().unwrap().active.cancel_as("host");
    }
    let (cancel_code, cancel_text) =
        call_code(&cancelled_lua, "mare.subagent.start({ prompt = 'after-cancel' })").await;
    assert_eq!(cancel_code, "subagent.tree_closed", "{cancel_text}");
}

#[test]
fn child_binding_map_preserves_running_entries_and_evicts_finished_bindings() {
    let mut map = ChildBindingMap::default();

    // A long-running child must survive even when >MAX_CHILD_BINDINGS short-lived children finish.
    map.insert_for_parent("running-0".into(), "session-1", "epoch-1", |_| true);
    for i in 0..(MAX_CHILD_BINDINGS + 12) {
        let id = format!("finished-{i}");
        map.insert_for_parent(id.clone(), "session-1", "epoch-1", |_| true);
        map.mark_finished(&id, |_| true);
    }
    assert!(map.by_subagent.contains_key("running-0"), "running child binding must never be evicted by FIFO cap");
    assert_eq!(map.by_subagent.len(), MAX_CHILD_BINDINGS);
    assert!(!map.by_subagent.contains_key("finished-0"), "oldest finished binding must be evicted by fallback cap");
    assert!(map.by_subagent.contains_key(&format!("finished-{}", MAX_CHILD_BINDINGS + 11)));

    // Finished bindings pruned from AgentRegistry are cleaned up immediately on finish.
    let latest = format!("finished-{}", MAX_CHILD_BINDINGS + 11);
    map.insert_for_parent("short-child".into(), "session-1", "epoch-1", |id| id == latest);
    map.mark_finished("short-child", |id| id == "short-child");
    assert!(map.by_subagent.contains_key("running-0"), "running child still preserved");
    assert!(map.by_subagent.contains_key("short-child"), "retained finished child still queryable");
    assert!(!map.by_subagent.contains_key(&latest), "unretained finished child cleaned up on completion");

    // Switching to a new parent session/epoch drops prior session bindings immediately.
    map.insert_for_parent("child-new".into(), "session-2", "epoch-2", |_| true);
    assert_eq!(map.by_subagent.len(), 1);
    assert!(map.by_subagent.contains_key("child-new"));
}

#[tokio::test]
async fn drain_session_tracks_timed_out_scope_until_reservation_drops() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    lua.globals().set("mare", mare.clone()).unwrap();
    lua.set_app_data(crate::agent_tree::Scope::root(&serde_json::json!({ "agents": { "max_active": 4 } })).unwrap());
    install(&lua, &mare).unwrap();

    let shared = lua.app_data_ref::<SessionScope>().unwrap().0.clone();
    let (_child_scope, stubborn_res) = {
        let st = shared.lock().unwrap();
        st.active.reserve().unwrap()
    };

    // First drain cancels the scope and times out, rotating `active` while retaining the old scope in `pending_drains`.
    let err1 = drain_session_as(&lua, "session_switch", std::time::Duration::ZERO)
        .await
        .expect_err("first drain must time out while stubborn reservation is held");
    assert!(err1.to_string().contains("did not stop"), "{err1}");

    // Current session can still spawn into the fresh rotated active scope.
    let (fresh_child, fresh_res) = {
        let st = shared.lock().unwrap();
        assert_eq!(st.pending_drains.len(), 1, "timed-out scope must be retained in pending_drains");
        st.active.reserve().unwrap()
    };

    // Keep `fresh_res` alive while draining with zero timeout: even though the older stubborn
    // scope in `pending_drains` times out, concurrent drain must STILL cancel the fresh active scope.
    let err2 = drain_session_as(&lua, "session_switch", std::time::Duration::ZERO)
        .await
        .expect_err("second drain must still fail while timed-out scope has a live reservation");
    assert!(err2.to_string().contains("did not stop"), "{err2}");
    assert!(
        fresh_child.cancel.is_cancelled(),
        "concurrent drain must cancel newer active scope even when an older pending scope times out"
    );
    drop(fresh_res);

    // Once the stubborn reservation drops, draining succeeds and prunes `pending_drains`.
    drop(stubborn_res);
    drain_session_as(&lua, "session_switch", DEFAULT_DRAIN_TIMEOUT)
        .await
        .expect("drain must succeed after stubborn reservation drops");
    assert!(shared.lock().unwrap().pending_drains.is_empty(), "drained scopes must be pruned");
}

#[tokio::test]
async fn snap_cleanup_guard_stays_armed_when_cleanup_future_is_dropped_mid_await() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let deleted_for_lua = deleted.clone();
            let notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let notify_for_lua = notify.clone();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
            let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                let deleted_for_lua = deleted_for_lua.clone();
                let notify_for_lua = notify_for_lua.clone();
                async move {
                    tokio::task::yield_now().await;
                    deleted_for_lua.lock().unwrap().push(id);
                    notify_for_lua.notify_one();
                    Ok(())
                }
            })
            .unwrap();
            session_svc.set("delete", delete_fn).unwrap();

            let mut guard = SnapCleanupGuard {
                lua: lua.clone(),
                host: std::sync::Arc::downgrade(&host),
                snap_id: Some("snap-drop-test".to_string()),
            };
            {
                let mut fut = std::pin::pin!(guard.cleanup_now());
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                // First poll enters `delete_snapshot_via_session` and yields before completion.
                assert!(fut.as_mut().poll(&mut cx).is_pending());
            }
            // `snap_id` must still be armed so Drop schedules fallback cleanup.
            assert_eq!(guard.snap_id.as_deref(), Some("snap-drop-test"));
            drop(guard);
            tokio::time::timeout(std::time::Duration::from_secs(2), notify.notified())
                .await
                .expect("Drop fallback cleanup must run when cleanup_now was cancelled mid-await");
            assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-test"]);
            let _ = host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn cancel_signal_fires_on_exec_or_run_cancel_during_prepare_fork() {
    let exec_tok = CancellationToken::new();
    let run_tok = CancellationToken::new();
    let exec_clone = exec_tok.clone();
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        exec_clone.cancel();
    });
    let hit = tokio::select! {
        biased;
        _ = cancel_signal(Some(&exec_tok), Some(&run_tok)) => true,
        _ = std::future::pending::<()>() => false,
    };
    assert!(hit);
    assert!(is_fork_cancelled(Some(&exec_tok), Some(&run_tok)));
}

#[tokio::test]
async fn pending_snapshot_guard_cleans_snapshot_created_during_in_flight_cancel() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let deleted_for_lua = deleted.clone();
            let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let delete_notify_lua = delete_notify.clone();
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let entered_lua = entered.clone();
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let release_lua = release.clone();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

            let snap_fn = mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| {
                let entered_lua = entered_lua.clone();
                let release_lua = release_lua.clone();
                async move {
                    entered_lua.notify_one();
                    release_lua.notified().await;
                    let res = lua.create_table()?;
                    res.set("session_id", "snap-in-flight-1")?;
                    Ok(res)
                }
            })
            .unwrap();
            let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                let deleted_for_lua = deleted_for_lua.clone();
                let delete_notify_lua = delete_notify_lua.clone();
                async move {
                    deleted_for_lua.lock().unwrap().push(id);
                    delete_notify_lua.notify_one();
                    Ok(())
                }
            })
            .unwrap();
            session_svc.set("snapshot", snap_fn).unwrap();
            session_svc.set("delete", delete_fn).unwrap();

            let exec_tok = CancellationToken::new();
            let exec_tok_cancel = exec_tok.clone();
            tokio::task::spawn_local(async move {
                entered.notified().await;
                exec_tok_cancel.cancel();
                tokio::task::yield_now().await;
                release.notify_one();
            });

            let lua_for_snap = lua.clone();
            let host_for_snap = std::sync::Arc::clone(&host);
            let mut pending = PendingSnapshotGuard::new(
                lua.clone(),
                std::sync::Arc::downgrade(&host),
                tokio::task::spawn_local(async move {
                    call_session_with_options(
                        &lua_for_snap,
                        &host_for_snap,
                        "snapshot",
                        serde_json::json!({ "session_id": "parent-1" }),
                    )
                    .await
                }),
            );
            let cancelled = tokio::select! {
                biased;
                _ = cancel_signal(Some(&exec_tok), None) => {
                    pending.finish_and_cleanup().await;
                    true
                }
                _ = pending.task.as_mut().unwrap() => {
                    pending.task = None;
                    false
                }
            };
            assert!(cancelled, "cancel_signal should win while snapshot call awaits completion");
            assert_eq!(
                deleted.lock().unwrap().as_slice(),
                &["snap-in-flight-1"],
                "snapshot committed just as cancel fired must be deleted before finish_and_cleanup returns"
            );
            let _ = delete_notify;
            let _ = host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn pending_snapshot_guard_finish_and_cleanup_dropped_while_waiting_spawns_fallback_cleanup() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let deleted_for_lua = deleted.clone();
            let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let delete_notify_lua = delete_notify.clone();
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let release_lua = release.clone();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

            let snap_fn = mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| {
                let release_lua = release_lua.clone();
                async move {
                    release_lua.notified().await;
                    let res = lua.create_table()?;
                    res.set("session_id", "snap-drop-wait-1")?;
                    Ok(res)
                }
            })
            .unwrap();
            let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                let deleted_for_lua = deleted_for_lua.clone();
                let delete_notify_lua = delete_notify_lua.clone();
                async move {
                    deleted_for_lua.lock().unwrap().push(id);
                    delete_notify_lua.notify_one();
                    Ok(())
                }
            })
            .unwrap();
            session_svc.set("snapshot", snap_fn).unwrap();
            session_svc.set("delete", delete_fn).unwrap();

            let lua_for_snap = lua.clone();
            let host_for_snap = std::sync::Arc::clone(&host);
            let mut pending = PendingSnapshotGuard::new(
                lua.clone(),
                std::sync::Arc::downgrade(&host),
                tokio::task::spawn_local(async move {
                    call_session_with_options(
                        &lua_for_snap,
                        &host_for_snap,
                        "snapshot",
                        serde_json::json!({ "session_id": "parent-wait" }),
                    )
                    .await
                }),
            );
            {
                let mut fut = std::pin::pin!(pending.finish_and_cleanup());
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                assert!(fut.as_mut().poll(&mut cx).is_pending());
            }
            assert!(pending.task.is_some(), "task must stay armed when finish_and_cleanup is dropped mid-wait");
            drop(pending);
            release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(2), delete_notify.notified())
                .await
                .expect("Drop fallback must spawn cleanup when finish_and_cleanup is dropped while waiting");
            assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-wait-1"]);
            let _ = host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn pending_snapshot_guard_finish_and_cleanup_dropped_during_delete_spawns_fallback_cleanup() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let deleted_for_lua = deleted.clone();
            let delete_entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let delete_entered_lua = delete_entered.clone();
            let delete_notify = std::sync::Arc::new(tokio::sync::Notify::new());
            let delete_notify_lua = delete_notify.clone();
            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();

            let snap_fn =
                mare_shared::lua::reg::test_async_fn(&lua, move |lua, (_, _opts): (Table, Value)| async move {
                    let res = lua.create_table()?;
                    res.set("session_id", "snap-drop-del-1")?;
                    Ok(res)
                })
                .unwrap();
            let delete_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, (_, id): (Table, String)| {
                let deleted_for_lua = deleted_for_lua.clone();
                let delete_entered_lua = delete_entered_lua.clone();
                let delete_notify_lua = delete_notify_lua.clone();
                let mut release_rx = release_rx.clone();
                async move {
                    delete_entered_lua.notify_one();
                    let _ = release_rx.wait_for(|&v| v).await;
                    deleted_for_lua.lock().unwrap().push(id);
                    delete_notify_lua.notify_one();
                    Ok(())
                }
            })
            .unwrap();
            session_svc.set("snapshot", snap_fn).unwrap();
            session_svc.set("delete", delete_fn).unwrap();

            let lua_for_snap = lua.clone();
            let host_for_snap = std::sync::Arc::clone(&host);
            let mut pending = PendingSnapshotGuard::new(
                lua.clone(),
                std::sync::Arc::downgrade(&host),
                tokio::task::spawn_local(async move {
                    call_session_with_options(
                        &lua_for_snap,
                        &host_for_snap,
                        "snapshot",
                        serde_json::json!({ "session_id": "parent-del" }),
                    )
                    .await
                }),
            );
            // Let the spawned snapshot task finish, then run finish_and_cleanup until delete suspends.
            tokio::task::yield_now().await;
            {
                let finish = pending.finish_and_cleanup();
                tokio::select! {
                    biased;
                    _ = finish => panic!("finish_and_cleanup should suspend while delete awaits release"),
                    _ = delete_entered.notified() => {}
                }
            }
            assert_eq!(
                pending.cleanup_guard.snap_id.as_deref(),
                Some("snap-drop-del-1"),
                "cleanup_guard must stay armed when finish_and_cleanup is dropped mid-delete"
            );
            drop(pending);
            let _ = release_tx.send(true);
            tokio::time::timeout(std::time::Duration::from_secs(2), delete_notify.notified())
                .await
                .expect("Drop fallback must delete snapshot when finish_and_cleanup is dropped mid-delete");
            assert_eq!(deleted.lock().unwrap().as_slice(), &["snap-drop-del-1"]);
            let _ = host.shutdown().await;
        })
        .await;
}

std::thread_local! {
    static AFTER_TRANSCRIPT_CREATE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn run_after_transcript_create_hook() {
    if let Some(hook) = AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

struct AfterTranscriptHookGuard;
impl Drop for AfterTranscriptHookGuard {
    fn drop(&mut self) {
        AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| {
            cell.borrow_mut().take();
        });
    }
}

fn count_jsonl_and_lock_files(dir: &std::path::Path) -> usize {
    fn walk(dir: &std::path::Path, count: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, count);
            } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e == "jsonl" || e == "lock") {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(dir, &mut count);
    count
}

#[tokio::test]
async fn start_prepared_discards_unpublished_transcript_when_cancelled_post_create() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let children_root = crate::test_utils::TempDir::new("mare-post-create-cancel-test");
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let children_dir_str = children_root.path().to_str().unwrap().to_owned();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
            let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                let t = lua.create_table()?;
                t.set("session_id", "parent-cancel-test")?;
                t.set("children_dir", children_dir_str.as_str())?;
                t.set("path", "/tmp/parent-cancel-test.jsonl")?;
                t.set("ephemeral", false)?;
                t.set("readonly", false)?;
                Ok(Some(t))
            })
            .unwrap();
            session_svc.set("info", info_fn).unwrap();

            let exec_tok = CancellationToken::new();
            let exec_tok_for_hook = exec_tok.clone();
            let children_root_for_hook = children_root.path().to_path_buf();
            let _hook_guard = AfterTranscriptHookGuard;
            AFTER_TRANSCRIPT_CREATE_HOOK.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    assert_eq!(
                        count_jsonl_and_lock_files(&children_root_for_hook),
                        2,
                        "child transcript and lock file must exist before post-create cancel hook fires"
                    );
                    exec_tok_for_hook.cancel();
                }));
            });

            let res = start_prepared(
                &lua,
                serde_json::json!({ "prompt": "hello", "name": "cancel-after-create" }),
                None,
                StartCallerSnapshot { exec_cancel: Some(exec_tok), ..Default::default() },
            )
            .await;
            match res {
                Err(StartError::Coded(code, _)) => assert_eq!(code, "cancelled"),
                Err(StartError::Other(err)) => panic!("expected cancelled error, got other error: {err}"),
                Ok(_) => panic!("expected cancelled error, got Ok"),
            }
            assert_eq!(
                count_jsonl_and_lock_files(children_root.path()),
                0,
                "cancelled start_prepared must discard unpublished transcript and lock files"
            );
            assert!(
                registry(&lua).unwrap().list().is_empty(),
                "cancelled start_prepared must not insert registry entry"
            );
            let _ = host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn start_prepared_aborts_on_session_switch_during_prepare_children_await() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let children_root = crate::test_utils::TempDir::new("mare-post-await-switch-test");
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({}),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let children_dir_str = children_root.path().to_str().unwrap().to_owned();
            let current_id = std::sync::Arc::new(std::sync::Mutex::new("parent-before-switch".to_string()));
            let current_id_info = current_id.clone();
            let current_id_prepare = current_id.clone();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
            let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                let t = lua.create_table()?;
                let id = current_id_info.lock().unwrap().clone();
                t.set("session_id", id.as_str())?;
                t.set("children_dir", children_dir_str.as_str())?;
                t.set("ephemeral", false)?;
                t.set("readonly", false)?;
                Ok(Some(t))
            })
            .unwrap();
            let prepare_fn = mare_shared::lua::reg::test_async_fn(&lua, move |_, _svc: Table| {
                let current_id_prepare = current_id_prepare.clone();
                async move {
                    *current_id_prepare.lock().unwrap() = "parent-after-switch".to_string();
                    Ok((true, Value::Nil))
                }
            })
            .unwrap();
            session_svc.set("info", info_fn).unwrap();
            session_svc.set("prepare_children", prepare_fn).unwrap();

            let res = start_prepared(
                &lua,
                serde_json::json!({ "prompt": "hello", "name": "switch-during-await" }),
                None,
                StartCallerSnapshot::default(),
            )
            .await;
            match res {
                Err(StartError::Coded(code, _)) => assert_eq!(code, "subagent.tree_closed"),
                Err(StartError::Other(err)) => {
                    panic!("expected subagent.tree_closed on session switch, got other error: {err}")
                }
                Ok(_) => panic!("expected subagent.tree_closed on session switch, got Ok"),
            }
            assert_eq!(
                count_jsonl_and_lock_files(children_root.path()),
                0,
                "session switch during parent_session_identity must not create a child transcript"
            );
            assert!(registry(&lua).unwrap().list().is_empty(), "session switch abort must not insert registry entry");
            let _ = host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn agent_handle_wait_preserves_structured_cancelled_code() {
    let lua = Lua::new();
    let make_handle = |id: &str, outcome: Result<serde_json::Value, ChildError>| {
        let (_ev_tx, ev_rx) = mpsc::channel(1);
        let (_res_tx, res_rx) = watch::channel(Some(outcome));
        let (steer_tx, _steer_rx) = mpsc::channel(1);
        AgentHandle {
            id: id.to_string(),
            info: AgentInfo {
                subagent_id: id.to_string(),
                agent_type: None,
                name: None,
                label: None,
                run_id: None,
                seq: None,
                task: None,
                parent_session_id: None,
                status: AgentStatus::Cancelled,
                started_at_ms: 0,
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            events: AsyncMutex::new(ev_rx),
            result: res_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer: steer_tx,
        }
    };

    let cancelled_ud = lua.create_userdata(make_handle("c-1", Err(ChildError::Cancelled))).unwrap();
    let wait_cancelled = lua
        .load("local h = ... return h:wait()")
        .call_async::<mlua::Value>(cancelled_ud)
        .await
        .expect_err("cancelled wait must error");
    let coded = match &wait_cancelled {
        mlua::Error::CallbackError { cause, .. } => {
            cause.downcast_ref::<mare_shared::errors::Coded>().or_else(|| match cause.as_ref() {
                mlua::Error::ExternalError(arc) => arc.downcast_ref::<mare_shared::errors::Coded>(),
                _ => None,
            })
        }
        mlua::Error::ExternalError(arc) => arc.downcast_ref::<mare_shared::errors::Coded>(),
        _ => None,
    }
    .expect("cancelled wait error must carry Coded metadata");
    assert_eq!(coded.code, "cancelled");
    assert_eq!(coded.message, "cancelled");
    assert!(wait_cancelled.to_string().contains("cancelled"));

    let failed_ud =
        lua.create_userdata(make_handle("c-2", Err(ChildError::Failed("provider cancelled".into())))).unwrap();
    let wait_failed = lua
        .load("local h = ... return h:wait()")
        .call_async::<mlua::Value>(failed_ud)
        .await
        .expect_err("failed wait must error");
    let is_coded_cancelled = match &wait_failed {
        mlua::Error::CallbackError { cause, .. } => match cause.as_ref() {
            mlua::Error::ExternalError(arc) => {
                arc.downcast_ref::<mare_shared::errors::Coded>().is_some_and(|c| c.code == "cancelled")
            }
            _ => false,
        },
        mlua::Error::ExternalError(arc) => {
            arc.downcast_ref::<mare_shared::errors::Coded>().is_some_and(|c| c.code == "cancelled")
        }
        _ => false,
    };
    assert!(!is_coded_cancelled, "ordinary failure mentioning 'cancelled' must not carry code=cancelled");
}

#[test]
fn agent_seed_and_spec_messages_preserve_schema_with_role_and_session_secrets() {
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let redact = |s: &str| s.replace("role", "[R_ROLE]").replace("session", "[R_SESS]");
    let projector = mare_shared::wire_projection::WireProjector::new(
        active,
        std::sync::Arc::new(|_| {}),
        std::sync::Arc::new(redact),
        std::sync::Arc::new(|b| b.to_vec()),
        std::sync::Arc::new(|| panic!("unused")),
    );
    let mut spec = serde_json::json!({
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "my role in session" },
                { "type": "tool_use", "id": "t1", "name": "role", "input": { "role": "admin", "session": "s1" } }
            ]
        }]
    });
    let mut seed_messages = vec![serde_json::json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "role ok" }]
    })];

    projector.project_message_json(spec.get_mut("messages").unwrap());
    for message in &mut seed_messages {
        projector.project_message_json(message);
    }

    assert_eq!(spec["messages"][0]["role"], "user");
    assert_eq!(spec["messages"][0]["content"][0]["type"], "text");
    assert_eq!(spec["messages"][0]["content"][0]["text"], "my [R_ROLE] in [R_SESS]");
    assert_eq!(spec["messages"][0]["content"][1]["type"], "tool_use");
    assert_eq!(spec["messages"][0]["content"][1]["name"], "[R_ROLE]");
    assert!(spec["messages"][0]["content"][1]["input"].get("role").is_none());
    assert_eq!(spec["messages"][0]["content"][1]["input"]["[R_ROLE]"], "admin");
    assert_eq!(spec["messages"][0]["content"][1]["input"]["[R_SESS]"], "s1");

    assert_eq!(seed_messages[0]["role"], "assistant");
    assert_eq!(seed_messages[0]["content"][0]["type"], "text");
    assert_eq!(seed_messages[0]["content"][0]["text"], "[R_ROLE] ok");
}

/// Issue #1061: If spawning the OS thread fails during InMemory or Disk resume, the child's
/// prior Completed status (and transcript `ok = true`) must be restored so it remains
/// resumable rather than permanently marked Failed/unresumable.
#[tokio::test]
async fn resume_preserves_resumability_when_spawn_child_thread_fails() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let children_root = crate::test_utils::TempDir::new("mare-resume-spawn-fail");
            let script = serde_json::json!([
                { "text": "turn-1-ok" },
                { "text": "turn-2-ok" },
                { "text": "disk-turn-2-ok" }
            ]);
            let host = Host::new(crate::HostOptions {
                cwd: std::env::temp_dir(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "onboarding": { "plugins": false },
                        "provider-faux": { "script_json": script.to_string() }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua().clone();
            let children_dir_str = children_root.path().to_str().unwrap().to_owned();
            let session_svc = host.service_table(crate::frontend::SESSION_SERVICE).unwrap();
            let info_fn = mare_shared::lua::reg::test_sync_fn(&lua, move |lua, _svc: Table| {
                let t = lua.create_table()?;
                t.set("session_id", "parent-resume-test")?;
                t.set("children_dir", children_dir_str.as_str())?;
                t.set("ephemeral", false)?;
                t.set("readonly", false)?;
                Ok(Some(t))
            })
            .unwrap();
            let prepare_fn =
                mare_shared::lua::reg::test_async_fn(&lua, |_, _svc: Table| async { Ok((true, Value::Nil)) }).unwrap();
            session_svc.set("info", info_fn).unwrap();
            session_svc.set("prepare_children", prepare_fn).unwrap();

            // 1. Start and complete a recorded subagent.
            let (handle, info) = start_prepared(
                &lua,
                serde_json::json!({ "prompt": "turn 1", "name": "inmem-worker" }),
                None,
                StartCallerSnapshot::default(),
            )
            .await
            .map_err(|e| e.message())
            .unwrap();
            let sid = info.subagent_id.clone();
            let ud = lua.create_userdata(handle).unwrap();
            let _: Value = lua.load("local h = ... return h:wait()").call_async(ud).await.unwrap();
            let reg = registry(&lua).unwrap();
            assert_eq!(reg.get(&sid).unwrap().status, AgentStatus::Completed);

            // Locate transcript path on disk (under `children_dir/agents/<run_id>/...`).
            fn find_jsonl(dir: &std::path::Path) -> Option<PathBuf> {
                for entry in std::fs::read_dir(dir).ok()? {
                    let p = entry.ok()?.path();
                    if p.is_dir() {
                        if let Some(found) = find_jsonl(&p) {
                            return Some(found);
                        }
                    } else if p.extension().is_some_and(|e| e == "jsonl") {
                        return Some(p);
                    }
                }
                None
            }
            let transcript_path =
                find_jsonl(&children_root.path().join("agents")).expect("recorded child transcript must exist");

            // 2. Inject thread spawn failure during InMemory resume.
            runtime::fail_next_spawn_for_test();
            let err =
                resume_prepared(&lua, &sid, serde_json::json!({ "prompt": "turn 2" }), StartCallerSnapshot::default())
                    .await;
            assert!(err.is_err(), "injected spawn failure must error");

            let after_inmem_fail = reg.get(&sid).expect("InMemory entry must remain in registry");
            assert_eq!(
                after_inmem_fail.status,
                AgentStatus::Completed,
                "InMemory resume spawn failure must restore Completed status instead of marking Failed"
            );
            let reopened = crate::child_transcript::Transcript::reopen_async(
                transcript_path.clone(),
                sid.clone(),
                Some("parent-resume-test".into()),
            )
            .await
            .expect("transcript must remain cleanly closed with ok=true after resume spawn failure");
            reopened.transcript.close_async(true).await.unwrap();

            // Retrying InMemory resume must succeed.
            let (handle2, _) = resume_prepared(
                &lua,
                &sid,
                serde_json::json!({ "prompt": "turn 2 retry" }),
                StartCallerSnapshot::default(),
            )
            .await
            .map_err(|e| e.message())
            .expect("InMemory resume retry must succeed after spawn failure recovery");
            let ud2 = lua.create_userdata(handle2).unwrap();
            let _: Value = lua.load("local h = ... return h:wait()").call_async(ud2).await.unwrap();
            assert_eq!(reg.get(&sid).unwrap().status, AgentStatus::Completed);

            // 3. Inject thread spawn failure during Disk resume (fresh registry without in-memory entry).
            reg.remove_entry(&sid);
            runtime::fail_next_spawn_for_test();
            let disk_err = resume_prepared(
                &lua,
                &sid,
                serde_json::json!({
                    "prompt": "disk turn 2",
                    "transcript_path": transcript_path.to_str().unwrap(),
                    "name": "disk-worker"
                }),
                StartCallerSnapshot::default(),
            )
            .await;
            assert!(disk_err.is_err(), "injected spawn failure on Disk resume must error");
            assert!(reg.get(&sid).is_none(), "failed Disk resume must not leave a Failed entry blocking retry");
            let reopened_disk = crate::child_transcript::Transcript::reopen_async(
                transcript_path.clone(),
                sid.clone(),
                Some("parent-resume-test".into()),
            )
            .await
            .expect("transcript must remain ok=true after Disk resume spawn failure");
            reopened_disk.transcript.close_async(true).await.unwrap();

            // Retrying Disk resume with the same name must succeed.
            let (handle3, _) = resume_prepared(
                &lua,
                &sid,
                serde_json::json!({
                    "prompt": "disk turn 2 retry",
                    "transcript_path": transcript_path.to_str().unwrap(),
                    "name": "disk-worker"
                }),
                StartCallerSnapshot::default(),
            )
            .await
            .map_err(|e| e.message())
            .expect("Disk resume retry with same name must succeed after spawn failure recovery");
            let ud3 = lua.create_userdata(handle3).unwrap();
            let _: Value = lua.load("local h = ... return h:wait()").call_async(ud3).await.unwrap();

            host.shutdown().await;
        })
        .await;
}

#[test]
fn narrow_resume_spec_from_opts_preserves_and_narrows_approval_policy_and_ceilings() {
    let mut disk_raw = serde_json::json!({ "type": "explore", "agent_type": "explore" });
    narrow_resume_spec_from_opts(
        &mut disk_raw,
        &serde_json::json!({
            "approval_policy": "never",
            "approval_policy_ceilings": ["never"],
        }),
    );
    assert_eq!(disk_raw["approval_policy"], "never");
    assert_eq!(disk_raw["approval_policy_ceilings"], serde_json::json!(["never"]));

    let mut stricter_raw = serde_json::json!({
        "approval_policy": "never",
        "approval_policy_ceilings": ["never"],
    });
    narrow_resume_spec_from_opts(
        &mut stricter_raw,
        &serde_json::json!({
            "approval_policy": "ask",
            "approval_policy_ceilings": ["untrusted", "never"],
        }),
    );
    assert_eq!(stricter_raw["approval_policy"], "never");
    assert_eq!(stricter_raw["approval_policy_ceilings"], serde_json::json!(["never", "untrusted"]));

    let mut ask_raw = serde_json::json!({ "approval_policy": "ask" });
    narrow_resume_spec_from_opts(
        &mut ask_raw,
        &serde_json::json!({
            "approval_policy": "untrusted",
            "approval_policy_ceilings": ["untrusted"],
        }),
    );
    assert_eq!(ask_raw["approval_policy"], "untrusted");
    assert_eq!(ask_raw["approval_policy_ceilings"], serde_json::json!(["untrusted"]));
}

#[test]
fn narrow_resume_spec_from_opts_does_not_widen_nested_never_policy_to_untrusted() {
    let mut raw = serde_json::json!({
        "approval_policy_ceilings": ["untrusted"],
        "config": {
            "plugins": {
                "approvals": {
                    "policy": "never"
                }
            }
        }
    });
    narrow_resume_spec_from_opts(&mut raw, &serde_json::json!({}));
    let policy = raw.get("approval_policy").and_then(serde_json::Value::as_str);
    assert!(
        matches!(policy, None | Some("never")),
        "nested never policy must not be widened to untrusted on empty resume opts: {raw}"
    );

    let mut raw_with_opts = serde_json::json!({
        "approval_policy_ceilings": ["untrusted"],
        "config": {
            "plugins": {
                "approvals": {
                    "policy": "never"
                }
            }
        }
    });
    narrow_resume_spec_from_opts(&mut raw_with_opts, &serde_json::json!({ "approval_policy": "untrusted" }));
    let policy_with_opts = raw_with_opts.get("approval_policy").and_then(serde_json::Value::as_str);
    assert!(
        matches!(policy_with_opts, None | Some("never")),
        "nested never policy must not be widened by untrusted resume opts: {raw_with_opts}"
    );

    let mut inherited_raw = serde_json::json!({
        "approval_policy_ceilings": ["untrusted"],
    });
    narrow_resume_spec_from_opts(&mut inherited_raw, &serde_json::json!({}));
    assert!(
        inherited_raw.get("approval_policy").is_none(),
        "missing policy under untrusted ceiling must defer narrowing until parent config inheritance: {inherited_raw}"
    );
    assert_eq!(inherited_raw["approval_policy_ceilings"], serde_json::json!(["untrusted"]));
}
