use super::*;

#[test]

fn rpc_wildcard_reports_unencodable_internal_event_as_incomplete() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
    std::fs::write(
        home.path().join("config/plugins/unencodable.lua"),
        r#"
        return {
            name = "unencodable",
            apply = function(ctx)
                ctx:on("agent/start", function()
                    ctx:emit("internal/unencodable", { bad = function() end })
                end)
            end,
        }
        "#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "not a successful stream" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    c.call("initialize", json!({}), |_| json!(null));
    c.call("events.subscribe", json!({"include":["*"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    loop {
        let line = c.read();
        assert_ne!(
            line.get("id").and_then(Value::as_u64),
            Some(prompt),
            "prompt succeeded despite incomplete stream: {line}"
        );
        if line["method"] == "stream.failed" {
            assert!(line["params"]["error"].as_str().unwrap().contains("incomplete"));
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_prompt_response_follows_its_selected_terminal_event() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    c.call("initialize", json!({}), |_| json!(null));
    c.call("events.subscribe", json!({"include":["agent/end"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    let mut ended = false;
    loop {
        let line = c.read();
        if line["method"] == "event" && line["params"]["type"] == "agent/end" {
            ended = true;
        }
        if line.get("id").and_then(Value::as_u64) == Some(prompt) {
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
        r#"return {name="bad_event", apply=function(ctx)
        ctx:on("request/prepare", function() ctx:emit("agent/start", {text="missing turn id"}) end)
    end}"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    c.call("initialize", json!({}), |_| json!(null));
    c.call("events.subscribe", json!({"include":["agent/start"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    loop {
        let line = c.read();
        assert_ne!(line.get("id").and_then(Value::as_u64), Some(prompt), "invalid event did not fail: {line}");
        if line["method"] == "stream.failed" {
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_options_set_obeys_soft_registry_and_rejects_invalid_approval_policy() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_LOG", "warn")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let soft = rpc.call("options.set", json!({"values": {"reduce_motion": "oops", "modle": "x"}}), |_| {
        panic!("unexpected callback")
    });
    assert!(soft.get("error").is_none(), "soft warnings should not fail options.set: {soft}");
    let got = rpc.call("options.get", json!({"keys": ["reduce_motion", "modle"]}), |_| panic!("unexpected callback"));
    assert_eq!(got["result"]["reduce_motion"], "oops", "{got}");
    assert_eq!(got["result"]["modle"], "x", "{got}");
    let bad_policy =
        rpc.call("options.set", json!({"values": {"approval_policy": 42}}), |_| panic!("unexpected callback"));
    assert!(bad_policy.get("error").is_some(), "{bad_policy}");
    let policy = rpc.call("options.get", json!({"keys": ["approval_policy"]}), |_| panic!("unexpected callback"));
    assert_eq!(policy["result"]["approval_policy"], "ask", "{policy}");
    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    assert!(log.contains("option `reduce_motion` expects a boolean, got string"), "{log}");
    assert!(log.contains("unknown option `modle` — did you mean `model`?"), "{log}");
}
