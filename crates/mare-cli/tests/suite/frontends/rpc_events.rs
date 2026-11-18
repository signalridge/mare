use std::io::BufReader;
use std::process::{Stdio};

use crate::common::*;
use serde_json::{Value, json};

#[test]
fn rpc_wildcard_reports_unencodable_internal_event_as_incomplete() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "not a successful stream" }]).to_string()).unwrap();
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
        r#"return {name="bad_event", cordis = true, inject = { "bus" }, apply=function(ctx)
        ctx:on("request/prepare", function() ctx:emit("agent/start", {text="missing turn id"}) end)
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
fn headless_invalid_builtin_event_reports_failure() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("bad_event.lua"),
        r#"return {name="bad_event", cordis = true, inject = { "bus" }, apply=function(ctx)
        ctx:on("request/prepare", function() ctx:emit("agent/start", {text="missing turn id"}) end)
    end}"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let out = mare_cmd()
        .args(["--json", "--model", "faux/echo", "--no-session", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let lines: Vec<Value> =
        String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines[0]["type"], "session");
    assert!(lines.iter().any(|line| line["type"] == "turn.failed"));
    assert_eq!(lines.last().unwrap()["type"], "settled");
    assert_ne!(lines.last().unwrap()["data"]["exit_code"], 0);
}

#[test]
fn headless_plugin_events_cannot_impersonate_lifecycle_records() {
    for (name, selection) in
        [("session", "session"), ("turn.failed", "turn.failed"), ("settled", "sett*"), ("lagged", "lagged")]
    {
        let home = tempfile::tempdir().unwrap();
        let plugins = home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("collision.lua"),
            format!(
                r#"return {{name="collision", cordis = true, inject = {{ "bus" }}, apply=function(ctx)
                  ctx:on("request/prepare", function()
                    ctx.bus:emit("example/event", {{ value = "kept" }})
                    ctx.bus:emit("{name}", {{ value = "impostor" }})
                  end)
                end}}"#
            ),
        )
        .unwrap();
        let script = home.path().join("script.json");
        std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
        let set = format!("public_events={}", json!(["example/event", selection]));
        let out = mare_cmd()
            .args(["--json", "--model", "faux/echo", "--no-session", "--set", &set, "go"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name}");
        let lines: Vec<Value> =
            String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines[0]["type"], "session", "{name}: {lines:?}");
        assert!(lines.iter().any(|line| line["type"] == "example/event" && line["data"]["value"] == "kept"));
        assert!(!lines.iter().any(|line| line["data"]["value"] == "impostor"));
        assert_eq!(lines.iter().filter(|line| line["type"] == "session").count(), 1);
        assert_eq!(lines.iter().filter(|line| line["type"] == "turn.failed").count(), 1);
        assert_eq!(lines.iter().filter(|line| line["type"] == "settled").count(), 1);
        assert_eq!(lines.last().unwrap()["type"], "settled");
        assert_ne!(lines.last().unwrap()["data"]["exit_code"], 0);
    }
}

/// A held policy callback gives the RPC turn a deterministic lifetime. A real journal
/// identity failure must never produce queued:true, and successful abort carries the bytes.
#[test]
fn rpc_queue_persistence_failure_and_abort_reply_preserve_complete_inputs() {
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
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    rpc.call("hooks.subscribe", json!({"hooks":[{"event":"request/ready","mode":"policy"}]}), |_| json!(null));
    let started = rpc.call("prompt", json!({"text":"held","wait":false}), |_| json!({"value":{"decision":"allow"}}));
    assert!(started["error"].is_null(), "{started}");
    let held = loop {
        let frame = rpc.read();
        if frame["method"] == "hook.call" {
            break frame;
        }
    };
    let image = json!({"mime":"image/png","data":"AQIDBA=="});
    let accepted = rpc.call("prompt", json!({"text":"return these bytes","attachments":[image]}), |_| json!(null));
    assert_eq!(accepted["result"]["queued"], true, "{accepted}");
    let sessions = rpc.call("session.list", json!({}), |_| json!(null));
    let path = std::path::PathBuf::from(sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap());
    let backup = path.with_extension("saved");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::write(&path, b"replaced journal identity").unwrap();
    let rejected = rpc.call("prompt", json!({"text":"must not confirm","wait":true}), |_| json!(null));
    assert!(rejected["error"].is_object(), "real writer failure must be an RPC error: {rejected}");
    assert!(rejected["result"].is_null(), "{rejected}");
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    let cancelled = rpc.call("abort", json!({}), |_| json!(null));
    assert_eq!(cancelled["result"]["ok"], true, "{cancelled}");
    assert_eq!(cancelled["result"]["cancelled"][0]["text"], "return these bytes", "{cancelled}");
    assert_eq!(cancelled["result"]["cancelled"][0]["images"][0]["data"], "AQIDBA==", "{cancelled}");
    rpc.send(json!({"jsonrpc":"2.0","id":held["id"],"result":{"value":{"decision":"allow"}}}));
    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn rpc_sigkill_at_the_production_inbox_commit_keeps_the_complete_input() {
    let home = tempfile::tempdir().unwrap();
    let spawn = |resume: Option<&str>| {
        let mut command = mare_cmd();
        command.args(["--rpc", "--model", "faux/echo"]);
        if let Some(path) = resume {
            command.args(["--resume", path]);
        }
        command
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let allow = |_: &Value| json!({"value":{"decision":"allow"}});
    let mut child = spawn(None);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    rpc.call(
        "hooks.subscribe",
        json!({"hooks":[
            {"event":"request/ready","mode":"policy"},{"event":"session/commit-ready","mode":"policy"}
        ]}),
        |_| json!(null),
    );
    rpc.call("prompt", json!({"text":"hold before model","wait":false}), allow);
    let held = loop {
        let frame = rpc.read();
        if frame["method"] == "hook.call" {
            break frame;
        }
    };
    let accepted = rpc.call(
        "prompt",
        json!({"text":"crash boundary image","attachments":[{"mime":"image/png","data":"AQIDBA=="}]}),
        allow,
    );
    assert_eq!(accepted["result"]["queued"], true, "{accepted}");
    let sessions = rpc.call("session.list", json!({}), allow);
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();
    rpc.send(json!({"jsonrpc":"2.0","id":held["id"],"result":allow(&held)}));
    let boundary = loop {
        let frame = rpc.read();
        if frame["method"] == "hook.call" {
            if frame["params"]["event"] == "session/commit-ready"
                && frame["params"]["args"][0]["messages"].as_array().is_some_and(|messages| !messages.is_empty())
            {
                break frame;
            }
            rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"result":allow(&frame)}));
        }
    };
    assert_eq!(
        boundary["params"]["args"][0]["messages"][0]["content"][1]["data"], "AQIDBA==",
        "actual consumption must own the complete image"
    );
    child.kill().unwrap(); // Unix SIGKILL at the actual production consume/commit boundary
    let _ = child.wait();
    drop(rpc);
    for expected in [1, 0] {
        let mut child = spawn(Some(&path));
        let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        rpc.call("initialize", json!({}), |_| json!(null));
        let state = rpc.call("state.get", json!({}), |_| json!(null));
        assert_eq!(state["result"]["queued"], expected, "{state}");
        if expected == 1 {
            let result = rpc.call("prompt", json!({"text":"retry after crash","wait":true}), |_| json!(null));
            assert!(result["error"].is_null(), "{result}");
        }
        let messages = rpc.call("session.messages", json!({}), |_| json!(null));
        let rows = messages["result"]["messages"].as_array().unwrap();
        let delivered: Vec<_> = rows
            .iter()
            .filter(|message| {
                message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["text"] == "crash boundary image"))
            })
            .collect();
        assert_eq!(
            delivered.len(),
            1,
            "accepted input must appear exactly once after delivery and restart: {messages}"
        );
        assert_eq!(delivered[0]["content"][1]["data"], "AQIDBA==");
        rpc.call("shutdown", json!({}), |_| json!(null));
        let _ = child.wait();
    }
}
