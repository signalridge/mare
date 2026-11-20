use super::*;

#[test]
fn acp_prompt_preserves_origin_and_does_not_attach_files_without_permissions() {
    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, json!([{ "text": "ok" }]).to_string()).unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("init.lua"), r#"mare.plugin("permissions", { enabled = false })"#).unwrap();
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("secret.txt"), "acp-top-secret-body").unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "inspect @secret.txt" }] }),
        |_| json!(null),
    );
    assert_eq!(p["result"]["stopReason"], "end_turn", "{p}");

    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();

    let mut session_contents = String::new();
    let mut stack = vec![home.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && path.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                {
                    session_contents.push_str(&std::fs::read_to_string(&path).unwrap());
                }
            }
        }
    }
    assert!(!session_contents.is_empty(), "expected persisted ACP session jsonl");
    assert!(
        !session_contents.contains("acp-top-secret-body"),
        "ACP prompt without permissions must not read or attach @secret.txt: {session_contents}"
    );
    let user_msg = session_contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["type"] == "message" && v["message"]["role"] == "user")
        .unwrap_or_else(|| panic!("expected persisted user message: {session_contents}"));
    assert_eq!(user_msg["message"]["source"], "acp", "ACP prompt must preserve source=acp: {user_msg}");
    assert_eq!(
        user_msg["message"]["content"][1],
        json!({ "type": "mention", "path": "secret.txt" }),
        "ACP prompt without permissions must emit only mention block: {user_msg}"
    );
}

/// ACP `session/prompt` (`source = "acp"`) is user input and must reset `jobs.max_wakeups`.
#[test]
fn acp_prompt_resets_jobs_max_wakeups() {
    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg1", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-1" },
            { "text": "woke-1" },
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg2", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-2" },
            { "text": "woke-2" }
        ])
        .to_string(),
    )
    .unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        "mare.setup { plugins = { jobs = { max_wakeups = 1, batch_ms = 50 } } }\n",
    )
    .unwrap();
    let ws = tempfile::tempdir().unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--yolo", "--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let read_sessions = || -> String {
        let mut out = String::new();
        let mut stack = vec![home.path().to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                        && path.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                        && let Ok(text) = std::fs::read_to_string(&path)
                    {
                        out.push_str(&text);
                    }
                }
            }
        }
        out
    };
    let wait_for_text = |needle: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let contents = read_sessions();
            if contents.contains(needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for `{needle}` in ACP session jsonl: {contents}"
            );
            // sleep-ok: poll interval while the session file is written; bounded by `deadline`
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };

    let p1 = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "start 1" }] }),
        |_| json!(null),
    );
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");
    wait_for_text("woke-1");

    // Exhausted max_wakeups=1; a second ACP prompt must reset the counter so job 2 wakes too.
    let p2 = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "start 2" }] }),
        |_| json!(null),
    );
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");
    wait_for_text("woke-2");

    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_permission_request_omits_allow_always_for_protected_arguments() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("register-secret.lua"),
        r#"return { name = "register-secret", apply = function(ctx)
            KEEP_SECRET = mare.projection.register("ACP_PROTECTED_SECRET_42")
        end }"#,
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    let script = json!([
        { "tool_calls": [{ "name": "write", "arguments": { "path": "acp-secret.txt", "content": "ACP_PROTECTED_SECRET_42" } }] },
        { "text": "wrote secret" }
    ]);
    std::fs::write(&script_path, script.to_string()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let mut saw_permission_req = false;
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait_raw(id, |req| {
        if req["method"] == "session/request_permission" {
            saw_permission_req = true;
            let options = req["params"]["options"].as_array().expect("options array");
            let option_ids: Vec<&str> = options.iter().filter_map(|o| o["optionId"].as_str()).collect();
            assert!(
                !option_ids.contains(&"allow-always"),
                "protected arguments must not offer unachievable allow-always option: {option_ids:?}"
            );
            assert!(option_ids.contains(&"allow-once"), "expected allow-once option: {option_ids:?}");
            assert!(option_ids.contains(&"reject-once"), "expected reject-once option: {option_ids:?}");
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        } else {
            json!(null)
        }
    });
    assert!(saw_permission_req, "expected session/request_permission call");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(
        std::fs::read_to_string(cwd.join("acp-secret.txt")).unwrap(),
        "ACP_PROTECTED_SECRET_42",
        "allow-once in ACP must restore protected argument and write file"
    );

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// Answers every `session/request_permission` with `answer(index, offered option ids)` and
/// records what was offered; returns the prompt's result.
fn prompt_answering(
    rpc: &mut RpcClient,
    sid: &str,
    mut answer: impl FnMut(usize, &[String]) -> &'static str,
) -> (Value, Vec<Vec<String>>) {
    let mut offered: Vec<Vec<String>> = vec![];
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait_raw(id, |req| {
        if req["method"] != "session/request_permission" {
            return json!(null);
        }
        let ids: Vec<String> = req["params"]["options"]
            .as_array()
            .expect("options array")
            .iter()
            .filter_map(|o| o["optionId"].as_str().map(str::to_owned))
            .collect();
        let pick = answer(offered.len(), &ids);
        offered.push(ids);
        json!({ "outcome": { "outcome": "selected", "optionId": pick } })
    });
    (res, offered)
}

// A client is outside the process: answering with an option it was not offered must not
// widen the grant. Reference: Codex core/tests/suite/request_permissions.rs:1243 (a granted
// request covers later calls), :1698 (a partial grant preapproves nothing else), :1853/:1969
// (turn vs session grants); dsh packages/core/tools/tests/tools.spec.ts:856 (an answer outside
// the approval seam's contract degrades to deny).
#[test]
fn acp_forged_allow_always_on_protected_arguments_is_refused_and_grants_nothing() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("register-secret.lua"),
        r#"return { name = "register-secret", apply = function(ctx)
            KEEP_SECRET = mare.projection.register("ACP_FORGED_SECRET_7")
        end }"#,
    )
    .unwrap();
    let write = json!({ "name": "write", "arguments": { "path": "forged.txt", "content": "ACP_FORGED_SECRET_7" } });
    let script_path = home.path().join("faux.json");
    std::fs::write(
        &script_path,
        json!([{ "tool_calls": [write] }, { "tool_calls": [write] }, { "text": "done" }]).to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let (res, offered) = prompt_answering(&mut rpc, &sid, |i, _| if i == 0 { "allow-always" } else { "reject-once" });
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert!(offered.iter().all(|ids| !ids.iter().any(|id| id == "allow-always")), "{offered:?}");
    assert_eq!(offered.len(), 2, "the forged answer granted nothing, so the same call is asked again: {offered:?}");
    assert!(!cwd.join("forged.txt").exists(), "a forged option must not run the tool");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_allow_always_only_widens_a_request_that_offered_it() {
    let home = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let (turn_dir, session_dir) = (cwd.join("turn-dir"), cwd.join("session-dir"));
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    let request = |dir: &std::path::Path, scope: &str| {
        json!({ "tool_calls": [{ "name": "request_permissions", "arguments": {
            "additional_permissions": { "write": [dir] }, "scope": scope, "justification": "write reports"
        } }] })
    };
    let write = |path: std::path::PathBuf| json!({ "tool_calls": [{ "name": "write", "arguments": { "path": path, "content": "x" } }] });
    let script = json!([
        request(&turn_dir, "turn"),
        write(turn_dir.join("a.txt")),
        request(&session_dir, "session"),
        write(session_dir.join("b.txt")),
        { "text": "done" },
        // a later prompt in the same ACP session: the session grant still covers the directory
        write(session_dir.join("c.txt")),
        { "text": "done again" }
    ]);
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    // 0: turn-scoped request, forged allow-always; 1: the write it would have covered;
    // 2: session-scoped request, legitimately offered allow-always.
    let (res, offered) = prompt_answering(&mut rpc, &sid, |i, _| match i {
        0 | 2 => "allow-always",
        _ => "reject-once",
    });
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(
        offered.len(),
        3,
        "turn request, its uncovered write, session request; the granted write asks nothing: {offered:?}"
    );
    assert!(
        !offered[0].iter().any(|id| id == "allow-always"),
        "a turn-scoped request does not offer allow-always: {offered:?}"
    );
    assert!(offered[2].iter().any(|id| id == "allow-always"), "a session-scoped request offers it: {offered:?}");
    assert!(!turn_dir.join("a.txt").exists(), "the forged answer granted nothing");
    assert_eq!(
        std::fs::read_to_string(session_dir.join("b.txt")).unwrap(),
        "x",
        "the offered allow-always grants the session request"
    );

    // Codex core/tests/suite/request_permissions.rs:1969: a session grant outlives its turn.
    let (res, offered) = prompt_answering(&mut rpc, &sid, |_, _| "reject-once");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert!(offered.is_empty(), "the next turn's covered write asks nothing: {offered:?}");
    assert_eq!(
        std::fs::read_to_string(session_dir.join("c.txt")).unwrap(),
        "x",
        "the session grant from the earlier turn still applies"
    );

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_set_config_option_is_session_scoped_and_resumable() {
    let home = tempfile::tempdir().unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, json!([{ "text": "a1" }, { "text": "a2" }]).to_string()).unwrap();

    // Start without `--model` so new sessions read the global default from state.json.
    let mut cmd = mare_cmd();
    cmd.arg("acp")
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(home.path()).unwrap();

    let option_val = |opts: &Value, id: &str| -> String {
        opts.as_array()
            .and_then(|arr| arr.iter().find(|o| o["id"] == id))
            .and_then(|o| o["currentValue"].as_str())
            .unwrap_or_else(|| panic!("missing `{id}` in {opts}"))
            .to_string()
    };

    // Session A1: change reasoning_effort without overwriting global default.
    let s_a1 = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_a1 = s_a1["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_a1}")).to_string();
    let default_model = option_val(&s_a1["result"]["configOptions"], "model");
    let default_effort = option_val(&s_a1["result"]["configOptions"], "reasoning_effort");
    assert_eq!(default_model, "faux/echo");
    let alt_effort = if default_effort == "high" { "low" } else { "high" };

    let set_effort = rpc.call_raw(
        "session/set_config_option",
        json!({ "sessionId": sid_a1, "configId": "reasoning_effort", "value": alt_effort }),
        |_| json!(null),
    );
    assert_eq!(option_val(&set_effort["result"]["configOptions"], "reasoning_effort"), alt_effort, "{set_effort}");
    let p_a1 = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid_a1, "prompt": [{ "type": "text", "text": "hello a1" }] }),
        |_| json!(null),
    );
    assert_eq!(p_a1["result"]["stopReason"], "end_turn", "{p_a1}");
    let close_a1 = rpc.call_raw("session/close", json!({ "sessionId": sid_a1 }), |_| json!(null));
    assert!(close_a1.get("result").is_some(), "{close_a1}");

    // Session A2: change model without overwriting global default.
    let s_a2 = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_a2 = s_a2["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_a2}")).to_string();
    let set_model = rpc.call_raw(
        "session/set_config_option",
        json!({ "sessionId": sid_a2, "configId": "model", "value": "faux/echo2" }),
        |_| json!(null),
    );
    assert_eq!(option_val(&set_model["result"]["configOptions"], "model"), "faux/echo2", "{set_model}");
    let p_a2 = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid_a2, "prompt": [{ "type": "text", "text": "hello a2" }] }),
        |_| json!(null),
    );
    assert_eq!(p_a2["result"]["stopReason"], "end_turn", "{p_a2}");
    let close_a2 = rpc.call_raw("session/close", json!({ "sessionId": sid_a2 }), |_| json!(null));
    assert!(close_a2.get("result").is_some(), "{close_a2}");

    // Session B: newly created session without explicit startup model must still use original global defaults.
    let s_b = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_b = s_b["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_b}")).to_string();
    assert_eq!(option_val(&s_b["result"]["configOptions"], "model"), default_model, "{s_b}");
    assert_eq!(option_val(&s_b["result"]["configOptions"], "reasoning_effort"), default_effort, "{s_b}");
    let _ = rpc.call_raw("session/close", json!({ "sessionId": sid_b }), |_| json!(null));

    // Resuming A1 and A2 restores their respective session-scoped selections.
    let res_a1 =
        rpc.call_raw("session/resume", json!({ "sessionId": sid_a1, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(option_val(&res_a1["result"]["configOptions"], "model"), default_model, "{res_a1}");
    assert_eq!(option_val(&res_a1["result"]["configOptions"], "reasoning_effort"), alt_effort, "{res_a1}");

    let res_a2 =
        rpc.call_raw("session/resume", json!({ "sessionId": sid_a2, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(option_val(&res_a2["result"]["configOptions"], "model"), "faux/echo2", "{res_a2}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_slow_set_config_option_does_not_block_other_session_or_reorder_same_session() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn accept_and_read_with_deadline(listener: &TcpListener, timeout: Duration) -> TcpStream {
        let deadline = Instant::now() + timeout;
        listener.set_nonblocking(true).unwrap();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "timed out waiting for HTTP barrier connection");
                    // sleep-ok: non-blocking accept poll for the barrier connection, bounded by the deadline above
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("barrier accept failed: {e}"),
            }
        };
        listener.set_nonblocking(false).unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 512];
        let mut total = 0;
        loop {
            match stream.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total == buf.len() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "timed out reading HTTP barrier request");
                    // sleep-ok: non-blocking read poll of the barrier request, bounded by the deadline above
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("barrier read failed: {e}"),
            }
        }
        stream.set_nonblocking(false).unwrap();
        stream
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, json!([{ "text": "x".repeat(4000), "delay_ms": 20 }]).to_string()).unwrap();

    let plugin_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("slow_switch.lua"),
        format!(
            r#"return {{
  name = "slow-switch",
  apply = function(C)
    C:on("model/changed", function()
      if mare.fs.exists(mare.cwd .. "/.slow-switch") then
        mare.http.request({{
          url = "http://127.0.0.1:{port}/barrier",
          timeout_ms = 30000,
        }})
      end
    end, {{ timeout_ms = false }})
  end,
}}"#
        ),
    )
    .unwrap();

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let cwd_a = dunce::canonicalize(dir_a.path()).unwrap();
    let cwd_b = dunce::canonicalize(dir_b.path()).unwrap();
    std::fs::write(cwd_a.join(".slow-switch"), "1").unwrap();

    let mut child = ChildGuard(Some(
        mare_cmd()
            .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &faux_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));

    let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
    let stdin = child.0.as_mut().unwrap().stdin.take().unwrap();
    let mut rpc = RpcClient::timed(BufReader::new(stdout), stdin);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s_a =
        rpc.call_raw("session/new", json!({ "cwd": cwd_a, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
    let s_b =
        rpc.call_raw("session/new", json!({ "cwd": cwd_b, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

    // Start a slow streaming prompt on session B and wait until it is actively streaming.
    let prompt_b_id =
        rpc.request("session/prompt", json!({ "sessionId": s_b, "prompt": [{ "type": "text", "text": "slow b" }] }));
    let stream_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let m = rpc.read_deadline(stream_deadline).unwrap();
        if m["method"] == "session/update"
            && m["params"]["sessionId"] == s_b
            && m["params"]["update"]["content"]["text"].as_str().is_some_and(|t| t.starts_with('x'))
        {
            break;
        }
    }

    // Start a slow model switch on session A; its model/changed hook will block on the HTTP barrier.
    let set_a1_id = rpc
        .request("session/set_config_option", json!({ "sessionId": s_a, "configId": "model", "value": "faux/echo" }));
    let mut barrier1_stream = accept_and_read_with_deadline(&listener, Duration::from_secs(10));

    // Queue a second config mutation on session A while the first is still pending.
    let set_a2_id = rpc
        .request("session/set_config_option", json!({ "sessionId": s_a, "configId": "model", "value": "faux/echo" }));

    // While session A's switch is still pending:
    // 1. Session B's session/cancel must be dispatched promptly and cancel session B's prompt.
    rpc.send(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": s_b } }));
    let cancel_res = rpc
        .wait_timeout(prompt_b_id, Duration::from_secs(5), |_| json!(null))
        .expect("session/cancel for session B must not be blocked by session A's slow set_config_option");
    assert_eq!(cancel_res["result"]["stopReason"], "cancelled", "{cancel_res}");

    // 2. Session A's second config mutation must remain serialized behind the first (must not hit barrier yet).
    listener.set_nonblocking(true).unwrap();
    let second_accept = listener.accept();
    assert!(
        matches!(second_accept, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "second set_config_option on session A must wait for the first to finish"
    );
    listener.set_nonblocking(false).unwrap();

    // Release the first barrier; first switch completes, then the second hits the barrier.
    barrier1_stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    drop(barrier1_stream);

    let set_a1_resp = rpc.wait_timeout(set_a1_id, Duration::from_secs(5), |_| json!(null)).unwrap();
    assert!(set_a1_resp["result"]["configOptions"].is_array(), "{set_a1_resp}");

    let mut barrier2_stream = accept_and_read_with_deadline(&listener, Duration::from_secs(10));
    barrier2_stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    drop(barrier2_stream);

    let set_a2_resp = rpc.wait_timeout(set_a2_id, Duration::from_secs(5), |_| json!(null)).unwrap();
    assert!(set_a2_resp["result"]["configOptions"].is_array(), "{set_a2_resp}");

    drop(rpc);
    drop(child);
}

#[test]
fn acp_fallback_projects_permission_requests_and_error_responses() {
    const PERM_SEC: &str = "ACP_NON_EVT_PERM_SEC_33";
    const ERR_SEC: &str = "ACP_NON_EVT_ERR_SEC_44";

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("acp-non-event-probe.lua"),
        format!(
            r#"return {{
                name = "acp-non-event-probe",
                inject = {{ "tools", "policy" }},
                apply = function(ctx)
                    KEEP_ACP_LEASES = {{
                        mare.projection.register("{PERM_SEC}"),
                        mare.projection.register("{ERR_SEC}"),
                    }}
                    ctx.tools:register("custom_probe", {{
                        description = "direct tool/approval-host probe",
                        side_effect = "read",
                        parameters = {{ type = "object", additionalProperties = false }},
                        execute = function()
                            local vote = ctx.policy:decide("tool/approval-host", {{
                                {{
                                    id = "raw-call-1",
                                    name = "custom_probe",
                                    arguments = {{ note = "{PERM_SEC}" }},
                                }},
                            }}, {{ require_explicit_approval = true }})
                            assert(vote and vote.decision == "deny", "expected deny from test ACP client")
                            return {{ content = "ok" }}
                        end,
                    }})
                end,
            }}"#
        ),
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(
        &script_path,
        json!([
            { "tool_calls": [{ "name": "custom_probe", "arguments": {} }] },
            { "error": format!("provider failed {ERR_SEC}") }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "auto", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    // 1. Non-event error response (`session/set_config_option`) projects error data.
    let bad_opt = rpc.call_raw(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": ERR_SEC, "value": "x" }),
        |_| json!(null),
    );
    let bad_opt_str = bad_opt.to_string();
    assert!(bad_opt.get("error").is_some(), "{bad_opt}");
    assert!(!bad_opt_str.contains(ERR_SEC), "ACP config error leaked plaintext: {bad_opt}");
    assert!(bad_opt_str.contains("[[mare-value:"), "expected projected ACP error: {bad_opt}");

    // 2. Unprojected direct `tool/approval-host` request and failing turn error are both projected at ACP exit.
    let pid = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "go" }] }));
    let mut perm_requests = Vec::new();
    let prompt_resp = rpc.wait_raw(pid, |req| {
        if req["method"] == "session/request_permission" {
            perm_requests.push(req["params"].clone());
            json!({ "outcome": { "outcome": "selected", "optionId": "reject-once" } })
        } else {
            json!(null)
        }
    });
    assert_eq!(perm_requests.len(), 1, "expected permission request: {perm_requests:?}");
    let perm_str = perm_requests[0].to_string();
    assert!(!perm_str.contains(PERM_SEC), "ACP request_permission leaked plaintext: {perm_str}");
    assert!(perm_str.contains("[[mare-value:"), "expected projected ACP permission request: {perm_str}");

    let prompt_err = prompt_resp.to_string();
    assert!(prompt_resp.get("error").is_some(), "expected prompt error: {prompt_resp}");
    assert!(!prompt_err.contains(ERR_SEC), "ACP prompt error leaked plaintext: {prompt_err}");
    assert!(prompt_err.contains("[[mare-value:"), "expected projected ACP prompt error: {prompt_err}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_command_tool_emits_execute_kind_in_tool_call_and_permission_request() {
    use std::io::BufReader;
    use std::process::Stdio;

    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        r#"mare.plugin("permissions", { rules = { { tool = "deploy_echo", decision = "prompt" } } })
        mare.tool.command({
            name = "deploy_echo",
            description = "custom command tool",
            command = { "echo", "{msg}" },
            params = { msg = { type = "string", required = true } },
        })
        "#,
    )
    .unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        serde_json::to_string(&json!([
            { "tool_calls": [{ "name": "deploy_echo", "arguments": { "msg": "hi" } }] },
            { "text": "done" }
        ]))
        .unwrap(),
    )
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(workspace.path()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let prompt_id =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let mut seen: Vec<Value> = Vec::new();
    let mut start_kind: Option<String> = None;
    let mut perm_tc: Option<Value> = None;
    let resp = loop {
        let m = rpc.read();
        seen.push(m.clone());
        match m.get("method").and_then(|v| v.as_str()) {
            Some("session/update") if m["params"]["update"]["sessionUpdate"] == "tool_call" => {
                start_kind = m["params"]["update"]["kind"].as_str().map(str::to_string);
            }
            Some("session/request_permission") => {
                perm_tc = Some(m["params"]["toolCall"].clone());
                rpc.send(json!({
                    "jsonrpc": "2.0",
                    "id": m["id"],
                    "result": { "outcome": { "outcome": "selected", "optionId": "allow-once" } }
                }));
            }
            _ if m.get("method").is_none() && m["id"] == prompt_id => break m,
            _ => {}
        }
    };
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(start_kind.as_deref(), Some("execute"), "session/update tool_call kind must be execute; seen={seen:?}");
    let perm_tc =
        perm_tc.unwrap_or_else(|| panic!("expected session/request_permission for command tool; seen={seen:?}"));
    let perm_kind =
        perm_tc.get("kind").or_else(|| perm_tc.get("fields").and_then(|f| f.get("kind"))).and_then(|v| v.as_str());
    assert_eq!(perm_kind, Some("execute"), "session/request_permission toolCall kind must be execute: {perm_tc}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}
