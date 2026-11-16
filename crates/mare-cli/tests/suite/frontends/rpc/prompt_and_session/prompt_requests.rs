use super::*;

#[test]
fn rpc_python_client_end_to_end() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::Duration;

    use crate::common::rpc::RpcClient;

    let malformed_results = || -> Vec<Value> {
        vec![
            json!({}),
            Value::Null,
            json!({ "content": null }),
            json!({ "content": 42 }),
            json!({ "content": {} }),
            json!({ "content": [{}] }),
            json!({ "content": [{ "type": "text" }] }),
            json!({ "content": "ignored", "isError": "not-a-boolean" }),
        ]
    };
    let malformed_count = malformed_results().len();
    let mut script_turns = vec![
        json!({ "tool_calls": [{ "name": "lookup", "arguments": { "q": "answer", "n": null, "a": [], "o": {} } }] }),
        json!({ "tool_calls": vec![json!({ "name": "malformed", "arguments": {} }); malformed_count] }),
        json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": "echo should-not-run" } }] }),
        json!({ "text": "done" }),
        json!({ "tool_calls": [{ "name": "slow", "arguments": {} }] }),
        json!({ "text": "never reached" }),
    ];

    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("faux.json");
    std::fs::write(&script, serde_json::to_string(&script_turns).unwrap()).unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let home = tmp.path().join("home");
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);

    // Uninitialized connection: shutdown works, business methods fail (-32600).
    let mut shut_only = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &env, &work);
    assert_eq!(shut_only.call("shutdown", json!({}))["ok"], true);
    shut_only.wait_exit();

    let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &env, &work);
    let pre_init_calls = [
        ("prompt", json!({ "text": "blocked" })),
        ("options.get", json!({})),
        ("options.set", json!({ "values": { "effort": "low" } })),
        ("tools.register", json!({ "tools": [] })),
        ("hooks.subscribe", json!({ "hooks": [] })),
        ("models.list", json!({})),
        ("command.run", json!({ "text": "/help" })),
        ("state.get", json!({})),
        ("status.get", json!({})),
    ];
    for (method, params) in &pre_init_calls {
        let err = c.call_err(method, params.clone());
        assert_eq!(err["code"], -32600, "{method}: {err}");
    }
    for bad_version in ["1.7", "2", "2.invalid", "2.0.1", "", " 2.0"] {
        let err = c.call_err("initialize", json!({ "protocolVersion": bad_version }));
        assert_eq!(err["data"]["code"], "unsupported_version", "{bad_version}: {err}");
        for (method, params) in &pre_init_calls[..3] {
            let after = c.call_err(method, params.clone());
            assert_eq!(after["code"], -32600, "{bad_version} {method}: {after}");
        }
    }

    let init = c.call(
        "initialize",
        json!({
            "protocolVersion": "2.0",
            "client": { "name": "rpc_client.rs" },
            "capabilities": { "tools": true, "hooks": true, "ui": true },
            "callbackTimeoutMs": 10000,
        }),
    );
    let methods = init["capabilities"]["methods"].as_array().unwrap();
    assert!(init["protocolVersion"].as_str().unwrap().starts_with("2."), "{init}");
    assert!(methods.iter().any(|m| m == "prompt"), "{init}");
    assert!(methods.iter().any(|m| m == "realtime.start"), "{init}");
    assert_eq!(init["capabilities"]["video"], false, "{init}");
    assert_eq!(init["capabilities"]["realtime"], false, "{init}");
    assert_eq!(
        init["capabilities"]["media"],
        json!({ "video": false, "realtimeAudio": false, "voices": [] }),
        "{init}"
    );

    for (method, params) in [
        ("realtime.start", json!({ "outputModality": "audio", "voice": "alloy" })),
        (
            "realtime.append",
            json!({ "sessionId": "rt-1", "audio": { "data": "AAAA", "sampleRate": 24000, "numChannels": 1 } }),
        ),
        ("realtime.stop", json!({ "sessionId": "rt-1" })),
    ] {
        let err = c.call_err(method, params);
        assert!(
            err["code"] == -32000
                && err["data"] == json!({ "code": "unsupported", "data": { "capability": "realtime" } }),
            "{method}: {err}"
        );
        assert!(err["message"].as_str().unwrap().to_lowercase().contains("unsupported"), "{method}: {err}");
    }

    for payload in [
        json!({ "text": "watch", "attachments": [{ "kind": "video", "mime": "video/mp4", "data": "AAAA" }] }),
        json!({ "text": "watch", "attachments": [{ "path": "clip.mp4" }] }),
        json!({ "text": "watch", "content": [{ "type": "video", "url": "https://example.com/clip.mp4" }] }),
    ] {
        let err = c.call_err("prompt", payload.clone());
        assert!(
            err["code"] == -32000 && err["data"] == json!({ "code": "unsupported", "data": { "capability": "video" } }),
            "{payload}: {err}"
        );
        assert!(err["message"].as_str().unwrap().to_lowercase().contains("unsupported"), "{payload}: {err}");
    }

    for event in ["provider/request", "provider/transport", "provider/event"] {
        let err = c.call_err("hooks.subscribe", json!({ "hooks": [{ "event": event, "mode": "bail" }] }));
        assert!(err.to_string().to_lowercase().contains("private"), "{event}: {err}");
    }

    for bad in [
        json!({ "name": "bad", "description": "bad", "parameters": { "type": "object", "properties": { "x": { "format": "email" } } } }),
        json!({ "name": "missing", "description": "missing" }),
    ] {
        let err = c.call_err("tools.register", json!({ "tools": [bad] }));
        assert!(err.to_string().contains(bad["name"].as_str().unwrap()), "{err}");
    }

    c.call(
        "tools.register",
        json!({
            "tools": [
                {
                    "name": "lookup",
                    "description": "Look something up on the host",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "q": { "type": "string" },
                            "n": { "const": null },
                            "a": { "type": "array" },
                            "o": { "type": "object" },
                        },
                        "required": ["q", "n", "a", "o"],
                    },
                    "readonly": true,
                },
                {
                    "name": "slow",
                    "description": "Never answers",
                    "parameters": { "type": "object", "properties": {} },
                },
                {
                    "name": "malformed",
                    "description": "Returns a malformed result from the host",
                    "parameters": { "type": "object", "properties": {} },
                },
            ]
        }),
    );
    c.call("hooks.subscribe", json!({ "hooks": [{ "event": "tool/before", "mode": "bail" }] }));

    // 1. prompt: valid host tool, malformed host responses, hook-blocked bash, final answer.
    let mut malformed_iter = malformed_results().into_iter();
    c.on_method = Some(Box::new(move |client, msg| {
        if msg.get("method").and_then(Value::as_str) != Some("tool.call") {
            return false;
        }
        let params = msg["params"].clone();
        client.tool_calls.push(params.clone());
        let name = params["name"].as_str().unwrap();
        if name == "lookup" {
            let call_id = params["callId"].as_str().unwrap();
            client.tool_update(call_id, json!({ "output": "searching..." }));
            client.tool_update("unknown-call-id", json!({ "output": "should-be-dropped" }));
            client.send(json!({ "id": msg["id"], "result": { "content": "42" } }));
            client.tool_update(call_id, json!({ "output": "late-after-result" }));
            return true;
        }
        if name == "malformed" {
            let reply = malformed_iter.next().expect("extra malformed call");
            client.send(json!({ "id": msg["id"], "result": reply }));
            return true;
        }
        true
    }));

    let r = c.call("prompt", json!({ "text": "go", "wait": true }));
    let result = &r["result"];
    assert_eq!(result["text"], "done", "{result}");
    let tool_names: Vec<&str> = c.tool_calls.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let mut expected_tools = vec!["lookup"];
    expected_tools.extend(std::iter::repeat_n("malformed", malformed_count));
    assert_eq!(tool_names, expected_tools, "{:?}", c.tool_calls);
    assert_eq!(c.tool_calls[0]["arguments"], json!({ "q": "answer", "n": null, "a": [], "o": {} }));
    let hook_names: BTreeSet<&str> = c.hook_calls.iter().map(|h| h["args"][0]["name"].as_str().unwrap()).collect();
    assert_eq!(hook_names, BTreeSet::from(["lookup", "malformed", "bash"]), "{:?}", c.hook_calls);
    let dump = result["messages"].to_string();
    assert!(dump.contains("42") && dump.contains("invalid result") && dump.contains("denied by host"), "{dump}");
    let invalid_results: Vec<&Value> = result["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool_result" && m["tool_name"] == "malformed")
        .collect();
    assert_eq!(invalid_results.len(), malformed_count);
    assert!(invalid_results.iter().all(|m| m["is_error"] == true));
    assert!(c.events.iter().any(|e| e["type"] == "agent/tool-end"), "no tool-end event");
    let tool_results: Vec<&Value> =
        c.events.iter().filter(|e| e["type"] == "agent/tool-result").map(|e| &e["data"]).collect();
    assert!(!tool_results.is_empty(), "no agent/tool-result events");
    for tr in tool_results {
        assert!(tr["call"]["id"].as_str().is_some_and(|s| !s.is_empty()), "{tr}");
        assert!(tr["call"]["name"].as_str().is_some_and(|s| !s.is_empty()), "{tr}");
        assert_eq!(tr["message"]["role"], "tool_result", "{tr}");
        assert!(tr["message"]["content"].is_array(), "{tr}");
        assert_eq!(tr["message"]["tool_call_id"], tr["call"]["id"], "{tr}");
    }
    let tool_updates: Vec<&Value> = c.events.iter().filter(|e| e["type"] == "agent/tool-update").collect();
    assert!(tool_updates.iter().any(|e| e["data"]["partial"]["output"] == "searching..."), "{tool_updates:?}");
    assert!(
        !tool_updates.iter().any(|e| {
            let out = e["data"]["partial"]["output"].as_str();
            matches!(out, Some("should-be-dropped" | "late-after-result"))
        }),
        "{tool_updates:?}"
    );
    let turn = r["turnId"].clone();
    assert!(c.events.iter().any(|e| e["turnId"] == turn && e["type"] == "agent/start"));
    let eseq: Vec<u64> = c.events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(eseq.windows(2).all(|w| w[0] < w[1]), "{eseq:?}");

    let msgs = c.call("session.messages", json!({}))["messages"].as_array().unwrap().clone();
    assert!(msgs.iter().any(|m| m["role"] == "assistant"));
    assert!(c.call("session.entries", json!({})).get("entries").is_some());
    let models = c.call("models.list", json!({}))["models"].as_array().unwrap().clone();
    assert!(models.iter().any(|m| m["ref"] == "faux/echo"));

    c.wait_status("idle");
    let states: Vec<&str> = c.statuses.iter().map(|s| s["state"].as_str().unwrap()).collect();
    assert!(states.contains(&"working") && states.last() == Some(&"idle"), "{states:?}");
    let seqs: Vec<u64> = c.statuses.iter().map(|s| s["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");

    // 2. prompt without waiting; abort while the host tool is pending
    c.events.clear();
    let r = c.call("prompt", json!({ "text": "again" }));
    assert_eq!(r["started"], true, "{r}");
    while !c.tool_calls.iter().any(|t| t["name"] == "slow") {
        let msg = c.read();
        c.dispatch(msg);
    }
    let slow_call_id =
        c.tool_calls.iter().find(|t| t["name"] == "slow").unwrap()["callId"].as_str().unwrap().to_string();
    c.tool_update(&slow_call_id, json!({ "output": "working..." }));
    let live_update = c.wait_event("agent/tool-update");
    assert_eq!(live_update["data"]["partial"]["output"], "working...", "{live_update}");
    let err = c.call_err("session.new", json!({}));
    assert!(err.to_string().to_lowercase().contains("turn"), "{err}");
    assert_eq!(c.call("abort", json!({}))["ok"], true);
    c.tool_update(&slow_call_id, json!({ "output": "late-after-cancel" }));
    let end = c.wait_event("agent/end");
    assert!(!end.to_string().contains("never reached"), "{end}");
    assert!(
        !c.events
            .iter()
            .any(|e| { e["type"] == "agent/tool-update" && e["data"]["partial"]["output"] == "late-after-cancel" }),
        "{:?}",
        c.events
    );
    assert!(c.call("state.get", json!({})).is_object());
    c.shutdown_and_wait();

    // 3. disconnect while a policy hook (tool/before) is pending
    let marker = work.join("ran");
    script_turns = vec![
        json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("echo ok > {}", marker.display()) } }] }),
        json!({ "text": "after" }),
    ];
    std::fs::write(&script, serde_json::to_string(&script_turns).unwrap()).unwrap();
    let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &env, &work);
    c.call(
        "initialize",
        json!({ "protocolVersion": "2.0", "capabilities": { "hooks": true }, "callbackTimeoutMs": 60000 }),
    );
    c.call("hooks.subscribe", json!({ "hooks": [{ "event": "tool/before", "mode": "policy" }] }));
    c.request("prompt", json!({ "text": "go" }));
    loop {
        let m = c.read();
        if m.get("method").and_then(Value::as_str) == Some("hook.call") {
            break;
        }
    }
    c.close_stdin();
    c.wait_exit();
    assert!(!marker.exists(), "tool ran although its policy hook disconnected");

    // 4. approvals over RPC
    let one = work.join("one");
    let two = work.join("two");
    let subdir = work.join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let turns = vec![
        json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("cd {}", subdir.display()) } }] }),
        json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("echo ok > {}", one.display()) } }] }),
        json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("echo ok > {}", two.display()) } }] }),
        json!({ "text": "never reached" }),
    ];
    std::fs::write(&script, serde_json::to_string(&turns).unwrap()).unwrap();
    let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &env, &work);
    let init =
        c.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "hooks": true, "approvals": true } }));
    assert_eq!(init["capabilities"]["callbacks"]["approvals"], true, "{init}");
    c.call("hooks.subscribe", json!({ "hooks": [{ "event": "tool/before", "mode": "policy" }] }));
    c.on_hook = Some(Box::new(|params| {
        if params["args"][0]["arguments"]["command"].as_str().unwrap().starts_with("cd ") {
            Value::Null
        } else {
            json!({ "decision": "ask", "reason": "needs approval" })
        }
    }));
    c.on_approval = Some(Box::new(|p| {
        if p["command"].as_str().unwrap().ends_with("one") { json!("allow_session") } else { json!("abort") }
    }));
    let r = c.call("prompt", json!({ "text": "go", "wait": true }));
    assert!(one.exists() && !two.exists(), "{r}");
    assert_eq!(r["result"]["error"], "aborted", "{r}");
    let first = &c.approvals[0];
    assert!(
        first["kind"] == "tool" && first["tool"] == "bash" && first["cwd"] == subdir.display().to_string(),
        "{first}"
    );
    assert_eq!(first["reason"], "needs approval", "{first}");
    c.shutdown_and_wait();

    // Structured permission grants
    let grant_dir = work.join("grant");
    std::fs::create_dir(&grant_dir).unwrap();
    let grant_dir_str = grant_dir.display().to_string();
    let turns = vec![
        json!({
            "tool_calls": [{
                "name": "request_permissions",
                "arguments": {
                    "additional_permissions": { "write": [grant_dir_str], "network": true },
                    "justification": "write the report",
                    "scope": "session",
                }
            }]
        }),
        json!({
            "tool_calls": [{
                "name": "write",
                "arguments": { "path": grant_dir.join("report").display().to_string(), "content": "ok" }
            }]
        }),
        json!({ "text": "done" }),
    ];
    std::fs::write(&script, serde_json::to_string(&turns).unwrap()).unwrap();
    let mut c =
        RpcClient::spawn(&["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"], &env, &work);
    c.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "approvals": true } }));
    let gd = grant_dir_str.clone();
    c.on_approval =
        Some(Box::new(move |_| json!({ "decision": "allow", "permissions": { "write": [gd] }, "scope": "session" })));
    c.call("prompt", json!({ "text": "write report", "wait": true }));
    assert_eq!(c.approvals.len(), 1, "{:?}", c.approvals);
    assert_eq!(c.approvals[0]["requestedPermissions"]["network"], true, "{:?}", c.approvals);
    assert_eq!(c.approvals[0]["scope"], "session", "{:?}", c.approvals);
    assert_eq!(std::fs::read_to_string(grant_dir.join("report")).unwrap(), "ok");
    c.shutdown_and_wait();

    // 5. queued_image_prompt (normal + crash recovery)
    fn run_queued_image_prompt(env: &BTreeMap<String, String>, work: &std::path::Path, crash: bool) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (req_tx, req_rx) = mpsc::channel::<(String, Value)>();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_srv = release.clone();

        let server_thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let req_tx = req_tx.clone();
                let release = release_srv.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    if path == "/__stop" {
                        return;
                    }
                    let mut content_len = 0usize;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        if h == "\r\n" || h == "\n" || h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body_bytes = vec![0u8; content_len];
                    reader.read_exact(&mut body_bytes).unwrap();
                    let body: Value = serde_json::from_slice(&body_bytes).unwrap();
                    let _ = req_tx.send((path, body));
                    let (lock, cvar) = &*release;
                    let mut released = lock.lock().unwrap();
                    let wait_res = cvar.wait_timeout_while(released, Duration::from_secs(15), |r| !*r).unwrap();
                    released = wait_res.0;
                    assert!(*released, "first provider request was never released");
                    let payload = concat!(
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg\",\"delta\":\"done\"}\n\n",
                        "event: response.output_item.done\n",
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"msg\",\"type\":\"message\",",
                        "\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"test\",",
                        "\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        let mut rpc_env = env.clone();
        rpc_env.insert("OPENAI_API_KEY".to_string(), "test-key".to_string());
        let base_url = format!("plugins.provider-openai.base_url=http://127.0.0.1:{port}");
        let mut base_args = vec![
            "--rpc",
            "--yolo",
            "--model",
            "openai/gpt-6.1-terra",
            "--set",
            &base_url,
            "--set",
            "plugins.provider-openai.transport=http",
        ];
        if !crash {
            base_args.push("--no-session");
        }
        let mut c = RpcClient::spawn(&base_args, &rpc_env, work);
        c.call("initialize", json!({ "protocolVersion": "2.0" }));
        let started = c.call("prompt", json!({ "text": "first turn" }));
        assert!(started["started"] == true && started["queued"] != true, "{started}");
        let (_, first) = req_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(first.to_string().contains("first turn"), "{first}");

        let image = json!({
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC",
            "mime": "image/png",
        });
        let second_image = json!({
            "data": "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
            "mime": "image/gif",
        });
        let queued =
            c.call("prompt", json!({ "text": "queued image", "attachments": [image, second_image], "wait": true }));
        assert!(queued["queued"] == true && queued["started"] != true, "{queued}");

        if crash {
            c.kill_and_wait();
            {
                let (lock, cvar) = &*release;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let mut cont_args = base_args.clone();
            cont_args.push("--continue");
            c = RpcClient::spawn(&cont_args, &rpc_env, work);
            c.call("initialize", json!({ "protocolVersion": "2.0" }));
            assert_eq!(c.call("command.run", json!({ "text": "/continue" }))["ok"], true);
            let (_, retry) = req_rx.recv_timeout(Duration::from_secs(15)).unwrap();
            assert!(retry.to_string().contains("first turn"), "{retry}");
        } else {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        let (path, body) = req_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(path, "/responses", "{path}");
        let users: Vec<&Value> =
            body["input"].as_array().unwrap().iter().filter(|item| item["role"] == "user").collect();
        assert_eq!(users.len(), 2, "{body}");
        assert_eq!(
            users.last().unwrap()["content"],
            json!([
                { "type": "input_text", "text": "queued image" },
                { "type": "input_image", "image_url": format!("data:image/png;base64,{}", image["data"].as_str().unwrap()), "detail": "auto" },
                { "type": "input_image", "image_url": format!("data:image/gif;base64,{}", second_image["data"].as_str().unwrap()), "detail": "auto" },
            ]),
            "{body}"
        );
        for att in [&image, &second_image] {
            let needle = att["data"].as_str().unwrap();
            let count: usize =
                body["input"].as_array().unwrap().iter().map(|i| i.to_string().matches(needle).count()).sum();
            assert_eq!(count, 1, "{body}");
        }
        c.wait_event("agent/end");
        c.shutdown_and_wait();
        assert!(req_rx.try_recv().is_err(), "queued prompt caused duplicate provider requests");

        if crash {
            let mut cont_args = base_args.clone();
            cont_args.push("--continue");
            let mut c2 = RpcClient::spawn(&cont_args, &rpc_env, work);
            c2.call("initialize", json!({ "protocolVersion": "2.0" }));
            let completed = c2.call("prompt", json!({ "text": "fresh turn", "wait": true }));
            assert!(completed["queued"] != true, "{completed}");
            let (_, replayed) = req_rx.recv_timeout(Duration::from_secs(15)).unwrap();
            let users: Vec<&Value> =
                replayed["input"].as_array().unwrap().iter().filter(|item| item["role"] == "user").collect();
            assert_eq!(users.len(), 3, "{replayed}");
            for att in [&image, &second_image] {
                let needle = att["data"].as_str().unwrap();
                let count: usize =
                    replayed["input"].as_array().unwrap().iter().map(|i| i.to_string().matches(needle).count()).sum();
                assert_eq!(count, 1, "{replayed}");
            }
            c2.shutdown_and_wait();
            assert!(req_rx.try_recv().is_err(), "consumed queue entry replayed after a second restart");
        }
        drop(server_thread);
    }

    run_queued_image_prompt(&env, &work, false);
    let recovery_home = tempfile::tempdir().unwrap();
    let mut rec_env = env.clone();
    rec_env.insert("MARE_HOME".to_string(), recovery_home.path().display().to_string());
    run_queued_image_prompt(&rec_env, &work, true);

    // 6. empty_and_image_only_tool_results
    {
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("faux.json");
        std::fs::write(
            &s,
            serde_json::to_string(&json!([
                { "tool_calls": [{ "name": "empty_tool", "arguments": {} }, { "name": "image_only_tool", "arguments": {} }] },
                { "text": "done" }
            ]))
            .unwrap(),
        )
        .unwrap();
        let rpc_env = BTreeMap::from([
            ("MARE_HOME".to_string(), t.path().join("home").display().to_string()),
            ("MARE_FAUX_SCRIPT".to_string(), s.display().to_string()),
        ]);
        let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &rpc_env, &work);
        c.call(
            "initialize",
            json!({
                "protocolVersion": "2.0",
                "client": { "name": "rpc_client.rs" },
                "capabilities": { "tools": true },
                "callbackTimeoutMs": 10000,
            }),
        );
        c.call(
            "tools.register",
            json!({
                "tools": [
                    { "name": "empty_tool", "description": "Returns an empty content array", "parameters": { "type": "object", "properties": {} }, "readonly": true },
                    { "name": "image_only_tool", "description": "Returns an image-only content array", "parameters": { "type": "object", "properties": {} }, "readonly": true },
                ]
            }),
        );
        c.on_tool = Some(Box::new(move |m| match m["params"]["name"].as_str().unwrap() {
            "empty_tool" => Some(json!({ "content": [] })),
            "image_only_tool" => {
                Some(json!({ "content": [{ "type": "image", "data": png_b64, "mime": "image/png" }] }))
            }
            _ => Some(json!({ "content": "unexpected" })),
        }));
        let r = c.call("prompt", json!({ "text": "go", "wait": true }));
        c.wait_status("idle");
        assert_eq!(r["result"]["text"], "done", "{r}");
        // PROV-I1b: a tool's image stays in its tool_result message; the empty one stays empty
        let expected_content = |name: &str| {
            if name == "image_only_tool" {
                json!([{ "type": "image", "data": png_b64, "mime": "image/png" }])
            } else {
                json!([])
            }
        };

        let tool_msg_events: Vec<&Value> = c
            .events
            .iter()
            .filter(|e| e["type"] == "agent/message" && e["data"]["message"]["role"] == "tool_result")
            .collect();
        let names: Vec<&str> =
            tool_msg_events.iter().map(|e| e["data"]["message"]["tool_name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["empty_tool", "image_only_tool"]);
        for ev in tool_msg_events {
            let name = ev["data"]["message"]["tool_name"].as_str().unwrap();
            assert_eq!(ev["data"]["message"]["content"], expected_content(name), "{ev}");
        }
        let tool_result_events: Vec<&Value> = c.events.iter().filter(|e| e["type"] == "agent/tool-result").collect();
        let names: Vec<&str> = tool_result_events.iter().map(|e| e["data"]["call"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["empty_tool", "image_only_tool"]);
        for ev in tool_result_events {
            assert_eq!(ev["data"]["result_status"], "success", "{ev}");
            let name = ev["data"]["call"]["name"].as_str().unwrap();
            assert_eq!(ev["data"]["message"]["content"], expected_content(name), "{ev}");
        }
        let empty_end = c
            .events
            .iter()
            .find(|e| e["type"] == "agent/tool-end" && e["data"]["call"]["name"] == "empty_tool")
            .unwrap();
        assert_eq!(empty_end["data"]["result"]["content"], json!([]), "{empty_end}");

        let image_user_msgs: Vec<&Value> = c
            .events
            .iter()
            .filter(|e| {
                e["type"] == "agent/message"
                    && e["data"]["message"]["role"] == "user"
                    && e["data"]["message"]["content"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|b| b["type"] == "image" && b["data"] == png_b64))
            })
            .collect();
        assert_eq!(image_user_msgs.len(), 0, "no separate user message carries the tool image");

        for msg_source in [&r["result"]["messages"], &c.call("session.messages", json!({}))["messages"]] {
            let tr: Vec<&Value> =
                msg_source.as_array().unwrap().iter().filter(|m| m["role"] == "tool_result").collect();
            let names: Vec<&str> = tr.iter().map(|m| m["tool_name"].as_str().unwrap()).collect();
            assert_eq!(names, vec!["empty_tool", "image_only_tool"]);
            for m in tr {
                assert_eq!(m["content"], expected_content(m["tool_name"].as_str().unwrap()), "{m}");
            }
        }
        c.shutdown_and_wait();
    }

    // 7. options_redaction_and_describe
    {
        let home = tempfile::tempdir().unwrap();
        let cfg_dir = home.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("init.lua"),
            r#"
mare.setup({ border = "double", editor = "sk-PY_RAW_TOKEN_1234567890abcdef" })
mare.provider("example", {
  api_key = "PY_API_KEY_SENTINEL",
  headers = { ["X-Secret"] = "PY_HDR_SENTINEL" },
  query = { token = "PY_QUERY_SENTINEL" },
  query_params = { sig = "PY_QP_SENTINEL" },
  base_url = "https://example.invalid/?secret=PY_URL_SENTINEL",
  retries = 4,
})
mare.plugin("probe", {
  private_value = "PY_PLUGIN_SECRET",
  public_value = "py-ok",
  nested = { headers = { Authorization = "Bearer PY_NESTED_HDR" }, query = { auth = "PY_NESTED_Q" } },
})
mare.config_sensitive("plugins.probe.private_value")
"#,
        )
        .unwrap();
        let opt_env = BTreeMap::from([("MARE_HOME".to_string(), home.path().display().to_string())]);
        let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &opt_env, &work);
        let init = c.call("initialize", json!({ "protocolVersion": "2.0" }));
        assert!(init["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "config.describe"), "{init}");
        let sentinels = [
            "PY_RAW_TOKEN_1234567890abcdef",
            "PY_API_KEY_SENTINEL",
            "PY_HDR_SENTINEL",
            "PY_QUERY_SENTINEL",
            "PY_QP_SENTINEL",
            "PY_URL_SENTINEL",
            "PY_PLUGIN_SECRET",
            "PY_NESTED_HDR",
            "PY_NESTED_Q",
        ];
        for req in [json!({}), json!({ "keys": [] }), json!({ "keys": ["providers"] })] {
            let res = c.call("options.get", req.clone());
            let dumped = res.to_string();
            for s in sentinels {
                assert!(!dumped.contains(s), "{s} leaked in {req}: {dumped}");
            }
            assert_eq!(res["providers"]["example"]["api_key"], "[REDACTED]", "{res}");
            assert_eq!(res["providers"]["example"]["headers"], "[REDACTED]", "{res}");
            assert_eq!(res["providers"]["example"]["query"], "[REDACTED]", "{res}");
            assert_eq!(res["providers"]["example"]["query_params"], "[REDACTED]", "{res}");
            assert_eq!(res["providers"]["example"]["retries"], 4, "{res}");
            if res.get("plugins").is_some() {
                assert_eq!(res["plugins"]["probe"]["private_value"], "[REDACTED]", "{res}");
                assert_eq!(res["plugins"]["probe"]["public_value"], "py-ok", "{res}");
                assert_eq!(res["plugins"]["probe"]["nested"]["headers"], "[REDACTED]", "{res}");
                assert_eq!(res["plugins"]["probe"]["nested"]["query"], "[REDACTED]", "{res}");
            }
        }
        let dotted =
            c.call("options.get", json!({ "keys": ["plugins.probe.private_value", "plugins.probe.public_value"] }));
        assert_eq!(dotted["plugins.probe.private_value"], "[REDACTED]", "{dotted}");
        assert_eq!(dotted["plugins.probe.public_value"], "py-ok", "{dotted}");
        let desc = c.call(
            "options.get",
            json!({ "keys": ["border", "providers", "plugins.probe.private_value"], "describe": true }),
        );
        let dumped_desc = desc.to_string();
        for s in sentinels {
            assert!(!dumped_desc.contains(s), "{s} leaked in describe: {dumped_desc}");
        }
        assert_eq!(desc["border"]["effective"], "double", "{desc}");
        assert_eq!(desc["border"]["default"], "rounded", "{desc}");
        assert_eq!(desc["border"]["source"]["layer"], "user", "{desc}");
        assert_eq!(desc["border"]["redacted"], false, "{desc}");
        assert_eq!(desc["providers"]["redacted"], true, "{desc}");
        assert_eq!(desc["plugins.probe.private_value"]["effective"], "[REDACTED]", "{desc}");
        assert_eq!(desc["plugins.probe.private_value"]["sensitive"], true, "{desc}");
        assert_eq!(desc["plugins.probe.private_value"]["redacted"], true, "{desc}");
        let cfg = c.call("config.describe", json!({ "keys": ["border", "providers"] }));
        assert_eq!(cfg["options"]["border"]["effective"], "double", "{cfg}");
        assert_eq!(cfg["options"]["providers"]["redacted"], true, "{cfg}");
        c.shutdown_and_wait();
    }

    // 5b. host_tool_terminate
    {
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("faux.json");
        std::fs::write(
            &s,
            serde_json::to_string(&json!([
                { "tool_calls": [{ "name": "finish_tool", "arguments": {} }] },
                { "text": "asked again" }
            ]))
            .unwrap(),
        )
        .unwrap();
        let rpc_env = BTreeMap::from([
            ("MARE_HOME".to_string(), t.path().join("home").display().to_string()),
            ("MARE_FAUX_SCRIPT".to_string(), s.display().to_string()),
        ]);
        let mut c = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &rpc_env, &work);
        c.call("initialize", json!({ "capabilities": { "tools": true }, "callbackTimeoutMs": 10000 }));
        c.call(
            "tools.register",
            json!({
                "tools": [{
                    "name": "finish_tool",
                    "description": "Ends the run",
                    "parameters": { "type": "object", "properties": {} },
                    "readonly": true,
                }]
            }),
        );
        c.on_tool = Some(Box::new(|_| Some(json!({ "content": "final answer", "terminate": true }))));
        c.call("prompt", json!({ "text": "go", "wait": true }));
        c.wait_status("idle");
        let starts: Vec<&Value> = c.events.iter().filter(|e| e["type"] == "agent/turn-start").collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        let texts: Vec<&Value> = c
            .events
            .iter()
            .filter(|e| {
                e["type"] == "agent/message"
                    && e["data"]["message"]["role"] == "assistant"
                    && e["data"]["message"].to_string().contains("asked again")
            })
            .collect();
        assert!(texts.is_empty(), "{texts:?}");
        c.kill_and_wait();
    }
}

/// RPC `prompt` with a `requestId` is idempotent per session (SPEC §5.8): a repeat returns the
/// original turn, the same id with different content is refused.
#[test]
fn prompt_request_ids_are_idempotent() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let first = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r1" }), |_| json!(null));
    let turn = first["result"]["turnId"].clone();
    assert!(turn.is_string(), "{first}");
    let again = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r1" }), |_| json!(null));
    assert_eq!(again["result"]["turnId"], turn, "{again}");
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    let conflict = c.call("prompt", json!({ "text": "something else", "requestId": "r1" }), |_| json!(null));
    assert_eq!(conflict["error"]["data"]["code"], "request_id_conflict", "{conflict}");
    // a new id starts a new turn
    let other = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r2" }), |_| json!(null));
    assert_ne!(other["result"]["turnId"], turn, "{other}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Switching sessions (`A -> B -> A`) must retain session A's `requestId` receipt so retrying the
/// same `requestId` after switching back is still idempotent and does not re-run the turn (LZ225).
#[test]
fn prompt_request_id_survives_session_switch_a_b_a() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "turn-a" }, { "text": "turn-b" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    let info_a = c.call("session.new", json!({}), |_| json!(null));
    let sid_a = info_a["result"]["id"].as_str().unwrap().to_string();

    let first_a = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    let turn_a = first_a["result"]["turnId"].clone();
    assert!(turn_a.is_string(), "{first_a}");
    assert_ne!(first_a["result"]["duplicate"], true, "{first_a}");

    // Switch to session B and use the same requestId (scoped per session, so B runs a new turn).
    let info_b = c.call("session.new", json!({}), |_| json!(null));
    let sid_b = info_b["result"]["id"].as_str().unwrap().to_string();
    assert_ne!(sid_b, sid_a);

    let first_b = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    let turn_b = first_b["result"]["turnId"].clone();
    assert!(turn_b.is_string(), "{first_b}");
    assert_ne!(turn_b, turn_a, "{first_b}");
    assert_ne!(first_b["result"]["duplicate"], true, "{first_b}");

    // Switch back to session A: retrying r-aba must return turn_a as a duplicate without running a 3rd turn.
    let resumed_a = c.call("session.resume", json!({ "session": sid_a }), |_| json!(null));
    assert_eq!(resumed_a["result"]["id"], sid_a, "{resumed_a}");

    let replay_a = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    assert_eq!(replay_a["result"]["turnId"], turn_a, "{replay_a}");
    assert_eq!(replay_a["result"]["duplicate"], true, "{replay_a}");

    let conflict_a =
        c.call("prompt", json!({ "text": "changed A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    assert_eq!(conflict_a["error"]["data"]["code"], "request_id_conflict", "{conflict_a}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A blocked startup (`-c` with nothing to continue) refuses an RPC `prompt` with an error instead
/// of holding it or running it in a silent new session (SPEC §3.3, after pi); `session.new` lifts
/// the block.
#[test]
fn rpc_prompt_fails_while_startup_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "answered" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "-c"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let refused = c.call("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    let msg = refused["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(msg.starts_with("startup blocked:") && msg.contains("session.new"), "{refused}");
    c.call("session.new", json!({}), |_| json!(null));
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// The RPC session methods are a contract with the `session` *service*, not the built-in plugin
/// (SPEC §5.8; dsh: consumers depend on Service Definitions, never concrete providers,
/// `packages/README.md:99`): a user plugin replacing `session` can implement the required contract
/// and omit optional methods such as `set_default_sandbox_mode` and `rewind_conversation`.
#[test]
fn rpc_session_methods_work_against_a_replaced_session_service() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("session.lua"),
        r#"return {
  name = "session", override = true, provide = { "session" },
  apply = function(ctx)
    local all, cur, n = {}, nil, 0
    local function open(prefix)
      n = n + 1
      cur = { id = prefix .. n, path = "/stub/" .. prefix .. n .. ".jsonl" }
      all[#all + 1] = cur
    end
    open("stub-")
    ctx:provide("session", {
      record = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      records = function() return {} end,
      set_sandbox_mode = function(_, _, spec) return mare.proc.sandbox.set_current(spec) end,
      info = function() return { id = cur.id, path = cur.path, count = 0 } end,
      available = function() return true end,
      switching = function() return false end,
      child = function() return nil end,
      children = function() return {} end,
      short_id = function(_, _, id) return id end,
      open_transcript = function() end,
      new = function() open("stub-") end,
      list = function()
        local out = {}
        for i, s in ipairs(all) do out[i] = { id = s.id, path = s.path } end
        return out
      end,
      load = function(_, _, path) for _, s in ipairs(all) do if s.path == path then cur = s end end end,
      fork = function() open("fork-") end,
      entries = function() return { { id = "e1", type = "message", from = cur.id } } end,
      leaf = function() return "e1" end,
      path_to = function() return {} end,
      set_leaf = function() return true end,
      set_name = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      rename = function(_, _, name) cur.name = name; return { id = cur.id, path = cur.path, name = cur.name } end,
      label = function() return { id = cur.id, path = cur.path } end,
      archive = function() open("stub-"); return { id = cur.id, path = cur.path } end,
      unarchive = function(_, _, id) return { id = id, archived = false } end,
      delete = function(_, _, id) return { deleted_id = id } end,
      rewind = function() return { id = cur.id, path = cur.path, leaf = "e1" } end,
      rewind_conversation = function() return true end,
      transition = function() return { status = "rejected", error = "unsupported" } end,
    })
  end,
}"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");
    let new = c.call("session.new", json!({}), |_| json!(null));
    assert_eq!(new["result"]["id"], "stub-2", "{new}");
    let list = c.call("session.list", json!({}), |_| json!(null));
    let ids: Vec<&str> = list["result"].as_array().into_iter().flatten().filter_map(|s| s["id"].as_str()).collect();
    assert_eq!(ids, ["stub-1", "stub-2"], "{list}");
    let resumed = c.call("session.resume", json!({ "session": "stub-1" }), |_| json!(null));
    assert_eq!(resumed["result"]["id"], "stub-1", "{resumed}");
    let forked = c.call("session.fork", json!({}), |_| json!(null));
    assert_eq!(forked["result"]["id"], "fork-3", "{forked}");
    let entries = c.call("session.entries", json!({}), |_| json!(null));
    assert_eq!(entries["result"]["leaf"], "e1", "{entries}");
    assert_eq!(entries["result"]["entries"][0]["from"], "fork-3", "{entries}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_select_forwards_string_and_list_bodies() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("select_body.lua"),
        r#"return { name = "select-body", optional = { "commands" }, apply = function(ctx)
      ctx.commands:register("select-body", { run = function()
        mare.ui.select({title = "first", body = "line one\nline two", items = {"ok"}})
        mare.ui.select({title = "second", body = {"third", "fourth"}, items = {"ok"}})
      end })
    end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({"capabilities": {"ui": true}}), |_| json!(null));
    let mut bodies = Vec::new();
    let r = c.call("command.run", json!({"text": "/select-body"}), |m| {
        if m["method"] == "ui.select" {
            bodies.push(m["params"]["body"].clone());
            json!({"index": 0})
        } else {
            json!(null)
        }
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(bodies, vec![json!(["line one", "line two"]), json!(["third", "fourth"])]);
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A `requestId` too large to keep in the idempotency cache is refused before the prompt runs, so
/// a request is never executed without being retry-safe; a retry gets the same refusal and still
/// runs nothing (LZ256).
#[test]
fn oversized_prompt_request_id_is_rejected_before_execution() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "first-scripted-answer" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let huge = "r".repeat(64 * 1024);
    for attempt in 0..2 {
        let refused = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": huge }), |_| json!(null));
        assert_eq!(refused["error"]["code"], -32602, "attempt {attempt}: {refused}");
        assert!(refused["result"].is_null(), "attempt {attempt}: {refused}");
        let msg = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("requestId"), "attempt {attempt}: {refused}");
    }
    // nothing ran: the first scripted answer is still unconsumed and no turn was recorded
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-ok" }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    assert!(ok["result"]["result"].to_string().contains("first-scripted-answer"), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// An empty `requestId` is refused before anything runs (the schema says `minLength: 1`); a
/// repeat is refused the same way, so it can never run a prompt twice unkeyed (LZ271).
#[test]
fn empty_prompt_request_id_is_rejected_before_execution() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "first-scripted-answer" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    for attempt in 0..2 {
        let refused = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "" }), |_| json!(null));
        assert_eq!(refused["error"]["code"], -32602, "attempt {attempt}: {refused}");
        assert!(refused["result"].is_null(), "attempt {attempt}: {refused}");
        let msg = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("requestId"), "attempt {attempt}: {refused}");
    }
    // nothing ran: the first scripted answer is still unconsumed
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-ok" }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    assert!(ok["result"]["result"].to_string().contains("first-scripted-answer"), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A `session.delete` that fails leaves the session's `requestId` receipts in place: a retry of
/// an already-answered prompt still returns the cached turn instead of running again (LZ256).
#[test]
fn failed_session_delete_keeps_prompt_request_receipts() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let info = c.call("session.new", json!({}), |_| json!(null));
    let sid = info["result"]["id"].as_str().unwrap_or_else(|| panic!("{info}")).to_string();
    let first = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-del" }), |_| json!(null));
    let turn = first["result"]["turnId"].clone();
    assert!(turn.is_string(), "{first}");

    // nothing is saved without a session file, so both delete forms fail without deleting
    let del_current = c.call("session.delete", json!({}), |_| json!(null));
    assert!(del_current["result"]["deleted_id"].is_null(), "{del_current}");
    let del_target = c.call("session.delete", json!({ "session": sid }), |_| json!(null));
    assert!(del_target["result"]["deleted_id"].is_null(), "{del_target}");

    let again = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-del" }), |_| json!(null));
    assert_eq!(again["result"]["turnId"], turn, "{again}");
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
