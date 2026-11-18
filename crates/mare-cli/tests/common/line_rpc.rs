#[cfg(test)]
mod line_rpc_tests;

use std::time::Duration;

use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// Line-delimited JSON-RPC client for subprocess tests (`mare --rpc`, peer sockets, `mare acp`)
// ---------------------------------------------------------------------------------------------

/// Bound messages retained while a test waits for something else, as in the admission inbox.
pub const RPC_MAX_KEPT: usize = 100_000;

#[derive(Default)]
pub struct RpcMessageBuffer {
    messages: std::collections::VecDeque<Value>,
}

impl RpcMessageBuffer {
    pub fn ensure_capacity(&self, what: &str) {
        assert!(
            self.messages.len() < RPC_MAX_KEPT,
            "{what} never arrived; {} other messages kept",
            self.messages.len()
        );
    }

    pub fn push(&mut self, message: Value, what: &str) {
        self.ensure_capacity(what);
        self.messages.push_back(message);
    }

    pub fn pop(&mut self) -> Option<Value> {
        self.messages.pop_front()
    }

    pub fn take_matching(&mut self, predicate: impl FnMut(&Value) -> bool) -> Option<Value> {
        let position = self.messages.iter().position(predicate)?;
        self.messages.remove(position)
    }

    pub fn retain(&mut self, predicate: impl FnMut(&Value) -> bool) {
        self.messages.retain(predicate);
    }
}

/// Handle one frame read from the stream while waiting for a particular response.
fn dispatch_waiting<W: std::io::Write>(
    message: Value,
    id: u64,
    on_call: &mut Option<&mut dyn FnMut(&Value) -> Value>,
    kept: &mut RpcMessageBuffer,
    answered: &mut Vec<(Value, Value)>,
    writer: &mut W,
) -> Option<Value> {
    if message.get("method").is_none() && message["id"] == id {
        return Some(message);
    }
    if message.get("method").is_some()
        && let Some(callback_id) = message.get("id")
        && let Some(on_call) = on_call.as_mut()
    {
        assert!(answered.len() < RPC_MAX_KEPT, "the reply to {id} never arrived; too many requests answered");
        let result = on_call(&message);
        let response = json!({ "jsonrpc": "2.0", "id": callback_id, "result": result });
        writeln!(writer, "{response}").unwrap();
        writer.flush().unwrap();
        answered.push((message, response));
    } else {
        kept.push(message, &format!("the reply to {id}"));
    }
    None
}

pub struct LineRpc<R: std::io::BufRead, W: std::io::Write> {
    pub r: R,
    pub w: W,
    pub next: u64,
    kept: RpcMessageBuffer,
    /// Server requests answered automatically, paired with the responses sent.
    pub answered: Vec<(Value, Value)>,
}

impl<R: std::io::BufRead, W: std::io::Write> LineRpc<R, W> {
    pub fn new(r: R, w: W) -> Self {
        Self { r, w, next: 0, kept: RpcMessageBuffer::default(), answered: Vec::new() }
    }
    pub fn send(&mut self, v: Value) {
        writeln!(self.w, "{v}").unwrap();
        self.w.flush().unwrap();
    }
    fn read_stream(&mut self) -> std::io::Result<Option<Value>> {
        let mut line = String::new();
        if self.r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))))
    }
    pub fn read_optional(&mut self) -> std::io::Result<Option<Value>> {
        if let Some(message) = self.kept.pop() {
            return Ok(Some(message));
        }
        self.read_stream()
    }
    pub fn read(&mut self) -> Value {
        self.read_optional().unwrap().expect("connection closed")
    }
    /// Close the writer and drain buffered and subsequent messages until EOF.
    pub fn into_messages(self) -> impl Iterator<Item = Value> {
        let Self { r, w, kept, .. } = self;
        drop(w);
        let mut reader = LineRpc { r, w: std::io::sink(), next: 0, kept, answered: Vec::new() };
        std::iter::from_fn(move || reader.read_optional().unwrap())
    }
    /// Send a request without waiting; returns its id.
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }
    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }
    /// Read until the response to `id`; `on_call` answers server → client requests meanwhile.
    fn wait_inner(&mut self, id: u64, mut on_call: Option<&mut dyn FnMut(&Value) -> Value>) -> Value {
        if let Some(reply) = self.kept.take_matching(|m| m.get("method").is_none() && m["id"] == id) {
            return reply;
        }
        loop {
            let message = self.read_stream().unwrap().expect("connection closed");
            if let Some(reply) =
                dispatch_waiting(message, id, &mut on_call, &mut self.kept, &mut self.answered, &mut self.w)
            {
                return reply;
            }
        }
    }
    pub fn wait(&mut self, id: u64, mut on_call: impl FnMut(&Value) -> Value) -> Value {
        self.wait_inner(id, Some(&mut on_call))
    }
    pub fn call(&mut self, method: &str, params: Value, on_call: impl FnMut(&Value) -> Value) -> Value {
        let id = self.request(method, params);
        self.wait(id, on_call)
    }
    pub fn wait_holding(&mut self, id: u64) -> Value {
        self.wait_inner(id, None)
    }
    pub fn call_holding(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.wait_holding(id)
    }
}

/// Non-blocking line-delimited JSON-RPC client backed by a reader thread so `read_timeout`
/// genuinely respects deadlines even when the child process hangs without writing EOF.
pub struct TimedLineRpc<W: std::io::Write> {
    rx: std::sync::mpsc::Receiver<Result<Value, String>>,
    pub w: W,
    pub next: u64,
    kept: RpcMessageBuffer,
    /// Server requests answered automatically, paired with the responses sent.
    pub answered: Vec<(Value, Value)>,
}

impl<W: std::io::Write> TimedLineRpc<W> {
    pub fn new(mut r: impl std::io::BufRead + Send + 'static, w: W) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(RPC_MAX_KEPT);
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                match r.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err("connection closed (EOF)".to_string()));
                        break;
                    }
                    Ok(_) => {
                        let parsed =
                            serde_json::from_str::<Value>(&line).map_err(|e| format!("not JSON ({e}): {line}"));
                        let is_err = parsed.is_err();
                        if tx.send(parsed).is_err() || is_err {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("read error: {e}")));
                        break;
                    }
                }
            }
        });
        Self { rx, w, next: 0, kept: RpcMessageBuffer::default(), answered: Vec::new() }
    }

    pub fn send(&mut self, v: Value) {
        writeln!(self.w, "{v}").unwrap();
        self.w.flush().unwrap();
    }

    pub fn read_timeout(&mut self, deadline: std::time::Instant) -> Result<Value, String> {
        if let Some(message) = self.kept.pop() {
            return Ok(message);
        }
        self.read_stream_timeout(deadline)
    }

    fn read_stream_timeout(&mut self, deadline: std::time::Instant) -> Result<Value, String> {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("timed out waiting for RPC line".to_string()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("connection closed (EOF)".to_string()),
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn wait_inner(
        &mut self,
        id: u64,
        timeout: std::time::Duration,
        mut on_call: Option<&mut dyn FnMut(&Value) -> Value>,
    ) -> Result<Value, String> {
        let deadline = std::time::Instant::now() + timeout;
        if let Some(reply) = self.kept.take_matching(|m| m.get("method").is_none() && m["id"] == id) {
            return Ok(reply);
        }
        loop {
            let message = self.read_stream_timeout(deadline)?;
            if let Some(reply) =
                dispatch_waiting(message, id, &mut on_call, &mut self.kept, &mut self.answered, &mut self.w)
            {
                return Ok(reply);
            }
        }
    }

    pub fn wait_timeout(
        &mut self,
        id: u64,
        timeout: std::time::Duration,
        mut on_call: impl FnMut(&Value) -> Value,
    ) -> Result<Value, String> {
        self.wait_inner(id, timeout, Some(&mut on_call))
    }

    pub fn call(&mut self, method: &str, params: Value, on_call: impl FnMut(&Value) -> Value) -> Value {
        let id = self.request(method, params);
        self.wait_timeout(id, std::time::Duration::from_secs(30), on_call)
            .unwrap_or_else(|e| panic!("RPC call `{method}` failed: {e}"))
    }
    pub fn wait_holding_timeout(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        self.wait_inner(id, timeout, None)
    }
    pub fn call_holding(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.wait_holding_timeout(id, Duration::from_secs(30))
            .unwrap_or_else(|e| panic!("RPC call `{method}` failed: {e}"))
    }
}
