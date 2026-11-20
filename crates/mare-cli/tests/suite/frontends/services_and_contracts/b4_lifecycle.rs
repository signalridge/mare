use super::*;

/// A follower of the remote service `b4-svc` whose cleanup takes a while, and a probe that says
/// how often it started and finished cleaning up (CK-2 audit B4 #6/#7).
const B4_DEPENDENT: &str = r#"return {name="b4-dep",provide={"b4-probe"},contracts={["b4-probe"]={methods={state={doc="state",
    expose="both",params={type="object",properties={},additionalProperties=false},order={},result={type="object"}}}}},
apply=function(ctx)
    local state = {started=0, cleaned=0}
    ctx:inject({"b4-svc"}, function(sub)
        state.started = state.started + 1
        sub:effect(function() return function() mare.task.sleep(300); state.cleaned = state.cleaned + 1 end end, "slow")
    end)
    require("mare_lib").service(ctx, "b4-probe", {state=function() return {started=state.started, cleaned=state.cleaned} end})
end}
"#;

/// `mare --rpc` with [`B4_DEPENDENT`] installed, initialized with `capabilities.services`, answering
/// every reverse `service.call` with "pong".
fn b4_client() -> (crate::common::rpc::RpcClient, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/plugins/b4-dep.lua"), B4_DEPENDENT).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    client.on_method = Some(Box::new(|c, msg| {
        if msg["method"] == "service.call" {
            c.send(json!({ "id": msg["id"], "result": "pong" }));
            return true;
        }
        false
    }));
    client.call("initialize", json!({ "capabilities": { "services": true } }));
    (client, root)
}

fn b4_service(extra: Value) -> Value {
    let mut echo = json!({
        "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
        "result": { "type": "string" },
    });
    for (k, v) in extra.as_object().unwrap() {
        echo[k] = v.clone();
    }
    json!({ "name": "b4-svc", "methods": { "echo": echo } })
}

/// The probe's state once its follower has started `started` times.
fn b4_probe(client: &mut crate::common::rpc::RpcClient, started: u64) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
        if state["started"] == started || std::time::Instant::now() > deadline {
            return state;
        }
        // sleep-ok: poll interval for the probe state over RPC (bounded by the 10 s deadline)
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// CK-2 audit B4 #6/#8: `services.unregister` answers once the withdrawal is done (the dependents'
/// asynchronous cleanup included), and `removed` says whether this connection's registration
/// existed: true for a live one, false when released again.
#[test]
fn rpc_service_unregister_awaits_the_cleanup_and_answers_whether_it_existed() {
    let (mut client, _root) = b4_client();
    let registered = client.call("services.register", b4_service(json!({})));
    let state = b4_probe(&mut client, 1);
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the follower started on the remote service");
    let removed = client.call("services.unregister", json!({ "id": registered["id"] }));
    assert_eq!(removed, json!({ "removed": true }));
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state["cleaned"], 1, "services.unregister answered before the cleanup finished: {state}");
    let again = client.call("services.unregister", json!({ "id": registered["id"] }));
    assert_eq!(again, json!({ "removed": false }));
    client.shutdown_and_wait();
}

/// CK-2 audit B4 #7: an explicit replacement whose new contract is invalid is refused before the
/// old provision is withdrawn: the old service keeps answering and its dependents keep running.
#[test]
fn rpc_service_invalid_replacement_keeps_the_old_service() {
    let (mut client, _root) = b4_client();
    client.call("services.register", b4_service(json!({})));
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let mut bad = b4_service(json!({ "expose": "nowhere" }));
    bad["replace"] = json!(true);
    let err = client.call_err("services.register", bad);
    assert!(err.to_string().contains("expose"), "{err}");
    let answer = client.call("services.call", json!({ "service": "b4-svc", "method": "echo", "arguments": {} }));
    assert_eq!(answer, json!("pong"), "the old service no longer answers");
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the old provision was withdrawn: {state}");
    client.shutdown_and_wait();
}

#[test]
fn rpc_service_can_publish_an_inject_method() {
    let (mut client, _root) = b4_client();
    let mut service = b4_service(json!({}));
    service["methods"]["inject"] = json!({
        "parameters": { "type": "object", "properties": { "message": { "type": "string" } },
            "required": ["message"], "additionalProperties": false },
        "param_order": ["message"],
        "result": { "type": "string" }
    });
    client.call("services.register", service);
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let answer = client
        .call("services.call", json!({ "service": "b4-svc", "method": "inject", "arguments": { "message": "hello" } }));
    assert_eq!(answer, json!("pong"));
    client.shutdown_and_wait();
}

fn reserved_method_replacement_keeps_the_old_service(method: &str) {
    let (mut client, _root) = b4_client();
    client.call("services.register", b4_service(json!({})));
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let mut bad = b4_service(json!({}));
    bad["replace"] = json!(true);
    bad["methods"][method] = bad["methods"]["echo"].clone();
    let err = client.call_err("services.register", bad);
    assert!(err.to_string().contains(method), "{err}");
    let answer = client.call("services.call", json!({ "service": "b4-svc", "method": "echo", "arguments": {} }));
    assert_eq!(answer, json!("pong"), "the old service no longer answers");
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the old provision was withdrawn: {state}");
    client.shutdown_and_wait();
}

#[test]
fn rpc_service_replacement_refuses_the_reserved_name_method() {
    reserved_method_replacement_keeps_the_old_service("name");
}

#[test]
fn rpc_service_replacement_refuses_the_reserved_ctx_method() {
    reserved_method_replacement_keeps_the_old_service("ctx");
}

/// ck2-quick review item 3: a replacement of a declared-contract service (the built-in `usage`
/// contract, its built-in provider turned off) that leaves out a required method is refused by the
/// kernel's admission, dry-run before anything is withdrawn: the old remote provider keeps answering
/// `usage.get`.
#[test]
fn rpc_declared_contract_replacement_missing_a_required_method_keeps_the_old_service() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), r#"mare.plugin("usage", { enabled = false })"#).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    let totals = json!({ "input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cache_write_1h": 0,
        "cost": 0.0, "cost_unknown": false, "requests": 0, "subscription_requests": 0, "side_requests": 0,
        "last_context": 0, "last_cache_read": 0 });
    let answer = json!({ "totals": totals, "context_tokens": 7, "rate_limits": {} });
    client.on_method = Some(Box::new(move |c, msg| {
        if msg["method"] == "service.call" {
            c.send(json!({ "id": msg["id"], "result": answer.clone() }));
            return true;
        }
        false
    }));
    client.call("initialize", json!({ "capabilities": { "services": true } }));
    let methods = ["get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines"];
    let full: serde_json::Map<String, Value> = methods.iter().map(|&m| (m.to_string(), json!({}))).collect();
    client.call("services.register", json!({ "name": "usage", "methods": full }));
    let session = client.call("session.create", json!({}))["session_id"].as_str().unwrap().to_string();
    let get = |client: &mut crate::common::rpc::RpcClient| {
        client.call(
            "services.call",
            json!({ "service": "usage", "method": "get", "arguments": { "session_id": session } }),
        )
    };
    assert_eq!(get(&mut client)["context_tokens"], 7, "the remote usage provider answers");

    let mut short = full.clone();
    short.remove("totals");
    let err = client.call_err("services.register", json!({ "name": "usage", "replace": true, "methods": short }));
    assert!(err.to_string().contains("totals"), "refused for the missing required method: {err}");
    assert_eq!(get(&mut client)["context_tokens"], 7, "the old usage provider was withdrawn before the refusal");
    client.shutdown_and_wait();
}

#[tokio::test]
async fn rpc_rate_limits_are_pushed_with_usage_changed() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_c = stop.clone();
        let srv_task = tokio::task::spawn_local(mare_cli::rpc::serve(h.clone(), srv_r, srv_w, true, async move {
            stop_c.cancelled().await;
        }));
        let mut lines = tokio::io::BufReader::new(cli_r).lines();
        let mut events = Vec::new();
        let mut next_id = 0u64;
        async fn rpc_call(
            cli_w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            events: &mut Vec<Value>,
            next_id: &mut u64,
            method: &str,
            params: Value,
        ) -> Value {
            *next_id += 1;
            let id = *next_id;
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            cli_w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            cli_w.flush().await.unwrap();
            loop {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .expect("rpc reply timed out")
                    .unwrap()
                    .expect("rpc stream closed");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == id {
                    assert!(msg.get("error").is_none(), "{method}: {msg}");
                    return msg["result"].clone();
                }
                if msg["method"] == "event" {
                    events.push(msg["params"].clone());
                }
            }
        }
        let init = rpc_call(&mut cli_w, &mut lines, &mut events, &mut next_id, "initialize", json!({})).await;
        let session = init["session_id"].as_str().expect("session_id").to_string();
        rpc_call(
            &mut cli_w,
            &mut lines,
            &mut events,
            &mut next_id,
            "events.subscribe",
            json!({ "include": ["usage/changed"] }),
        )
        .await;
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("llm/rate-limits", {
                provider = "openai",
                limits = { primary = { used_percent = 42, window_minutes = 300, reset_at = 1700000000 } },
            })"#,
        )
        .await;
        let usage =
            rpc_call(&mut cli_w, &mut lines, &mut events, &mut next_id, "usage.get", json!({ "session_id": session }))
                .await;
        let ev = loop {
            if let Some(found) = events.iter().find(|e| e["type"] == "usage/changed") {
                break found.clone();
            }
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("usage/changed timed out")
                .unwrap()
                .expect("rpc stream closed");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["method"] == "event" {
                events.push(msg["params"].clone());
            }
        };
        let pushed = &ev["data"]["rate_limits"]["openai"];
        assert_eq!(pushed["primary"]["used_percent"], 42, "{ev}");
        assert_eq!(pushed["primary"]["window_minutes"], 300, "{ev}");
        assert_eq!(pushed["primary"]["reset_at"], 1700000000, "{ev}");
        assert!(pushed["at"].is_number(), "{ev}");
        assert_eq!(usage["rate_limits"]["openai"], *pushed, "{usage}");

        rpc_call(&mut cli_w, &mut lines, &mut events, &mut next_id, "shutdown", json!({})).await;
        drop((cli_w, lines));
        stop.cancel();
        let _ = srv_task.await;
        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_queue_list_remove_and_clear_follow_the_inbox() {
    use std::collections::BTreeMap;

    // Codex: app-server/tests/suite/v2/thread_queue.rs:120 (identity, order, notifications).
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { peer = { allow = { \"agent.*\" } } }\n").unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(&script, r#"[{"text":"busy done"}]"#).unwrap();
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, root.path());
    let held_hook: std::sync::Arc<std::sync::Mutex<Option<Value>>> = std::sync::Arc::new(std::sync::Mutex::new(None));
    let held_slot = std::sync::Arc::clone(&held_hook);
    client.on_method = Some(Box::new(move |_c, msg| {
        if msg["method"] == "callback.call" && msg["params"]["arguments"]["event"] == "request/ready" {
            let mut slot = held_slot.lock().unwrap();
            if slot.is_none() {
                *slot = Some(msg["id"].clone());
                return true;
            }
        }
        false
    }));
    let initialized = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    let session = initialized["session_id"].as_str().expect("session_id").to_string();
    client.call("hooks.subscribe", json!({ "event": "request/ready", "callbacks": ["handle"] }));
    client.call("events.subscribe", json!({ "include": ["queue/changed", "turn/completed"] }));

    let prompt = client.call("prompt", json!({ "text": "busy turn", "wait": false }));
    assert_eq!(prompt["started"], true, "{prompt}");
    while held_hook.lock().unwrap().is_none() {
        let msg = client.read();
        client.dispatch(msg);
    }

    let queued = client.call(
        "prompt",
        json!({ "text": "queued follow-up", "attachments": [{ "mime": "image/png", "data": "AQID" }] }),
    );
    assert_eq!(queued["queued"], true, "{queued}");
    client.wait_event("queue/changed");
    client.call("steer", json!({ "text": "queued steer" }));
    client.wait_event("queue/changed");

    let listed = client.call("agent.queue_list", json!({ "session_id": session }));
    assert!(!listed.to_string().contains("AQID"), "queue_list must not include image bytes: {listed}");
    let items = listed["data"].as_array().expect("data array");
    assert_eq!(items.len(), 2, "{listed}");
    assert_eq!(items[0]["delivery"], "steer", "{listed}");
    assert_eq!(items[0]["text"], "queued steer", "{listed}");
    assert_eq!(items[1]["delivery"], "follow_up", "{listed}");
    assert_eq!(items[1]["text"], "queued follow-up", "{listed}");
    assert_eq!(items[1]["images"][0]["mime"], "image/png", "{listed}");
    let steer_id = items[0]["input_id"].as_str().unwrap().to_string();
    let follow_id = items[1]["input_id"].as_str().unwrap().to_string();

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    peer.call("initialize", json!({ "protocolVersion": initialized["protocolVersion"] }));
    let peer_list = peer.call("agent.queue_list", json!({ "session_id": session }));
    assert_eq!(peer_list["result"]["data"].as_array().map(Vec::len), Some(2), "{peer_list}");
    let denied_remove = peer.call("agent.delete_queued", json!({ "session_id": session, "input_id": follow_id }));
    assert_eq!(denied_remove["error"]["data"]["code"], "denied", "{denied_remove}");
    let denied_clear = peer.call("agent.queue_clear", json!({ "session_id": session }));
    assert_eq!(denied_clear["error"]["data"]["code"], "denied", "{denied_clear}");

    let removed = client.call("agent.delete_queued", json!({ "session_id": session, "input_id": follow_id }));
    assert_eq!(removed["input_id"], follow_id, "{removed}");
    assert_eq!(removed["delivery"], "follow_up", "{removed}");
    assert_eq!(removed["images"][0]["mime"], "image/png", "{removed}");
    assert!(!removed.to_string().contains("AQID"), "{removed}");
    let queue_ev = client.wait_event("queue/changed");
    assert_eq!(queue_ev["data"]["follow"].as_array().map(Vec::len), Some(0), "{queue_ev}");

    let after_remove = client.call("agent.queue_list", json!({ "session_id": session }));
    assert_eq!(after_remove["data"].as_array().map(Vec::len), Some(1), "{after_remove}");
    assert_eq!(after_remove["data"][0]["input_id"], steer_id, "{after_remove}");

    let unknown = client.call_err("agent.delete_queued", json!({ "session_id": session, "input_id": "missing-id" }));
    assert!(unknown.to_string().contains("unknown_input"), "{unknown}");

    let cleared = client.call("agent.queue_clear", json!({ "session_id": session }));
    assert_eq!(cleared["cancelled"].as_array().map(Vec::len), Some(1), "{cleared}");
    assert_eq!(cleared["cancelled"][0]["input_id"], steer_id, "{cleared}");
    let clear_ev = client.wait_event("queue/changed");
    assert_eq!(clear_ev["data"]["steer"].as_array().map(Vec::len), Some(0), "{clear_ev}");
    assert_eq!(client.call("agent.queue_list", json!({ "session_id": session }))["data"], json!([]));

    let held_id = held_hook.lock().unwrap().take().unwrap();
    client.send(json!({ "id": held_id, "result": { "value": { "decision": "allow" } } }));
    client.wait_event("turn/completed");
    drop(peer);
    client.shutdown_and_wait();
}

#[test]
fn status_get_uses_contract_validation_and_peer_default() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, root.path());
    let init = client.call("initialize", json!({}));
    assert!(
        init["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "status.get"),
        "primary initialize missing status.get: {init}"
    );
    let st = client.call("status.get", json!({}));
    assert!(st["state"].is_string() && st["seq"].is_u64() && st["pid"].is_u64(), "{st}");

    let err = client.call_err("status.get", json!({ "unexpected": 1 }));
    assert_eq!(err["data"]["code"], json!("invalid_arguments"), "unexpected param must fail contract schema: {err}");

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call("initialize", json!({ "protocolVersion": init["protocolVersion"] }));
    assert!(
        peer_init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "status.get"),
        "peer initialize must advertise default status.get: {peer_init}"
    );
    let peer_st = peer.call("status.get", json!({}));
    assert!(peer_st["error"].is_null(), "peer status.get failed: {peer_st}");
    assert_eq!(peer_st["result"]["pid"], st["pid"]);

    let peer_err = peer.call("status.get", json!({ "unexpected": 1 }));
    assert_eq!(peer_err["error"]["data"]["code"], json!("invalid_arguments"), "peer invalid args: {peer_err}");

    drop(peer);
    client.shutdown_and_wait();
}

/// Wire-level RPC assertion (`error.data.code == "inactive_ctx"`) for `SPEC.md` §3.2.2 / §5.8.1:
/// both explicit `inactive_ctx` errors and Cordis `CordisError("INACTIVE_EFFECT")` arrive over JSON-RPC
/// with `error.data.code == "inactive_ctx"` instead of degrading to `internal`.
#[test]
fn rpc_wire_error_preserves_inactive_ctx_and_cordis_inactive_effect() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/plugins/wire_inactive_victim.lua"),
        r#"return { name = "wire-victim", apply = function(ctx) mare._wire_victim = ctx end }"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/wire_inactive_svc.lua"),
        r#"return {
    name = "wire-inactive-svc",
    provide = { "wire-inactive" },
    contracts = {
        ["wire-inactive"] = {
            methods = {
                stale = { doc = "raise inactive_ctx", expose = "both", result = { type = "object" } },
                cordis = { doc = "effect on inactive ctx", expose = "both", result = { type = "object" } },
            },
        },
    },
    apply = function(ctx)
        local S = require("cordis").class("WireInactive", mare.Service)
        function S:constructor(c)
            S.super.constructor(self, c, "wire-inactive")
        end
        function S:stale()
            error({ code = "inactive_ctx", message = "caller ctx disposed" })
        end
        function S:cordis()
            mare._wire_victim:effect(function() end)
            return {}
        end
        ctx:plugin(S)
    end,
}"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    client.call("initialize", json!({}));
    client.call("wire-inactive.cordis", json!({}));
    std::fs::remove_file(home.join("config/plugins/wire_inactive_victim.lua")).unwrap();
    client.call("commands.run", json!({ "line": "/reload" }));

    let send_err = |c: &mut crate::common::rpc::RpcClient, method: &str| -> Value {
        let req = c.request(method, json!({}));
        loop {
            let msg = c.read();
            if msg.get("id").and_then(Value::as_u64) == Some(req) {
                return msg;
            }
            c.dispatch(msg);
        }
    };
    let stale = send_err(&mut client, "wire-inactive.stale");
    assert_eq!(stale["error"]["data"]["code"], json!("inactive_ctx"), "{stale}");
    let cordis = send_err(&mut client, "wire-inactive.cordis");
    assert_eq!(cordis["error"]["data"]["code"], json!("inactive_ctx"), "{cordis}");
    client.shutdown_and_wait();
}
