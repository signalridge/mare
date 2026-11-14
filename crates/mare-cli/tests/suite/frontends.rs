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
fn theme_pty_preview_cancel_and_persistence() {
    python_helper("themes_pty.py");
}

/// Kitty keyboard query-first with one pop, zero bytes while idle, hostile tool output filtered
/// (real PTY; SPEC §6.4.1, §6.5, §8.1).
#[cfg(unix)]
#[test]
fn terminal_kitty_idle_and_hostile_output_under_a_pty() {
    python_helper("pty_terminal.py");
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
    let mut mare = Command::new(mare_bin());
    // Windows' default sandbox tier has no network control, so the read-only preset of this
    // untrusted folder asks before every shell command (permissions/vote.lua `net_note`) and
    // headless denies it: the call runs there only without approvals
    if cfg!(windows) {
        mare.arg("--yolo");
    }
    let out = mare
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
    assert_eq!(events[0]["data"]["protocol_version"], "2.0");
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

#[test]
fn headless_usage_error_starts_with_protocol_version() {
    let out =
        Command::new(mare_bin()).args(["--json", "--timeout", "invalid", "go"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let lines: Vec<Value> =
        String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["data"]["protocol_version"], "2.0");
    assert_eq!(lines.last().unwrap()["type"], "settled");
}

/// `--json` is item level (Codex `exec --json`): no per-chunk `agent/stream` events — the
/// finished message carries the text; `--stream-deltas` adds them back.
#[test]
fn headless_json_streams_deltas_only_when_asked() {
    let home = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| -> Vec<String> {
        let mut args = vec!["--json", "--model", "faux/echo", "--no-session"];
        args.extend_from_slice(extra);
        args.push("a long enough prompt to stream in more than one chunk");
        let out = Command::new(mare_bin())
            .args(&args)
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["type"].as_str().unwrap().to_string())
            .collect()
    };
    let items = run(&[]);
    assert!(!items.iter().any(|n| n == "agent/stream"), "deltas in plain --json: {items:?}");
    assert!(items.iter().any(|n| n == "agent/message") && items.iter().any(|n| n == "usage/changed"), "{items:?}");
    let deltas = run(&["--stream-deltas"]);
    assert!(deltas.iter().any(|n| n == "agent/stream"), "--stream-deltas: {deltas:?}");
}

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

#[cfg(unix)]
#[test]
fn headless_sigint_cancels_the_turn_instead_of_hanging() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": "touch started; sleep 30" } }] }, { "text": "done" }])
            .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // signal only once the tool is running (startup of a debug build can be slow)
    let t0 = std::time::Instant::now();
    while !home.path().join("started").exists() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "the command never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let t0 = std::time::Instant::now();
    let out = loop {
        if child.try_wait().unwrap().is_some() {
            break child.wait_with_output().unwrap();
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(15), "SIGINT didn't end the turn");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cancelling the turn"), "status {:?}: {err}", out.status);
    assert_eq!(out.status.code(), Some(130), "SIGINT exits 130: {err}");
}

/// The first SIGTERM cancels the turn and completes the regular app/shutdown path.
#[cfg(unix)]
#[test]
fn headless_sigterm_runs_shutdown_hooks_before_exit() {
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    let started = home.path().join("started");
    let shutdown_started = home.path().join("shutdown-started");
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {:?}; sleep 30", started) } }] }, { "text": "done" }])
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"
mare.on("app/shutdown", function()
  local marker = assert(io.open({shutdown_started:?}, "w"))
  marker:write("finished")
  marker:close()
end)
"#
        ),
    )
    .unwrap();

    let mut child = Command::new(mare_bin())
        .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let startup_deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() {
        if Instant::now() >= startup_deadline {
            let _ = child.kill();
            panic!("the scripted command never started");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };

    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() < exit_deadline => std::thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("first SIGTERM did not finish the regular shutdown path");
            }
        }
    };
    assert!(shutdown_started.exists(), "app/shutdown must finish before the normal exit");
    assert_eq!(status.code(), Some(1), "SIGTERM keeps the existing headless error status");
}

/// A second signal must force-exit even when an app/shutdown hook blocks on the stdout pipe.
#[cfg(unix)]
#[test]
fn second_signal_forces_exit_while_shutdown_output_is_blocked() {
    use std::time::{Duration, Instant};

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    let started = home.path().join("started");
    let shutdown_started = home.path().join("shutdown-started");
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {:?}; sleep 30", started) } }] }, { "text": "done" }])
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"
mare.on("app/shutdown", function()
  local marker = assert(io.open({shutdown_started:?}, "w"))
  marker:write("started")
  marker:close()
  io.stdout:setvbuf("no")
  io.stdout:write(string.rep("x", 16 * 1024 * 1024))
  io.stdout:flush()
end)
"#
        ),
    )
    .unwrap();

    let mut child = Command::new(mare_bin())
        .args(["-p", "--model", "faux/echo", "--no-session", "--yolo", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped()) // Keep the pipe unread; app/shutdown fills it and blocks.
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let startup_deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() {
        if Instant::now() >= startup_deadline {
            let _ = child.kill();
            panic!("the scripted command never started");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // SIGTERM begins the ordinary drain; the shutdown hook marks entry before its blocking write.
    // SIGINT during that write must bypass Tokio and exit directly with the interrupt code.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let drain_deadline = Instant::now() + Duration::from_secs(30);
    while !shutdown_started.exists() {
        if Instant::now() >= drain_deadline {
            let _ = child.kill();
            panic!("SIGTERM did not enter app/shutdown");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(100));
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };

    let force_deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() < force_deadline => std::thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("second signal did not bypass blocked shutdown output");
            }
        }
    };
    assert_eq!(status.code(), Some(130), "second SIGINT should force exit with 130");
}

/// Windows has no Unix signal equivalent here: a console break starts shutdown, whose process
/// deadline must still terminate the child while its synchronous stdout write is blocked.
#[cfg(windows)]
#[test]
fn windows_shutdown_deadline_forces_exit_while_output_is_blocked() {
    use std::io::BufRead;
    use std::os::windows::process::CommandExt;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    let shutdown_started = home.path().join("shutdown-started");
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(&script, json!([{ "text": "done", "delay_ms": 30_000 }]).to_string()).unwrap();
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"
mare.on("app/shutdown", function()
  local marker = assert(io.open({shutdown_started:?}, "w"))
  marker:write("started")
  marker:close()
  io.stdout:setvbuf("no")
  io.stdout:write(string.rep("x", 16 * 1024 * 1024))
  io.stdout:flush()
end)
"#
        ),
    )
    .unwrap();

    let mut child_command = Command::new(mare_bin());
    child_command
        .args(["--json", "--model", "faux/echo", "--approve", "--no-session", "--yolo", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped()) // Leave the pipe unread so app/shutdown blocks writing to it.
        .stderr(Stdio::inherit())
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    let mut child = child_command.spawn().unwrap();

    let stdout = child.stdout.take().unwrap();
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = BufReader::new(stdout);
        let mut first = String::new();
        let read = out.read_line(&mut first);
        let _ = line_tx.send((read, first, out));
    });
    let (read, first, _out) = match line_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(value) => value,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("headless did not start: {error}");
        }
    };
    if let Err(error) = read {
        let _ = child.kill();
        let _ = child.wait();
        panic!("could not read headless startup event: {error}");
    }
    if !first.contains("\"session\"") {
        let _ = child.kill();
        let _ = child.wait();
        panic!("headless did not start: {first}");
    }
    // The JSON session record is written just before headless installs its persistent signal listeners.
    std::thread::sleep(Duration::from_millis(500));

    let signal_sent_at = Instant::now();
    // The test child owns a new console process group, so the event targets only that process.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) } == 0 {
        let _ = child.kill();
        let _ = child.wait();
        panic!("could not send the first console break");
    }
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    while !shutdown_started.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the child exited before app/shutdown blocked output: {status}");
        }
        if Instant::now() >= drain_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("console break did not enter app/shutdown");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    std::thread::sleep(Duration::from_millis(250));
    assert!(child.try_wait().unwrap().is_none(), "the child should remain in its bounded drain");
    let force_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() < force_deadline => std::thread::sleep(Duration::from_millis(25)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the five-second deadline did not bypass blocked shutdown output");
            }
        }
    };
    let elapsed = signal_sent_at.elapsed();
    assert!(
        elapsed >= Duration::from_millis(4_500),
        "the regular drain must get the five-second window before force exit; elapsed {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(10), "the process exceeded the five-second bound: {elapsed:?}");
    assert_eq!(status.code(), Some(1), "the deadline force exit uses the first signal's exit code");
}

/// `mare --json …` with a faux script: (exit code, the `settled` line's data).
fn headless_run(script: Value, extra: &[&str]) -> (Option<i32>, Value) {
    let (code, settled, _) = headless_run_with(script, extra, "");
    (code, settled)
}

/// [`headless_run`] with Lua as the config's `init.lua`, plus the run's stderr.
fn headless_run_with(script: Value, extra: &[&str], init_lua: &str) -> (Option<i32>, Value, String) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("faux.json");
    std::fs::write(&path, script.to_string()).unwrap();
    if !init_lua.is_empty() {
        std::fs::create_dir_all(home.path().join("config")).unwrap();
        std::fs::write(home.path().join("config/init.lua"), init_lua).unwrap();
    }
    let mut args = vec!["--json", "--model", "faux/echo", "--no-session"];
    args.extend_from_slice(extra);
    let out = Command::new(mare_bin())
        .args(&args)
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &path)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let last = stdout.lines().last().unwrap_or_else(|| panic!("no output: {stderr}"));
    let ev: Value = serde_json::from_str(last).unwrap();
    assert_eq!(ev["type"], "settled", "{stdout}");
    (out.status.code(), ev["data"].clone(), stderr)
}

/// Headless exit codes (SPEC §5.1): each outcome has its code, and `settled` says the same.
#[test]
fn headless_exit_codes_follow_the_outcome_and_are_in_settled() {
    let tool = |cmd: &str| json!({ "tool_calls": [{ "name": "bash", "arguments": { "command": cmd } }] });
    // 0: completed
    let (code, s) = headless_run(json!([{ "text": "ok" }]), &["hi"]);
    assert_eq!((code, s["exit_code"].as_i64(), s["reason"].as_str()), (Some(0), Some(0), Some("completed")), "{s}");
    // the run's total cost rides on settled.usage (live tests and evals report it)
    assert!(s["usage"]["cost"].is_number(), "settled.usage.cost: {s}");
    // 4: --max-turns reached (the model keeps calling tools)
    let (code, s) = headless_run(
        json!([tool("true"), tool("true"), tool("true"), { "text": "never" }]),
        &["--yolo", "--max-turns", "1", "go"],
    );
    assert_eq!((code, s["reason"].as_str()), (Some(4), Some("max_turns")), "{s}");
    // 4: --timeout reached (a slow reply)
    let (code, s) = headless_run(json!([{ "text": "x".repeat(4000), "delay_ms": 20 }]), &["--timeout", "300ms", "go"]);
    assert_eq!((code, s["reason"].as_str()), (Some(4), Some("timeout")), "{s}");
    // an approval nobody could answer is a denied call, not a failed run: the turn completes (0)
    let ask = json!({ "tool_calls": [{ "name": "bash", "arguments": {
        "command": "touch x", "sandbox_permissions": "all", "justification": "test" } }] });
    let (code, s) = headless_run(json!([ask, { "text": "gave up" }]), &["--permission", "read-only", "go"]);
    assert_eq!((code, s["reason"].as_str(), s["error"].is_null()), (Some(0), Some("completed"), true), "{s}");
    // 2: bad arguments (an unparseable --timeout) — still one settled line in --json
    let (code, s) = headless_run(json!([]), &["--timeout", "soon", "go"]);
    assert_eq!((code, s["reason"].as_str()), (Some(2), Some("usage")), "{s}");
}

/// Headless denials (SPEC §5.1; Codex `exec/src/lib.rs:1795-1797`, pi `print-mode.ts:146-169`, dsh
/// `headless/README.md:96`): calls denied because nobody could answer are listed on stderr, and a
/// turn that completes after them still exits 0 with no `settled.error`.
#[test]
fn headless_denied_calls_are_listed_on_stderr_and_the_completed_turn_exits_0() {
    let ask = |cmd: &str| {
        json!({ "tool_calls": [{ "name": "bash", "arguments": {
            "command": cmd, "sandbox_permissions": "all", "justification": "test" } }] })
    };
    let (code, s, err) = headless_run_with(
        json!([ask("touch one"), ask("rm -rf /tmp/two"), { "text": "done anyway" }]),
        &["--permission", "read-only", "go"],
        "",
    );
    assert_eq!(
        (code, s["reason"].as_str(), s["text"].as_str()),
        (Some(0), Some("completed"), Some("done anyway")),
        "{s}\n{err}"
    );
    assert!(s["error"].is_null(), "a completed turn has no error: {s}");
    assert!(err.contains("mare: 2 approvals were needed and nobody could answer (denied)"), "{err}");
    let lines: Vec<&str> = err.lines().filter(|l| l.starts_with("mare:   denied bash: ")).collect();
    assert_eq!(lines.len(), 2, "one line per denied call: {err}");
    assert!(lines[0].contains("touch one") && lines[1].contains("rm -rf /tmp/two"), "{err}");
    assert!(lines.iter().all(|l| l.ends_with(')')), "each line ends with its reason: {err}");
}

/// A denial nobody could answer followed by an abort that has nothing to do with approvals (a
/// `tool/before` policy abort): exit 1, not 3, and the denial is still listed on stderr.
#[test]
fn headless_unrelated_abort_after_a_denial_exits_1_and_still_lists_the_denial() {
    let ask = |cmd: &str| {
        json!({ "tool_calls": [{ "name": "bash", "arguments": {
            "command": cmd, "sandbox_permissions": "all", "justification": "test" } }] })
    };
    let init = r#"mare.on("tool/before", function(call)
  if call.arguments.command == "touch two" then return { decision = "deny", abort = true, reason = "policy stop" } end
end)
"#;
    let (code, s, err) = headless_run_with(
        json!([ask("touch one"), ask("touch two"), { "text": "never reached" }]),
        &["--permission", "read-only", "go"],
        init,
    );
    assert_eq!((code, s["exit_code"].as_i64(), s["reason"].as_str()), (Some(1), Some(1), Some("error")), "{s}\n{err}");
    assert_eq!(s["error"], "aborted", "no approval sentence outside exit 3: {s}");
    assert!(err.contains("mare: 1 approval was needed and nobody could answer (denied)"), "{err}");
    assert!(err.contains("mare:   denied bash: touch one"), "{err}");
}

/// A turn stopped by an approval (an `abort` answer) after a denial nobody could answer: exit 3,
/// `settled.error` says why, and the denied call is on stderr.
#[test]
fn headless_run_aborted_by_an_approval_exits_3_with_the_error_and_the_denial_lines() {
    let ask = |cmd: &str| {
        json!({ "tool_calls": [{ "name": "bash", "arguments": {
            "command": cmd, "sandbox_permissions": "all", "justification": "test" } }] })
    };
    let init = r#"local n = 0
mare.on("tool/approval", function()
  n = n + 1
  if n == 1 then return { decision = "deny", unavailable = true, reason = "nobody here" } end
  return { decision = "deny", abort = true, reason = "stop the turn" }
end)
"#;
    let (code, s, err) = headless_run_with(
        json!([ask("touch one"), ask("touch two"), { "text": "never reached" }]),
        &["--permission", "read-only", "go"],
        init,
    );
    assert_eq!(
        (code, s["exit_code"].as_i64(), s["reason"].as_str()),
        (Some(3), Some(3), Some("approval_unavailable")),
        "{s}\n{err}"
    );
    assert_eq!(s["error"], "an approval was needed and nobody could answer (denied)", "{s}");
    assert!(err.contains("mare: 1 approval was needed and nobody could answer (denied)"), "{err}");
    assert!(err.contains("mare:   denied bash: touch one (nobody here)"), "{err}");
    assert!(err.contains("mare: an approval was needed and nobody could answer (denied)"), "{err}");
}

/// `mare doctor` lists a session's half-written last entry (a crash mid-write) as a warning and a
/// damaged line in the middle as a failure (SPEC §3.6 part four).
#[test]
fn doctor_reports_torn_and_damaged_session_files() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("state/sessions/project");
    std::fs::create_dir_all(&dir).unwrap();
    let header = r#"{"type":"session","version":2,"id":"s1","cwd":"/x"}"#;
    std::fs::write(dir.join("torn.jsonl"), format!("{header}\n{{\"type\":\"mess")).unwrap();
    std::fs::write(dir.join("bad.jsonl"), format!("{header}\nnot json\n")).unwrap();
    let out = Command::new(mare_bin())
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report.as_array().or(report["checks"].as_array()).unwrap_or_else(|| panic!("{text}"));
    let check = |name: &str| checks.iter().find(|c| c["name"] == name).cloned();
    let torn = check("session torn writes").expect("torn tail reported");
    assert!(torn["warn"] == true && torn["detail"].as_str().unwrap().contains("torn.jsonl"), "{torn}");
    let files = check("session files").unwrap();
    assert!(files["ok"] == false && files["detail"].as_str().unwrap().contains("bad.jsonl"), "{files}");
}

/// `mare doctor` reports the session index (SPEC §6.7): an unusable file is set aside and
/// rebuilt from the session files, then it is ok, with as many rows as session files.
#[test]
fn doctor_reports_the_session_index_state() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("state/sessions");
    for id in ["s1", "s2"] {
        let dir = sessions.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        let header = json!({"type":"session","version":2,"id":id,"cwd":"/x"});
        std::fs::write(dir.join(format!("{id}.jsonl")), format!("{header}\n")).unwrap();
    }
    std::fs::write(sessions.join("index.sqlite"), "not a database, just some text long enough").unwrap();
    let legacy = home.path().join("data/sessions/index.jsonl");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, "{\"id\":\"s1\",\"seq\":1}\n").unwrap();
    let index_check = || {
        let out = Command::new(mare_bin())
            .args(["doctor", "--json"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let checks = report.as_array().or(report["checks"].as_array()).cloned().unwrap_or_default();
        checks.into_iter().find(|c| c["name"] == "session index").unwrap_or_else(|| panic!("{text}"))
    };
    let first = index_check();
    let detail = first["detail"].as_str().unwrap();
    assert!(first["ok"] == false && first["warn"] == true && detail.starts_with("rebuilt"), "{first}");
    assert!(detail.contains("2 rows, 2 session files"), "{first}");
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "{\"id\":\"s1\",\"seq\":1}\n");
    assert!(!legacy.with_extension("jsonl.migrated").exists());
    let second = index_check();
    assert!(second["ok"] == true && second["detail"].as_str().unwrap().starts_with("ok: 2 rows"), "{second}");
}

/// `mare doctor --fix` only creates missing directories and tightens permissions (SPEC §5.1).
/// Windows: DACLs (`mare_shared::private`) — auth.json inherits a MARE_HOME open to everyone.
#[test]
fn doctor_fix_creates_directories_and_tightens_permissions() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(home.path());
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let auth = config.join("auth.json");
    std::fs::write(&auth, "{}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let doctor = |fix: bool| {
        let mut c = Command::new(mare_bin());
        c.arg("doctor").env("MARE_HOME", home.path()).current_dir(home.path()).stdin(Stdio::null());
        if fix {
            c.arg("--fix");
        }
        String::from_utf8_lossy(&c.output().unwrap().stdout).to_string()
    };
    let before = doctor(false);
    // the Windows wording names users, not mode bits
    let loose = if cfg!(windows) { "readable by other users" } else { "readable by group/others" };
    assert!(before.contains(loose) && before.contains("auth.json"), "{before}");
    let _ = doctor(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&auth).unwrap().permissions().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert_eq!(mare_shared::private::check(&auth), Ok(()));
    let after = doctor(false);
    assert!(after.contains("credentials and sessions are private"), "{after}");
    assert!(!after.contains("directories") || !after.contains("missing:"), "{after}");
}

/// RPC `prompt` with a `requestId` is idempotent per session (SPEC §5.8): a repeat returns the
/// original turn, the same id with different content is refused.
#[test]
fn prompt_request_ids_are_idempotent() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    assert_eq!(conflict["error"]["code"], -32003, "{conflict}");
    // a new id starts a new turn
    let other = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r2" }), |_| json!(null));
    assert_ne!(other["result"]["turnId"], turn, "{other}");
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
    let mut child = Command::new(mare_bin())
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
    })
  end,
}"#,
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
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

#[test]
fn rpc_approval_waits_and_abort_cancels_by_request_id() {
    use std::io::{BufRead, Write};
    use std::time::Duration;
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([
        {"tool_calls": [{"name":"bash", "arguments":{"command":"touch should-not-run", "sandbox_permissions":"all", "justification":"test"}}]},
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
    let output = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if tx.send(serde_json::from_str::<Value>(&line).unwrap()).is_err() {
                break;
            }
        }
    });
    let send = |input: &mut std::process::ChildStdin, msg: Value| {
        writeln!(input, "{msg}").unwrap();
        input.flush().unwrap();
    };
    let next = || rx.recv_timeout(Duration::from_secs(10)).expect("RPC response timed out");
    send(
        &mut input,
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"capabilities":{"approvals":true}, "callbackTimeoutMs":30}}),
    );
    while next()["id"] != 1 {}
    send(&mut input, json!({"jsonrpc":"2.0", "id":2, "method":"prompt", "params":{"text":"go"}}));
    let ask = loop {
        let m = next();
        if m["method"] == "approval.request" {
            break m;
        }
    };
    std::thread::sleep(Duration::from_millis(150));
    send(&mut input, json!({"jsonrpc":"2.0", "id":3, "method":"abort", "params":{}}));
    let mut cancelled = false;
    let mut aborted = false;
    let mut ended = false;
    while !(cancelled && aborted) {
        let m = next();
        ended |= m["method"] == "event" && m["params"]["type"] == "agent/end";
        if m["method"] == "$/cancelRequest" {
            assert_eq!(m["params"]["id"], ask["id"]);
            cancelled = true;
        }
        if m["id"] == 3 {
            aborted = true;
        }
    }
    send(&mut input, json!({"jsonrpc":"2.0", "id":ask["id"], "result":{"decision":"allow"}}));
    while !ended {
        let m = next();
        ended = m["method"] == "event" && m["params"]["type"] == "agent/end";
    }
    send(&mut input, json!({"jsonrpc":"2.0", "id":4, "method":"shutdown", "params":{}}));
    let _ = child.wait();
    assert!(!home.path().join("should-not-run").exists(), "late approval must not execute the command");
}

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

#[test]
fn rpc_explicit_approval_deadline_cancels_the_request() {
    use std::io::{BufRead, Write};
    use std::time::Duration;
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([
        {"tool_calls": [{"name":"bash", "arguments":{"command":"touch should-not-run", "sandbox_permissions":"all", "justification":"test"}}]},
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
    let output = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if tx.send(serde_json::from_str::<Value>(&line).unwrap()).is_err() {
                break;
            }
        }
    });
    let send = |input: &mut std::process::ChildStdin, msg: Value| {
        writeln!(input, "{msg}").unwrap();
        input.flush().unwrap();
    };
    let next = |stage: &str| {
        rx.recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("RPC response timed out while waiting for {stage}: {error:?}"))
    };
    send(
        &mut input,
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"capabilities":{"approvals":true}, "approvalTimeoutMs":40}}),
    );
    while next("initialize response")["id"] != 1 {}
    send(&mut input, json!({"jsonrpc":"2.0", "id":2, "method":"prompt", "params":{"text":"go"}}));
    let ask = loop {
        let m = next("approval.request");
        if m["method"] == "approval.request" {
            break m;
        }
    };
    let cancel = loop {
        let m = next("$/cancelRequest");
        if m["method"] == "$/cancelRequest" {
            break m;
        }
    };
    assert_eq!(cancel["params"]["id"], ask["id"]);
    send(&mut input, json!({"jsonrpc":"2.0", "id":ask["id"], "result":{"decision":"allow"}}));
    loop {
        let m = next("agent/end after late approval response");
        if m["method"] == "event" && m["params"]["type"] == "agent/end" {
            break;
        }
    }
    send(&mut input, json!({"jsonrpc":"2.0", "id":3, "method":"shutdown", "params":{}}));
    let _ = child.wait();
    assert!(!home.path().join("should-not-run").exists());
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

#[test]

fn rpc_independent_approval_policy_precedes_host_and_can_switch() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("approval-policy.json");
    std::fs::write(
        &script,
        json!([
            {"tool_calls":[{"name":"write","arguments":{"path":"blocked.txt","content":"blocked"}}]},
            {"text":"first done"},
            {"tool_calls":[{"name":"write","arguments":{"path":"allowed.txt","content":"allowed"}}]},
            {"text":"second done"}
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args([
            "--rpc",
            "--permission",
            "read-only",
            "--approval-policy",
            "never",
            "--model",
            "faux/echo",
            "--no-session",
        ])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({"capabilities":{"approvals":true}}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let options = rpc.call("options.get", json!({"keys":["approval_policy"]}), |_| panic!("unexpected callback"));
    assert_eq!(options["result"]["approval_policy"], "never", "{options}");
    let first = rpc.call("prompt", json!({"text":"first","wait":true}), |_| panic!("never must not call host"));
    assert!(first.get("error").is_none(), "{first}");
    assert!(!home.path().join("blocked.txt").exists());
    let set = rpc.call("options.set", json!({"values":{"approval_policy":"ask"}}), |_| panic!("unexpected callback"));
    assert!(set.get("error").is_none(), "{set}");
    let mut approvals = 0;
    let second = rpc.call("prompt", json!({"text":"second","wait":true}), |request| {
        assert_eq!(request["method"], "approval.request", "{request}");
        approvals += 1;
        json!({"decision":"allow"})
    });
    assert!(second.get("error").is_none(), "{second}");
    assert_eq!(approvals, 1);
    assert_eq!(std::fs::read_to_string(home.path().join("allowed.txt")).unwrap(), "allowed");
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn rpc_options_set_obeys_soft_registry_and_rejects_invalid_approval_policy() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_LOG", "warn")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| panic!("unexpected callback"));
    assert!(init.get("error").is_none(), "{init}");
    let soft = rpc.call(
        "options.set",
        json!({"values": {"reduce_motion": "oops", "modle": "x"}}),
        |_| panic!("unexpected callback"),
    );
    assert!(soft.get("error").is_none(), "soft warnings should not fail options.set: {soft}");
    let got = rpc.call("options.get", json!({"keys": ["reduce_motion", "modle"]}), |_| panic!("unexpected callback"));
    assert_eq!(got["result"]["reduce_motion"], "oops", "{got}");
    assert_eq!(got["result"]["modle"], "x", "{got}");
    let bad_policy = rpc.call(
        "options.set",
        json!({"values": {"approval_policy": 42}}),
        |_| panic!("unexpected callback"),
    );
    assert!(bad_policy.get("error").is_some(), "{bad_policy}");
    let policy = rpc.call("options.get", json!({"keys": ["approval_policy"]}), |_| panic!("unexpected callback"));
    assert_eq!(policy["result"]["approval_policy"], "ask", "{policy}");
    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    assert!(log.contains("option `reduce_motion` expects a boolean, got string"), "{log}");
    assert!(log.contains("unknown option `modle` — did you mean `model`?"), "{log}");
}

#[test]
fn headless_never_is_a_deterministic_refusal_with_normal_completion() {
    let (code, settled) = headless_run(
        json!([
            {"tool_calls":[{"name":"write","arguments":{"path":"blocked.txt","content":"blocked"}}]},
            {"text":"reported refusal"}
        ]),
        &["--permission", "read-only", "--approval-policy", "never", "go"],
    );
    assert_eq!(code, Some(0), "{settled}");
    assert_eq!(settled["reason"], "completed", "{settled}");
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

#[test]

fn rpc_wildcard_reports_unencodable_internal_event_as_incomplete() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "not a successful stream" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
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
    c.call("events.subscribe", json!({"include":["*"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    loop {
        let line = c.read();
        assert_ne!(
            line.get("id").and_then(Value::as_u64),
            Some(prompt),
            "prompt succeeded despite incomplete stream: {line}"
        );
        if line["method"] == "stream.failed" {
            assert!(line["params"]["error"].as_str().unwrap().contains("incomplete"));
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_prompt_response_follows_its_selected_terminal_event() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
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
    c.call("events.subscribe", json!({"include":["agent/end"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    let mut ended = false;
    loop {
        let line = c.read();
        if line["method"] == "event" && line["params"]["type"] == "agent/end" {
            ended = true;
        }
        if line.get("id").and_then(Value::as_u64) == Some(prompt) {
            assert!(ended, "response preceded the selected agent/end event: {line}");
            assert!(line.get("result").is_some(), "{line}");
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn rpc_invalid_builtin_event_fails_the_stream() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("bad_event.lua"),
        r#"return {name="bad_event", apply=function(ctx)
        ctx:on("request/prepare", function() ctx:emit("agent/start", {text="missing turn id"}) end)
    end}"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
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
    c.call("events.subscribe", json!({"include":["agent/start"]}), |_| json!(null));
    let prompt = c.request("prompt", json!({"text":"go", "wait":true}));
    loop {
        let line = c.read();
        assert_ne!(line.get("id").and_then(Value::as_u64), Some(prompt), "invalid event did not fail: {line}");
        if line["method"] == "stream.failed" {
            break;
        }
    }
    drop(c);
    let _ = child.wait();
}

#[test]
fn headless_invalid_builtin_event_reports_failure() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("bad_event.lua"),
        r#"return {name="bad_event", apply=function(ctx)
        ctx:on("request/prepare", function() ctx:emit("agent/start", {text="missing turn id"}) end)
    end}"#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
    let out = Command::new(mare_bin())
        .args(["--json", "--model", "faux/echo", "--no-session", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let lines: Vec<Value> =
        String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines[0]["type"], "session");
    assert!(lines.iter().any(|line| line["type"] == "turn.failed"));
    assert_eq!(lines.last().unwrap()["type"], "settled");
    assert_ne!(lines.last().unwrap()["data"]["exit_code"], 0);
}

#[test]
fn headless_plugin_events_cannot_impersonate_lifecycle_records() {
    for (name, selection) in
        [("session", "session"), ("turn.failed", "turn.failed"), ("settled", "sett*"), ("lagged", "lagged")]
    {
        let home = tempfile::tempdir().unwrap();
        let plugins = home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("collision.lua"),
            format!(
                r#"return {{name="collision", apply=function(ctx)
                  ctx:on("request/prepare", function()
                    ctx:emit("example/event", {{ value = "kept" }})
                    ctx:emit("{name}", {{ value = "impostor" }})
                  end)
                end}}"#
            ),
        )
        .unwrap();
        let script = home.path().join("script.json");
        std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();
        let set = format!("public_events={}", json!(["example/event", selection]));
        let out = Command::new(mare_bin())
            .args(["--json", "--model", "faux/echo", "--no-session", "--set", &set, "go"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name}");
        let lines: Vec<Value> =
            String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines[0]["type"], "session", "{name}: {lines:?}");
        assert!(lines.iter().any(|line| line["type"] == "example/event" && line["data"]["value"] == "kept"));
        assert!(!lines.iter().any(|line| line["data"]["value"] == "impostor"));
        assert_eq!(lines.iter().filter(|line| line["type"] == "session").count(), 1);
        assert_eq!(lines.iter().filter(|line| line["type"] == "turn.failed").count(), 1);
        assert_eq!(lines.iter().filter(|line| line["type"] == "settled").count(), 1);
        assert_eq!(lines.last().unwrap()["type"], "settled");
        assert_ne!(lines.last().unwrap()["data"]["exit_code"], 0);
    }
}

/// Observe real kernel pipe backpressure before sending any signal. The reader stays open
/// throughout: signal escalation, rather than an EPIPE, must release the blocked process.
#[cfg(target_os = "linux")]
fn signal_after_stdout_is_already_blocked(second: bool) {
    use std::io::BufRead;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "done" }]).to_string()).unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("fill-output.lua"),
        r#"return {
        name = "fill-output", apply = function(ctx)
            ctx:on("agent/start", function()
                ctx:emit("agent/notice", { level = "info", text = string.rep("blocked-output", 32768) })
            end)
        end,
    }"#,
    )
    .unwrap();
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // Retain a writer solely to inspect kernel POLLOUT readiness; no bytes are written by it.
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let mut child = Command::new(mare_bin())
        .args(["-p", "--json", "--model", "faux/echo", "--no-session", "--yolo", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(writer.try_clone().unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(reader);
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["type"], "session");
    let fd = output.get_ref().as_raw_fd();
    let capacity = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
    assert!(capacity > 0);
    let ready = Instant::now() + Duration::from_secs(20);
    loop {
        let mut buffered: libc::c_int = 0;
        assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut buffered) }, 0);
        // The next JSON record is much larger than the pipe. Once the kernel pipe is full,
        // write_line cannot return or poll the async signal future until this reader drains.
        // This observes backpressure without ptrace access (disabled by CLI hardening).
        let mut writable = libc::pollfd { fd: writer.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        assert!(unsafe { libc::poll(&mut writable, 1, 0) } >= 0);
        // Linux may have no writable pipe slots while a partial page leaves FIONREAD
        // below F_GETPIPE_SZ. POLLOUT observes the actual kernel admission condition.
        if buffered > 0 && writable.revents & libc::POLLOUT == 0 {
            break;
        }
        if Instant::now() >= ready || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("headless did not fill the stdout pipe: {buffered}/{capacity}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let sent = Instant::now();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    if second {
        // The first callback must have run before a second signal can be delivered; the
        // native signal counter is set synchronously in that callback, even while Lua is stuck.
        // A different signal avoids POSIX coalescing two identical pending standard signals.
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
    }
    let limit = if second { Duration::from_secs(2) } else { Duration::from_secs(7) };
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if sent.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("signal did not terminate a headless process whose stdout was already blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(matches!(status.code(), Some(130 | 143)), "native signal exit: {status}");
    if !second {
        assert_eq!(status.code(), Some(130), "the first SIGINT deadline preserves exit code130");
        assert!(sent.elapsed() >= Duration::from_secs(4), "first signal should allow the graceful deadline");
    }
    drop(writer);
    drop(output);
}

#[cfg(target_os = "linux")]
#[test]
fn first_signal_starts_shutdown_deadline_when_stdout_is_already_blocked() {
    signal_after_stdout_is_already_blocked(false);
}

#[cfg(target_os = "linux")]
#[test]
fn second_signal_exits_when_stdout_was_blocked_before_the_first_signal() {
    signal_after_stdout_is_already_blocked(true);
}

/// A graceful RPC signal path requests code zero. If its shutdown hook blocks the
/// runtime, the native deadline must mark the forced/truncated exit as a failure.
#[cfg(unix)]
#[test]
fn rpc_forced_shutdown_deadline_cannot_report_success() {
    use std::time::{Duration, Instant};
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    let started = home.path().join("shutdown-started");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("block-shutdown.lua"),
        format!(
            r#"return {{
        name = "block-shutdown", apply = function(ctx)
            ctx:on("app/shutdown", function()
                local file = assert(io.open({started:?}, "w"))
                file:write("started"); file:close()
                io.write(string.rep("blocked shutdown output", 1024 * 1024))
                io.flush()
            end)
        end,
    }}"#
        ),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session", "--yolo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let ready = rpc.call("initialize", json!({"protocolVersion":"2.0"}), |_| json!(null));
    assert_eq!(ready["result"]["protocolVersion"], "2.0", "{ready}");
    let signaled = Instant::now();
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if signaled.elapsed() >= Duration::from_secs(7) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("RPC shutdown exceeded the native five-second deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Hold both transport handles through process exit; neither EOF nor EPIPE may be
    // responsible for releasing the shutdown hook's blocked write.
    assert!(started.exists(), "RPC must enter the graceful shutdown hook before forcing exit");
    assert!(signaled.elapsed() >= Duration::from_secs(4), "must exercise the native deadline");
    assert_eq!(status.code(), Some(1), "forced zero-code drain must fail: {status}");
    drop(rpc);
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

#[test]
fn rpc_host_tool_call_id_matches_approval_and_terminal_event() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("host-tool-callid.json");
    std::fs::write(
        &script,
        json!([
            {"tool_calls":[{"id":"model-call-xyz","name":"host_echo","arguments":{"msg":"hi"}}]},
            {"text":"done"}
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--approval-policy", "ask", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call(
        "initialize",
        json!({"capabilities": {"tools": true, "approvals": true, "hooks": true}}),
        |_| panic!("unexpected callback"),
    );
    assert!(init.get("error").is_none(), "{init}");
    let reg = rpc.call(
        "tools.register",
        json!({"tools": [{"name": "host_echo", "description": "echo", "parameters": {"type": "object"}}]}),
        |_| panic!("unexpected callback"),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let sub = rpc.call(
        "hooks.subscribe",
        json!({"hooks": [{"event": "tool/before", "mode": "policy"}]}),
        |_| panic!("unexpected callback"),
    );
    assert!(sub.get("error").is_none(), "{sub}");
    let rid = rpc.request("prompt", json!({"text":"go","wait":true}));
    let mut approval_call_id = None;
    let mut tool_call_id = None;
    let mut tool_transport_id = None;
    let mut terminal_call_id = None;
    loop {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event") {
            let p = &m["params"];
            if p.get("type").and_then(|v| v.as_str()) == Some("agent/tool-result") {
                terminal_call_id = p["data"]["call"]["id"].as_str().map(str::to_string);
            }
            continue;
        }
        if let Some(method) = m.get("method").and_then(|v| v.as_str()) {
            let Some(cid) = m.get("id").cloned() else {
                continue;
            };
            let result = match method {
                "hook.call" => json!({"value": {"decision": "ask", "reason": "needs approval"}}),
                "approval.request" => {
                    approval_call_id = m["params"]["callId"].as_str().map(str::to_string);
                    json!({"decision": "allow"})
                }
                "tool.call" => {
                    tool_call_id = m["params"]["callId"].as_str().map(str::to_string);
                    tool_transport_id = m.get("id").cloned();
                    json!({"content": "from-host"})
                }
                other => panic!("unexpected callback {other}: {m}"),
            };
            rpc.send(json!({"jsonrpc": "2.0", "id": cid, "result": result}));
            continue;
        }
        if m["id"] == rid {
            assert!(m.get("error").is_none(), "{m}");
            break;
        }
    }
    let approval_id = approval_call_id.expect("approval.request callId");
    let call_id = tool_call_id.expect("tool.call callId");
    let event_id = terminal_call_id.expect("agent/tool-result call.id");
    assert!(!call_id.is_empty());
    assert_eq!(approval_id, call_id, "approval.request and tool.call callId must match");
    assert_eq!(event_id, call_id, "agent/tool-result call.id and tool.call callId must match");
    let tid = tool_transport_id.expect("JSON-RPC request id on tool.call");
    assert_ne!(tid, json!(call_id), "JSON-RPC transport id should be distinct from callId");
    assert_ne!(call_id, "call-3");
    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
