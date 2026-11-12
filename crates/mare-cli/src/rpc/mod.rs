//! Bidirectional RPC (`mare --rpc`, SPEC §5.8): JSON-RPC 2.0, one message per line on
//! stdin/stdout. Types and schema live in `mare-protocol`.
//!
//! * host → mare requests are handled concurrently (each in its own local task), so a long
//!   `prompt {wait: true}` never blocks the responses to mare's own callbacks;
//! * mare → host callbacks (`tool.call`, `hook.call`, `ui.*`) are JSON-RPC requests with ids
//!   `mare-<n>`; they time out after `callbackTimeoutMs` (default 30s) and fall back to the
//!   default behaviour (tool error, hook doesn't intervene, UI cancelled);
//! * everything the host registers (tools, hooks, UI forwarding) belongs to one connection ctx
//!   and is disposed when the connection closes;
//! * stdout carries protocol messages only — logs go to the log file.
//!
//! The same server also runs over a local socket for peer sessions (SPEC §5.11, see `peer.rs`):
//! [`serve`] takes any reader/writer pair. A socket connection is secondary — it never takes over
//! the session's UI (`ui.*` forwarding stays with the primary frontend) and `shutdown` only ends
//! that connection, not the session.
//!
//! Layout: the connection (`Conn`) and the helpers every handler shares live here; `access`
//! (which methods a connection may call), `dispatch` (host → mare requests), `options`,
//! `inbound` (peer messages), `host_tools` (host tools and hooks), `forward_approvals`,
//! `forward_ui` and `serve` (the connection loop) hold the rest.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use mlua::{AnyUserData, Function, MultiValue, Table, Value};
use serde_json::{Value as J, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use mare_host::Host;
use mare_protocol::{self as proto, Message, RequestId, codes, methods};
use mare_shared::lua::{json_to_lua, lua_to_json};

mod access;
mod dispatch;
mod forward_approvals;
mod forward_ui;
mod host_tools;
mod inbound;
mod options;
mod serve;

pub use serve::{run, serve_peer};

type Pending = RefCell<HashMap<String, oneshot::Sender<Result<J, proto::RpcError>>>>;

/// One RPC connection (single-threaded: everything runs on the main LocalSet).
struct Conn {
    host: Arc<Host>,
    out: mpsc::Sender<String>,
    pending: Pending,
    next_id: Cell<u64>,
    caps: RefCell<proto::ClientCapabilities>,
    timeout: Cell<Duration>,
    /// event filter (`events.subscribe`)
    include: RefCell<Option<Vec<String>>>,
    exclude: RefCell<Vec<String>>,
    /// connection ctx: owns host tools / hooks; disposed on disconnect
    ctx: AnyUserData,
    ctx_id: u64,
    /// original mare.ui functions while UI calls are forwarded to the host
    saved_ui: RefCell<Vec<(&'static str, Value)>>,
    shutdown: Cell<bool>,
    /// the host disconnected: new callbacks fail at once
    closed: Cell<bool>,
    /// the outgoing queue filled up (the host stopped reading): the connection is dropped
    overflowed: Cell<bool>,
    overflow_notify: tokio::sync::Notify,
    /// The output failed; newly scheduled turns must not start.
    output_lost: Cell<bool>,
    /// requests being handled right now (bounded by [`MAX_INFLIGHT`])
    inflight: Cell<usize>,
    /// the session's own frontend (stdio `--rpc`); peer socket connections are secondary
    primary: bool,
    /// peer socket: the connecting process's pid from the socket credentials (SO_PEERCRED /
    /// LOCAL_PEERPID), when the platform reports one
    peer_pid: Option<u32>,
    /// pending `peer.notify_when_idle` requests: one `peer.idle` on the next idle (or exit)
    idle_waiters: Cell<u32>,
    /// event notifications: per-connection sequence number, current session / turn ids
    seq: Cell<u64>,
    session_id: RefCell<Option<String>>,
    turn_id: RefCell<Option<String>>,
}

/// Outgoing lines queued for the writer; a host that stops reading is disconnected when full.
const OUT_QUEUE: usize = 4096;

impl Conn {
    /// Queue one outgoing line. The queue is bounded ([`OUT_QUEUE`]): a host that stops reading
    /// while the session keeps producing is disconnected instead of growing memory without limit
    /// (Codex app-server transport.rs:157-165 bounds its channels the same way).
    fn send(&self, m: &Message) {
        let Ok(s) = serde_json::to_string(m) else { return };
        match self.out.try_send(s) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.closed.replace(true) {
                    tracing::warn!(
                        "rpc: the host is not reading its output ({OUT_QUEUE} lines queued) — disconnecting"
                    );
                    self.overflowed.set(true);
                    self.overflow_notify.notify_one();
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    fn notify(&self, method: &str, params: J) {
        self.send(&Message::notification(method, params));
    }

    /// Send a callback request to the host and wait (with the connection timeout). `None` on
    /// timeout, error, or when the host closed the connection.
    async fn call(&self, method: &str, params: J) -> Option<J> {
        if self.closed.get() {
            return None;
        }
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("mare-{n}");
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(id.clone(), tx);
        self.send(&Message::request(RequestId::String(id.clone()), method, params));
        let r = tokio::time::timeout(self.timeout.get(), rx).await;
        self.pending.borrow_mut().remove(&id);
        match r {
            Ok(Ok(Ok(v))) => Some(v),
            Ok(Ok(Err(e))) => {
                tracing::debug!("rpc callback {method} failed: {}", e.message);
                None
            }
            _ => {
                tracing::debug!("rpc callback {method} timed out");
                None
            }
        }
    }

    fn wants(&self, event: &str) -> bool {
        let m = |pat: &String| match pat.strip_suffix('*') {
            Some(prefix) => event.starts_with(prefix),
            None => pat == event,
        };
        if self.exclude.borrow().iter().any(m) {
            return false;
        }
        match &*self.include.borrow() {
            // explicit include patterns may opt into internal events
            Some(inc) => inc.iter().any(m),
            // default: the same public event contract as `mare --json` (SPEC §5.1)
            None => proto::headless::is_public_with(event, &crate::headless::public_extra(&self.host)),
        }
    }
}

fn params<T: serde::de::DeserializeOwned + Default>(p: &Option<J>) -> Result<T, String> {
    match p {
        None | Some(J::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string()),
    }
}

fn params_req<T: serde::de::DeserializeOwned>(p: &Option<J>) -> Result<T, String> {
    serde_json::from_value(p.clone().unwrap_or(J::Null)).map_err(|e| e.to_string())
}

async fn call_service(host: &Host, service: &str, method: &str, args: Vec<J>) -> Result<J> {
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(json_to_lua(lua, &a)?);
    }
    let r = host.call_service(service, method, mv).await?;
    Ok(match r.into_iter().next() {
        Some(Value::Nil) | None => J::Null,
        Some(v) => lua_to_json(lua, v)?,
    })
}

fn ok() -> J {
    json!({ "ok": true })
}

fn new_turn_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
    format!("{:x}{:x}", t as u64, N.fetch_add(1, Ordering::Relaxed))
}
