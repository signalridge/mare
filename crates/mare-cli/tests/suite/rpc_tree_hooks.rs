//! Remote hooks on the cordis tree (CK-E / API6 B16; SPEC 5.8.3, fable-content.md §7.4):
//! a remote participant attaches via `hooks.subscribe` with D11 `callback.call` (`handle`) on
//! events the protocol lists for it (mare-protocol `REMOTE_HOOKS`) or policy decision/rewrite
//! points; an unlisted event is `invalid_arguments`, and release goes via `registrations.release`.

use crate::common::*;
use serde_json::json;
use std::io::BufReader;
use std::process::Stdio;

#[test]
fn remote_hooks_attach_to_asynchronous_events_only() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "capabilities": { "callbacks": true } }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");
    let subscribe = |rpc: &mut LineRpc<_, _>, event: &str| {
        rpc.call("hooks.subscribe", json!({ "event": event, "callbacks": ["handle"] }), |_| json!(null))
    };
    let missing = rpc.call("hooks.subscribe", json!({ "event": "status/changed" }), |_| json!(null));
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    assert!(missing.to_string().contains("callback"), "{missing}");
    let status = subscribe(&mut rpc, "status/changed");
    assert!(status["result"]["registration_id"].is_string(), "{status}");
    // an event the protocol does not list for remote participants
    let unlisted = subscribe(&mut rpc, "custom/anything");
    assert_eq!(unlisted["error"]["code"], -32602, "{unlisted}");
    // a listed event in its mode: a registration on this connection's fiber, released via registrations.release
    let ok = subscribe(&mut rpc, "agent/queue");
    let id = ok["result"]["registration_id"].as_str().unwrap_or_else(|| panic!("{ok}")).to_owned();
    let gone = rpc.call("registrations.release", json!({ "registration_id": id }), |_| json!(null));
    assert_eq!(gone["result"]["removed"], json!(true), "{gone}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

// The same distinction between delegation and a result is tested by dsh's remote-event protocol.
#[test]
fn request_build_requires_an_explicit_waterfall_reply() {
    for (answer, valid) in [(json!({"next": true}), true), (json!({}), false)] {
        let home = tempfile::tempdir().unwrap();
        let mut child = mare_cmd()
            .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        let init = rpc.call("initialize", json!({"capabilities":{"callbacks":true}}), |_| json!(null));
        assert!(init["error"].is_null(), "{init}");
        let sid = init["result"]["session_id"].as_str().unwrap().to_string();
        let sub = rpc.call("hooks.subscribe", json!({"event":"request/build","callbacks":["handle"]}), |_| json!(null));
        assert!(sub["error"].is_null(), "{sub}");
        let mut called = false;
        let mut on_hook = |call: &serde_json::Value| {
            assert_eq!(call["method"], "callback.call", "{call}");
            assert_eq!(call["params"]["callback"], "handle", "{call}");
            assert_eq!(call["params"]["arguments"]["event"], "request/build", "{call}");
            called = true;
            answer.clone()
        };
        let started = rpc.call("agent.prompt", json!({"session_id": sid, "input":"hello"}), &mut on_hook);
        let prompt = if started["error"].is_null() {
            rpc.call("agent.wait", json!({"session_id": sid, "turn_id": started["result"]["turn_id"]}), on_hook)
        } else {
            started
        };
        assert!(called, "the request/build hook did not run: {prompt}");
        if valid {
            assert!(
                prompt["error"].is_null() && prompt["result"].is_object() && prompt["result"]["error"].is_null(),
                "{prompt}"
            );
        } else {
            assert!(prompt.to_string().contains("invalid_result"), "{prompt}");
        }
        rpc.call("shutdown", json!({}), |_| json!(null));
        let _ = child.wait();
    }
}
