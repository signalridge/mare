//! C5: durable `session:record(..., {sync=true})` with owner/write-barrier enforcement,
//! RPC `session.record`/`session.records`, and explicit `termination_reason` parity.
use crate::common::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

fn msg(id: &str, parent: Option<&str>, role: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "parent": parent,
        "message": { "role": role, "content": [{ "type": "text", "text": text }] }
    })
}

#[tokio::test]
async fn custom_sync_record_is_durable_and_disabled_sessions_refuse_it() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        let path: String = eval(
            &h,
            "assert(S:record('sync-probe', { revision = 1 }, { sync = true })); assert(#S:records('sync-probe') == 1); return S:info().path",
        )
        .await;
        assert!(std::fs::read_to_string(path).unwrap().contains("sync-probe"));
        h.shutdown().await;

        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        let (ok, count): (bool, usize) = eval(
            &h,
            "local ok, err = S:record('sync-probe', {}, { sync = true }); assert(err); return ok == true, #S:records('sync-probe')",
        )
        .await;
        assert!(!ok);
        assert_eq!(count, 0);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn failed_custom_sync_record_is_not_published() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(env.home.path().join("state/sessions"), "").unwrap();
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        let (ok, count): (bool, usize) = eval(
            &h,
            "local ok, err = S:record('failed-sync', {}, { sync = true }); assert(err); return ok == true, #S:records('failed-sync')",
        )
        .await;
        assert!(!ok);
        assert_eq!(count, 0);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn readonly_custom_sync_record_never_acknowledges_or_publishes() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("locked-custom.jsonl", &[msg("m1", None, "user", "hello")]);
        let before = std::fs::read(&path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            mare.ui.confirm = function() return true end
            mare.ui.select = function() return 2 end
            assert(S:load({ path = PATH }))
            assert(S:info().readonly)
            "#,
        )
        .await;
        let (ok, count): (bool, usize) = eval(
            &h,
            "local ok, err = S:record('readonly-sync', {}, { sync = true }); assert(err); return ok == true, #S:records('readonly-sync')",
        )
        .await;
        assert!(!ok);
        assert_eq!(count, 0);
        assert_eq!(std::fs::read(path).unwrap(), before);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn custom_record_owner_options_reject_stale_session_or_generation() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        let (wrote_ok, read_len, stale_write, stale_read): (bool, usize, bool, bool) = eval(
            &h,
            r#"
            local info = S:info()
            local owner = { session_id = info.id, generation = info.generation }
            assert(S:record('owned', { step = 1 }, { persist = true, sync = true, session_id = owner.session_id, generation = owner.generation }))
            local rows = assert(S:records('owned', owner))
            local w_ok, w_err = S:record('owned', { step = 2 }, { sync = true, session_id = owner.session_id, generation = 'stale' })
            local r_rows, r_err = S:records('owned', { session_id = owner.session_id, generation = 'stale' })
            return true, #rows, (w_ok == nil and type(w_err) == 'string'), (r_rows == nil and type(r_err) == 'string')
            "#,
        )
        .await;
        assert!(wrote_ok);
        assert_eq!(read_len, 1);
        assert!(stale_write);
        assert!(stale_read);
        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_custom_records_bind_owner_and_report_durability() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "rpc ok" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut w = child.stdin.take().unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0;
    let mut notifications = Vec::new();
    let mut request = |method: &str, params: Value, notes: &mut Vec<Value>| {
        id += 1;
        writeln!(w, "{}", json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).unwrap();
        loop {
            let mut line = String::new();
            assert!(r.read_line(&mut line).unwrap() > 0);
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == id {
                break value;
            }
            notes.push(value);
        }
    };
    let init = request("initialize", json!({ "protocolVersion": "2.0" }), &mut notifications);
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    assert!(methods.contains(&json!("session.add_record")), "{init}");
    assert!(methods.contains(&json!("session.list_records")), "{init}");

    let session = request("session.create", json!({}), &mut notifications)["result"].clone();
    let s1_id = session["session_id"].as_str().unwrap().to_owned();
    let owner = json!({"kind": "probe", "session_id": s1_id});
    let mut write = owner.clone();
    write["data"] = json!({"revision": 1});
    write["sync"] = json!(true);
    let result = request("session.add_record", write.clone(), &mut notifications);
    assert_eq!(result["result"]["durable"], true, "{result}");
    let read = request("session.list_records", owner.clone(), &mut notifications);
    assert_eq!(read["result"]["data"][0]["revision"], 1, "{read}");
    for reserved in ["permission/preset", "sandbox/mode", "agent/queue", "session/transition-initial"] {
        let mut forged = owner.clone();
        forged["kind"] = json!(reserved);
        forged["data"] = json!({"preset": "full-access"});
        let resp = request("session.add_record", forged, &mut notifications);
        assert!(resp.get("error").is_some(), "RPC session.add_record must reject reserved kind {reserved}: {resp}");
    }
    let s2 = request("session.create", json!({}), &mut notifications);
    assert_eq!(request("session.add_record", write, &mut notifications)["error"]["data"]["code"], "unknown_session");
    assert_eq!(request("session.list_records", owner, &mut notifications)["error"]["data"]["code"], "unknown_session");
    let s2_id = s2["result"]["session_id"].as_str().unwrap().to_owned();

    let started = request("agent.prompt", json!({ "session_id": s2_id, "input": "hello" }), &mut notifications);
    assert!(started.get("error").is_none(), "{started}");
    let prompt_res = request(
        "agent.wait",
        json!({ "session_id": s2_id, "turn_id": started["result"]["turn_id"] }),
        &mut notifications,
    );
    assert_eq!(prompt_res["result"]["termination_reason"], "completed", "{prompt_res}");
    let end = notifications
        .iter()
        .find(|n| n["method"] == "event" && n["params"]["type"] == "agent/end")
        .expect("missing agent/end notification");
    assert_eq!(end["params"]["data"]["termination_reason"], "completed", "{end}");
    mare_protocol::events::validate_builtin("agent/end", &end["params"]["data"]).unwrap();

    request("shutdown", json!({}), &mut notifications);
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn final_termination_reason_uses_structured_outcome() {
    local(async {
        for (kind, message, reason) in [
            ("usage_limit", "account exhausted", "usage_limit"),
            ("quota", "account exhausted", "usage_limit"),
            ("rate_limit", "too many requests", "error"),
        ] {
            let env = TestEnv::new().await;
            let h = env
                .host()
                .faux(json!([{ "error": message, "kind": kind }]))
                .config(json!({ "plugins": { "llm": { "retries": 0 } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            exec(&h, r#"C.cordis:on("agent/end", function(res) FINAL_END = res end)"#).await;
            let res = h.prompt("hi", json!({})).await.unwrap();
            assert_eq!(res["termination_reason"], reason, "{res}");
            assert_eq!(res["error_kind"], kind, "{res}");
            let end_json: String = eval(&h, "return mare.json.encode(FINAL_END)").await;
            let end: Value = serde_json::from_str(&end_json).unwrap();
            assert_eq!(end["termination_reason"], reason, "{end}");
            mare_protocol::events::validate_builtin("agent/end", &end).unwrap();
            h.shutdown().await;
        }

        // Turn limit
        {
            let env = TestEnv::new().await;
            let h = env
                .host()
                .faux(json!([{ "text": "one" }, { "text": "two" }]))
                .config(json!({ "plugins": { "agent": { "max_turns": 1 } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            exec(&h, r#"C.cordis:on("agent/turn-stopping", function() return "again" end)"#).await;
            let res = h.prompt("hi", json!({})).await.unwrap();
            assert_eq!(res["termination_reason"], "turn_limit", "{res}");
            assert_eq!(res["error"], "max turns exceeded");
            assert_eq!(res["error_kind"], "max_turns");
            h.shutdown().await;
        }

        // Interrupted
        {
            let env = TestEnv::new().await;
            let h = env.host().faux(json!([{ "text": "slow reply", "delay_ms": 5000 }])).no_session().build().await;
            let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let h_prompt = h.clone();
            let prompt = tokio::task::spawn_local(async move { h_prompt.prompt("hi", json!({})).await.unwrap() });
            while let Some(rec) = cursor.recv().await {
                if let mare_kernel::CursorRecord::Event { event: ev, .. } = rec
                    && ev.name == "agent/turn-start"
                {
                    break;
                }
            }
            h.abort().await.unwrap();
            let res = prompt.await.unwrap();
            assert_eq!(res["termination_reason"], "interrupted", "{res}");
            assert_eq!(res["error"], "aborted");
            h.shutdown().await;
        }
    })
    .await;
}

#[test]
fn headless_settled_carries_structured_termination_reason() {
    for (script, extra_args, expected_reason, expected_code) in [
        (json!([{ "text": "ok" }]), vec![], "completed", 0),
        (json!([{ "error": "quota exhausted", "kind": "usage_limit" }]), vec![], "usage_limit", 1),
        (
            json!([
                { "tool_calls": [{ "id": "t1", "name": "bash", "arguments": { "cmd": "true" } }] },
                { "text": "never" }
            ]),
            vec!["--yolo", "--max-turns", "1"],
            "turn_limit",
            4,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let script_path = home.path().join("script.json");
        std::fs::write(&script_path, script.to_string()).unwrap();
        let out = mare_cmd()
            .args(["--json", "--model", "faux/echo", "--no-session"])
            .args(extra_args)
            .arg("go")
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected_code), "{}", String::from_utf8_lossy(&out.stderr));
        let lines: Vec<Value> =
            String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let end = lines.iter().find(|l| l["type"] == "agent/end").expect("missing agent/end");
        assert_eq!(end["data"]["termination_reason"], expected_reason, "{end}");
        let settled = lines.last().expect("missing settled");
        assert_eq!(settled["type"], "settled");
        assert_eq!(settled["data"]["termination_reason"], expected_reason, "{settled}");
    }
}

#[test]
fn b18c_session_items_records_and_agent_list_messages() {
    use std::io::BufReader;
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(cfg.join("plugins")).unwrap();
    std::fs::write(cfg.join("init.lua"), r#"_G.KEEP_B18C_SECRET = mare.projection.register("top-secret-b18c")"#)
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
    let init = rpc.call("initialize", json!({}), |_| json!(null));
    let caps = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for present in ["session.list_items", "session.add_record", "session.list_records", "agent.list_messages"] {
        assert!(caps.iter().any(|m| m == present), "missing {present} in capabilities: {caps:?}");
    }
    for removed in ["session.entries", "session.messages", "session.record", "session.records"] {
        assert!(!caps.iter().any(|m| m == removed), "removed {removed} still advertised");
        let err = rpc.call(removed, json!({}), |_| json!(null));
        assert_eq!(err["error"]["code"], -32601, "removed {removed} must be -32601: {err}");
    }

    let s1 = rpc.call("session.create", json!({}), |_| json!(null))["result"].clone();
    let s1_id = s1["session_id"].as_str().unwrap().to_string();
    let started =
        rpc.call("agent.prompt", json!({ "session_id": s1_id, "input": "echo top-secret-b18c" }), |_| json!(null));
    assert!(started.get("error").is_none(), "{started}");
    let waited =
        rpc.call("agent.wait", json!({ "session_id": s1_id, "turn_id": started["result"]["turn_id"] }), |_| {
            json!(null)
        });
    assert!(waited.get("error").is_none(), "{waited}");

    let msgs = rpc.call("agent.list_messages", json!({ "session_id": s1_id }), |_| json!(null));
    let msg_arr = msgs["result"]["data"].as_array().expect("agent.list_messages must return { data }");
    assert!(!msg_arr.is_empty(), "{msgs}");
    assert!(!msgs.to_string().contains("top-secret-b18c"), "secret leaked in agent.list_messages: {msgs}");

    let items_all = rpc.call(
        "session.list_items",
        json!({ "session_id": s1_id, "branch": "current", "direction": "desc", "limit": 2 }),
        |_| json!(null),
    );
    let item_arr = items_all["result"]["data"].as_array().expect("session.list_items must return { data }");
    assert!(!item_arr.is_empty() && item_arr.len() <= 2, "{items_all}");
    assert!(items_all["result"]["leaf_id"].is_string(), "{items_all}");
    assert!(!items_all.to_string().contains("top-secret-b18c"), "secret leaked in session.list_items: {items_all}");

    let items_filtered =
        rpc.call("session.list_items", json!({ "session_id": s1_id, "types": ["message"] }), |_| json!(null));
    for it in items_filtered["result"]["data"].as_array().unwrap() {
        assert_eq!(it["type"], "message", "{it}");
    }

    let add_rec = rpc.call(
        "session.add_record",
        json!({
            "session_id": s1_id,
            "kind": "probe/custom",
            "data": { "token": "top-secret-b18c", "rev": 1 },
            "sync": true
        }),
        |_| json!(null),
    );
    assert!(add_rec["result"]["item_id"].is_string(), "{add_rec}");
    assert_eq!(add_rec["result"]["durable"], true, "{add_rec}");

    let list_rec = rpc.call(
        "session.list_records",
        json!({ "session_id": s1_id, "kind": "probe/custom", "branch": "current" }),
        |_| json!(null),
    );
    let rec_rows = list_rec["result"]["data"].as_array().expect("session.list_records must return { data }");
    assert_eq!(rec_rows.len(), 1, "{list_rec}");
    assert_eq!(rec_rows[0]["rev"], 1, "{list_rec}");
    assert!(!list_rec.to_string().contains("top-secret-b18c"), "secret leaked in session.list_records: {list_rec}");

    for reserved in [
        "job",
        "permission/preset",
        "sandbox/mode",
        "approval/resolved",
        "agent/queue",
        "session/transition-initial",
        "working-directory/change",
    ] {
        let err = rpc
            .call("session.add_record", json!({ "session_id": s1_id, "kind": reserved, "data": {} }), |_| json!(null));
        assert!(err.get("error").is_some(), "reserved kind {reserved} must be rejected: {err}");
    }

    // Switching sessions invalidates old session_id for session-scoped record calls.
    let s2 = rpc.call("session.create", json!({}), |_| json!(null))["result"].clone();
    let stale_err =
        rpc.call("session.list_records", json!({ "session_id": s1_id, "kind": "probe/custom" }), |_| json!(null));
    assert_eq!(stale_err["error"]["data"]["code"], "unknown_session", "{stale_err}");
    let _ = s2;

    let _ = rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
