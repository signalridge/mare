use super::*;

/// SPEC §5.8.3 part 5 (`m4-1`): an unencodable event never throws to the emitter or aborts the
/// turn; it takes no `seq` and emits `dropped { count }` to matching stream consumers.
#[test]
fn rpc_wildcard_reports_unencodable_internal_event_as_incomplete() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
    std::fs::write(
        home.path().join("config/plugins/unencodable.lua"),
        r#"
        return {
            name = "unencodable",
            inject = { "bus" }, apply = function(ctx)
                ctx:on("agent/start", function()
                    ctx.bus:emit("internal/unencodable", { bad = function() end })
                end)
            end,
        }
        "#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "stream continues past drop" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({}), |_| json!(null));
    let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();
    c.call("events.subscribe", json!({"include":["*"]}), |_| json!(null));
    let prompt = c.request("agent.prompt", json!({"session_id": sid, "input":"go"}));
    let mut dropped_count = 0_u64;
    let prompt_reply = loop {
        let line = c.read();
        assert_ne!(line["method"], "stream.failed", "unencodable event must not fail stream: {line}");
        if line["method"] == "dropped" {
            dropped_count += line["params"]["count"].as_u64().unwrap_or(0);
        }
        if line.get("id").and_then(Value::as_u64) == Some(prompt) {
            assert!(line.get("result").is_some(), "prompt must succeed despite dropped unencodable event: {line}");
            break line;
        }
    };
    let wait = c.request("agent.wait", json!({"session_id": sid, "turn_id": prompt_reply["result"]["turn_id"]}));
    loop {
        let line = c.read();
        assert_ne!(line["method"], "stream.failed", "unencodable event must not fail stream: {line}");
        if line["method"] == "dropped" {
            dropped_count += line["params"]["count"].as_u64().unwrap_or(0);
        }
        if line.get("id").and_then(Value::as_u64) == Some(wait) {
            assert!(line.get("result").is_some(), "wait must succeed: {line}");
            break;
        }
    }
    assert!(dropped_count >= 1, "expected dropped notification for unencodable event");
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_prompt_response_follows_its_selected_terminal_event() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({}), |_| json!(null));
    let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();
    c.call("events.subscribe", json!({"include":["agent/end"]}), |_| json!(null));
    let prompt = c.call("agent.prompt", json!({"session_id": sid, "input":"go"}), |_| json!(null));
    let wait = c.request("agent.wait", json!({"session_id": sid, "turn_id": prompt["result"]["turn_id"]}));
    let mut ended = false;
    loop {
        let line = c.read();
        if line["method"] == "event" && line["params"]["type"] == "agent/end" {
            ended = true;
        }
        if line.get("id").and_then(Value::as_u64) == Some(wait) {
            assert!(ended, "response preceded the selected agent/end event: {line}");
            assert!(line.get("result").is_some(), "{line}");
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_invalid_builtin_event_fails_the_stream() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("bad_event.lua"),
        r#"return {name="bad_event", inject = { "bus" }, apply=function(ctx)
        ctx:on("request/prepare", function() ctx.bus:emit("agent/start", {text="missing turn id"}) end)
    end}"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({}), |_| json!(null));
    let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();
    c.call("events.subscribe", json!({"include":["agent/start"]}), |_| json!(null));
    let started = c.call("agent.prompt", json!({"session_id": sid, "input":"go"}), |_| json!(null));
    let wait_req = c.request("agent.wait", json!({"session_id": sid, "turn_id": started["result"]["turn_id"]}));
    loop {
        let line = c.read();
        assert_ne!(line.get("id").and_then(Value::as_u64), Some(wait_req), "invalid event did not fail: {line}");
        if line["method"] == "stream.failed" {
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

/// SPEC 5.8.2 第 6 条: `options.set` validates the whole candidate before anything is committed
/// — an unknown key, a wrong type or a value an operation refuses fails the call and leaves every
/// value as it was (no half-applied batch); a valid batch commits.
#[test]
fn rpc_options_set_validates_the_whole_batch_before_committing() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let get = |rpc: &mut LineRpc<_, _>| {
        let got = rpc.call(
            "options.get",
            json!({"keys": ["reduce_motion", "modle", "effort", "plugins.approvals.policy"]}),
            |_| panic!("unexpected callback"),
        );
        got["result"].clone()
    };
    let before = get(&mut rpc);
    for values in [
        json!({"reduce_motion": "oops"}),
        json!({"reduce_motion": true, "modle": "x"}),
        json!({"reduce_motion": true, "effort": "not-an-effort"}),
        json!({"reduce_motion": true, "plugins.approvals.policy": 42}),
        // the schema accepts the form, the approvals plugin refuses it when applying (no categories):
        // the apply is part of the write, so the call fails and the committed reduce_motion rolls back
        json!({"reduce_motion": true, "plugins.approvals.policy": {"mode": "granular"}}),
    ] {
        let r = rpc.call("options.set", json!({ "values": values }), |_| panic!("unexpected callback"));
        assert!(r["error"].is_object(), "{values}: {r}");
        assert_eq!(get(&mut rpc), before, "{values}: nothing of a refused batch is committed");
    }
    let unknown = rpc.call("options.set", json!({"values": {"modle": "x"}}), |_| panic!("unexpected callback"));
    assert!(unknown["error"]["message"].as_str().unwrap_or_default().contains("did you mean `model`"), "{unknown}");
    let ok = rpc.call("options.set", json!({"values": {"reduce_motion": true}}), |_| panic!("unexpected callback"));
    assert!(ok.get("error").is_none(), "{ok}");
    assert_eq!(get(&mut rpc)["reduce_motion"], true);
    for null_values in [
        json!({"reduce_motion": null}),
        json!({"plugins.approvals.policy": null}),
        json!({"plugins.approvals.policy": {"mode": null}}),
    ] {
        let r = rpc.call("options.set", json!({ "values": null_values }), |_| panic!("unexpected callback"));
        assert!(r["error"].is_object(), "{null_values}: null must be rejected, not silently ignored: {r}");
    }
    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn events_list_returns_the_registry() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let listed = rpc.call("events.list", json!({}), |_| panic!("unexpected callback"));
    assert!(listed.get("error").is_none(), "{listed}");
    let result: mare_protocol::EventsListResult =
        serde_json::from_value(listed["result"].clone()).expect("events.list decodes into EventsListResult");
    let expected: Vec<mare_protocol::EventInfo> = mare_protocol::event_registry::list_events();
    assert_eq!(result.data, expected, "events.list must equal PROTOCOL_EVENTS");

    let schema_out = mare_cmd().args(["rpc", "schema"]).output().unwrap();
    assert!(schema_out.status.success(), "{}", String::from_utf8_lossy(&schema_out.stderr));
    let schema: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    let listed_names: Vec<&str> = result.data.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(schema["headless"]["publicEvents"], json!(listed_names));

    for entry in &result.data {
        let encoded = serde_json::to_value(entry).unwrap();
        assert!(!encoded["data_schema"].to_string().contains("\"$ref\""), "{} data_schema has $ref", entry.name);
        mare_protocol::validate_schema_at(&entry.data_schema, "#", &entry.example)
            .unwrap_or_else(|e| panic!("{} example failed data_schema: {e}", entry.name));
    }

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn rpc_agent_get_includes_projected_activity_without_separate_activity_method() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
    std::fs::write(
        home.path().join("config/plugins/act.lua"),
        r#"
        local KEEP_SEC
        return {
            name = "act-plug",
            inject = { "agent" },
            apply = function(ctx)
                KEEP_SEC = mare.projection.register("RPC_ACT_SECRET_99")
                ctx.agent:register_activity("demo.state", function()
                    return { phase = "ready", leaked = "before-RPC_ACT_SECRET_99-after" }
                end)
                ctx.agent:register_activity("demo.broken", function()
                    error("broken-activity")
                end)
            end,
        }
        "#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "ok" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();

    let got = rpc.call("agent.get", json!({"session_id": sid}), |_| panic!("unexpected callback"));
    assert!(got.get("error").is_none(), "agent.get failed: {got}");
    let res = &got["result"];
    assert!(!res.to_string().contains("RPC_ACT_SECRET_99"), "secret leaked via RPC agent.get: {res}");
    assert_eq!(res["activity"]["extra"]["demo.state"]["phase"], "ready", "{res}");
    let err = res["activity"]["extra_errors"]["demo.broken"].as_str().unwrap_or("");
    assert!(err.contains("broken-activity"), "expected error in extra_errors: {res}");

    let sep = rpc.call("agent.activity", json!({"session_id": sid}), |_| panic!("unexpected callback"));
    assert_eq!(sep["error"]["code"], -32601, "separate agent.activity RPC method must not exist: {sep}");

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
