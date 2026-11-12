//! Frontend taps: the bounded event stream each frontend reads.

use std::sync::Arc;

use mlua::MultiValue;

use crate::Kernel;
use mare_shared::lua::lua_to_json;

#[derive(Debug, Clone)]
pub struct TapEvent {
    pub name: String,
    pub payload: serde_json::Value,
}

/// Capacity of each tap (the event stream a frontend reads: TUI, headless, RPC, ACP, peers,
/// child agents). Bounded so a frontend that stops reading can't grow mare's memory without
/// limit; see [`Kernel::add_tap`] for what happens when one is full.
pub const TAP_CAPACITY: usize = 4096;

/// How long a must-deliver event waits for room in a full tap before it is dropped (counted).
const TAP_BLOCK_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct Tap {
    tx: tokio::sync::mpsc::Sender<TapEvent>,
    /// events dropped since the last delivery: reported as one `kernel/tap-dropped {count}`
    dropped: Arc<std::sync::atomic::AtomicU64>,
    /// the events this tap subscribes to (`None`: all); the others are never converted for it
    wants: Option<fn(&str) -> bool>,
}

impl Tap {
    fn wants(&self, event: &str) -> bool {
        self.wants.is_none_or(|f| f(event))
    }
}

/// Events a tap never drops: security votes and their outcomes, turn and session boundaries,
/// shutdown — frontends decide exit codes and approvals on them. Everything else (streaming
/// deltas, status, UI notices) is dropped when the tap is full and coalesced into one
/// `kernel/tap-dropped {count}` event.
fn must_deliver(event: &str) -> bool {
    event.ends_with("/approval-result")
        || event.ends_with("/approval")
        || matches!(event, "tool/before" | "tool/rewrite" | "agent/turn-end" | "app/shutdown" | "trust/changed")
        || event.starts_with("session/")
}

impl Kernel {
    /// Provider extension points contain secrets and are available only to in-process plugins.
    pub fn is_private_event(event: &str) -> bool {
        matches!(event, "provider/request" | "provider/transport" | "provider/event")
    }

    /// Subscribe a frontend to every kernel event. The channel is bounded (create it with
    /// [`TAP_CAPACITY`]); when it is full, policy-dispatched and other must-deliver events
    /// (approvals and their results, turn / session boundaries, shutdown) wait for room — the
    /// producer blocks, up to 5 s — while the rest are dropped and reported as one
    /// `kernel/tap-dropped {count}` event once there is room again.
    pub fn add_tap(&self, tx: tokio::sync::mpsc::Sender<TapEvent>) {
        self.st().taps.push(Tap { tx, dropped: Default::default(), wants: None });
    }

    /// [`Kernel::add_tap`] for a frontend that reads only some events: `wants(name)` picks
    /// them, and an event no tap wants is never converted to JSON. Same bounds and must-deliver
    /// rules for the events it gets (`kernel/tap-dropped` counts only those).
    pub fn add_tap_filtered(&self, tx: tokio::sync::mpsc::Sender<TapEvent>, wants: fn(&str) -> bool) {
        self.st().taps.push(Tap { tx, dropped: Default::default(), wants: Some(wants) });
    }

    fn tap_payload(&self, event: &str, args: &MultiValue) -> Option<(Vec<Tap>, serde_json::Value)> {
        // These internal extension points carry provider credentials, complete requests, and
        // raw responses. Listeners may use them, but no frontend subscription may observe them.
        if Self::is_private_event(event) {
            return None;
        }
        let taps: Vec<Tap> = self.st().taps.iter().filter(|t| t.wants(event)).cloned().collect();
        if taps.is_empty() {
            return None;
        }
        let payload = match args.iter().next() {
            Some(v) => lua_to_json(self.lua(), v.clone()).unwrap_or(serde_json::Value::Null),
            None => serde_json::Value::Null,
        };
        Some((taps, payload))
    }

    /// Before an event goes into a tap that dropped some: one `kernel/tap-dropped {count}`.
    fn flush_dropped(t: &Tap) {
        use std::sync::atomic::Ordering;
        let n = t.dropped.swap(0, Ordering::Relaxed);
        if n > 0 {
            let ev = TapEvent { name: "kernel/tap-dropped".into(), payload: serde_json::json!({ "count": n }) };
            if t.tx.try_send(ev).is_err() {
                t.dropped.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    /// Deliver to the taps without waiting: a full tap drops the event (counted, coalesced).
    pub(crate) fn tap(&self, event: &str, args: &MultiValue) {
        use std::sync::atomic::Ordering;
        let Some((taps, payload)) = self.tap_payload(event, args) else { return };
        let mut dead = false;
        for t in &taps {
            Self::flush_dropped(t);
            match t.tx.try_send(TapEvent { name: event.to_string(), payload: payload.clone() }) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    t.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => dead = true,
            }
        }
        if dead {
            self.st().taps.retain(|t| !t.tx.is_closed());
        }
    }

    /// Deliver a must-deliver event: a full tap makes the producer wait (bounded by
    /// [`TAP_BLOCK_LIMIT`], then the event is dropped and counted).
    pub(crate) async fn tap_wait(&self, event: &str, args: &MultiValue) {
        use std::sync::atomic::Ordering;
        let Some((taps, payload)) = self.tap_payload(event, args) else { return };
        let mut dead = false;
        for t in &taps {
            Self::flush_dropped(t);
            let ev = TapEvent { name: event.to_string(), payload: payload.clone() };
            match tokio::time::timeout(TAP_BLOCK_LIMIT, t.tx.send(ev)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => dead = true,
                Err(_) => {
                    tracing::warn!("event tap full for {}s: `{event}` dropped", TAP_BLOCK_LIMIT.as_secs());
                    t.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if dead {
            self.st().taps.retain(|t| !t.tx.is_closed());
        }
    }

    pub(crate) async fn tap_event(&self, event: &str, args: &MultiValue) {
        if must_deliver(event) { self.tap_wait(event, args).await } else { self.tap(event, args) }
    }
}
