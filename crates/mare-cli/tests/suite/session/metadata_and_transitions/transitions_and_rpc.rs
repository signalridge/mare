use super::*;

#[tokio::test]
async fn before_switch_before_fork_and_before_tree_policy_hooks_can_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"one"},{"text":"two"}])).build().await;
        expose(&h);
        let r1 = h.prompt("first", json!({})).await.unwrap();
        assert_eq!(r1["text"], "one");
        let r2 = h.prompt("second", json!({})).await.unwrap();
        assert_eq!(r2["text"], "two");

        exec(
            &h,
            r#"
            DENY_SWITCH, DENY_FORK, DENY_TREE = true, true, true
            C.cordis:get("policy"):voter('session/before-switch', function()
                return { decision = DENY_SWITCH and 'deny' or 'allow', reason = 'switch blocked' }
            end)
            C.cordis:get("policy"):voter('session/before-fork', function()
                return { decision = DENY_FORK and 'deny' or 'allow', reason = 'fork blocked' }
            end)
            C.cordis:get("policy"):voter('session/before-tree', function()
                return { decision = DENY_TREE and 'deny' or 'allow', reason = 'tree blocked' }
            end)

            local info = C.cordis:get("session"):info()
            local first_entry = C.cordis:get("session"):entries()[1].id
            local leaf_before = C.cordis:get("session"):leaf()

            local ok_tree, err_tree = C.cordis:get("session"):set_leaf(first_entry)
            assert(not ok_tree and tostring(err_tree):find('tree blocked', 1, true), tostring(err_tree))
            assert(C.cordis:get("session"):leaf() == leaf_before)

            local ok_fork, err_fork = pcall(function() C.cordis:get("session"):fork(nil, true) end)
            assert(not ok_fork and tostring(err_fork):find('fork blocked', 1, true), tostring(err_fork))
            assert(C.cordis:get("session"):info().id == info.id)

            local ok_new, err_new = pcall(function() C.cordis:get("session"):new() end)
            assert(not ok_new and tostring(err_new):find('switch blocked', 1, true), tostring(err_new))
            assert(C.cordis:get("session"):info().id == info.id)

            local ok_load, err_load = pcall(function() C.cordis:get("session"):load(info.path) end)
            assert(not ok_load and tostring(err_load):find('switch blocked', 1, true), tostring(err_load))
            assert(C.cordis:get("session"):info().id == info.id)

            DENY_TREE, DENY_FORK, DENY_SWITCH = false, false, false
            assert(C.cordis:get("session"):set_leaf(first_entry))
            assert(C.cordis:get("session"):leaf() == first_entry)
            assert(C.cordis:get("session"):set_leaf(leaf_before))
            C.cordis:get("session"):fork(nil, true)
            assert(C.cordis:get("session"):info().id ~= info.id)
            local forked_id = C.cordis:get("session"):info().id
            C.cordis:get("session"):new()
            assert(C.cordis:get("session"):info().id ~= forked_id)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_metadata_public_apis_return_version_leaf_and_errors() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"hello"},{"text":"world"}])).build().await;
        expose(&h);
        fake_ui(&h).await;
        assert_eq!(h.prompt("first", json!({})).await.unwrap()["text"], "hello");
        assert_eq!(h.prompt("second", json!({})).await.unwrap()["text"], "world");

        exec(
            &h,
            r#"
            local info = C.cordis:get("session"):info()
            local first_user_id = C.cordis:get("session"):entries()[1].id

            local ren = C.cordis:get("session"):update('renamed-session')
            assert(ren and ren.session_id == info.id and ren.name == 'renamed-session' and ren.leaf_id == info.leaf)
            assert(C.cordis:get("session"):info().name == 'renamed-session')

            local lbl = C.cordis:get("session"):label_item('checkpoint-1')
            assert(lbl and lbl.item_id == info.leaf and lbl.label == 'checkpoint-1')

            local ok_bad, bad_lbl = pcall(function()
                return C.cordis:get("session"):label_item('nope', { item_id = 'missing-entry-id' })
            end)
            assert(not ok_bad and tostring(bad_lbl):find('no such session entry', 1, true), tostring(bad_lbl))

            local rew, rwerr = C.cordis:get("session"):rewind(first_user_id)
            assert(rew and rew.id == info.id and rew.generation == info.generation and rew.leaf == first_user_id, rwerr)

            C.cordis:get("session"):new()
            local arch = C.cordis:get("session"):archive(info.id)
            assert(type(arch) == 'table' and next(arch) == nil)
            local archived_id = info.id
            local archived_path = info.path

            local unarch = C.cordis:get("session"):unarchive(archived_id)
            assert(type(unarch) == 'table' and next(unarch) == nil)

            local del = C.cordis:get("session"):delete(archived_id)
            assert(type(del) == 'table' and next(del) == nil and not mare.fs.exists(archived_path))

            local ok_missing, missing_err = pcall(function()
                return C.cordis:get("session"):delete('nonexistent-session-id')
            end)
            assert(not ok_missing and tostring(missing_err):find('no session matches', 1, true), tostring(missing_err))
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn clean_context_new_transition_commits_records_and_runs_initial_input() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {"tool_calls":[{"name":"handoff-tool","arguments":{}}]},
                {"text":"first-turn-done"},
                {"text":"clean-turn-done"}
            ]))
            .build()
            .await;
        expose(&h);
        let settled = std::sync::Arc::new(tokio::sync::Notify::new());
        let settled_signal = settled.clone();
        global(
            &h,
            "SIGNAL_SETTLED",
            h.lua()
                .create_function(move |_, ()| {
                    settled_signal.notify_one();
                    Ok(())
                })
                .unwrap(),
        );
        exec(
            &h,
            r#"
            TRANSITION_EVENT = nil
            FAILED_TRANSITION_EVENT = nil
            CLEAN_SETTLED = false
            C.cordis:on('session/transition-completed', function(ev)
                TRANSITION_EVENT = ev
                CLEAN_SETTLED = true
                SIGNAL_SETTLED()
            end)
            C.cordis:on('session/transition-failed', function(ev)
                FAILED_TRANSITION_EVENT = ev
                CLEAN_SETTLED = true
                SIGNAL_SETTLED()
            end)
            C.cordis:get("tools"):register('handoff-tool', {
                description = 'request clean-context transition',
                side_effect = 'read',
                parameters = { type = 'object' },
                execute = function(_, tctx)
                    local info = C.cordis:get("session"):info()
                    SOURCE_ID = info.id
                    local res = C.cordis:get("session"):transition({
                        mode = 'new',
                        records = { { kind = 'handoff/context', data = { plan = 'step 1' }, scope = 'session' } },
                        initial = { kind = 'input', content = { { type = 'text', text = 'execute clean plan' } }, source = 'handoff' }
                    }, { session_id = info.id, generation = info.generation, cancel = tctx.run_cancel, defer = true })
                    assert(res.status == 'deferred', tostring(res.error))
                    return { content = 'handoff scheduled' }
                end
            })
        "#,
        )
        .await;
        let first = h.prompt("start", json!({})).await.unwrap();
        assert_eq!(first["text"], "first-turn-done");
        if !eval::<bool>(&h, "return CLEAN_SETTLED").await {
            tokio::time::timeout(std::time::Duration::from_secs(5), settled.notified())
                .await
                .expect("timed out waiting for clean-context initial run to settle");
        }
        let err: Option<String> = eval(
            &h,
            "return FAILED_TRANSITION_EVENT and mare.json.encode(FAILED_TRANSITION_EVENT) or nil",
        )
        .await;
        assert!(err.is_none(), "transition failed: {err:?}");
        let detail: String = eval(
            &h,
            r#"
            local info = C.cordis:get("session"):info()
            local recs = C.cordis:get("session"):records('handoff/context')
            local msgs = C.cordis:get("agent"):messages()
            if TRANSITION_EVENT ~= nil
                and TRANSITION_EVENT.mode == 'new'
                and TRANSITION_EVENT.initial_status == 'settled'
                and TRANSITION_EVENT.source.session_id == SOURCE_ID
                and TRANSITION_EVENT.target.session_id == info.id
                and info.id ~= SOURCE_ID
                and #recs == 1 and recs[1].plan == 'step 1'
                and #msgs == 2
                and msgs[1].content[1].text == 'execute clean plan'
                and msgs[2].content[1].text == 'clean-turn-done' then
                return "ok"
            end
            return mare.json.encode({
                ev = TRANSITION_EVENT,
                info = info,
                source_id = SOURCE_ID,
                recs = recs,
                msgs = msgs,
            })
        "#,
        )
        .await;
        assert_eq!(detail, "ok");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn deferred_transition_is_cancelled_when_turn_aborts_even_without_explicit_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {"tool_calls":[{"name":"handoff-no-cancel","arguments":{}}]},
                {"text":"should-not-complete"}
            ]))
            .build()
            .await;
        expose(&h);
        let failed = std::sync::Arc::new(tokio::sync::Notify::new());
        let failed_signal = failed.clone();
        global(
            &h,
            "SIGNAL_FAILED",
            h.lua()
                .create_function(move |_, ()| {
                    failed_signal.notify_one();
                    Ok(())
                })
                .unwrap(),
        );
        exec(
            &h,
            r#"
            FAILED_EV = nil
            FINISHED_EV = nil
            C.cordis:on('session/transition-completed', function(ev) FINISHED_EV = ev end)
            C.cordis:on('session/transition-failed', function(ev)
                FAILED_EV = ev
                SIGNAL_FAILED()
            end)
            C.cordis:get("tools"):register('handoff-no-cancel', {
                description = 'schedule deferred handoff without explicit cancel, then abort',
                side_effect = 'read',
                parameters = { type = 'object' },
                execute = function()
                    local info = C.cordis:get("session"):info()
                    SOURCE_ID = info.id
                    local res = C.cordis:get("session"):transition({
                        mode = 'new',
                        records = { { kind = 'handoff/context', data = { plan = 'aborted' }, scope = 'session' } },
                    }, { session_id = info.id, generation = info.generation, defer = true })
                    assert(res.status == 'deferred', tostring(res.error))
                    C.cordis:get("agent"):abort()
                    return { content = 'aborted turn' }
                end
            })
        "#,
        )
        .await;
        let _ = h.prompt("start", json!({})).await;
        if eval::<bool>(&h, "return FAILED_EV == nil").await {
            tokio::time::timeout(std::time::Duration::from_secs(5), failed.notified())
                .await
                .expect("timed out waiting for cancelled deferred transition failure");
        }
        let err: Option<String> =
            eval(&h, "return FAILED_TRANSITION_EVENT and mare.json.encode(FAILED_TRANSITION_EVENT) or nil").await;
        assert!(err.is_none(), "transition failed: {err:?}");
        let ok: bool = eval(
            &h,
            r#"
            return FINISHED_EV == nil
                and FAILED_EV ~= nil
                and FAILED_EV.status == 'rejected'
                and tostring(FAILED_EV.error):find('cancelled', 1, true) ~= nil
                and C.cordis:get("session"):info().id == SOURCE_ID
        "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn initial_handoff_failure_surfaces_as_rejected_and_does_not_emit_finished() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        exec(
            &h,
            r#"
            FINISHED_EV = nil
            FAILED_EV = nil
            COMMITTED_EV = nil
            C.cordis:on('session/transition-committed', function(ev) COMMITTED_EV = ev end)
            C.cordis:on('session/transition-completed', function(ev) FINISHED_EV = ev end)
            C.cordis:on('session/transition-failed', function(ev) FAILED_EV = ev end)

            -- the seam: a method replaced on the published agent service is what every caller,
            -- the provider's own calls included, runs (mare_lib.service)
            local orig_prompt = A.prompt
            A.prompt = function()
                return { error = 'provider unavailable', not_sent = true }
            end

            local info = S:info()
            local res = S:transition({
                mode = 'new',
                initial = { kind = 'input', content = 'implement plan', source = 'handoff' },
            }, { session_id = info.id, generation = info.generation })

            A.prompt = orig_prompt
            assert(res.status == 'rejected', tostring(res.status))
            assert(tostring(res.error):find('provider unavailable', 1, true), tostring(res.error))
            assert(COMMITTED_EV ~= nil and COMMITTED_EV.has_initial == true)
            assert(FINISHED_EV == nil, 'transition-finished must not fire on initial failure')
            assert(FAILED_EV ~= nil and FAILED_EV.status == 'rejected')
            local recs = S:records('session/transition-initial')
            assert(#recs == 2 and recs[1].status == 'pending' and recs[2].status == 'failed', 'expected durable pending -> failed records')
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[test]
fn rpc_session_metadata_and_transition_parity() {
    use std::{io::BufReader, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call_raw("initialize", json!({}), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in [
        "session.list",
        "session.update",
        "session.label_item",
        "session.archive",
        "session.unarchive",
        "session.delete",
        "session.rewind",
        "session.transition",
    ] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities");
    }

    let s1 = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let s1_id = s1["id"].as_str().unwrap().to_string();
    let p1 = rpc.call_raw("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");

    let ren = rpc.call_raw("session.update", json!({ "session_id": s1_id, "name": "rpc-renamed" }), |_| json!(null));
    assert_eq!(ren["result"]["name"], "rpc-renamed", "{ren}");
    assert_eq!(ren["result"]["session_id"], s1_id, "{ren}");

    let lbl = rpc.call_raw("session.label_item", json!({ "session_id": s1_id, "label": "tag-1" }), |_| json!(null));
    assert_eq!(lbl["result"]["label"], "tag-1", "{lbl}");
    assert!(lbl["result"]["item_id"].is_string(), "{lbl}");

    let rew = rpc.call_raw("session.rewind", json!({ "beforeEntry": Value::Null }), |_| json!(null));
    assert!(rew.get("error").is_none(), "{rew}");
    assert!(rew["result"]["leaf"].is_null(), "{rew}");

    let _s2 = rpc.call_raw("session.new", json!({}), |_| json!(null));
    let arch = rpc.call_raw("session.archive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(arch["result"], json!({}), "{arch}");

    let unarch = rpc.call_raw("session.unarchive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(unarch["result"], json!({}), "{unarch}");

    let del = rpc.call_raw("session.delete", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(del["result"], json!({}), "{del}");

    let cur = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let tr = rpc.call_raw(
        "session.transition",
        json!({
            "spec": {
                "mode": "new",
                "records": [{"kind": "handoff/rpc", "data": {"n": 42}, "scope": "session"}]
            },
            "expected": { "session_id": cur["id"], "session_epoch": cur["session_epoch"] }
        }),
        |_| json!(null),
    );
    assert_eq!(tr["result"]["status"], "applied", "{tr}");
    assert_ne!(tr["result"]["target"]["session_id"], cur["id"], "{tr}");

    let _ = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_session_rewind_summarize_failure_reports_error_with_leaf() {
    use std::{io::BufReader, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    let script_path = home.path().join("script.json");
    std::fs::write(
        &script_path,
        json!([
            { "text": "first reply" },
            { "text": "second reply" },
            { "error": "provider down", "kind": "api_error", "retryable": false }
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({}), |_| json!(null));
    let _ = rpc.call_raw("session.new", json!({}), |_| json!(null));

    let p1 = rpc.call_raw("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");
    let entries1 = rpc.call_raw("session.entries", json!({}), |_| json!(null));
    let target_leaf = entries1["result"]["leaf"]
        .as_str()
        .unwrap_or_else(|| panic!("expected leaf in session.entries: {entries1}"))
        .to_owned();

    let p2 = rpc.call_raw("prompt", json!({ "text": "second", "wait": true }), |_| json!(null));
    assert!(p2.get("error").is_none(), "{p2}");

    let rew = rpc.call_raw("session.rewind", json!({ "beforeEntry": target_leaf, "summarize": true }), |_| json!(null));
    assert!(rew.get("error").is_some(), "expected RPC error when summarize failed, got: {rew}");
    let msg = rew["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("provider down"), "expected summarize failure reason in message: {rew}");
    assert_eq!(rew["error"]["data"]["data"]["rewound"], true, "{rew}");
    assert_eq!(rew["error"]["data"]["data"]["leaf"], target_leaf, "{rew}");

    let _ = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_session_transition_and_archive_do_not_self_cancel_on_session_changed() {
    use std::{io::BufReader, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    // Register a yielding session/changed listener in init.lua so session.new yields
    // after rotate_session_cancel() fires on the old session token.
    std::fs::write(
        home.path().join("init.lua"),
        r#"
        mare.on("session/changed", function()
            mare.task.sleep(20)
        end)
        "#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({}), |_| json!(null));

    let s1 = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let p1 = rpc.call_raw("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");

    // Switch explicitly and verify archiving an inactive session + transition with records work cleanly.
    let s2 = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let arch = rpc.call_raw("session.archive", json!({ "session_id": s1["id"] }), |_| json!(null));
    assert_eq!(arch["result"], json!({}), "session.archive failed: {arch}");

    // Transitioning with records and initial input switches via session.new, writes records,
    // and runs the initial turn. It must not cancel itself on session/changed.
    let cur = s2;
    let tr = rpc.call_raw(
        "session.transition",
        json!({
            "spec": {
                "mode": "new",
                "records": [{"kind": "handoff/rpc", "data": {"n": 7}, "scope": "session"}],
                "initial": { "kind": "input", "content": "follow-up", "source": "handoff" }
            },
            "expected": { "session_id": cur["id"], "session_epoch": cur["session_epoch"] }
        }),
        |_| json!(null),
    );
    assert!(tr.get("error").is_none(), "session.transition self-cancelled: {tr}");
    assert_eq!(tr["result"]["status"], "applied", "{tr}");
    assert_ne!(tr["result"]["target"]["session_id"], cur["id"], "{tr}");

    let _ = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_b18a_session_management_contract_and_no_implicit_switch() {
    use std::{io::BufReader, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = dunce::canonicalize(&work).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call_raw("initialize", json!({}), |_| json!(null));
    let caps = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for removed in ["session.rename", "session.label"] {
        assert!(!caps.iter().any(|m| m == removed), "legacy {removed} still advertised");
        let err = rpc.call_raw(removed, json!({}), |_| json!(null));
        assert_eq!(err["error"]["code"], -32601, "legacy {removed} must be -32601: {err}");
    }
    for spi in [
        "session.persist_message",
        "session.record_tool_state",
        "session.record_request",
        "session.record_request_end",
        "session.record_request_aborted",
        "session.prepare_children",
    ] {
        assert!(!caps.iter().any(|m| m == spi), "SPI {spi} must not be advertised over RPC");
        let err = rpc.call_raw(spi, json!({}), |_| json!(null));
        assert_eq!(err["error"]["code"], -32601, "SPI {spi} must not be exposed over RPC: {err}");
    }
    for present in [
        "session.list",
        "session.update",
        "session.label_item",
        "session.archive",
        "session.unarchive",
        "session.delete",
    ] {
        assert!(caps.iter().any(|m| m == present), "missing {present} in capabilities");
    }

    let s1 = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let s1_id = s1["id"].as_str().unwrap().to_string();
    assert!(rpc.call_raw("prompt", json!({ "text": "one", "wait": true }), |_| json!(null)).get("error").is_none());

    // session.update validates session_id, expected_revision, and returns Session.
    let updated = rpc.call_raw(
        "session.update",
        json!({ "session_id": s1_id, "name": "renamed-v1", "expected_revision": 0 }),
        |_| json!(null),
    );
    assert!(updated.get("error").is_none(), "{updated}");
    assert_eq!(updated["result"]["session_id"], s1_id, "{updated}");
    assert_eq!(updated["result"]["name"], "renamed-v1", "{updated}");
    assert_eq!(updated["result"]["loaded"], true, "{updated}");
    let stale_rev =
        rpc.call_raw("session.update", json!({ "session_id": s1_id, "name": "stale", "expected_revision": 0 }), |_| {
            json!(null)
        });
    assert_eq!(stale_rev["error"]["data"]["code"], "session.revision_conflict", "{stale_rev}");
    let bad_sess =
        rpc.call_raw("session.update", json!({ "session_id": "nonexistent-session", "name": "nope" }), |_| json!(null));
    assert_eq!(bad_sess["error"]["data"]["code"], "unknown_session", "{bad_sess}");

    // session.label_item sets and clears labels on current leaf or item_id.
    let lbl = rpc.call_raw("session.label_item", json!({ "session_id": s1_id, "label": "pin-1" }), |_| json!(null));
    assert!(lbl.get("error").is_none(), "{lbl}");
    let item_id = lbl["result"]["item_id"].as_str().unwrap().to_string();
    assert_eq!(lbl["result"]["label"], "pin-1", "{lbl}");
    let cleared =
        rpc.call_raw("session.label_item", json!({ "session_id": s1_id, "item_id": item_id, "label": "" }), |_| {
            json!(null)
        });
    assert!(cleared.get("error").is_none(), "{cleared}");
    assert_eq!(cleared["result"]["item_id"], item_id, "{cleared}");
    assert!(cleared["result"].get("label").is_none(), "cleared label should be omitted: {cleared}");

    // session.archive/delete refuse the currently open session rather than implicitly switching.
    let arch_cur = rpc.call_raw("session.archive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(arch_cur["error"]["data"]["code"], "session.active_session", "{arch_cur}");
    let del_cur = rpc.call_raw("session.delete", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(del_cur["error"]["data"]["code"], "session.active_session", "{del_cur}");

    // Switch to a second session explicitly, then list/archive/unarchive/delete s1 via {session_id} -> {}.
    let s2 = rpc.call_raw("session.new", json!({}), |_| json!(null))["result"].clone();
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert!(rpc.call_raw("prompt", json!({ "text": "two", "wait": true }), |_| json!(null)).get("error").is_none());

    let listed = rpc.call_raw("session.list", json!({}), |_| json!(null));
    let data = listed["result"]["data"].as_array().expect("session.list must return { data }");
    assert_eq!(data.len(), 2, "{listed}");
    let s1_row = data.iter().find(|r| r["session_id"] == s1_id).unwrap();
    assert_eq!(s1_row["name"], "renamed-v1", "session.list must reflect session.update name: {listed}");
    let s1_path = s1_row["path"].as_str().unwrap().to_string();

    let cwd_filtered = rpc.call_raw("session.list", json!({ "cwd": work.to_string_lossy() }), |_| json!(null));
    assert_eq!(cwd_filtered["result"]["data"].as_array().unwrap().len(), 2, "{cwd_filtered}");
    let other_cwd_filtered =
        rpc.call_raw("session.list", json!({ "cwd": home.path().join("absent-dir").to_string_lossy() }), |_| {
            json!(null)
        });
    assert_eq!(other_cwd_filtered["result"]["data"].as_array().unwrap().len(), 0, "{other_cwd_filtered}");
    let parent_filtered = rpc.call_raw("session.list", json!({ "parent_session_id": s1_id }), |_| json!(null));
    assert_eq!(parent_filtered["result"]["data"].as_array().unwrap().len(), 0, "{parent_filtered}");

    // Another process holding the lock on s1 causes session.archive/delete to return `"busy"`.
    let mut lock_child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--resume", &s1_path])
        .env("MARE_HOME", home.path())
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lock_rpc =
        RpcClient::new(BufReader::new(lock_child.stdout.take().unwrap()), lock_child.stdin.take().unwrap());
    assert!(lock_rpc.call_raw("initialize", json!({}), |_| json!(null)).get("error").is_none());
    let locked_arch = rpc.call_raw("session.archive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(locked_arch["error"]["data"]["code"], "busy", "{locked_arch}");
    let locked_del = rpc.call_raw("session.delete", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(locked_del["error"]["data"]["code"], "busy", "{locked_del}");
    let _ = lock_rpc.call_raw("shutdown", json!({}), |_| json!(null));
    drop(lock_rpc);
    assert!(lock_child.wait().unwrap().success());

    let loaded_only = rpc.call_raw("session.list", json!({ "loaded": true }), |_| json!(null));
    let loaded_rows = loaded_only["result"]["data"].as_array().unwrap();
    assert_eq!(loaded_rows.len(), 1, "{loaded_only}");
    assert_eq!(loaded_rows[0]["session_id"], s2_id, "{loaded_only}");

    let bad_limit = rpc.call_raw("session.list", json!({ "limit": 0 }), |_| json!(null));
    assert_eq!(bad_limit["error"]["data"]["code"], "invalid_arguments", "{bad_limit}");

    let arch = rpc.call_raw("session.archive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(arch["result"], json!({}), "{arch}");
    // Active session stayed s2 (no implicit switch).
    let still_loaded = rpc.call_raw("session.list", json!({ "loaded": true }), |_| json!(null));
    assert_eq!(still_loaded["result"]["data"][0]["session_id"], s2_id, "{still_loaded}");

    let unarch = rpc.call_raw("session.unarchive", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(unarch["result"], json!({}), "{unarch}");

    let del = rpc.call_raw("session.delete", json!({ "session_id": s1_id }), |_| json!(null));
    assert_eq!(del["result"], json!({}), "{del}");
    let after_del = rpc.call_raw("session.list", json!({}), |_| json!(null));
    let after_rows = after_del["result"]["data"].as_array().unwrap();
    assert!(after_rows.iter().all(|r| r["session_id"] != s1_id), "{after_del}");

    let _ = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn tui_slash_archive_and_delete_explicitly_switch_without_implicit_service_switch() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "one" }, { "text": "two" }])).build().await;
        expose(&h);
        fake_ui(&h).await;

        assert_eq!(h.prompt("first", json!({})).await.unwrap()["text"], "one");
        let (first_id, first_path): (String, String) =
            eval(&h, "local i = C.cordis:get('session'):info(); return i.id, i.path").await;

        // Direct session:archive(active_id) refuses instead of switching implicitly.
        let (arch_ok, arch_code, stayed_same): (bool, String, bool) = eval(
            &h,
            r#"
            local S = C.cordis:get("session")
            local before = S:info()
            local ok, err = pcall(S.archive, S, before.id)
            local after = S:info()
            return ok, type(err) == "table" and tostring(err.code) or tostring(err), after.id == before.id
            "#,
        )
        .await;
        assert!(!arch_ok && arch_code == "session.active_session" && stayed_same, "{arch_code}");

        // TUI `/archive` explicitly switches to a new session and archives the old one.
        exec(&h, "C.cordis:get('commands'):run('/archive')").await;
        let (second_id, first_archived_rows): (String, usize) = eval(
            &h,
            &format!(
                r#"
                local i = C.cordis:get("session"):info()
                local rows = mare.store.index_read({{ id = {first_id:?}, archived = true }})
                return i.id, #rows
                "#
            ),
        )
        .await;
        assert_ne!(second_id, first_id, "TUI /archive must explicitly switch to a new session");
        assert_eq!(first_archived_rows, 1, "TUI /archive must archive the prior session");
        assert!(std::fs::read_to_string(&first_path).unwrap().contains("\"type\":\"archive\""));

        // TUI `/delete` explicitly switches to a new session and deletes the prior one.
        assert_eq!(h.prompt("second", json!({})).await.unwrap()["text"], "two");
        let (before_del_id, before_del_path): (String, String) =
            eval(&h, "local i = C.cordis:get('session'):info(); return i.id, i.path").await;
        assert_eq!(before_del_id, second_id);

        let (third_id, cleared): (String, bool) = eval(
            &h,
            r#"
            local tx, rx = mare.task.channel()
            local cleared = false
            mare.ui.confirm = function() return true end
            mare.ui.clear = function() cleared = true end
            mare.ui.notify = function(msg)
                if tostring(msg):find("Deleted session", 1, true) then tx:send(true) end
            end
            C.cordis:get("commands"):run("/delete")
            rx:recv()
            return C.cordis:get("session"):info().id, cleared
            "#,
        )
        .await;
        assert_ne!(third_id, before_del_id, "TUI /delete must explicitly switch to a new session");
        assert!(cleared, "TUI /delete must clear the UI");
        assert!(!std::path::Path::new(&before_del_path).exists(), "deleted session file must be removed");

        h.shutdown().await;
    })
    .await
}
