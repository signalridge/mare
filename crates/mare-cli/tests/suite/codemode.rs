//! C16: code mode `sandbox.run` + host callback + RPC parity.

use crate::common::*;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

fn spawn_rpc_with_probe(
    home: &std::path::Path,
) -> (std::process::Child, std::process::ChildStdin, BufReader<std::process::ChildStdout>) {
    let plugins = home.join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("codemode_probe.lua"),
        r#"return {
  name = "codemode-probe",
   inject = { "tools" },
  apply = function(ctx)
    ctx.tools:register("echo_tool", {
      description = "Echo probe tool for codemode host callback",
      readonly = true,
      parameters = {
        type = "object",
        additionalProperties = false,
        required = { "msg" },
        properties = { msg = { type = "string" } },
      },
      execute = function(args)
        return { content = "echo:" .. tostring(args.msg), value = { echoed = args.msg } }
      end,
    })
  end,
}"#,
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--no-session", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (child, stdin, stdout)
}

fn rpc_call(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut BufReader<std::process::ChildStdout>,
    next_id: &mut u64,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    *next_id += 1;
    let id = *next_id;
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
    stdin.flush().unwrap();
    loop {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF waiting for response to {method}");
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
            assert!(msg.get("error").is_none(), "RPC error for {method}: {msg}");
            return msg["result"].clone();
        }
    }
}

#[test]
fn rpc_sandbox_run_host_callback_and_capabilities() {
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut stdin, mut stdout) = spawn_rpc_with_probe(home.path());
    let mut next_id = 0_u64;

    let _init = rpc_call(&mut stdin, &mut stdout, &mut next_id, "initialize", json!({ "capabilities": {} }));

    let catalog = rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.catalog", json!({}));
    assert!(
        catalog.as_array().unwrap().iter().any(|entry| entry["name"].as_str() == Some("echo_tool")),
        "sandbox.catalog missing echo_tool: {catalog}"
    );

    let denied = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "sandbox.run",
        json!({
            "id": "no-cap",
            "code": "return { has_echo = tools.echo_tool ~= nil }",
            "capabilities": []
        }),
    );
    assert_eq!(denied["isError"], false, "{denied}");
    assert_eq!(denied["result"]["has_echo"], false, "{denied}");

    let ok = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "sandbox.run",
        json!({
            "id": "with-cap",
            "code": "text('before'); print('log'); return tools.echo_tool({ msg = 'hello-c16' })",
            "capabilities": ["echo_tool"]
        }),
    );
    assert_eq!(ok["id"], "with-cap", "{ok}");
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(ok["cancelled"], false, "{ok}");
    assert_eq!(ok["result"]["echoed"], "hello-c16", "{ok}");
    assert!(ok["output"].as_str().unwrap_or("").contains("log"), "{ok}");
    assert!(ok["outputItems"].as_array().unwrap().iter().any(|item| item["text"].as_str() == Some("before")), "{ok}");

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn rpc_sandbox_start_wait_list_cancel_and_reset() {
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut stdin, mut stdout) = spawn_rpc_with_probe(home.path());
    let mut next_id = 0_u64;

    let _init = rpc_call(&mut stdin, &mut stdout, &mut next_id, "initialize", json!({ "capabilities": {} }));

    let started = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "sandbox.start",
        json!({
            "id": "cell-1",
            "code": "text('started'); yield_control(); sleep(5000); return 'done'",
            "yieldTimeMs": 1000
        }),
    );
    assert_eq!(started["cellId"], "cell-1", "{started}");
    assert_eq!(started["status"], "running", "{started}");

    let listed = rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.list", json!({}));
    assert!(listed.as_array().unwrap().iter().any(|c| c["cellId"] == "cell-1" && c["status"] == "running"), "{listed}");

    let cancelled = rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.cancel", json!({ "id": "cell-1" }));
    assert_eq!(cancelled["ok"], true, "{cancelled}");

    let waited =
        rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.wait", json!({ "id": "cell-1", "yieldTimeMs": 2000 }));
    assert_eq!(waited["cancelled"], true, "{waited}");
    assert_eq!(waited["isError"], true, "{waited}");

    let status = rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.status", json!({}));
    assert!(status.is_object(), "{status}");

    let reset = rpc_call(&mut stdin, &mut stdout, &mut next_id, "sandbox.reset", json!({}));
    assert_eq!(reset["ok"], true, "{reset}");

    drop(stdin);
    let _ = child.wait();
}

fn spawn_rpc_with_args(
    home: &std::path::Path,
    extra_args: &[&str],
) -> (std::process::Child, LineRpc<BufReader<std::process::ChildStdout>, std::process::ChildStdin>) {
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--no-session", "--model", "faux/echo"]);
    cmd.args(extra_args);
    let mut child = cmd
        .env("MARE_HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    (child, rpc)
}

#[test]
fn rpc_sandbox_run_denies_nested_write_without_yolo_or_approvals() {
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut rpc) = spawn_rpc_with_args(home.path(), &[]);

    let init = rpc.call("initialize", json!({ "capabilities": {} }), |req| {
        panic!("unexpected server request without approvals capability: {req}");
    });
    assert!(init.get("error").is_none(), "{init}");

    let target = home.path().join("unapproved.txt");
    let res = rpc.call(
        "sandbox.run",
        json!({
            "id": "write-unapproved",
            "code": "return tools.write({ path = 'unapproved.txt', content = 'should-not-write' })",
            "capabilities": ["write"]
        }),
        |req| panic!("unexpected server request without approvals capability: {req}"),
    );
    assert!(res.get("error").is_none(), "RPC transport error: {res}");
    assert_eq!(res["result"]["isError"], true, "expected nested write to be denied: {res}");
    assert!(!target.exists(), "unapproved nested write must not create {}", target.display());

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_sandbox_run_nested_write_requests_approval_under_default_permissions() {
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut rpc) = spawn_rpc_with_args(home.path(), &[]);

    let init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }), |req| {
        panic!("unexpected server request during initialize: {req}");
    });
    assert!(init.get("error").is_none(), "{init}");

    let target = home.path().join("default-perms.txt");
    let mut approval_tools = Vec::new();
    let denied = rpc.call(
        "sandbox.run",
        json!({
            "id": "write-denied-default",
            "code": "return tools.write({ path = 'default-perms.txt', content = 'denied-content' })",
            "capabilities": ["write"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            approval_tools.push(req["params"]["tool"].as_str().unwrap_or("").to_string());
            json!({ "decision": "deny", "reason": "denied by test" })
        },
    );
    assert!(denied.get("error").is_none(), "RPC transport error: {denied}");
    assert_eq!(denied["result"]["isError"], true, "expected denied write to error: {denied}");
    assert_eq!(approval_tools, vec!["write"]);
    assert!(!target.exists(), "denied nested write must not create {}", target.display());

    // Even if approved interactively, default read-only sandbox still blocks file writes.
    let approved_ro = rpc.call(
        "sandbox.run",
        json!({
            "id": "write-approved-readonly",
            "code": "return tools.write({ path = 'default-perms.txt', content = 'ro-blocked' })",
            "capabilities": ["write"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            approval_tools.push(req["params"]["tool"].as_str().unwrap_or("").to_string());
            json!({ "decision": "allow" })
        },
    );
    assert!(approved_ro.get("error").is_none(), "RPC transport error: {approved_ro}");
    assert_eq!(approved_ro["result"]["isError"], true, "read-only sandbox must still block write: {approved_ro}");
    assert_eq!(approval_tools, vec!["write", "write"]);
    assert!(!target.exists(), "read-only sandbox must not create {}", target.display());

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_sandbox_run_nested_write_obeys_rpc_approval_flow() {
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut rpc) =
        spawn_rpc_with_args(home.path(), &["--permission", "auto", "--approval-policy", "untrusted"]);

    let init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }), |req| {
        panic!("unexpected server request during initialize: {req}");
    });
    assert!(init.get("error").is_none(), "{init}");

    let target = home.path().join("approved.txt");
    let mut approval_tools = Vec::new();
    let denied = rpc.call(
        "sandbox.run",
        json!({
            "id": "write-denied",
            "code": "return tools.write({ path = 'approved.txt', content = 'denied-content' })",
            "capabilities": ["write"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            let tool = req["params"]["tool"].as_str().unwrap_or("").to_string();
            let decision = if tool == "write" { "deny" } else { "allow" };
            approval_tools.push(tool);
            json!({ "decision": decision, "reason": "test decision" })
        },
    );
    assert!(denied.get("error").is_none(), "RPC transport error: {denied}");
    assert_eq!(denied["result"]["isError"], true, "expected denied write to error: {denied}");
    assert_eq!(approval_tools, vec!["_sandbox_script", "write"]);
    assert!(!target.exists(), "denied nested write must not create {}", target.display());

    let approved = rpc.call(
        "sandbox.run",
        json!({
            "id": "write-approved",
            "code": "return tools.write({ path = 'approved.txt', content = 'approved-content' })",
            "capabilities": ["write"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            approval_tools.push(req["params"]["tool"].as_str().unwrap_or("").to_string());
            json!({ "decision": "allow" })
        },
    );
    assert!(approved.get("error").is_none(), "RPC transport error: {approved}");
    assert_eq!(approved["result"]["isError"], false, "expected approved write to succeed: {approved}");
    assert_eq!(approval_tools, vec!["_sandbox_script", "write", "_sandbox_script", "write"]);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved-content");

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_codemode_mcp_tier_enforces_isolation_approvals_and_disabled_list() {
    let home = tempfile::tempdir().unwrap();
    let cm_log = home.path().join("cm.log");
    let def_log = home.path().join("def.log");
    let unapproved_log = home.path().join("unapproved.log");
    let bin = serde_json::to_string(fake_mcp_bin()).unwrap();
    let cm_cfg = json!({ "log": cm_log, "tools": ["echo", "blocked"] }).to_string();
    let def_cfg = json!({ "log": def_log, "tools": ["echo"] }).to_string();
    let unapproved_cfg = json!({ "log": unapproved_log, "tools": ["echo"] }).to_string();

    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        format!(
            r#"
mare.setup {{ model = "faux/echo" }}
mare.plugin("mcp", {{
  servers = {{
    cm = {{
      command = {bin},
      args = {{ "scripted", {} }},
      tier = "codemode",
      disabled_tools = {{ "blocked" }},
    }},
    def = {{
      command = {bin},
      args = {{ "scripted", {} }},
      tier = "deferred",
    }},
  }}
}})
"#,
            serde_json::to_string(&cm_cfg).unwrap(),
            serde_json::to_string(&def_cfg).unwrap(),
        ),
    )
    .unwrap();
    std::fs::write(
        home.path().join(".mcp.json"),
        json!({
            "mcpServers": {
                "unapproved": {
                    "command": fake_mcp_bin(),
                    "args": ["scripted", unapproved_cfg],
                    "tier": "codemode"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let (mut child, mut rpc) =
        spawn_rpc_with_args(home.path(), &["--permission", "auto", "--approval-policy", "untrusted"]);

    let init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }), |req| {
        panic!("unexpected server request during initialize: {req}");
    });
    assert!(init.get("error").is_none(), "{init}");

    let catalog = rpc.call("sandbox.catalog", json!({}), |req| {
        panic!("unexpected approval request during sandbox.catalog: {req}");
    });
    let names: Vec<&str> = catalog["result"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
    assert!(names.contains(&"mcp__cm__echo"), "missing codemode MCP tool: {names:?}");
    assert!(!names.contains(&"mcp__cm__blocked"), "disabled tool leaked into catalog: {names:?}");
    assert!(!names.contains(&"mcp__def__echo"), "deferred tool leaked into codemode catalog: {names:?}");
    assert!(!names.contains(&"mcp__unapproved__echo"), "unapproved project server leaked: {names:?}");
    assert!(!unapproved_log.exists(), "unapproved project server must not start");

    let filtered = rpc.call(
        "sandbox.run",
        json!({
            "id": "filtered-caps",
            "code": "return { blocked = tools.mcp__cm__blocked == nil, def = tools.mcp__def__echo == nil, unapproved = tools.mcp__unapproved__echo == nil }",
            "capabilities": ["mcp__cm__blocked", "mcp__def__echo", "mcp__unapproved__echo"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            json!({ "decision": "allow" })
        },
    );
    assert_eq!(filtered["result"]["isError"], false, "{filtered}");
    assert_eq!(filtered["result"]["result"], json!({ "blocked": true, "def": true, "unapproved": true }));

    let mut asked = Vec::new();
    let denied = rpc.call(
        "sandbox.run",
        json!({
            "id": "mcp-denied",
            "code": "return tools.mcp__cm__echo({ text = 'hi-denied' })",
            "capabilities": ["mcp__cm__echo"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            let tool = req["params"]["tool"].as_str().unwrap_or("").to_string();
            let decision = if tool == "mcp__cm__echo" { "deny" } else { "allow" };
            asked.push(tool);
            json!({ "decision": decision, "reason": "denied by test" })
        },
    );
    assert_eq!(denied["result"]["isError"], true, "denied MCP call must fail: {denied}");
    assert_eq!(asked, vec!["_sandbox_script", "mcp__cm__echo"]);
    let cm_lines = std::fs::read_to_string(&cm_log).unwrap_or_default();
    assert_eq!(
        cm_lines.lines().filter(|l| *l == "tools/call").count(),
        0,
        "denied MCP call must not reach server: {cm_lines}"
    );

    let allowed = rpc.call(
        "sandbox.run",
        json!({
            "id": "mcp-allowed",
            "code": "return tools.mcp__cm__echo({ text = 'hi-allowed' })",
            "capabilities": ["mcp__cm__echo"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            asked.push(req["params"]["tool"].as_str().unwrap_or("").to_string());
            json!({ "decision": "allow" })
        },
    );
    assert_eq!(allowed["result"]["isError"], false, "approved MCP call must succeed: {allowed}");
    assert_eq!(allowed["result"]["result"]["content"][0]["text"], "echo: hi-allowed", "{allowed}");
    assert_eq!(asked, vec!["_sandbox_script", "mcp__cm__echo", "_sandbox_script", "mcp__cm__echo"]);
    let cm_lines_after = std::fs::read_to_string(&cm_log).unwrap_or_default();
    assert_eq!(cm_lines_after.lines().filter(|l| *l == "tools/call").count(), 1);

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[cfg(target_os = "linux")]
fn retained_worker_pids(parent_pid: u32) -> Vec<u32> {
    let path = format!("/proc/{parent_pid}/task/{parent_pid}/children");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.split_whitespace()
        .filter_map(|tok| tok.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .map(|bytes| bytes.windows(b"__lua-vm-worker".len()).any(|w| w == b"__lua-vm-worker"))
                .unwrap_or(false)
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn persistent_sandbox_worker_is_closed_on_worker_limit_and_timeout() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        "mare.setup { model = \"faux/echo\" }\n\
         mare.plugin(\"sandbox\", { execution_mode = \"persistent-in-memory\", max_instructions = 50000 })\n",
    )
    .unwrap();
    let (mut child, mut rpc) = spawn_rpc_with_args(home.path(), &["--yolo"]);
    let mare_pid = child.id();

    let init = rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");

    let seed = rpc.call(
        "sandbox.run",
        json!({
            "id": "seed",
            "code": "counter = 7; function inc() counter = counter + 1; return counter end; return counter"
        }),
        |_| json!(null),
    );
    assert_eq!(seed["result"]["isError"], false, "{seed}");
    assert_eq!(seed["result"]["result"], 7, "{seed}");

    let initial_pids = retained_worker_pids(mare_pid);
    assert_eq!(initial_pids.len(), 1, "expected 1 retained worker pid: {initial_pids:?}");

    // Normal Lua script error must retain the persistent worker and state.
    let script_err =
        rpc.call("sandbox.run", json!({ "id": "err", "code": "counter = 9; error('expected')" }), |_| json!(null));
    assert_eq!(script_err["result"]["isError"], true, "{script_err}");
    let after_err = rpc.call("sandbox.run", json!({ "id": "after-err", "code": "return inc()" }), |_| json!(null));
    assert_eq!(after_err["result"]["result"], 10, "{after_err}");
    assert_eq!(retained_worker_pids(mare_pid), initial_pids, "normal Lua error should keep the same worker");

    // Worker hits instruction limit long before host's 60s timeout and sends Done{error}:
    // host must close/reap the persistent worker rather than leaving it alive.
    let limit_abort = rpc.call("sandbox.run", json!({ "id": "limit", "code": "while true do end" }), |_| json!(null));
    assert_eq!(limit_abort["result"]["isError"], true, "{limit_abort}");
    for pid in &initial_pids {
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "aborted persistent worker pid {pid} survived limit abort"
        );
    }

    let after_limit = rpc.call(
        "sandbox.run",
        json!({ "id": "after-limit", "code": "assert(counter == nil); return 'cleared'" }),
        |_| json!(null),
    );
    assert_eq!(after_limit["result"]["result"], "cleared", "{after_limit}");
    assert!(
        after_limit["result"]["output"].as_str().unwrap_or("").contains("environment was lost"),
        "expected state_lost notice after worker close: {after_limit}"
    );

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());

    // Separate session without max_instructions override so timeoutMs=50 genuinely hits the 50ms timeout.
    let timeout_home = tempfile::tempdir().unwrap();
    let timeout_cfg = timeout_home.path().join("config");
    std::fs::create_dir_all(&timeout_cfg).unwrap();
    std::fs::write(
        timeout_cfg.join("init.lua"),
        "mare.setup { model = \"faux/echo\" }\n\
         mare.plugin(\"sandbox\", { execution_mode = \"persistent-in-memory\" })\n",
    )
    .unwrap();
    let (mut t_child, mut t_rpc) = spawn_rpc_with_args(timeout_home.path(), &["--yolo"]);
    let t_mare_pid = t_child.id();
    let t_init = t_rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(t_init.get("error").is_none(), "{t_init}");
    let t_seed =
        t_rpc.call("sandbox.run", json!({ "id": "t-seed", "code": "counter = 7; return counter" }), |_| json!(null));
    assert_eq!(t_seed["result"]["result"], 7, "{t_seed}");
    let timeout_pids = retained_worker_pids(t_mare_pid);
    assert_eq!(timeout_pids.len(), 1, "expected 1 worker pid before timeout: {timeout_pids:?}");
    let timed_out =
        t_rpc.call("sandbox.run", json!({ "id": "timeout", "code": "sleep(500)", "timeoutMs": 50 }), |_| json!(null));
    assert_eq!(timed_out["result"]["isError"], true, "{timed_out}");
    assert!(
        timed_out["result"]["error"].as_str().unwrap_or("").contains("time limit"),
        "expected time limit error: {timed_out}"
    );
    for pid in &timeout_pids {
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "timed-out persistent worker pid {pid} survived"
        );
    }
    let after_timeout = t_rpc.call(
        "sandbox.run",
        json!({ "id": "after-timeout", "code": "assert(counter == nil); return 'cleared'" }),
        |_| json!(null),
    );
    assert_eq!(after_timeout["result"]["result"], "cleared", "{after_timeout}");
    assert!(
        after_timeout["result"]["output"].as_str().unwrap_or("").contains("environment was lost"),
        "expected state_lost notice after timeout: {after_timeout}"
    );
    t_rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(t_child.wait().unwrap().success());
}
