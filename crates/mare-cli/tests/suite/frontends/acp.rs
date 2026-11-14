//! Real process regressions for acp.
use super::*;

/// `mare acp` with a scripted faux model in a temp MARE_HOME.
fn acp(script: Value) -> (std::process::Child, tempfile::TempDir) {
    acp_with_args(script, &[], &[])
}

fn acp_with_args(
    script: Value,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (std::process::Child, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("faux.json");
    std::fs::write(&path, script.to_string()).unwrap();
    let mut cmd = Command::new(mare_bin());
    cmd.args(["--model", "faux/echo"])
        .args(extra_args)
        .arg("acp")
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let child = cmd.spawn().unwrap();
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

#[test]
fn acp_capabilities_authenticate_and_config_options() {
    let (mut child, home) = acp(json!([{ "text": "ok" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let caps = &init["result"]["agentCapabilities"];
    assert_eq!(caps["mcpCapabilities"]["http"], true, "{init}");
    assert_eq!(caps["promptCapabilities"]["image"], true, "{init}");
    assert_eq!(caps["promptCapabilities"]["embeddedContext"], true, "{init}");
    assert!(caps["sessionCapabilities"]["list"].is_object(), "{init}");
    assert!(caps["sessionCapabilities"]["resume"].is_object(), "{init}");
    assert!(caps["sessionCapabilities"]["close"].is_object(), "{init}");

    let auth = rpc.call("authenticate", json!({ "methodId": "none" }), |_| json!(null));
    assert!(auth.get("result").is_some(), "{auth}");

    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();
    let opts = s["result"]["configOptions"].as_array().unwrap_or_else(|| panic!("{s}"));
    let model_opt = opts.iter().find(|o| o["id"] == "model").unwrap_or_else(|| panic!("{s}"));
    assert_eq!(model_opt["currentValue"], "faux/echo", "{s}");

    // set_config_option rejects unknown configId and unknown model
    let bad_id =
        rpc.call("session/set_config_option", json!({ "sessionId": sid, "configId": "nope", "value": "x" }), |_| {
            json!(null)
        });
    assert_eq!(bad_id["error"]["code"], -32602, "{bad_id}");

    let bad_val = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": "model", "value": "no/such-model" }),
        |_| json!(null),
    );
    assert_eq!(bad_val["error"]["code"], -32602, "{bad_val}");

    // valid set_config_option succeeds
    let ok_set = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": "model", "value": "faux/echo" }),
        |_| json!(null),
    );
    assert!(ok_set["result"]["configOptions"].is_array(), "{ok_set}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_session_list_resume_and_close() {
    let (mut child, home) =
        acp_with_args(json!([{ "text": "first turn" }, { "text": "resumed turn" }]), &["--name", "named-acp"], &[]);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // Run one prompt so the session is persisted to disk
    let p1 =
        rpc.call("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }), |_| {
            json!(null)
        });
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");

    // Active session is excluded from session/list
    let listed_active = rpc.call("session/list", json!({ "cwd": cwd }), |_| json!(null));
    let arr = listed_active["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed_active}"));
    assert!(!arr.iter().any(|e| e["sessionId"] == sid), "{listed_active}");

    // Resuming an already-active session fails with invalid params
    let dup_resume =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(dup_resume["error"]["code"], -32602, "{dup_resume}");

    // Close the session
    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    // Now session/list includes the closed session with title from --name
    let listed = rpc.call("session/list", json!({ "cwd": cwd }), |_| json!(null));
    let arr = listed["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed}"));
    let entry = arr.iter().find(|e| e["sessionId"] == sid).unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(entry["title"], "named-acp", "{listed}");

    // Resume with mismatched cwd fails
    let wrong_cwd = std::env::temp_dir().join("nonexistent-acp-cwd");
    let bad_resume =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": wrong_cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(bad_resume["error"]["code"], -32602, "{bad_resume}");

    // Resume with matching cwd succeeds and can run a prompt
    let resumed =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert!(resumed["result"]["configOptions"].is_array(), "{resumed}");
    let p2 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "again" }] }),
        |_| json!(null),
    );
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_mcp_validation_and_df5_cli_flags() {
    // --strict-config with unparseable MARE_* env var fails startup with exit code 2
    let (mut bad_child, _) = acp_with_args(json!([]), &["--strict-config"], &[("MARE_EFFORT", "[bad")]);
    let status = bad_child.wait().unwrap();
    assert_eq!(status.code(), Some(2));

    // -C, --approve, --approve-mcps work and session/new validates mcpServers & cwd
    let workdir = tempfile::tempdir().unwrap();
    let workdir_canon = dunce::canonicalize(workdir.path()).unwrap();
    let (mut child, _) = acp_with_args(
        json!([{ "text": "ok" }]),
        &["--approve", "--approve-mcps", "-C", workdir_canon.to_str().unwrap()],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    // Relative stdio command is rejected
    let bad_mcp = rpc.call(
        "session/new",
        json!({
            "cwd": workdir_canon,
            "mcpServers": [{ "name": "rel", "command": "relative/bin", "args": [], "env": [] }]
        }),
        |_| json!(null),
    );
    assert_eq!(bad_mcp["error"]["code"], -32602, "{bad_mcp}");

    // Empty cwd falls back to -C workdir
    let ok = rpc.call("session/new", json!({ "cwd": "", "mcpServers": [] }), |_| json!(null));
    assert!(ok["result"]["sessionId"].is_string(), "{ok}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_permission_request_forwards_and_resolves_tool_approval() {
    let (mut child, home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "acp-test.txt", "content": "ok" } }] },
            { "text": "ran tool" }
        ]),
        &["--permission", "read-only", "--approval-policy", "ask"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let mut saw_permission_req = false;
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait(id, |req| {
        if req["method"] == "session/request_permission" {
            saw_permission_req = true;
            assert_eq!(req["params"]["sessionId"], sid, "{req}");
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        } else {
            json!(null)
        }
    });
    assert!(saw_permission_req, "expected session/request_permission call");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_prompt_preserves_interleaved_text_and_image_order() {
    let (mut child, home) = acp(json!([{ "text": "ok" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let res = rpc.call(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [
                { "type": "text", "text": "before" },
                { "type": "image", "data": "AQID", "mimeType": "image/png" },
                { "type": "text", "text": "after" }
            ]
        }),
        |_| json!(null),
    );
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");

    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();

    // Verify the persisted user message kept [text("before"), image, text("after")] in order.
    let mut session_files = Vec::new();
    let mut dirs = vec![home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                {
                    session_files.push(p);
                }
            }
        }
    }
    assert_eq!(session_files.len(), 1, "expected 1 session file, got {session_files:?}");
    let raw = std::fs::read_to_string(&session_files[0]).unwrap();
    let user_msg = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "message" && v["message"]["role"] == "user")
        .unwrap_or_else(|| panic!("missing user message in {raw}"));
    let content = user_msg["message"]["content"].as_array().unwrap_or_else(|| panic!("{user_msg}"));
    assert_eq!(content.len(), 3, "{user_msg}");
    assert_eq!(content[0], json!({ "type": "text", "text": "before" }), "{user_msg}");
    assert_eq!(content[1]["type"], "image", "{user_msg}");
    assert_eq!(content[1]["mime"], "image/png", "{user_msg}");
    assert!(content[1]["attachment"].is_string() || content[1]["data"] == "AQID", "{user_msg}");
    assert_eq!(content[2], json!({ "type": "text", "text": "after" }), "{user_msg}");
}

#[test]
fn acp_concurrent_sessions_keep_snapshot_journals_isolated() {
    let w1 = tempfile::tempdir().unwrap();
    let w2 = tempfile::tempdir().unwrap();
    let w1_canon = dunce::canonicalize(w1.path()).unwrap();
    let w2_canon = dunce::canonicalize(w2.path()).unwrap();

    let (mut child, home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "first.txt", "content": "one" } }], "delay_ms": 20 },
            { "text": "done 1", "delay_ms": 20 },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "second.txt", "content": "two" } }], "delay_ms": 20 },
            { "text": "done 2", "delay_ms": 20 }
        ]),
        &["--permission", "auto"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s1 = rpc.call("session/new", json!({ "cwd": w1_canon, "mcpServers": [] }), |_| json!(null));
    let sid1 = s1["result"]["sessionId"].as_str().unwrap().to_string();
    let s2 = rpc.call("session/new", json!({ "cwd": w2_canon, "mcpServers": [] }), |_| json!(null));
    let sid2 = s2["result"]["sessionId"].as_str().unwrap().to_string();
    assert_ne!(sid1, sid2);

    // Run both sessions' prompts concurrently in the same `mare acp` process.
    let id1 =
        rpc.request("session/prompt", json!({ "sessionId": sid1, "prompt": [{ "type": "text", "text": "edit 1" }] }));
    let id2 =
        rpc.request("session/prompt", json!({ "sessionId": sid2, "prompt": [{ "type": "text", "text": "edit 2" }] }));
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let m = rpc.read();
        if m.get("method").is_some() {
            continue;
        }
        if m["id"] == id1 {
            r1 = Some(m);
        } else if m["id"] == id2 {
            r2 = Some(m);
        }
    }
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    assert_eq!(r2["result"]["stopReason"], "end_turn", "{r2}");

    // Verify each session's snapshot journal on disk only recorded its own file.
    let mut journals: Vec<String> = Vec::new();
    fn collect_indexes(dir: &std::path::Path, out: &mut Vec<String>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    collect_indexes(&p, out);
                } else if p.file_name().and_then(|n| n.to_str()) == Some("index.jsonl")
                    && let Ok(text) = std::fs::read_to_string(&p)
                {
                    out.push(text);
                }
            }
        }
    }
    collect_indexes(home.path(), &mut journals);
    assert_eq!(journals.len(), 2, "expected 2 independent snapshot journals, got {journals:?}");
    let p1 = w1_canon.join("first.txt").to_string_lossy().into_owned();
    let p2 = w2_canon.join("first.txt").to_string_lossy().into_owned();
    let has_s1_only = journals.iter().filter(|j| j.contains(&p1) && !j.contains(&p2)).count();
    let has_s2_only = journals.iter().filter(|j| j.contains(&p2) && !j.contains(&p1)).count();
    assert_eq!(has_s1_only, 1, "journals: {journals:?}");
    assert_eq!(has_s2_only, 1, "journals: {journals:?}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}
