//! Real process regressions for rpc.
use super::*;

#[cfg(unix)]
#[test]
fn rpc_python_client_end_to_end() {
    python_helper("rpc_client.py");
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
    let next = |stage: &str, timeout: Duration| {
        rx.recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("RPC response timed out while waiting for {stage}: {error:?}"))
    };
    send(
        &mut input,
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"capabilities":{"approvals":true}, "callbackTimeoutMs":30}}),
    );
    while next("initialize response", Duration::from_secs(30))["id"] != 1 {}
    send(&mut input, json!({"jsonrpc":"2.0", "id":2, "method":"prompt", "params":{"text":"go"}}));
    let ask = loop {
        let m = next("approval.request", Duration::from_secs(10));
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
        let m = next("$/cancelRequest and abort response", Duration::from_secs(10));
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
        let m = next("agent/end after late approval response", Duration::from_secs(10));
        ended = m["method"] == "event" && m["params"]["type"] == "agent/end";
    }
    send(&mut input, json!({"jsonrpc":"2.0", "id":4, "method":"shutdown", "params":{}}));
    let _ = child.wait();
    assert!(!home.path().join("should-not-run").exists(), "late approval must not execute the command");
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
    let next = |stage: &str, timeout: Duration| {
        rx.recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("RPC response timed out while waiting for {stage}: {error:?}"))
    };
    send(
        &mut input,
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"capabilities":{"approvals":true}, "approvalTimeoutMs":40}}),
    );
    while next("initialize response", Duration::from_secs(30))["id"] != 1 {}
    send(&mut input, json!({"jsonrpc":"2.0", "id":2, "method":"prompt", "params":{"text":"go"}}));
    let ask = loop {
        let m = next("approval.request", Duration::from_secs(10));
        if m["method"] == "approval.request" {
            break m;
        }
    };
    let cancel = loop {
        let m = next("$/cancelRequest", Duration::from_secs(10));
        if m["method"] == "$/cancelRequest" {
            break m;
        }
    };
    assert_eq!(cancel["params"]["id"], ask["id"]);
    send(&mut input, json!({"jsonrpc":"2.0", "id":ask["id"], "result":{"decision":"allow"}}));
    loop {
        let m = next("agent/end after late approval response", Duration::from_secs(10));
        if m["method"] == "event" && m["params"]["type"] == "agent/end" {
            break;
        }
    }
    send(&mut input, json!({"jsonrpc":"2.0", "id":3, "method":"shutdown", "params":{}}));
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
    let soft = rpc.call("options.set", json!({"values": {"reduce_motion": "oops", "modle": "x"}}), |_| {
        panic!("unexpected callback")
    });
    assert!(soft.get("error").is_none(), "soft warnings should not fail options.set: {soft}");
    let got = rpc.call("options.get", json!({"keys": ["reduce_motion", "modle"]}), |_| panic!("unexpected callback"));
    assert_eq!(got["result"]["reduce_motion"], "oops", "{got}");
    assert_eq!(got["result"]["modle"], "x", "{got}");
    let bad_policy =
        rpc.call("options.set", json!({"values": {"approval_policy": 42}}), |_| panic!("unexpected callback"));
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
    let init =
        rpc.call("initialize", json!({"capabilities": {"tools": true, "approvals": true, "hooks": true}}), |_| {
            panic!("unexpected callback")
        });
    assert!(init.get("error").is_none(), "{init}");
    let reg = rpc.call(
        "tools.register",
        json!({"tools": [{"name": "host_echo", "description": "echo", "parameters": {"type": "object"}}]}),
        |_| panic!("unexpected callback"),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let sub = rpc.call("hooks.subscribe", json!({"hooks": [{"event": "tool/before", "mode": "policy"}]}), |_| {
        panic!("unexpected callback")
    });
    assert!(sub.get("error").is_none(), "{sub}");
    let rid = rpc.request("prompt", json!({"text":"go","wait":true}));
    let mut approval_call_id = None;
    let mut tool_call_id = None;
    let mut tool_idempotency_key = None;
    let mut tool_cwd = None;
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
                    tool_idempotency_key = m["params"]["idempotencyKey"].as_str().map(str::to_string);
                    tool_cwd = m["params"]["cwd"].as_str().map(str::to_string);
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
    assert_eq!(tool_idempotency_key.as_deref(), Some(call_id.as_str()), "tool.call idempotencyKey must match callId");
    let expected_cwd = dunce::canonicalize(home.path()).unwrap_or_else(|_| home.path().to_path_buf());
    let actual_cwd = std::path::PathBuf::from(tool_cwd.expect("tool.call cwd"));
    let actual_cwd = dunce::canonicalize(&actual_cwd).unwrap_or(actual_cwd);
    assert_eq!(actual_cwd, expected_cwd, "tool.call cwd must match session cwd");
    let tid = tool_transport_id.expect("JSON-RPC request id on tool.call");
    assert_ne!(tid, json!(call_id), "JSON-RPC transport id should be distinct from callId");
    assert_ne!(call_id, "call-3");
    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

fn recv_until<R: std::io::BufRead, W: std::io::Write>(
    rpc: &mut LineRpc<R, W>,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    loop {
        let m = rpc.read();
        if pred(&m) {
            return m;
        }
    }
}

#[test]
fn rpc_commands_register_list_invoke_cancel_and_unregister() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "ok" }]).to_string()).unwrap();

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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    // Without capabilities.commands, commands.register must be rejected.
    let init_no_cap = rpc.call("initialize", json!({ "protocolVersion": "2.0" }), |_| json!(null));
    assert!(init_no_cap.get("error").is_none(), "{init_no_cap}");
    let denied =
        rpc.call("commands.register", json!({ "name": "hostcmd", "description": "host command" }), |_| json!(null));
    assert!(denied.get("error").is_some(), "expected capability error: {denied}");

    // Re-initialize with capabilities.commands = true.
    let init =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "commands": true } }), |_| {
            json!(null)
        });
    assert!(init.get("error").is_none(), "{init}");
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["commands.register", "commands.list", "commands.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities.methods");
    }

    let reg = rpc.call(
        "commands.register",
        json!({ "name": "hostcmd", "description": "host command", "availability": ["always"] }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let reg_id = reg["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(reg["result"]["name"], "hostcmd");

    // Duplicate registration without replace=true must fail.
    let dup = rpc.call("commands.register", json!({ "name": "hostcmd" }), |_| json!(null));
    assert!(dup.get("error").is_some(), "duplicate without replace must fail: {dup}");

    // commands.list includes the registered command.
    let list = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(list.get("error").is_none(), "{list}");
    assert!(
        list["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd"),
        "commands.list missing hostcmd: {list}"
    );

    // command.run invokes command.call on the host.
    let mut called_args = None;
    let mut called_reg_id = None;
    let run = rpc.call("command.run", json!({ "text": "/hostcmd hello world" }), |cb| {
        assert_eq!(cb["method"], "command.call", "{cb}");
        called_args = cb["params"]["args"].as_str().map(str::to_string);
        called_reg_id = cb["params"]["registrationId"].as_str().map(str::to_string);
        json!({ "ok": true })
    });
    assert!(run.get("error").is_none(), "{run}");
    assert_eq!(called_args.as_deref(), Some("hello world"));
    assert_eq!(called_reg_id.as_deref(), Some(reg_id.as_str()));

    // In-flight command.call is cancelled ($/cancelRequest) when commands.unregister is called.
    let run_id = json!(rpc.request("command.run", json!({ "text": "/hostcmd slow" })));
    let cb = recv_until(&mut rpc, |m| m.get("method").and_then(|v| v.as_str()) == Some("command.call"));
    let cb_id = cb["id"].clone();
    let unreg_id = json!(rpc.request("commands.unregister", json!({ "id": reg_id })));
    let mut unreg_resp = None;
    let mut cancel_seen = false;
    let mut run_done = false;
    while unreg_resp.is_none() || !cancel_seen || !run_done {
        let m = rpc.read();
        if m["id"] == unreg_id {
            unreg_resp = Some(m);
        } else if m["id"] == run_id {
            run_done = true;
        } else if m.get("method").and_then(|v| v.as_str()) == Some("$/cancelRequest") && m["params"]["id"] == cb_id {
            cancel_seen = true;
        }
    }
    let unreg = unreg_resp.unwrap();
    assert_eq!(unreg["result"]["removed"], true, "{unreg}");

    // Second unregister returns removed=false, and commands.list no longer has hostcmd.
    let unreg2 = rpc.call("commands.unregister", json!({ "id": reg_id }), |_| json!(null));
    assert_eq!(unreg2["result"]["removed"], false, "{unreg2}");
    let list2 = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(
        !list2["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd"),
        "hostcmd should be removed: {list2}"
    );

    // Re-register and verify withdrawing capability via re-initialize cleans it up.
    let reg2 = rpc.call("commands.register", json!({ "name": "hostcmd2" }), |_| json!(null));
    assert!(reg2.get("error").is_none(), "{reg2}");
    let reinit =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "commands": false } }), |_| {
            json!(null)
        });
    assert!(reinit.get("error").is_none(), "{reinit}");
    let list3 = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(
        !list3["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd2"),
        "hostcmd2 should be withdrawn when commands capability is withdrawn: {list3}"
    );

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn rpc_providers_register_stream_cancel_and_unregister() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "faux fallback" }]).to_string()).unwrap();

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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "providers": true } }), |_| {
            json!(null)
        });
    assert!(init.get("error").is_none(), "{init}");
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["providers.register", "providers.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities.methods");
    }

    let reg = rpc.call(
        "providers.register",
        json!({
            "name": "hostprov",
            "defaultModel": "m1",
            "models": [{ "id": "m1", "name": "Host Model 1", "contextWindow": 128000, "maxOutput": 4096 }]
        }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let reg_id = reg["result"]["id"].as_str().unwrap().to_string();

    let models = rpc.call("models.list", json!({}), |_| json!(null));
    assert!(
        models["result"]["models"].as_array().unwrap().iter().any(|m| m["ref"] == "hostprov/m1"),
        "models.list missing hostprov/m1: {models}"
    );

    let set_model = rpc.call("options.set", json!({ "values": { "model": "hostprov/m1" } }), |_| json!(null));
    assert!(set_model.get("error").is_none(), "{set_model}");

    let sub = rpc.call("events.subscribe", json!({}), |_| json!(null));
    assert!(sub.get("error").is_none(), "{sub}");

    // Streaming prompt: host sends provider.stream_delta chunks then returns final assistant message.
    let prompt_id = json!(rpc.request("prompt", json!({ "text": "say hi", "wait": true })));
    let mut deltas = Vec::new();
    let mut stream_cb_seen = false;
    let prompt_resp;
    loop {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event")
            && m["params"]["type"] == "agent/stream"
            && m["params"]["data"]["type"] == "text_delta"
        {
            if let Some(d) = m["params"]["data"]["delta"].as_str() {
                deltas.push(d.to_string());
            }
            continue;
        }
        if m.get("method").and_then(|v| v.as_str()) == Some("provider.stream") {
            stream_cb_seen = true;
            assert_eq!(m["params"]["registrationId"], reg_id);
            assert_eq!(m["params"]["provider"], "hostprov");
            let stream_id = m["params"]["streamId"].as_str().unwrap().to_string();
            rpc.send(json!({
                "jsonrpc": "2.0",
                "method": "provider.stream_delta",
                "params": { "streamId": stream_id, "event": { "type": "text_delta", "delta": "Hello, " } }
            }));
            rpc.send(json!({
                "jsonrpc": "2.0",
                "method": "provider.stream_delta",
                "params": { "streamId": stream_id, "event": { "type": "text_delta", "delta": "world!" } }
            }));
            rpc.send(json!({
                "jsonrpc": "2.0",
                "id": m["id"],
                "result": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "Hello, world!" }],
                    "stopReason": "stop",
                    "usage": { "input": 5, "output": 2 }
                }
            }));
            continue;
        }
        if m["id"] == prompt_id {
            prompt_resp = m;
            break;
        }
    }
    assert!(stream_cb_seen);
    assert!(prompt_resp.get("error").is_none(), "{prompt_resp}");
    assert_eq!(prompt_resp["result"]["result"]["text"], "Hello, world!", "{prompt_resp}");
    assert_eq!(deltas, vec!["Hello, ", "world!"], "streamed deltas must arrive in order");

    // In-flight provider.stream cancellation via abort sends $/cancelRequest.
    let p2_id = json!(rpc.request("prompt", json!({ "text": "slow stream", "wait": true })));
    let cb2 = recv_until(&mut rpc, |m| m.get("method").and_then(|v| v.as_str()) == Some("provider.stream"));
    let cb2_id = cb2["id"].clone();
    let abort_id = json!(rpc.request("abort", json!({})));
    let mut cancel_seen = false;
    let mut abort_done = false;
    let mut p2_done = false;
    while !cancel_seen || !abort_done || !p2_done {
        let m = rpc.read();
        if m["id"] == abort_id {
            abort_done = true;
        } else if m["id"] == p2_id {
            p2_done = true;
        } else if m.get("method").and_then(|v| v.as_str()) == Some("$/cancelRequest") && m["params"]["id"] == cb2_id {
            cancel_seen = true;
        }
    }

    // Unregister removes the provider and its models.
    let unreg = rpc.call("providers.unregister", json!({ "id": reg_id }), |_| json!(null));
    assert_eq!(unreg["result"]["removed"], true, "{unreg}");
    let models_after = rpc.call("models.list", json!({}), |_| json!(null));
    assert!(
        !models_after["result"]["models"].as_array().unwrap().iter().any(|m| m["ref"] == "hostprov/m1"),
        "hostprov/m1 should be removed after unregister: {models_after}"
    );

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn rpc_agent_spawn_list_wait_and_child_events() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "child-ok" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in [
        "agent.spawn",
        "agent.list",
        "agent.get",
        "agent.wait",
        "agent.steer",
        "agent.cancel",
        "jobs.list",
        "jobs.read",
        "jobs.background",
        "jobs.kill",
    ] {
        assert!(methods.iter().any(|v| v.as_str() == Some(m)), "missing {m} in {methods:?}");
    }
    let sub = rpc.call("events.subscribe", json!({ "include": ["agent/child-*"] }), |_| json!(null));
    assert!(sub.get("error").is_none(), "{sub}");

    let mut events = Vec::new();
    let spawn_req =
        rpc.request("agent.spawn", json!({ "prompt": "do work", "name": "worker-1", "runId": "run-c12", "seq": 1 }));
    let mut spawned = json!(null);
    loop {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event") {
            events.push(m["params"].clone());
            continue;
        }
        if m["id"] == spawn_req {
            spawned = m;
            break;
        }
    }
    assert!(spawned.get("error").is_none(), "{spawned}");
    while !events.iter().any(|e| e["type"] == "agent/child-start") {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event") {
            events.push(m["params"].clone());
        }
    }
    let id = spawned["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(spawned["result"]["name"], "worker-1");
    assert_eq!(spawned["result"]["runId"], "run-c12");
    assert!(spawned["result"]["parentSession"].is_string(), "{spawned}");
    assert!(spawned["result"]["childSessionId"].is_string(), "{spawned}");

    let dup = rpc.call("agent.spawn", json!({ "prompt": "dup", "name": "worker-1" }), |_| json!(null));
    assert!(dup.get("error").is_some(), "duplicate name should fail: {dup}");

    let listed = rpc.call("agent.list", json!({}), |_| json!(null));
    let agents = listed["result"]["agents"].as_array().unwrap();
    assert!(agents.iter().any(|a| a["id"] == id && a["name"] == "worker-1"), "{listed}");

    let got = rpc.call("agent.get", json!({ "id": "worker-1" }), |_| json!(null));
    assert_eq!(got["result"]["id"], id, "{got}");

    let wait_req = rpc.request("agent.wait", json!({ "id": id }));
    let mut wait_res = json!(null);
    loop {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event") {
            events.push(m["params"].clone());
            continue;
        }
        if m["id"] == wait_req {
            wait_res = m;
            break;
        }
    }
    assert!(wait_res.get("error").is_none(), "{wait_res}");
    assert_eq!(wait_res["result"]["status"], "completed", "{wait_res}");
    assert_eq!(wait_res["result"]["timedOut"], false, "{wait_res}");
    assert_eq!(wait_res["result"]["text"], "child-ok", "{wait_res}");

    let mut started_seen = false;
    let mut ended_seen = false;
    for ev in &events {
        if ev["type"] == "agent/child-start" {
            started_seen = true;
            assert_eq!(ev["data"]["agent_id"], id, "{ev}");
            assert_eq!(ev["data"]["run_id"], "run-c12", "{ev}");
            assert!(ev["data"]["parent_session"].is_string(), "{ev}");
            assert!(ev["data"]["child_session_id"].is_string(), "{ev}");
        } else if ev["type"] == "agent/child-end" {
            ended_seen = true;
            assert_eq!(ev["data"]["agent_id"], id, "{ev}");
            assert_eq!(ev["data"]["status"], "completed", "{ev}");
            assert_eq!(ev["data"]["run_id"], "run-c12", "{ev}");
            assert_eq!(ev["data"]["ok"], true, "{ev}");
        }
    }
    assert!(started_seen, "missing agent/child-start in {events:?}");
    assert!(ended_seen, "missing agent/child-end in {events:?}");

    let shutdown = rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[cfg(unix)]
#[test]
fn rpc_jobs_list_read_background_and_kill() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(
        &faux,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "echo job-hello; sleep 30", "run_in_background": true } }] },
            { "text": "started" }
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session", "--permission", "full-access"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let prompt_res = rpc.call("prompt", json!({ "text": "start job", "wait": true }), |_| json!(null));
    assert!(prompt_res.get("error").is_none(), "{prompt_res}");

    let listed = rpc.call("jobs.list", json!({}), |_| json!(null));
    assert!(listed.get("error").is_none(), "{listed}");
    let jobs = listed["result"]["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{listed}");
    let job_id = jobs[0]["id"].as_str().unwrap().to_string();
    assert_eq!(jobs[0]["status"], "running", "{listed}");

    let bg = rpc.call("jobs.background", json!({ "id": job_id }), |_| json!(null));
    assert_eq!(bg["result"]["ok"], true, "{bg}");

    let read = rpc.call("jobs.read", json!({ "id": job_id }), |_| json!(null));
    assert!(read.get("error").is_none(), "{read}");
    assert!(read["result"]["text"].as_str().unwrap_or_default().contains("[status:"), "{read}");

    let killed = rpc.call("jobs.kill", json!({ "id": job_id, "reason": "rpc test" }), |_| json!(null));
    assert_eq!(killed["result"]["killed"], true, "{killed}");

    let shutdown = rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn rpc_command_run_returns_real_outcome() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("cmd_outcomes.lua"),
        r#"return {
    name = "cmd-outcomes",
    optional = { "commands" },
    apply = function(ctx)
        if not ctx.commands then return end
        ctx.commands:register("boom", {
            run = function()
                error("boom-reason")
            end,
        })
        ctx.commands:register("fail-tuple", {
            run = function()
                return false, "bad args"
            end,
        })
        ctx.commands:register("rich-ok", {
            run = function()
                return { ok = true, message = "done", count = 42 }
            end,
        })
        ctx.commands:register("ok-nil", {
            run = function() end,
        })
    end,
}"#,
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({ "capabilities": { "commands": true } }), |_| json!(null));

    // Unknown command
    let r = rpc.call("command.run", json!({ "text": "/nonexistent" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert!(r["result"]["message"].as_str().unwrap_or("").contains("Unknown command: /nonexistent"), "{r}");

    // Refused by availability (--no-session refuses /resume)
    let r = rpc.call("command.run", json!({ "text": "/resume" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert!(r["result"]["message"].as_str().unwrap_or("").contains("isn't available"), "{r}");

    // Thrown error in Lua command
    let r = rpc.call("command.run", json!({ "text": "/boom" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert!(r["result"]["message"].as_str().unwrap_or("").contains("boom-reason"), "{r}");

    // Lua (false, msg) return
    let r = rpc.call("command.run", json!({ "text": "/fail-tuple" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert_eq!(r["result"]["message"], "bad args", "{r}");

    // Rich table return
    let r = rpc.call("command.run", json!({ "text": "/rich-ok" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert_eq!(r["result"]["message"], "done", "{r}");
    assert_eq!(r["result"]["result"]["count"], 42, "{r}");

    // Void Lua command
    let r = rpc.call("command.run", json!({ "text": "/ok-nil" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert!(r["result"].get("message").is_none(), "{r}");

    // Built-in /thinking with invalid effort
    let r = rpc.call("command.run", json!({ "text": "/thinking bogus" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert!(r["result"]["message"].as_str().unwrap_or("").contains("unknown effort"), "{r}");

    // Host-registered command returning { ok = false } and { ok = true, ... }
    let reg =
        rpc.call("commands.register", json!({ "name": "hostoutcome", "description": "Host outcome" }), |_| json!(null));
    assert!(reg.get("error").is_none(), "{reg}");

    let r = rpc.call("command.run", json!({ "text": "/hostoutcome reject" }), |cb| {
        assert_eq!(cb["method"], "command.call", "{cb}");
        json!({ "ok": false, "message": "host rejected" })
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], false, "{r}");
    assert_eq!(r["result"]["message"], "host rejected", "{r}");

    let r = rpc.call("command.run", json!({ "text": "/hostoutcome accept" }), |cb| {
        assert_eq!(cb["method"], "command.call", "{cb}");
        json!({ "ok": true, "message": "host ok", "extra": 7 })
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert_eq!(r["result"]["message"], "host ok", "{r}");
    assert_eq!(r["result"]["result"]["extra"], 7, "{r}");

    // Invalid command syntax
    let r = rpc.call("command.run", json!({ "text": "/foo/bar" }), |_| json!(null));
    assert_eq!(r["error"]["code"], -32602, "{r}");

    let shutdown = rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
