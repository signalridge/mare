//! End-to-end RPC tests for host tool incremental progress (`tool.update` -> `agent/tool-update`).

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, ChildStdin, Command, Stdio};

use crate::common::*;
use serde_json::{Value, json};

type Rpc = LineRpc<BufReader<ChildStdout>, ChildStdin>;

struct RpcProc {
    child: Child,
    rpc: Rpc,
    _home: tempfile::TempDir,
}

fn spawn_rpc(script: Value) -> RpcProc {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, script.to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    RpcProc { child, rpc, _home: home }
}

fn read_until_method(rpc: &mut Rpc, method: &str, events: &mut Vec<Value>) -> Value {
    loop {
        let msg = rpc.read();
        if msg["method"] == "event" {
            events.push(msg["params"].clone());
        }
        if msg["method"] == method {
            return msg;
        }
    }
}

fn read_until_event(rpc: &mut Rpc, event_type: &str, events: &mut Vec<Value>) -> Value {
    loop {
        let msg = rpc.read();
        if msg["method"] == "event" {
            let params = msg["params"].clone();
            events.push(params.clone());
            if params["type"] == event_type {
                return params;
            }
        }
    }
}

#[test]
fn host_tool_update_streams_live_and_rejects_late_unknown_or_invalid_updates() {
    let mut p = spawn_rpc(json!([
        { "tool_calls": [{ "name": "stream_tool", "arguments": { "q": "1" } }] },
        { "text": "done" }
    ]));
    let init = p.rpc.call(
        "initialize",
        json!({ "protocolVersion": "2.0", "capabilities": { "tools": true }, "callbackTimeoutMs": 10_000 }),
        |_| json!(null),
    );
    assert!(init.get("error").is_none(), "{init}");
    let reg = p.rpc.call(
        "tools.register",
        json!({
            "tools": [{
                "name": "stream_tool",
                "description": "Streams incremental output",
                "parameters": { "type": "object", "properties": { "q": { "type": "string" } } }
            }]
        }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");

    let prompt_reply = p.rpc.call("prompt", json!({ "text": "go", "wait": false }), |_| json!(null));
    assert_eq!(prompt_reply["result"]["started"], true, "{prompt_reply}");

    let mut events = Vec::new();
    let call_msg = read_until_method(&mut p.rpc, "tool.call", &mut events);
    let call_id = call_msg["params"]["callId"].as_str().unwrap().to_owned();

    // 1. Live in-flight update arrives as `agent/tool-update` before the tool finishes.
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "chunk 1", "step": 1 } }));
    let first_update = read_until_event(&mut p.rpc, "agent/tool-update", &mut events);
    assert_eq!(first_update["data"]["partial"]["output"], "chunk 1", "{first_update}");
    assert_eq!(first_update["data"]["partial"]["step"], 1, "{first_update}");
    assert_eq!(first_update["data"]["call"]["name"], "stream_tool", "{first_update}");
    assert!(!events.iter().any(|e| e["type"] == "agent/tool-end"), "{events:?}");

    // 2. Unknown callId and malformed payloads are dropped without emitting events.
    p.rpc.notify("tool.update", json!({ "callId": "unknown-call-id", "partial": { "output": "ghost" } }));
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": "not-an-object" }));
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": 123 } }));

    // 3. Second valid update followed immediately by `tool.call` completion and a pipelined late update.
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "chunk 2", "step": 2 } }));
    p.rpc.send(json!({ "jsonrpc": "2.0", "id": call_msg["id"], "result": { "content": "finished" } }));
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "late-after-result" } }));

    let _end = read_until_event(&mut p.rpc, "agent/end", &mut events);

    // 4. Late update after full completion is also dropped.
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "late-after-end" } }));
    let _ = p.rpc.call("shutdown", json!({}), |_| json!(null));
    drop(p.rpc.w);
    // Drain remaining events until stdout closes.
    let mut line = String::new();
    while p.rpc.r.read_line(&mut line).unwrap() > 0 {
        if let Ok(msg) = serde_json::from_str::<Value>(&line)
            && msg["method"] == "event"
        {
            events.push(msg["params"].clone());
        }
        line.clear();
    }
    assert!(p.child.wait().unwrap().success());

    let tool_updates: Vec<_> = events.iter().filter(|e| e["type"] == "agent/tool-update").collect();
    let outputs: Vec<_> = tool_updates.iter().map(|e| e["data"]["partial"]["output"].as_str().unwrap()).collect();
    assert_eq!(outputs, vec!["chunk 1", "chunk 2"], "{tool_updates:?}");

    let last_update_pos = events.iter().rposition(|e| e["type"] == "agent/tool-update").unwrap();
    let tool_end_pos = events.iter().position(|e| e["type"] == "agent/tool-end").unwrap();
    assert!(last_update_pos < tool_end_pos, "tool-update must precede tool-end: {events:?}");
}

#[test]
fn host_tool_update_rejects_updates_after_cancellation_and_capability_withdrawal() {
    let mut p = spawn_rpc(json!([
        { "tool_calls": [{ "name": "slow_tool", "arguments": {} }] },
        { "text": "never reached" },
        { "tool_calls": [{ "name": "slow_tool", "arguments": {} }] },
        { "text": "after revoke" }
    ]));
    p.rpc.call(
        "initialize",
        json!({ "protocolVersion": "2.0", "capabilities": { "tools": true }, "callbackTimeoutMs": 10_000 }),
        |_| json!(null),
    );
    p.rpc.call(
        "tools.register",
        json!({
            "tools": [{
                "name": "slow_tool",
                "description": "Waits until cancelled or answered",
                "parameters": { "type": "object", "properties": {} }
            }]
        }),
        |_| json!(null),
    );

    // Part A: cancellation via `abort` drops all subsequent `tool.update` notifications.
    p.rpc.call("prompt", json!({ "text": "first", "wait": false }), |_| json!(null));
    let mut events = Vec::new();
    let call_msg = read_until_method(&mut p.rpc, "tool.call", &mut events);
    let call_id = call_msg["params"]["callId"].as_str().unwrap().to_owned();

    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "before-abort" } }));
    let live = read_until_event(&mut p.rpc, "agent/tool-update", &mut events);
    assert_eq!(live["data"]["partial"]["output"], "before-abort", "{live}");

    let abort_id = p.rpc.request("abort", json!({}));
    let mut saw_end = false;
    loop {
        let msg = p.rpc.read();
        if msg["method"] == "event" {
            if msg["params"]["type"] == "agent/end" {
                saw_end = true;
            }
            events.push(msg["params"].clone());
        } else if msg["id"] == abort_id {
            assert_eq!(msg["result"]["ok"], true, "{msg}");
            break;
        }
    }
    p.rpc.notify("tool.update", json!({ "callId": call_id, "partial": { "output": "after-abort" } }));
    if !saw_end {
        read_until_event(&mut p.rpc, "agent/end", &mut events);
    }

    // Part B: withdrawing `capabilities.tools` via re-initialize drops updates for in-flight calls.
    p.rpc.call("prompt", json!({ "text": "second", "wait": false }), |_| json!(null));
    let call2 = read_until_method(&mut p.rpc, "tool.call", &mut events);
    let call2_id = call2["params"]["callId"].as_str().unwrap().to_owned();
    let reinit_id = p.rpc.request("initialize", json!({ "capabilities": { "tools": false } }));
    loop {
        let msg = p.rpc.read();
        if msg["method"] == "event" {
            events.push(msg["params"].clone());
        } else if msg["id"] == reinit_id {
            assert!(msg.get("error").is_none(), "{msg}");
            break;
        }
    }
    p.rpc.notify("tool.update", json!({ "callId": call2_id, "partial": { "output": "after-revoke" } }));
    p.rpc.send(json!({ "jsonrpc": "2.0", "id": call2["id"], "result": { "content": "ok" } }));
    read_until_event(&mut p.rpc, "agent/end", &mut events);

    let _ = p.rpc.call("shutdown", json!({}), |_| json!(null));
    drop(p.rpc.w);
    let mut line = String::new();
    while p.rpc.r.read_line(&mut line).unwrap() > 0 {
        if let Ok(msg) = serde_json::from_str::<Value>(&line)
            && msg["method"] == "event"
        {
            events.push(msg["params"].clone());
        }
        line.clear();
    }
    assert!(p.child.wait().unwrap().success());

    let outputs: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "agent/tool-update")
        .map(|e| e["data"]["partial"]["output"].as_str().unwrap())
        .collect();
    assert_eq!(outputs, vec!["before-abort"], "{events:?}");
}
