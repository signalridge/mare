//! Cross-platform JSON-RPC 2.0 test client for `mare --rpc` and its peer socket/pipe.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{ensure_test_offline, mare_bin};

const RPC_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(unix)]
type PeerStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type PeerStream = std::fs::File;

fn spawn_line_reader<R: std::io::Read + Send + 'static>(reader: R) -> Receiver<std::io::Result<Option<String>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = BufReader::new(reader);
        loop {
            let mut line = String::new();
            match buf.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Ok(None));
                    break;
                }
                Ok(_) => {
                    if tx.send(Ok(Some(line))).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });
    rx
}

/// Line-delimited JSON-RPC 2.0 connection over a peer socket (Unix) or named pipe (Windows).
pub struct PeerClient {
    lines: Receiver<std::io::Result<Option<String>>>,
    writer: PeerStream,
    next_id: u64,
}

impl PeerClient {
    /// Connect to `home/state/peers/<pid>.sock` (or the Windows named pipe resolved from it).
    pub fn connect(home: &Path, pid: u32) -> Self {
        let sock = home.join("state/peers").join(format!("{pid}.sock"));
        let stream = connect_peer_stream(&sock);
        let writer = stream.try_clone().expect("clone peer stream");
        Self { lines: spawn_line_reader(stream), writer, next_id: 100 }
    }

    /// Read one JSON-RPC message sent by the server over this peer socket.
    pub fn read(&mut self) -> Value {
        self.read_frame("message")
    }

    /// Send a JSON-RPC frame (adding `"jsonrpc": "2.0"` if absent) over this peer socket.
    pub fn send(&mut self, mut msg: Value) {
        if let Some(obj) = msg.as_object_mut() {
            obj.entry("jsonrpc").or_insert_with(|| json!("2.0"));
        }
        let line = serde_json::to_string(&msg).expect("serialize peer frame");
        writeln!(self.writer, "{line}").expect("write peer frame");
        self.writer.flush().expect("flush peer frame");
    }

    /// Send a JSON-RPC request and read until its matching response (ignoring notifications).
    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let reply = self.read_frame(method);
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                return reply;
            }
        }
    }

    fn read_frame(&self, what: &str) -> Value {
        let buf = match self.lines.recv_timeout(RPC_TIMEOUT) {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => panic!("peer closed connection before {what}"),
            Ok(Err(e)) => panic!("read peer {what}: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("timed out waiting for peer {what}"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("peer reader disconnected before {what}"),
        };
        serde_json::from_str(&buf).expect("parse peer reply")
    }
}

impl Drop for PeerClient {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}

fn connect_peer_stream(sock: &Path) -> PeerStream {
    #[cfg(unix)]
    {
        PeerStream::connect(sock).unwrap_or_else(|e| panic!("connecting to peer socket {}: {e}", sock.display()))
    }
    #[cfg(windows)]
    {
        let name = mare_binding::platform::pipe::resolve(sock)
            .unwrap_or_else(|e| panic!("resolving peer pipe {}: {e}", sock.display()));
        let t0 = Instant::now();
        loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(&name) {
                Ok(f) => return f,
                // ERROR_PIPE_BUSY: the server creates the next instance right after accepting
                Err(e) if e.raw_os_error() == Some(231) && t0.elapsed() < Duration::from_secs(10) => {
                    // sleep-ok: retry interval while Windows named pipe server re-arms
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("connecting to peer pipe {name}: {e}"),
            }
        }
    }
}

/// Custom handler for server-initiated JSON-RPC notifications/requests.
/// Return `true` if handled (so default dispatch is skipped).
pub type MethodHandler = Box<dyn FnMut(&mut RpcClient, &Value) -> bool>;
pub type ToolHandler = Box<dyn FnMut(&Value) -> Option<Value>>;
pub type HookHandler = Box<dyn FnMut(&Value) -> Value>;
pub type ApprovalHandler = Box<dyn FnMut(&Value) -> Value>;

/// Subprocess `mare --rpc` client mirroring `rpc_client.py`.
pub struct RpcClient {
    pub child: Child,
    stdin: Option<ChildStdin>,
    lines: Option<Receiver<std::io::Result<Option<String>>>>,
    next_id: u64,
    pub events: Vec<Value>,
    pub tool_calls: Vec<Value>,
    pub hook_calls: Vec<Value>,
    pub statuses: Vec<Value>,
    pub approvals: Vec<Value>,
    pub notices: Vec<Value>,
    pub on_tool: Option<ToolHandler>,
    pub on_hook: Option<HookHandler>,
    pub on_approval: Option<ApprovalHandler>,
    pub on_method: Option<MethodHandler>,
}

impl RpcClient {
    /// Spawn `mare_bin()` with `args`, `env` overrides, and `cwd`.
    pub fn spawn(args: &[&str], env: &BTreeMap<String, String>, cwd: &Path) -> Self {
        Self::spawn_with_env_removed(args, env, cwd, &[])
    }

    /// Spawn with explicit removals for variables that must not be inherited.
    pub fn spawn_with_env_removed(args: &[&str], env: &BTreeMap<String, String>, cwd: &Path, removed: &[&str]) -> Self {
        ensure_test_offline();
        let mut cmd = Command::new(mare_bin());
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).current_dir(cwd);
        for (k, v) in env {
            cmd.env(k, v);
        }
        for name in removed {
            cmd.env_remove(name);
        }
        if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
            cmd.env("MARE_TEST_OFFLINE", "1");
        }
        Self::from_child(cmd.spawn().expect("spawn mare --rpc"))
    }

    fn from_child(mut child: Child) -> Self {
        let stdin = child.stdin.take().expect("take stdin");
        let stdout = child.stdout.take().expect("take stdout");
        Self {
            child,
            stdin: Some(stdin),
            lines: Some(spawn_line_reader(stdout)),
            next_id: 0,
            events: Vec::new(),
            tool_calls: Vec::new(),
            hook_calls: Vec::new(),
            statuses: Vec::new(),
            approvals: Vec::new(),
            notices: Vec::new(),
            on_tool: None,
            on_hook: None,
            on_approval: None,
            on_method: None,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, mut msg: Value) {
        let obj = msg.as_object_mut().expect("RPC message must be a JSON object");
        obj.insert("jsonrpc".to_string(), json!("2.0"));
        let line = serde_json::to_string(&msg).expect("serialize RPC message");
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{line}").expect("write to mare stdin");
        stdin.flush().expect("flush mare stdin");
    }

    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "id": id, "method": method, "params": params }));
        id
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "method": method, "params": params }));
    }

    pub fn tool_update(&mut self, call_id: &str, partial: Value) {
        self.notify("tool.update", json!({ "callId": call_id, "partial": partial }));
    }

    pub fn read(&mut self) -> Value {
        self.read_timeout(RPC_TIMEOUT).unwrap_or_else(|| {
            self.kill_and_wait();
            panic!("timed out after {}s waiting for mare --rpc stdout line", RPC_TIMEOUT.as_secs());
        })
    }

    pub fn read_timeout(&mut self, timeout: Duration) -> Option<Value> {
        let rx = self.lines.as_ref().expect("stdout already closed");
        let line = match rx.recv_timeout(timeout) {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => {
                self.kill_and_wait();
                panic!("mare closed stdout");
            }
            Ok(Err(e)) => {
                self.kill_and_wait();
                panic!("read mare stdout: {e}");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.kill_and_wait();
                panic!("mare stdout reader disconnected");
            }
        };
        let msg: Value =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON on mare stdout ({e}): {line}"));
        assert_eq!(msg.get("jsonrpc").and_then(Value::as_str), Some("2.0"), "{msg}");
        Some(msg)
    }

    pub fn dispatch(&mut self, msg: Value) -> Option<Value> {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Some(msg);
        };
        if let Some(mut handler) = self.on_method.take() {
            let handled = handler(self, &msg);
            if self.on_method.is_none() {
                self.on_method = Some(handler);
            }
            if handled {
                return None;
            }
        }
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "event" => {
                if params.get("type").and_then(Value::as_str) == Some("status/changed")
                    && let Some(data) = params.get("data")
                {
                    self.statuses.push(data.clone());
                }
                self.events.push(params);
            }
            "ui.notify" => self.notices.push(params),
            "tool.call" => {
                self.tool_calls.push(params);
                let result =
                    if let Some(cb) = self.on_tool.as_mut() { cb(&msg) } else { Some(json!({ "content": "ok" })) };
                if let Some(result) = result {
                    self.send(json!({ "id": msg["id"], "result": result }));
                }
            }
            "callback.call" => {
                let arguments = params["arguments"].clone();
                self.hook_calls.push(arguments.clone());
                let call = &arguments["args"][0];
                let value = if let Some(cb) = self.on_hook.as_mut() {
                    cb(&arguments)
                } else if call.get("name").and_then(Value::as_str) == Some("bash") {
                    json!({ "decision": "deny", "reason": "denied by host" })
                } else {
                    Value::Null
                };
                self.send(json!({ "id": msg["id"], "result": { "value": value } }));
            }
            "approval.request" => {
                self.approvals.push(params.clone());
                let decision = if let Some(cb) = self.on_approval.as_mut() { cb(&params) } else { json!("deny") };
                let result = if decision.is_object() { decision } else { json!({ "decision": decision }) };
                self.send(json!({ "id": msg["id"], "result": result }));
            }
            "ui.select" | "ui.input" | "ui.confirm" => {
                self.send(json!({ "id": msg["id"], "result": {} }));
            }
            _ => {}
        }
        None
    }

    fn read_before(&mut self, deadline: Instant, what: &str) -> Value {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            self.kill_and_wait();
            panic!("timed out after {}s waiting for {what}", RPC_TIMEOUT.as_secs());
        }
        self.read_timeout(rem).unwrap_or_else(|| {
            self.kill_and_wait();
            panic!("timed out after {}s waiting for {what}", RPC_TIMEOUT.as_secs());
        })
    }

    pub fn wait(&mut self, rid: u64) -> Result<Value, Value> {
        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            let msg = self.read_before(deadline, &format!("rpc response id={rid}"));
            if let Some(resp) = self.dispatch(msg)
                && resp.get("id").and_then(Value::as_u64) == Some(rid)
            {
                if let Some(err) = resp.get("error") {
                    assert!(resp.get("result").is_none(), "error response must not contain result: {resp}");
                    return Err(err.clone());
                }
                assert!(resp.get("result").is_some(), "response must contain result or error: {resp}");
                return Ok(resp["result"].clone());
            }
        }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        let rid = self.request(method, params);
        self.wait(rid).unwrap_or_else(|err| panic!("rpc error on {method}: {err}"))
    }

    pub fn call_err(&mut self, method: &str, params: Value) -> Value {
        let rid = self.request(method, params);
        self.wait(rid).expect_err(&format!("expected rpc error on {method}"))
    }

    pub fn wait_status(&mut self, state: &str) {
        let deadline = Instant::now() + RPC_TIMEOUT;
        while self.statuses.last().and_then(|s| s.get("state")).and_then(Value::as_str) != Some(state) {
            let msg = self.read_before(deadline, &format!("status {state}"));
            self.dispatch(msg);
        }
    }

    pub fn wait_event(&mut self, kind: &str) -> Value {
        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            if let Some(pos) = self.events.iter().position(|e| e.get("type").and_then(Value::as_str) == Some(kind)) {
                return self.events.remove(pos);
            }
            let msg = self.read_before(deadline, &format!("event {kind}"));
            self.dispatch(msg);
        }
    }

    /// Close stdin without sending `shutdown` (for disconnect-mid-callback tests).
    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// Close stdin and wait up to 20s for the process to exit cleanly with status 0.
    pub fn wait_exit(&mut self) {
        self.stdin.take();
        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            match self.child.try_wait().expect("try_wait mare --rpc") {
                Some(status) => {
                    assert!(status.success(), "mare exited with {status}");
                    return;
                }
                None if Instant::now() < deadline => {
                    // sleep-ok: bounded poll waiting for child exit after RPC shutdown
                    std::thread::sleep(Duration::from_millis(20));
                }
                None => {
                    self.kill_and_wait();
                    panic!("timed out after {}s waiting for mare --rpc to exit", RPC_TIMEOUT.as_secs());
                }
            }
        }
    }

    /// Send `shutdown`, close stdin, and wait up to 20s for exit status 0.
    pub fn shutdown_and_wait(&mut self) {
        self.call("shutdown", json!({}));
        self.wait_exit();
    }

    /// Close stdin/stdout and kill the process (for crash-recovery and timeout cleanup).
    pub fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stdin.take();
        self.lines.take();
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Feed the existing client's real reader a known wire order, including the case where the
    // notification has already been consumed while waiting for the prompt reply.
    fn event_and_reply_in_order(event_first: bool) {
        let event = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"agent/tool-start"}}"#;
        let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"started":true}}"#;
        let (first, second) = if event_first { (event, reply) } else { (reply, event) };
        let script = format!("IFS= read -r request; printf '%s\\n' '{first}' '{second}'");
        let child =
            Command::new("sh").args(["-c", &script]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut client = RpcClient::from_child(child);
        assert_eq!(client.call("prompt", json!({}))["started"], true);
        assert_eq!(client.wait_event("agent/tool-start")["type"], "agent/tool-start");
        client.wait_exit();
    }

    #[test]
    fn web_rpc_event_before_prompt_reply_is_retained() {
        event_and_reply_in_order(true);
    }

    #[test]
    fn web_rpc_event_after_prompt_reply_is_read() {
        event_and_reply_in_order(false);
    }
}
