//! Remote hooks on the cordis tree (CK-E; SPEC 5.8.3 parts four and seven; fidelity A3): a remote
//! participant attaches to asynchronous dispatch only, on events the protocol lists for it
//! (mare-protocol REMOTE_HOOKS); a synchronous mode or an unlisted event is `invalid_arguments`.
//! Dispatch reaches these hooks once the plugins' listeners move to the tree (the legacy flip);
//! the dispatch itself is covered by the rpc host plugin's spec (cordis_host/rpc_spec.lua).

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
    let init = rpc.call("initialize", json!({ "capabilities": { "hooks": true } }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");
    let subscribe = |rpc: &mut LineRpc<_, _>, event: &str, mode: &str| {
        rpc.call("hooks.subscribe", json!({ "hooks": [{ "event": event, "mode": mode }] }), |_| json!(null))
    };
    let missing = rpc.call("hooks.subscribe", json!({ "hooks": [{ "event": "status/changed" }] }), |_| json!(null));
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    assert!(missing.to_string().contains("mode"), "{missing}");
    let status = subscribe(&mut rpc, "status/changed", "emit");
    assert!(status["result"]["ids"][0].is_string(), "{status}");
    // synchronous dispatch never reaches a remote participant
    let sync = subscribe(&mut rpc, "tool/rewrite", "bail");
    assert_eq!(sync["error"]["code"], -32602, "{sync}");
    // an event the protocol does not list for remote participants
    let unlisted = subscribe(&mut rpc, "custom/anything", "emit");
    assert_eq!(unlisted["error"]["code"], -32602, "{unlisted}");
    // the wrong mode for a listed event
    let wrong = subscribe(&mut rpc, "request/build", "emit");
    assert_eq!(wrong["error"]["code"], -32602, "{wrong}");
    // a listed event in its mode: a listener on this connection's fiber
    let ok = subscribe(&mut rpc, "agent/queue", "emit");
    let id = ok["result"]["ids"][0].as_str().unwrap_or_else(|| panic!("{ok}")).to_owned();
    let gone = rpc.call("hooks.unsubscribe", json!({ "ids": [id] }), |_| json!(null));
    assert_eq!(gone["result"]["removed"].as_array().map(Vec::len), Some(1), "{gone}");
    // a next_id this connection was never given
    let next = rpc.call("hooks.next", json!({ "nextId": "nope" }), |_| json!(null));
    assert_eq!(next["error"]["code"], -32602, "{next}");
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
        let init = rpc.call("initialize", json!({"capabilities":{"hooks":true}}), |_| json!(null));
        assert!(init["error"].is_null(), "{init}");
        let sub = rpc
            .call("hooks.subscribe", json!({"hooks":[{"event":"request/build","mode":"waterfall"}]}), |_| json!(null));
        assert!(sub["error"].is_null(), "{sub}");
        let mut called = false;
        let prompt = rpc.call("prompt", json!({"text":"hello", "wait":true}), |call| {
            assert_eq!(call["method"], "hook.call", "{call}");
            assert_eq!(call["params"]["event"], "request/build", "{call}");
            called = true;
            answer.clone()
        });
        assert!(called, "the request/build hook did not run: {prompt}");
        if valid {
            assert!(
                prompt["error"].is_null()
                    && prompt["result"]["result"].is_object()
                    && prompt["result"]["result"]["error"].is_null(),
                "{prompt}"
            );
        } else {
            assert!(prompt.to_string().contains("invalid_result"), "{prompt}");
        }
        rpc.call("shutdown", json!({}), |_| json!(null));
        let _ = child.wait();
    }
}
