//! C16: code mode `sandbox.run` + host callback + RPC parity.

use crate::common::*;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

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

    let mut child = Command::new(mare_bin())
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
    let mut cmd = Command::new(mare_bin());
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
