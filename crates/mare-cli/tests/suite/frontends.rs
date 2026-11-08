//! Process-level frontends against the real binary: `--rpc` (stdlib Python client), ACP over
//! stdio, the headless `--json` event contract, and terminal restore under a PTY.

use std::io::BufReader;
use std::process::{Command, Stdio};

use crate::common::*;
use serde_json::{Value, json};

#[cfg(unix)]
#[test]
fn rpc_python_client_end_to_end() {
    python_helper("rpc_client.py");
}

#[cfg(unix)]
#[test]
fn terminal_is_restored_after_quit_under_a_pty() {
    python_helper("pty_restore.py");
}

/// `mare acp` with a scripted faux model in a temp MARE_HOME.
fn acp(script: Value) -> (std::process::Child, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("faux.json");
    std::fs::write(&path, script.to_string()).unwrap();
    let child = Command::new(mare_bin())
        .args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (child, home)
}

#[test]
fn acp_prompt_ends_turn_cancel_cancels_and_unknown_session_errors() {
    let (mut child, home) = acp(json!([
        { "text": "hello from mare" },
        { "text": "x".repeat(4000), "delay_ms": 20 }
    ]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // prompt → streamed message chunks → end_turn
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }));
    let mut chunks = String::new();
    let res = loop {
        let m = rpc.read();
        if m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
            chunks.push_str(m["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        } else if m["id"] == id {
            break m;
        }
    };
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(chunks, "hello from mare");

    // a slow prompt is cancelled by session/cancel
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "long" }] }));
    loop {
        // wait until this prompt is streaming (late updates of the first prompt don't count)
        let m = rpc.read();
        if m["params"]["update"]["content"]["text"].as_str().is_some_and(|t| t.starts_with('x')) {
            break;
        }
    }
    rpc.notify("session/cancel", json!({ "sessionId": sid }));
    let res = rpc.wait(id, |_| json!(null));
    assert_eq!(res["result"]["stopReason"], "cancelled", "{res}");

    // an unknown session is a JSON-RPC error, never end_turn
    let res =
        rpc.call("session/prompt", json!({ "sessionId": "nope", "prompt": [{ "type": "text", "text": "x" }] }), |_| {
            json!(null)
        });
    assert!(res.get("error").is_some(), "{res}");
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn headless_json_emits_one_event_per_line_in_turn_order() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": "echo hi" } }] }, { "text": "done" }])
            .to_string(),
    )
    .unwrap();
    let out = Command::new(mare_bin())
        .args(["--json", "--model", "faux/echo", "--no-session", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not one JSON event per line ({e}): {l}")))
        .collect();
    assert!(events.iter().all(|e| e["type"].is_string() && e.get("data").is_some()), "every event is {{type, data}}");
    let names: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    let at = |n: &str| names.iter().position(|x| *x == n).unwrap_or_else(|| panic!("no {n} in {names:?}"));
    let order =
        ["session", "agent/start", "agent/turn-start", "agent/tool-start", "agent/tool-end", "agent/end", "settled"];
    let idx: Vec<usize> = order.iter().map(|n| at(n)).collect();
    assert!(idx.windows(2).all(|w| w[0] < w[1]), "event order {order:?} at {idx:?}");
    // the contract: session record first, settled last, only public events in between
    assert_eq!(names.first(), Some(&"session"));
    assert_eq!(names.last(), Some(&"settled"));
    assert!(events[0]["data"]["id"].is_string() && events[0]["data"]["cwd"].is_string(), "{}", events[0]);
    let internal = ["app/shutdown", "context/transform", "request/build", "input/transform", "agent/persist"];
    assert!(!names.iter().any(|n| internal.contains(n)), "internal events leaked: {names:?}");
    let end = &events[at("agent/end")]["data"];
    assert!(end["error"].is_null(), "{end}");
    let settled = &events[names.len() - 1]["data"];
    assert_eq!(settled["text"], "done", "{settled}");
    assert!(!names.contains(&"turn.failed"));
}

#[cfg(unix)]
#[test]
fn no_session_runs_are_marked_ephemeral_in_the_session_record() {
    let home = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["--json", "--model", "faux/echo"];
        args.extend_from_slice(extra);
        args.push("hi");
        let out = Command::new(mare_bin())
            .args(&args)
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let first = String::from_utf8(out.stdout).unwrap().lines().next().unwrap().to_string();
        serde_json::from_str::<Value>(&first).unwrap()
    };
    // --no-session: nothing persisted, no crash recovery — the caller is told up front
    let rec = run(&["--no-session"]);
    assert_eq!(rec["type"], "session");
    assert_eq!(rec["data"]["ephemeral"], true, "{rec}");
    assert!(rec["data"]["path"].is_null(), "{rec}");
    // a normal run (its file is created on the first write) carries no ephemeral mark
    let rec = run(&[]);
    assert!(rec["data"].get("ephemeral").is_none(), "{rec}");
}
