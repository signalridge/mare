//! C16: code mode `cells.*` contract + host callback + RPC parity.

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

    let catalog = rpc_call(&mut stdin, &mut stdout, &mut next_id, "cells.catalog", json!({}));
    assert!(
        catalog["data"].as_array().unwrap().iter().any(|entry| entry["name"].as_str() == Some("echo_tool")),
        "cells.catalog missing echo_tool: {catalog}"
    );

    let denied = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "cells.start",
        json!({
            "cell_id": "no-cap",
            "code": "return { has_echo = tools.echo_tool ~= nil }",
            "capabilities": []
        }),
    );
    assert_eq!(denied["is_error"], false, "{denied}");
    assert_eq!(denied["result"]["has_echo"], false, "{denied}");

    let ok = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "cells.start",
        json!({
            "cell_id": "with-cap",
            "code": "text('before'); print('log'); return tools.echo_tool({ msg = 'hello-c16' })",
            "capabilities": ["echo_tool"]
        }),
    );
    assert_eq!(ok["cell_id"], "with-cap", "{ok}");
    assert_eq!(ok["is_error"], false, "{ok}");
    assert_eq!(ok["cancelled"], false, "{ok}");
    assert_eq!(ok["result"]["echoed"], "hello-c16", "{ok}");
    let items = ok["content"].as_array().unwrap();
    assert!(items.iter().any(|item| item["text"].as_str() == Some("before")), "{ok}");
    assert!(items.iter().any(|item| item["text"].as_str().unwrap_or("").contains("log")), "{ok}");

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
        "cells.start",
        json!({
            "cell_id": "cell-1",
            "code": "text('started'); yield_control(); sleep(5000); return 'done'",
            "yield_time_ms": 1000
        }),
    );
    assert_eq!(started["cell_id"], "cell-1", "{started}");
    assert_eq!(started["status"], "running", "{started}");

    let listed = rpc_call(&mut stdin, &mut stdout, &mut next_id, "cells.list", json!({}));
    assert!(
        listed["data"].as_array().unwrap().iter().any(|c| c["cell_id"] == "cell-1" && c["status"] == "running"),
        "{listed}"
    );

    let cancelled = rpc_call(&mut stdin, &mut stdout, &mut next_id, "cells.cancel", json!({ "cell_id": "cell-1" }));
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");

    let waited = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "cells.wait",
        json!({ "cell_id": "cell-1", "yield_time_ms": 2000 }),
    );
    assert_eq!(waited["cancelled"], true, "{waited}");
    assert_eq!(waited["is_error"], true, "{waited}");

    let status = rpc_call(&mut stdin, &mut stdout, &mut next_id, "cells.status", json!({}));
    assert!(status.is_object(), "{status}");

    let reset = rpc_call(&mut stdin, &mut stdout, &mut next_id, "cells.reset", json!({}));
    assert_eq!(reset, json!({}), "{reset}");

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
        "cells.start",
        json!({
            "cell_id": "write-unapproved",
            "code": "return tools.write({ path = 'unapproved.txt', content = 'should-not-write' })",
            "capabilities": ["write"]
        }),
        |req| panic!("unexpected server request without approvals capability: {req}"),
    );
    assert!(res.get("error").is_none(), "RPC transport error: {res}");
    assert_eq!(res["result"]["is_error"], true, "expected nested write to be denied: {res}");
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
        "cells.start",
        json!({
            "cell_id": "write-denied-default",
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
    assert_eq!(denied["result"]["is_error"], true, "expected denied write to error: {denied}");
    assert_eq!(approval_tools, vec!["write"]);
    assert!(!target.exists(), "denied nested write must not create {}", target.display());

    // Even if approved interactively, default read-only sandbox still blocks file writes.
    let approved_ro = rpc.call(
        "cells.start",
        json!({
            "cell_id": "write-approved-readonly",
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
    assert_eq!(approved_ro["result"]["is_error"], true, "read-only sandbox must still block write: {approved_ro}");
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
        "cells.start",
        json!({
            "cell_id": "write-denied",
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
    assert_eq!(denied["result"]["is_error"], true, "expected denied write to error: {denied}");
    assert_eq!(approval_tools, vec!["_sandbox_script", "write"]);
    assert!(!target.exists(), "denied nested write must not create {}", target.display());

    let approved = rpc.call(
        "cells.start",
        json!({
            "cell_id": "write-approved",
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
    assert_eq!(approved["result"]["is_error"], false, "expected approved write to succeed: {approved}");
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

    let catalog = rpc.call("cells.catalog", json!({}), |req| {
        panic!("unexpected approval request during cells.catalog: {req}");
    });
    let names: Vec<&str> =
        catalog["result"]["data"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
    assert!(names.contains(&"mcp__cm__echo"), "missing codemode MCP tool: {names:?}");
    assert!(!names.contains(&"mcp__cm__blocked"), "disabled tool leaked into catalog: {names:?}");
    assert!(!names.contains(&"mcp__def__echo"), "deferred tool leaked into codemode catalog: {names:?}");
    assert!(!names.contains(&"mcp__unapproved__echo"), "unapproved project server leaked: {names:?}");
    assert!(!unapproved_log.exists(), "unapproved project server must not start");

    let filtered = rpc.call(
        "cells.start",
        json!({
            "cell_id": "filtered-caps",
            "code": "return { blocked = tools.mcp__cm__blocked == nil, def = tools.mcp__def__echo == nil, unapproved = tools.mcp__unapproved__echo == nil }",
            "capabilities": ["mcp__cm__blocked", "mcp__def__echo", "mcp__unapproved__echo"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            json!({ "decision": "allow" })
        },
    );
    assert_eq!(filtered["result"]["is_error"], false, "{filtered}");
    assert_eq!(filtered["result"]["result"], json!({ "blocked": true, "def": true, "unapproved": true }));

    let mut asked = Vec::new();
    let denied = rpc.call(
        "cells.start",
        json!({
            "cell_id": "mcp-denied",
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
    assert_eq!(denied["result"]["is_error"], true, "denied MCP call must fail: {denied}");
    assert_eq!(asked, vec!["_sandbox_script", "mcp__cm__echo"]);
    let cm_lines = std::fs::read_to_string(&cm_log).unwrap_or_default();
    assert_eq!(
        cm_lines.lines().filter(|l| *l == "tools/call").count(),
        0,
        "denied MCP call must not reach server: {cm_lines}"
    );

    let allowed = rpc.call(
        "cells.start",
        json!({
            "cell_id": "mcp-allowed",
            "code": "return tools.mcp__cm__echo({ text = 'hi-allowed' })",
            "capabilities": ["mcp__cm__echo"]
        }),
        |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            asked.push(req["params"]["tool"].as_str().unwrap_or("").to_string());
            json!({ "decision": "allow" })
        },
    );
    assert_eq!(allowed["result"]["is_error"], false, "approved MCP call must succeed: {allowed}");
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
        "cells.start",
        json!({
            "cell_id": "seed",
            "code": "counter = 7; function inc() counter = counter + 1; return counter end; return counter"
        }),
        |_| json!(null),
    );
    assert_eq!(seed["result"]["is_error"], false, "{seed}");
    assert_eq!(seed["result"]["result"], 7, "{seed}");

    let initial_pids = retained_worker_pids(mare_pid);
    assert_eq!(initial_pids.len(), 1, "expected 1 retained worker pid: {initial_pids:?}");

    // Normal Lua script error must retain the persistent worker and state.
    let script_err =
        rpc.call("cells.start", json!({ "cell_id": "err", "code": "counter = 9; error('expected')" }), |_| json!(null));
    assert_eq!(script_err["result"]["is_error"], true, "{script_err}");
    let after_err = rpc.call("cells.start", json!({ "cell_id": "after-err", "code": "return inc()" }), |_| json!(null));
    assert_eq!(after_err["result"]["result"], 10, "{after_err}");
    assert_eq!(retained_worker_pids(mare_pid), initial_pids, "normal Lua error should keep the same worker");

    // Worker hits instruction limit long before host's 60s timeout and sends Done{error}:
    // host must close/reap the persistent worker rather than leaving it alive.
    let limit_abort =
        rpc.call("cells.start", json!({ "cell_id": "limit", "code": "while true do end" }), |_| json!(null));
    assert_eq!(limit_abort["result"]["is_error"], true, "{limit_abort}");
    for pid in &initial_pids {
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "aborted persistent worker pid {pid} survived limit abort"
        );
    }

    let after_limit = rpc.call(
        "cells.start",
        json!({ "cell_id": "after-limit", "code": "assert(counter == nil); return 'cleared'" }),
        |_| json!(null),
    );
    assert_eq!(after_limit["result"]["result"], "cleared", "{after_limit}");
    assert!(
        after_limit["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["text"].as_str().unwrap_or("").contains("environment was lost")),
        "expected state_lost notice after worker close: {after_limit}"
    );

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());

    // Separate session without max_instructions override so timeout_ms=50 genuinely hits the 50ms timeout.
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
        t_rpc.call("cells.start", json!({ "cell_id": "t-seed", "code": "counter = 7; return counter" }), |_| {
            json!(null)
        });
    assert_eq!(t_seed["result"]["result"], 7, "{t_seed}");
    let timeout_pids = retained_worker_pids(t_mare_pid);
    assert_eq!(timeout_pids.len(), 1, "expected 1 worker pid before timeout: {timeout_pids:?}");
    let timed_out =
        t_rpc.call("cells.start", json!({ "cell_id": "timeout", "code": "sleep(500)", "timeout_ms": 50 }), |_| {
            json!(null)
        });
    assert_eq!(timed_out["result"]["is_error"], true, "{timed_out}");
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
        "cells.start",
        json!({ "cell_id": "after-timeout", "code": "assert(counter == nil); return 'cleared'" }),
        |_| json!(null),
    );
    assert_eq!(after_timeout["result"]["result"], "cleared", "{after_timeout}");
    assert!(
        after_timeout["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["text"].as_str().unwrap_or("").contains("environment was lost")),
        "expected state_lost notice after timeout: {after_timeout}"
    );
    t_rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(t_child.wait().unwrap().success());
}

#[test]
fn cells_contract_methods_paginate_isolate_callers_and_raise_coded_errors() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let marker = home.path().join("lua-cells-contract.txt");
    std::fs::write(
        plugins.join("cells_contract_probe.lua"),
        format!(
            r#"return {{
  name = "cells-contract-probe",
  inject = {{ "cells", "task", "tools" }},
  apply = function(ctx)
    ctx.tools:register("hold_cell", {{
      description = "Hold a cell deterministically until cancelled",
      readonly = true,
      parameters = {{ type = "object", additionalProperties = false, properties = {{}} }},
      execute = function(_, tctx)
        tctx.cancel:wait()
        return {{ content = "held-cancelled", is_error = true, cancelled = true }}
      end,
    }})
    local out_path = {marker_json}
    ctx:spawn(function()
      local ok, res = pcall(function()
        assert(ctx:get("sandbox") == nil, "legacy sandbox service must be removed without dual path")
        local svc = ctx.cells
        assert(svc, "cells service must be published")

        local miss_ok, miss_err = pcall(function() return svc:wait("missing-cell") end)
        assert(not miss_ok and miss_err.code == "cells.unknown_cell", tostring(miss_err))

        local a = svc:start("yield_control(); return tools.hold_cell({{}})", {{ cell_id = "cell-a", capabilities = {{ "hold_cell" }}, yield_time_ms = 5000 }})
        assert(a.cell_id == "cell-a" and a.status == "running", mare.json.encode_strict(a))

        local dup_ok, dup_err = pcall(function() return svc:start("return 1", {{ cell_id = "cell-a" }}) end)
        assert(not dup_ok and dup_err.code == "cells.duplicate_cell", tostring(dup_err))

        local b = svc:start("return 'two'", {{ cell_id = "cell-b", yield_time_ms = 5000 }})
        assert(b.cell_id == "cell-b" and b.status == "completed" and b.result == "two", mare.json.encode_strict(b))

        local page1 = svc:list({{ limit = 1 }})
        assert(#page1.data == 1 and page1.data[1].cell_id == "cell-a")
        local cat1 = svc:catalog({{ limit = 1 }})
        assert(#cat1.data == 1 and type(cat1.next_cursor) == "string")

        local st = svc:status()
        assert(st.running >= 1)

        local cancelled = svc:cancel("cell-a")
        assert(cancelled.cancelled == true)
        local waited = svc:wait("cell-a", {{ yield_time_ms = 2000 }})
        assert(waited.cell_id == "cell-a" and waited.cancelled == true, mare.json.encode_strict(waited))
        local rst = svc:reset()
        assert(next(rst) == nil)
        return "OK:" .. a.cell_id .. ":" .. b.cell_id
      end)
      local f = assert(io.open(out_path, "w"))
      f:write(ok and res or ("ERR:" .. tostring(res)))
      f:close()
    end)
  end,
}}"#,
            marker_json = serde_json::to_string(&marker.display().to_string()).unwrap(),
        ),
    )
    .unwrap();

    let (mut child, mut stdin, mut stdout) = spawn_rpc_with_probe(home.path());
    let mut next_id = 0_u64;
    let _init = rpc_call(&mut stdin, &mut stdout, &mut next_id, "initialize", json!({ "capabilities": {} }));
    let t0 = std::time::Instant::now();
    let result = loop {
        if let Ok(text) = std::fs::read_to_string(&marker)
            && !text.is_empty()
        {
            break text;
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(15), "lua cells contract probe timed out");
        std::thread::yield_now();
    };
    assert_eq!(result, "OK:cell-a:cell-b");
    let _ = rpc_call(&mut stdin, &mut stdout, &mut next_id, "shutdown", json!({}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_cells_enforce_os_sandbox_and_protected_path_boundaries() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(work.join(".mare")).unwrap();
    let secret = home.path().join("outside-secret.txt");
    std::fs::write(&secret, "TOP_SECRET_MARKER_B11").unwrap();
    let protected_target = work.join(".mare/injected.txt");
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        format!(
            "mare.setup {{ model = \"faux/echo\" }}\n\
             mare.plugin(\"permissions\", {{ deny_read = {{ {} }} }})\n",
            serde_json::to_string(&secret).unwrap()
        ),
    )
    .unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--no-session", "--model", "faux/echo", "--permission", "auto", "--approval-policy", "never"]);
    let mut child = cmd
        .env("MARE_HOME", home.path())
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");

    // Zero dual paths: old sandbox.* RPC methods must return MethodNotFound (-32601).
    for old_method in ["sandbox.run", "sandbox.start", "sandbox.list"] {
        let old = rpc.call(old_method, json!({}), |_| json!(null));
        assert_eq!(old["error"]["code"], -32601, "legacy {old_method} must be gone: {old}");
    }

    // Protected path (.mare) write via tools.write inside a cell must be denied.
    let write_protected = rpc.call(
        "cells.start",
        json!({
            "cell_id": "write-protected",
            "code": "return tools.write({ path = '.mare/injected.txt', content = 'owned' })",
            "capabilities": ["write"],
            "yield_time_ms": 5000
        }),
        |_| json!(null),
    );
    assert!(write_protected.get("error").is_none(), "{write_protected}");
    assert_eq!(write_protected["result"]["is_error"], true, "write to .mare must be denied: {write_protected}");
    assert!(!protected_target.exists(), "protected .mare file must not be created");

    // deny-read file read via tools.read inside a cell must be denied and never leak secret text.
    let read_code = format!("return tools.read({{ path = {} }})", serde_json::to_string(&secret).unwrap());
    let read_secret = rpc.call(
        "cells.start",
        json!({
            "cell_id": "read-deny",
            "code": read_code,
            "capabilities": ["read"],
            "yield_time_ms": 5000
        }),
        |_| json!(null),
    );
    assert!(read_secret.get("error").is_none(), "{read_secret}");
    assert_eq!(read_secret["result"]["is_error"], true, "deny-read path must be denied: {read_secret}");
    assert!(!read_secret.to_string().contains("TOP_SECRET_MARKER_B11"), "secret leaked through cell: {read_secret}");

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}
