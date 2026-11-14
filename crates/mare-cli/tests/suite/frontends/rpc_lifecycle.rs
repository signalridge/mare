//! Real process regressions for rpc lifecycle.
use super::*;

#[test]
fn rpc_lost_output_aborts_an_active_primary_turn() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            {"text":"x".repeat(4000), "delay_ms":25,
             "tool_calls":[{"name":"bash", "arguments":{"command":"touch should-not-run"}}]},
            {"text":"done"}
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let mut c = LineRpc::new(BufReader::new(output), &mut input);
    c.call("initialize", json!({}), |_| json!(null));
    c.call("events.subscribe", json!({"include":["agent/stream"]}), |_| json!(null));
    c.request("prompt", json!({"text":"go"}));
    loop {
        let m = c.read();
        if m["method"] == "event" && m["params"]["type"] == "agent/stream" {
            break;
        }
    }
    drop(c); // close the actual read end while keeping stdin open
    let end = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = input.flush();
    assert!(status.is_some(), "RPC process continued after output failed");
    assert!(!home.path().join("should-not-run").exists());
}

#[test]
fn rpc_stdin_eof_closes_primary_and_cancels_an_active_turn() {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{"text":"must not finish after input EOF", "delay_ms":60_000}]).to_string())
        .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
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
    c.request("prompt", json!({"text":"go", "wait": true}));
    loop {
        let message = c.read();
        if message["method"] == "event" && message["params"]["type"] == "agent/start" {
            break;
        }
    }
    let LineRpc { r, w, .. } = c;
    drop(w);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = String::new();
        let _ = BufReader::new(r).read_to_string(&mut output);
        let _ = tx.send(output);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("RPC process kept the active turn after stdin EOF");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = rx.recv_timeout(Duration::from_secs(1)).expect("RPC stdout did not close");
    let messages: Vec<Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(status.success(), "{status}");
    assert!(
        !messages.iter().any(|message| message["method"] == "stream.failed"),
        "EOF is connection closure, not a stream failure: {messages:?}"
    );
    assert!(!messages.iter().any(|message| message.to_string().contains("must not finish after input EOF")));
}

fn run_pre_start_rpc_eof_barrier(
    script: Option<Value>,
    init_lua: Option<&str>,
    plugin_body: impl FnOnce(&str) -> String,
    method: &str,
    params: Value,
) -> (tempfile::TempDir, Vec<Value>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let barrier_url = format!("http://127.0.0.1:{}/barrier", listener.local_addr().unwrap().port());
    let config_dir = home.path().join("config");
    let plugin_dir = config_dir.join("plugins/barrier");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    if let Some(init) = init_lua {
        std::fs::write(config_dir.join("init.lua"), init).unwrap();
    }
    std::fs::write(plugin_dir.join("init.lua"), plugin_body(&barrier_url)).unwrap();

    let mut cmd = Command::new(mare_bin());
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(script) = script {
        let script_path = home.path().join("script.json");
        std::fs::write(&script_path, script.to_string()).unwrap();
        cmd.env("MARE_FAUX_SCRIPT", script_path);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({}), |_| json!(null));
    c.request(method, params);

    // Block until the spawned process actually enters the pre-start async boundary.
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = match accept_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(res) => res.unwrap(),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let mut err = String::new();
            let _ = stderr.read_to_string(&mut err);
            panic!("barrier listener did not receive connection for {method}; stderr:\n{err}");
        }
    };

    let LineRpc { r, w, .. } = c;
    drop(w);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = String::new();
        let _ = BufReader::new(r).read_to_string(&mut output);
        let _ = tx.send(output);
    });

    // Release the barrier only after stdin EOF has been delivered.
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let mut err = String::new();
            let _ = stderr.read_to_string(&mut err);
            panic!("RPC process hung after stdin EOF during pre-start {method}; stderr:\n{err}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = rx.recv_timeout(Duration::from_secs(1)).expect("RPC stdout did not close");
    let messages: Vec<Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(status.success(), "{status}");
    assert!(
        !messages.iter().any(|message| message["method"] == "stream.failed"),
        "EOF is connection closure, not a stream failure: {messages:?}"
    );
    (home, messages)
}

#[test]
fn rpc_stdin_eof_cancels_pre_start_prompt_without_tool_side_effects() {
    let script = json!([
        {"tool_calls": [{"name":"bash", "arguments":{"command":"touch should-not-run"}}]},
        {"text":"must not run"}
    ]);
    let (home, messages) = run_pre_start_rpc_eof_barrier(
        Some(script),
        None,
        |url| {
            format!(
                r#"return {{
    name = "barrier",
    apply = function(ctx)
        ctx:on("frontend/busy", function()
            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
            return nil
        end, {{ priority = 100 }})
    end,
}}"#
            )
        },
        "prompt",
        json!({"text": "run tool", "wait": false}),
    );
    assert!(
        !messages.iter().any(|m| m["method"] == "event" && m["params"]["type"] == "agent/start"),
        "pre-start prompt must not start a turn after stdin EOF: {messages:?}"
    );
    assert!(!home.path().join("should-not-run").exists(), "tool side effect ran after stdin EOF");
}

#[test]
fn rpc_stdin_eof_cancels_pre_start_command_without_side_effects() {
    let (home, messages) = run_pre_start_rpc_eof_barrier(
        None,
        Some("mare.setup { plugins = { commands = { enabled = false } } }\n"),
        |url| {
            format!(
                r#"return {{
    name = "barrier",
    provide = {{ "commands" }},
    apply = function(ctx)
        local commands = {{
            register = function() end,
            local_only = function(_, _, line)
                if line == "/sideeffect" then
                    mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                end
                return false
            end,
            alias = function() end,
            run = function(_, _, line)
                if line == "/sideeffect" then
                    mare.fs.write(mare.cwd .. "/command-ran", "ran")
                end
                return true
            end,
            list = function() return mare.json.array() end,
            get = function() return nil end,
        }}
        ctx:provide("commands", commands)
        ctx:on("input/submit", function(ev)
            if ev.text == "/sideeffect" then
                ev.handled = commands.run(commands, ctx, ev.text)
            end
        end, {{ priority = 100 }})
    end,
}}"#
            )
        },
        "command.run",
        json!({"text": "/sideeffect"}),
    );
    assert!(
        !messages.iter().any(|m| m["method"] == "event" && m["params"]["type"] == "agent/start"),
        "pre-start command must not start work after stdin EOF: {messages:?}"
    );
    assert!(!home.path().join("command-ran").exists(), "command side effect ran after stdin EOF");
}

#[test]
fn rpc_stdin_eof_disconnects_while_stdout_remains_open() {
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{"text":"x".repeat(4000), "delay_ms":25}]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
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
    c.call("events.subscribe", json!({"include":["agent/stream"]}), |_| json!(null));
    c.request("prompt", json!({"text":"go", "wait":true}));
    loop {
        let m = c.read();
        if m["method"] == "event" && m["params"]["type"] == "agent/stream" {
            break;
        }
    }
    let LineRpc { r, w, .. } = c;
    drop(w);
    // The initialize reply and first stream frame above establish that the connection
    // is running. Keep its output reader alive while awaiting input-EOF teardown.
    let end = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(completed, "stdin EOF must close the primary connection while stdout remains open");
    drop(r);
}

#[test]
fn rpc_output_failure_aborts_a_command_started_turn() {
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("start_turn.lua"),
        r#"return { name = "start-turn", optional = { "commands", "agent" }, apply = function(ctx)
      ctx.commands:register("start-turn", { run = function()
        ctx:spawn(function() ctx.agent:prompt("from command") end)
      end })
    end }"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            {"text":"x".repeat(4000), "delay_ms":25,
             "tool_calls":[{"name":"bash", "arguments":{"command":"touch should-not-run"}}]},
            {"text":"done"}
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), input);
    c.call("initialize", json!({}), |_| json!(null));
    c.call("events.subscribe", json!({"include":["agent/stream"]}), |_| json!(null));
    c.request("command.run", json!({"text":"/start-turn"}));
    loop {
        let m = c.read();
        if m["method"] == "event" && m["params"]["type"] == "agent/stream" {
            break;
        }
    }
    let LineRpc { r, w, .. } = c;
    drop(r); // stdout has lost its reader; keep stdin writable
    let end = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(w);
    assert!(completed, "the command-started turn survived output failure");
    assert!(!home.path().join("should-not-run").exists());
}

#[tokio::test]
async fn conditional_turn_abort_ignores_an_old_id() {
    use std::time::Duration;
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                { "text": "first turn" },
                { "text": "x".repeat(4000), "delay_ms": 20 }
            ]))
            .no_session()
            .build()
            .await;
        h.prompt("old", json!({"turn_id":"older"})).await.unwrap();
        let turn = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("go", json!({"turn_id":"current"})).await.unwrap() })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !h.is_busy().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(h.state().await["turn_id"], "current");
        h.abort_turn("older").await.unwrap();
        assert!(h.is_busy().await, "a stale ID must not cancel the current run");
        h.abort_turn("current").await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), turn).await.unwrap().unwrap();
        assert_eq!(result["error"], "aborted", "{result}");
        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_refuses_turn_start_if_the_agent_cannot_cancel_by_id() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("init.lua"), "mare.setup { plugins = { agent = { enabled = false } } }\n").unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({}), |_| json!(null));
    for (method, params) in [("prompt", json!({"text":"go"})), ("command.run", json!({"text":"/continue"}))] {
        let result = c.call(method, params, |_| json!(null));
        assert!(result["error"]["message"].as_str().unwrap_or("").contains("turn-scoped cancellation"), "{result}");
    }
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_output_failure_cancels_a_waiting_approval() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([
        {"tool_calls":[{"name":"bash", "arguments":{"command":"touch should-not-run", "sandbox_permissions":"all", "justification":"test"}}]},
        {"text":"done"}
    ]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), &mut input);
    c.call("initialize", json!({"capabilities":{"approvals":true}}), |_| json!(null));
    c.request("prompt", json!({"text":"go"}));
    loop {
        if c.read()["method"] == "approval.request" {
            break;
        }
    }
    drop(c); // close stdout's reader, then force an observable write failure
    writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":99, "method":"status.get", "params":{}})).unwrap();
    input.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(completed, "the approval kept waiting after an observed output failure");
    assert!(!home.path().join("should-not-run").exists());
}

#[test]
fn rpc_shutdown_cancels_the_outstanding_approval() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([
        {"tool_calls":[{"name":"bash", "arguments":{"command":"touch should-not-run", "sandbox_permissions":"all", "justification":"test"}}]}
    ]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({"capabilities":{"approvals":true}}), |_| json!(null));
    c.request("prompt", json!({"text":"go"}));
    let ask = loop {
        let m = c.read();
        if m["method"] == "approval.request" {
            break m;
        }
    };
    let shutdown = c.request("shutdown", json!({}));
    let mut cancelled = false;
    let mut answered = false;
    while !(cancelled && answered) {
        let m = c.read();
        if m["method"] == "$/cancelRequest" {
            assert_eq!(m["params"]["id"], ask["id"]);
            cancelled = true;
        }
        if m["id"] == shutdown {
            answered = true;
        }
    }
    drop(c);
    let _ = child.wait();
    assert!(!home.path().join("should-not-run").exists());
}

fn rpc_disconnect_keeps_acknowledged_images_for_restart(stdin_eof: bool) {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), &mut input);
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    rpc.call("hooks.subscribe", json!({"hooks":[{"event":"request/ready","mode":"policy"}]}), |_| json!(null));
    rpc.call("prompt", json!({"text":"held","wait":false}), |_| json!({"value":{"decision":"allow"}}));
    loop {
        if rpc.read()["method"] == "hook.call" {
            break;
        }
    }
    let accepted = rpc.call(
        "prompt",
        json!({"text":"queued disconnect bytes","attachments":[{"mime":"image/png","data":"AQIDBA=="}]}),
        |_| json!(null),
    );
    assert_eq!(accepted["result"]["queued"], true, "{accepted}");
    let sessions = rpc.call("session.list", json!({}), |_| json!(null));
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();
    if stdin_eof {
        let LineRpc { r, .. } = rpc;
        drop(input);
        // Keep the output reader alive: only stdin EOF may trigger this disconnect.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                panic!("stdin EOF did not cancel the primary connection");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(r);
    } else {
        drop(rpc); // output is gone while the provider is still held at an explicit policy gate
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":99,"method":"state.get","params":{}})).unwrap();
        input.flush().unwrap();
        let _ = child.wait().unwrap();
        drop(input);
    }
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--resume", &path])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 1, "disconnect must retain the accepted durable input: {state}");
    let delivered = rpc.call("prompt", json!({"text":"deliver pending","wait":true}), |_| json!(null));
    assert!(delivered["error"].is_null(), "{delivered}");
    let messages = rpc.call("session.messages", json!({}), |_| json!(null));
    let body = messages.to_string();
    assert!(body.contains("queued disconnect bytes") && body.contains("AQIDBA=="), "{messages}");
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 0, "{state}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_disconnect_cancels_work_but_keeps_acknowledged_images_for_restart() {
    rpc_disconnect_keeps_acknowledged_images_for_restart(false);
}

#[test]
fn rpc_stdin_eof_keeps_acknowledged_images_for_restart() {
    rpc_disconnect_keeps_acknowledged_images_for_restart(true);
}

/// A held policy callback gives the RPC turn a deterministic lifetime. A real journal
/// identity failure must never produce queued:true, and successful abort carries the bytes.
#[test]
fn rpc_queue_persistence_failure_and_abort_reply_preserve_complete_inputs() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(mare_bin())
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
        let mut command = Command::new(mare_bin());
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

fn hold_turn_at_request_ready<R: std::io::BufRead, W: std::io::Write>(
    rpc: &mut LineRpc<R, W>,
    text: &str,
    allow: impl Fn(&Value) -> Value,
) -> Value {
    let req = rpc.request("prompt", json!({"text": text, "wait": false}));
    let mut prompt_done = false;
    let mut held = None;
    while !(prompt_done && held.is_some()) {
        let frame = rpc.read();
        if frame["id"] == req {
            assert!(frame["error"].is_null(), "{frame}");
            prompt_done = true;
        } else if frame["method"] == "hook.call" {
            if frame["params"]["event"] == "request/ready" && held.is_none() {
                held = Some(frame);
            } else {
                rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"result":allow(&frame)}));
            }
        }
    }
    held.unwrap()
}

#[cfg(unix)]
#[test]
fn rpc_abort_with_request_id_replays_complete_cancelled_inputs_after_sigkill_and_preserves_newer_queue() {
    let home = tempfile::tempdir().unwrap();
    let spawn = |resume: Option<&str>| {
        let mut command = Command::new(mare_bin());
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
    let sub = rpc.call(
        "hooks.subscribe",
        json!({"hooks":[
            {"event":"request/ready","mode":"policy"},
            {"event":"session/commit-ready","mode":"policy"},
            {"event":"agent/queue","mode":"emit"}
        ]}),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    let _held = hold_turn_at_request_ready(&mut rpc, "hold before model", allow);
    let accepted = rpc.call(
        "prompt",
        json!({"text":"abort receipt image","attachments":[{"mime":"image/png","data":"AQIDBA=="}]}),
        allow,
    );
    assert_eq!(accepted["result"]["queued"], true, "{accepted}");
    let sessions = rpc.call("session.list", json!({}), allow);
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();
    let abort_req = rpc.request("abort", json!({"requestId":"abort-req-1"}));
    loop {
        let frame = rpc.read();
        assert!(frame["id"] != abort_req, "abort returned unexpectedly early: {frame}");
        if frame["method"] == "hook.call" {
            let empty_table =
                |v: &Value| v.as_array().is_some_and(|a| a.is_empty()) || v.as_object().is_some_and(|o| o.is_empty());
            let is_abort_commit = frame["params"]["event"] == "session/commit-ready"
                && empty_table(&frame["params"]["args"][0]["inbox"]["follow"])
                && empty_table(&frame["params"]["args"][0]["messages"]);
            rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"result":allow(&frame)}));
            if is_abort_commit {
                break;
            }
        }
    }
    // Wait for `agent/queue` hook.call (emitted synchronously right after `session:commit` returns)
    // so the receipt is guaranteed durable on disk, then SIGKILL before `abort` response leaves.
    loop {
        let frame = rpc.read();
        if frame["method"] == "hook.call" && frame["params"]["event"] == "agent/queue" {
            break;
        }
        if frame["method"] == "hook.call" {
            rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"result":allow(&frame)}));
        }
    }
    child.kill().unwrap();
    let _ = child.wait();
    drop(rpc);

    let mut child = spawn(Some(&path));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    rpc.call("hooks.subscribe", json!({"hooks":[{"event":"request/ready","mode":"policy"}]}), |_| json!(null));
    let held_new = hold_turn_at_request_ready(&mut rpc, "newer turn", allow);
    let newer = rpc.call("prompt", json!({"text":"newer queued item"}), allow);
    assert_eq!(newer["result"]["queued"], true, "{newer}");

    let replay = rpc.call("abort", json!({"requestId":"abort-req-1"}), allow);
    assert_eq!(replay["result"]["ok"], true, "{replay}");
    assert_eq!(replay["result"]["cancelled"][0]["text"], "abort receipt image", "{replay}");
    assert_eq!(replay["result"]["cancelled"][0]["images"][0]["data"], "AQIDBA==", "{replay}");

    let state = rpc.call("state.get", json!({}), allow);
    assert_eq!(state["result"]["queued"], 1, "replay must not clear newer queue items: {state}");
    assert_eq!(state["result"]["busy"], true, "replay must not cancel a newer turn: {state}");

    rpc.send(json!({"jsonrpc":"2.0","id":held_new["id"],"result":allow(&held_new)}));
    rpc.call("shutdown", json!({}), allow);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn rpc_sigkill_during_attachment_preparation_leaves_journal_intact() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("latch.lua"),
        r#"return {
    name = "latch",
    apply = function(ctx)
        if mare.env("MARE_LATCH_ATTACH") ~= "1" then
            return
        end
        local original = mare.fs.write
        mare.fs.write = function(path, bytes, opts)
            if path:find("%.attachments/") then
                ctx:policy("test/latch-attachment-prepare", { path = path })
            end
            return original(path, bytes, opts)
        end
    end,
}
"#,
    )
    .unwrap();
    let spawn = |resume: Option<&str>, latch: bool| {
        let mut command = Command::new(mare_bin());
        command.args(["--rpc", "--model", "faux/echo"]);
        if let Some(path) = resume {
            command.args(["--resume", path]);
        }
        if latch {
            command.env("MARE_LATCH_ATTACH", "1");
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
    let mut child = spawn(None, true);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    let sub = rpc.call(
        "hooks.subscribe",
        json!({"hooks":[{"event":"test/latch-attachment-prepare","mode":"policy"}]}),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    let seed = rpc.call("prompt", json!({"text":"seed session","wait":true}), allow);
    assert!(seed["error"].is_null(), "{seed}");
    let sessions = rpc.call("session.list", json!({}), allow);
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();

    let attach_req = rpc.request(
        "prompt",
        json!({"text":"attachment crash","attachments":[{"mime":"image/png","data":"AQIDBA=="}],"wait":true}),
    );
    loop {
        let frame = rpc.read();
        assert!(frame["id"] != attach_req, "prompt finished before attachment latch: {frame}");
        if frame["method"] == "hook.call" && frame["params"]["event"] == "test/latch-attachment-prepare" {
            break;
        }
    }
    child.kill().unwrap();
    let _ = child.wait();
    drop(rpc);

    let mut child = spawn(Some(&path), false);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 0, "{state}");
    let messages = rpc.call("session.messages", json!({}), |_| json!(null));
    assert!(
        !messages.to_string().contains("attachment crash"),
        "SIGKILL during attachment preparation must not commit partial message: {messages}"
    );
    let after = rpc.call("prompt", json!({"text":"after attachment crash","wait":true}), |_| json!(null));
    assert!(after["error"].is_null(), "{after}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn rpc_sigkill_during_final_publish_callback_preserves_committed_queue_state() {
    let home = tempfile::tempdir().unwrap();
    let spawn = |resume: Option<&str>| {
        let mut command = Command::new(mare_bin());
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
    let sub = rpc.call(
        "hooks.subscribe",
        json!({"hooks":[
            {"event":"request/ready","mode":"policy"},
            {"event":"agent/queue","mode":"emit"}
        ]}),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    let seed = rpc.call("prompt", json!({"text":"seed session","wait":true}), allow);
    assert!(seed["error"].is_null(), "{seed}");
    let sessions = rpc.call("session.list", json!({}), allow);
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();
    let held = hold_turn_at_request_ready(&mut rpc, "hold turn", allow);
    let queue_req = rpc.request(
        "prompt",
        json!({"text":"publish boundary image","attachments":[{"mime":"image/png","data":"AQIDBA=="}]}),
    );
    // `agent/queue` fires synchronously right after `session:commit` durability + publish.
    loop {
        let frame = rpc.read();
        assert!(frame["id"] != queue_req, "prompt returned before publish latch: {frame}");
        if frame["method"] == "hook.call" && frame["params"]["event"] == "agent/queue" {
            break;
        }
    }
    child.kill().unwrap();
    let _ = child.wait();
    drop(rpc);
    let _ = held;

    let mut child = spawn(Some(&path));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 1, "{state}");
    let delivered = rpc.call("prompt", json!({"text":"deliver after publish crash","wait":true}), |_| json!(null));
    assert!(delivered["error"].is_null(), "{delivered}");
    let messages = rpc.call("session.messages", json!({}), |_| json!(null));
    let body = messages.to_string();
    assert!(body.contains("publish boundary image") && body.contains("AQIDBA=="), "{messages}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn rpc_sigkill_at_failure_rollback_point_preserves_queue_and_allows_request_id_retry() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("latch.lua"),
        r#"return {
    name = "latch",
    apply = function(ctx)
        if mare.env("MARE_LATCH_ROLLBACK") ~= "1" then
            return
        end
        local original = ctx.session.release_operation
        ctx.session.release_operation = function(self, value, reason)
            ctx:policy("test/latch-rollback", { reason = reason })
            return original(self, value, reason)
        end
    end,
}
"#,
    )
    .unwrap();
    let spawn = |resume: Option<&str>, latch: bool| {
        let mut command = Command::new(mare_bin());
        command.args(["--rpc", "--model", "faux/echo"]);
        if let Some(path) = resume {
            command.args(["--resume", path]);
        }
        if latch {
            command.env("MARE_LATCH_ROLLBACK", "1");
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
    let mut child = spawn(None, true);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"hooks":true},"callbackTimeoutMs":60000}), |_| json!(null));
    let sub = rpc.call(
        "hooks.subscribe",
        json!({"hooks":[
            {"event":"request/ready","mode":"policy"},
            {"event":"session/commit-ready","mode":"policy"},
            {"event":"test/latch-rollback","mode":"policy"}
        ]}),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    let _held = hold_turn_at_request_ready(&mut rpc, "hold before abort", allow);
    let accepted = rpc.call(
        "prompt",
        json!({"text":"rollback boundary image","attachments":[{"mime":"image/png","data":"AQIDBA=="}]}),
        allow,
    );
    assert_eq!(accepted["result"]["queued"], true, "{accepted}");
    let sessions = rpc.call("session.list", json!({}), allow);
    let path = sessions["result"].as_array().unwrap()[0]["path"].as_str().unwrap().to_owned();

    let abort_req = rpc.request("abort", json!({"requestId":"abort-rollback-1"}));
    let empty_table =
        |v: &Value| v.as_array().is_some_and(|a| a.is_empty()) || v.as_object().is_some_and(|o| o.is_empty());
    loop {
        let frame = rpc.read();
        assert!(frame["id"] != abort_req, "abort returned before rollback SIGKILL latch: {frame}");
        if frame["method"] == "hook.call" {
            if frame["params"]["event"] == "test/latch-rollback" {
                break;
            }
            let is_abort_commit = frame["params"]["event"] == "session/commit-ready"
                && empty_table(&frame["params"]["args"][0]["inbox"]["follow"])
                && empty_table(&frame["params"]["args"][0]["messages"]);
            let reply = if is_abort_commit {
                json!({"value":{"decision":"deny","reason":"injected rollback"}})
            } else {
                allow(&frame)
            };
            rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"result":reply}));
        }
    }
    child.kill().unwrap();
    let _ = child.wait();
    drop(rpc);

    let mut child = spawn(Some(&path), false);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 1, "rolled-back abort must keep queued input: {state}");
    let retry = rpc.call("abort", json!({"requestId":"abort-rollback-1"}), |_| json!(null));
    assert_eq!(retry["result"]["ok"], true, "{retry}");
    assert_eq!(retry["result"]["cancelled"][0]["text"], "rollback boundary image", "{retry}");
    assert_eq!(retry["result"]["cancelled"][0]["images"][0]["data"], "AQIDBA==", "{retry}");
    let state = rpc.call("state.get", json!({}), |_| json!(null));
    assert_eq!(state["result"]["queued"], 0, "{state}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}
