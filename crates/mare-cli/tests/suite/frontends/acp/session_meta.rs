//! Session titles and session deletion as seen by an ACP client.

use super::*;

fn saved_session_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(saved_session_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
    out
}

fn listed_ids(rpc: &mut RpcClient, cwd: &str) -> Vec<String> {
    let listed = rpc.call_raw("session/list", json!({ "cwd": cwd }), |_| json!(null));
    listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .filter_map(|s| s["sessionId"].as_str().map(str::to_string))
        .collect()
}

/// A rename pushes `session_info_update` with the new title (Kimi
/// packages/acp-server/test/lifecycle.test.ts:792 "a title change pushes session_info_update").
#[test]
fn acp_session_rename_pushes_session_info_update() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("retitle.lua"),
        r#"return {
    name = "retitle",
    inject = { "commands", "session" },
    apply = function(ctx)
        ctx.commands:register("retitle", {
            description = "Rename this session",
            args = "<title>",
            run = function(args)
                ctx.session:update(args)
                return "renamed"
            end,
        })
    end,
}"#,
    )
    .unwrap();
    let mut rpc = acp_in_home(home.path(), json!([]), &[], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let id = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/retitle Renamed Session" }] }),
    );
    let (resp, updates) = read_until(&mut rpc, id, Some(&sid));
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    let titles: Vec<&Value> =
        updates.iter().filter(|u| u["sessionUpdate"] == "session_info_update").map(|u| &u["title"]).collect();
    assert_eq!(titles, vec![&json!("Renamed Session")], "{updates:?}");

    rpc.kill_and_wait();
}

/// `session/delete` removes a saved session with its child agent sessions, whether another
/// session is open (through its session service) or none is (through the store), so neither
/// `session/list` nor `session/load` finds it again; an active session is refused as busy and
/// an unknown id is not found (Kimi packages/acp-server/test/session-endings.test.ts:592
/// "does not find a session that is being deleted").
#[test]
fn acp_session_delete_removes_saved_sessions_and_refuses_active_ones() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();
    let sessions = home.path().join("state/sessions/proj-delete");
    let write_session = |path: std::path::PathBuf, header: Value| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let message = json!({"type":"message","entry_id":"m1","created_at_ms":1700000000001i64,"message":{"role":"user","content":[{"type":"text","text":"hi"}]}});
        std::fs::write(path, format!("{header}\n{message}\n")).unwrap();
    };
    let parent_id = "aaaaaaaa-1111-2222-3333-444444444444";
    let other_id = "bbbbbbbb-1111-2222-3333-444444444444";
    let child_id = "cccccccc-1111-2222-3333-444444444444";
    let header = |id: &str, parent: Option<&str>| {
        let mut h = json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":id,"cwd":cwd_str,"created_at_ms":1700000000000i64});
        if let Some(parent) = parent {
            h["parent_session_id"] = json!(parent);
        }
        h
    };
    write_session(sessions.join("parent.jsonl"), header(parent_id, None));
    write_session(sessions.join("agents/run-1/child.jsonl"), header(child_id, Some(parent_id)));
    write_session(sessions.join("other.jsonl"), header(other_id, None));

    let mut rpc = acp_in_home(home.path(), json!([]), &[], &[]);
    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert!(init["result"]["agentCapabilities"]["sessionCapabilities"]["delete"].is_object(), "{init}");
    let listed = listed_ids(&mut rpc, &cwd_str);
    assert!(listed.contains(&parent_id.to_string()) && listed.contains(&other_id.to_string()), "{listed:?}");

    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let active = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();
    let busy = rpc.call_raw("session/delete", json!({ "sessionId": active }), |_| json!(null));
    assert_eq!(busy["error"]["code"], -32602, "{busy}");
    assert_eq!(busy["error"]["data"]["code"], "session_busy", "{busy}");
    assert_eq!(busy["error"]["data"]["reason"], "already_loaded", "{busy}");

    // Another session is open: the delete goes through its session service.
    let deleted = rpc.call_raw("session/delete", json!({ "sessionId": parent_id }), |_| json!(null));
    assert!(deleted.get("error").is_none(), "{deleted}");
    let left: Vec<_> = saved_session_files(&sessions);
    assert_eq!(left, vec![sessions.join("other.jsonl")], "the parent and its child must be gone");
    assert!(!listed_ids(&mut rpc, &cwd_str).contains(&parent_id.to_string()));
    let load =
        rpc.call_raw("session/load", json!({ "sessionId": parent_id, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(load["error"]["code"], -32002, "{load}");

    // No session is open: the delete goes through the store.
    let closed = rpc.call_raw("session/close", json!({ "sessionId": active }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");
    let deleted = rpc.call_raw("session/delete", json!({ "sessionId": other_id }), |_| json!(null));
    assert!(deleted.get("error").is_none(), "{deleted}");
    assert!(!sessions.join("other.jsonl").exists());
    assert!(!listed_ids(&mut rpc, &cwd_str).contains(&other_id.to_string()));

    let unknown = rpc.call_raw("session/delete", json!({ "sessionId": other_id }), |_| json!(null));
    assert_eq!(unknown["error"]["code"], -32002, "{unknown}");

    rpc.kill_and_wait();
}
