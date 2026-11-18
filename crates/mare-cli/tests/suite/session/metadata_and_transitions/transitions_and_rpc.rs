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

            local ren, rerr = C.cordis:get("session"):rename('renamed-session')
            assert(ren and ren.id == info.id and ren.generation == info.generation and ren.name == 'renamed-session' and ren.leaf == info.leaf, rerr)
            assert(C.cordis:get("session"):info().name == 'renamed-session')

            local lbl, lerr = C.cordis:get("session"):label('checkpoint-1')
            assert(lbl and lbl.id == info.id and lbl.generation == info.generation and lbl.leaf == info.leaf and lbl.label == 'checkpoint-1', lerr)

            local _, bad_lbl = C.cordis:get("session"):label('nope', { target = 'missing-entry-id' })
            assert(bad_lbl and tostring(bad_lbl):find('no such session entry', 1, true), tostring(bad_lbl))

            local rew, rwerr = C.cordis:get("session"):rewind(first_user_id)
            assert(rew and rew.id == info.id and rew.generation == info.generation and rew.leaf == first_user_id, rwerr)

            local arch, aerr = C.cordis:get("session"):archive()
            assert(arch and arch.archived_id == info.id and arch.id ~= info.id and arch.generation ~= info.generation, aerr)
            local archived_id = arch.archived_id
            local archived_path = arch.archived_path

            local unarch, uerr = C.cordis:get("session"):unarchive(archived_id)
            assert(unarch and unarch.id == archived_id and unarch.archived == false, uerr)

            local del, derr = C.cordis:get("session"):delete(archived_id)
            assert(del and del.deleted_id == archived_id and not mare.fs.exists(archived_path), derr)

            local _, missing_err = C.cordis:get("session"):delete('nonexistent-session-id')
            assert(missing_err and tostring(missing_err):find('no session matches', 1, true), tostring(missing_err))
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
            C.cordis:on('session/transition-finished', function(ev)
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
            C.cordis:on('session/transition-finished', function(ev) FINISHED_EV = ev end)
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
            C.cordis:on('session/transition-finished', function(ev) FINISHED_EV = ev end)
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in [
        "session.rename",
        "session.label",
        "session.archive",
        "session.unarchive",
        "session.delete",
        "session.rewind",
        "session.transition",
    ] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities");
    }

    let s1 = rpc.call("session.new", json!({}), |_| json!(null))["result"].clone();
    let p1 = rpc.call("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");

    let ren = rpc.call("session.rename", json!({ "name": "rpc-renamed" }), |_| json!(null));
    assert_eq!(ren["result"]["name"], "rpc-renamed", "{ren}");
    assert!(ren["result"]["generation"].is_string(), "{ren}");

    let lbl = rpc.call("session.label", json!({ "label": "tag-1" }), |_| json!(null));
    assert_eq!(lbl["result"]["label"], "tag-1", "{lbl}");
    assert!(lbl["result"]["leaf"].is_string(), "{lbl}");

    let rew = rpc.call("session.rewind", json!({ "beforeEntry": Value::Null }), |_| json!(null));
    assert!(rew.get("error").is_none(), "{rew}");
    assert!(rew["result"]["leaf"].is_null(), "{rew}");

    let arch = rpc.call("session.archive", json!({}), |_| json!(null));
    assert_eq!(arch["result"]["archived_id"], s1["id"], "{arch}");
    assert_ne!(arch["result"]["id"], s1["id"], "{arch}");

    let unarch = rpc.call("session.unarchive", json!({ "session": s1["id"] }), |_| json!(null));
    assert_eq!(unarch["result"]["id"], s1["id"], "{unarch}");
    assert_eq!(unarch["result"]["archived"], false, "{unarch}");

    let del = rpc.call("session.delete", json!({ "session": s1["id"] }), |_| json!(null));
    assert_eq!(del["result"]["deleted_id"], s1["id"], "{del}");

    let cur = rpc.call("session.new", json!({}), |_| json!(null))["result"].clone();
    let tr = rpc.call(
        "session.transition",
        json!({
            "spec": {
                "mode": "new",
                "records": [{"kind": "handoff/rpc", "data": {"n": 42}, "scope": "session"}]
            },
            "expected": { "session_id": cur["id"], "generation": cur["generation"] }
        }),
        |_| json!(null),
    );
    assert_eq!(tr["result"]["status"], "applied", "{tr}");
    assert_ne!(tr["result"]["target"]["session_id"], cur["id"], "{tr}");

    let _ = rpc.call("shutdown", json!({}), |_| json!(null));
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({}), |_| json!(null));
    let _ = rpc.call("session.new", json!({}), |_| json!(null));

    let p1 = rpc.call("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");
    let entries1 = rpc.call("session.entries", json!({}), |_| json!(null));
    let target_leaf = entries1["result"]["leaf"]
        .as_str()
        .unwrap_or_else(|| panic!("expected leaf in session.entries: {entries1}"))
        .to_owned();

    let p2 = rpc.call("prompt", json!({ "text": "second", "wait": true }), |_| json!(null));
    assert!(p2.get("error").is_none(), "{p2}");

    let rew = rpc.call("session.rewind", json!({ "beforeEntry": target_leaf, "summarize": true }), |_| json!(null));
    assert!(rew.get("error").is_some(), "expected RPC error when summarize failed, got: {rew}");
    let msg = rew["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("provider down"), "expected summarize failure reason in message: {rew}");
    assert_eq!(rew["error"]["data"]["data"]["rewound"], true, "{rew}");
    assert_eq!(rew["error"]["data"]["data"]["leaf"], target_leaf, "{rew}");

    let _ = rpc.call("shutdown", json!({}), |_| json!(null));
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({}), |_| json!(null));

    let s1 = rpc.call("session.new", json!({}), |_| json!(null))["result"].clone();
    let p1 = rpc.call("prompt", json!({ "text": "first", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");

    // Archiving the current session switches via session.new and then annotates the old session.
    // It must not cancel itself when session/changed rotates the old session cancel token.
    let arch = rpc.call("session.archive", json!({}), |_| json!(null));
    assert!(arch.get("error").is_none(), "session.archive self-cancelled: {arch}");
    assert_eq!(arch["result"]["archived_id"], s1["id"], "{arch}");
    assert_ne!(arch["result"]["id"], s1["id"], "{arch}");

    // Transitioning with records and initial input switches via session.new, writes records,
    // and runs the initial turn. It must not cancel itself on session/changed.
    let cur = arch["result"].clone();
    let tr = rpc.call(
        "session.transition",
        json!({
            "spec": {
                "mode": "new",
                "records": [{"kind": "handoff/rpc", "data": {"n": 7}, "scope": "session"}],
                "initial": { "kind": "input", "content": "follow-up", "source": "handoff" }
            },
            "expected": { "session_id": cur["id"], "generation": cur["generation"] }
        }),
        |_| json!(null),
    );
    assert!(tr.get("error").is_none(), "session.transition self-cancelled: {tr}");
    assert_eq!(tr["result"]["status"], "applied", "{tr}");
    assert_ne!(tr["result"]["target"]["session_id"], cur["id"], "{tr}");

    let _ = rpc.call("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    assert!(child.wait().unwrap().success());
}
