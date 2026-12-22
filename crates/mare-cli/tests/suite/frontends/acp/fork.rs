//! ACP `session/fork` as seen by a client.

use super::*;

fn texts(updates: &[Value], kind: &str) -> Vec<String> {
    updates
        .iter()
        .filter(|u| u["sessionUpdate"] == kind)
        .filter_map(|u| u["content"]["text"].as_str().map(str::to_string))
        .collect()
}

/// The user turns `session/load` replays for `sid`.
fn replayed_prompts(rpc: &mut RpcClient, sid: &str, cwd: &std::path::Path) -> Vec<String> {
    let id = rpc.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
    let (loaded, updates) = read_until(rpc, id, Some(sid));
    assert!(loaded.get("error").is_none(), "{loaded}");
    texts(&updates, "user_message_chunk")
}

fn prompt(rpc: &mut RpcClient, sid: &str, text: &str) {
    let res = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }),
        |_| json!(null),
    );
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
}

fn close(rpc: &mut RpcClient, sid: &str) {
    let res = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(res.get("result").is_some(), "{res}");
}

/// `session/fork` is advertised and opens a new, independently promptable session that starts
/// from the source's history, while the source keeps only its own. Both an active source and a
/// saved, inactive one fork. Ported from Kimi Code
/// `packages/acp-server/test/lifecycle.test.ts:282-363` ("session/fork creates an independently
/// promptable session carrying the source history"); dim advertises the capability the same way
/// (`crates/dim-acp/src/gateway.rs:384`).
#[test]
fn acp_fork_opens_an_independent_session_carrying_the_source_history() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    let mut rpc = acp_in_home(home.path(), json!([{ "text": "ok" }]), &[], &[]);
    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert!(init["result"]["agentCapabilities"]["sessionCapabilities"]["fork"].is_object(), "{init}");

    let created = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let source = created["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{created}")).to_string();
    prompt(&mut rpc, &source, "hello from the source session");

    // Fork while the source is active in this server.
    let forked =
        rpc.call_raw("session/fork", json!({ "sessionId": source, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let fork_id = forked["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{forked}")).to_string();
    assert_ne!(fork_id, source, "{forked}");
    assert!(forked["result"]["configOptions"].is_array(), "{forked}");
    prompt(&mut rpc, &fork_id, "hello from the fork");
    close(&mut rpc, &fork_id);
    close(&mut rpc, &source);

    let users = replayed_prompts(&mut rpc, &fork_id, &cwd);
    assert_eq!(users, ["hello from the source session", "hello from the fork"]);
    close(&mut rpc, &fork_id);
    let users = replayed_prompts(&mut rpc, &source, &cwd);
    assert_eq!(users, ["hello from the source session"], "the source must not change");
    close(&mut rpc, &source);

    // Fork a saved session that is not active.
    let forked =
        rpc.call_raw("session/fork", json!({ "sessionId": source, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let disk_fork = forked["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{forked}")).to_string();
    assert!(disk_fork != source && disk_fork != fork_id, "{forked}");
    prompt(&mut rpc, &disk_fork, "hello from the disk fork");
    close(&mut rpc, &disk_fork);
    let users = replayed_prompts(&mut rpc, &disk_fork, &cwd);
    assert_eq!(users, ["hello from the source session", "hello from the disk fork"]);

    rpc.kill_and_wait();
}
