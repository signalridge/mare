//! Frontend taps: the bounded event stream each frontend reads.

use std::sync::Arc;

use mlua::MultiValue;

use crate::Kernel;
use mare_shared::lua::{lua_to_json, strict_lua_to_json};

#[derive(Debug, Clone)]
pub struct TapEvent {
    pub name: String,
    pub payload: serde_json::Value,
}

/// One admitted event holds its serialized-byte budget until the consumer releases it.
#[derive(Debug)]
pub struct ReliableEvent {
    pub event: TapEvent,
    /// Whether this event was selected for forwarding at admission; false means tracking only.
    pub selected: bool,
    _budget: tokio::sync::OwnedSemaphorePermit,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

/// Admission decision: excluded, tracking-only, or selected for the external stream.
pub type ReliableFilter = Arc<dyn Fn(&str) -> Option<bool>>;

#[derive(Debug, Clone, Copy)]
pub struct HeadlessSelection {
    pub selected: bool,
    pub required: bool,
}

/// A private record written to the headless protocol when selected best-effort events were
/// dropped. It is separate from ordinary event names so a plugin cannot impersonate it.
#[derive(Debug)]
pub enum HeadlessRecord {
    Event(TapEvent),
    Lagged { skipped: u64 },
}

#[derive(Debug)]
pub struct HeadlessEvent {
    pub record: HeadlessRecord,
    /// Whether the event belongs in the external stream; false records are frontend tracking.
    pub selected: bool,
}

pub type HeadlessFilter = Arc<dyn Fn(&str) -> Option<HeadlessSelection>>;

#[derive(Clone)]
pub(crate) struct ReliableTap {
    tx: tokio::sync::mpsc::Sender<ReliableEvent>,
    failure: tokio::sync::watch::Sender<Option<String>>,
    budget: Arc<tokio::sync::Semaphore>,
    slots: Arc<tokio::sync::Semaphore>,
    max_item: usize,
    wants: ReliableFilter,
}

#[derive(Clone)]
pub(crate) struct HeadlessTap {
    tx: tokio::sync::mpsc::Sender<HeadlessEvent>,
    failure: tokio::sync::watch::Sender<Option<String>>,
    skipped: Arc<std::sync::atomic::AtomicU64>,
    admission: Arc<tokio::sync::Mutex<()>>,
    wants: HeadlessFilter,
}

/// The consumer side of one headless tap. `flush_lagged` sends pending drop counts before the
/// frontend writes its terminal record.
pub struct HeadlessTapHandle {
    pub failure: tokio::sync::watch::Receiver<Option<String>>,
    tap: HeadlessTap,
}

impl HeadlessTapHandle {
    pub async fn flush_lagged(&self) -> Result<(), String> {
        self.tap.flush_lagged().await
    }
}

/// Dropping a required send while it waits for room must fail the stream visibly.
struct RequiredAdmission {
    tap: HeadlessTap,
    committed: bool,
}

impl Drop for RequiredAdmission {
    fn drop(&mut self) {
        if !self.committed && self.tap.failure.borrow().is_none() {
            self.tap.failure.send_replace(Some("required headless event admission was cancelled".into()));
        }
    }
}

impl HeadlessTap {
    fn add_skipped(&self) {
        use std::sync::atomic::Ordering;
        let _ = self.skipped.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(1)));
    }

    fn failed(&self) -> Option<String> {
        self.failure.borrow().clone()
    }

    async fn send_required(&self, record: HeadlessRecord, selected: bool) -> Result<(), String> {
        let mut admission = RequiredAdmission { tap: self.clone(), committed: false };
        if self.tx.send(HeadlessEvent { record, selected }).await.is_err() {
            let error = "headless event receiver closed".to_string();
            self.failure.send_replace(Some(error.clone()));
            return Err(error);
        }
        admission.committed = true;
        Ok(())
    }

    async fn admit(&self, event: TapEvent, selection: HeadlessSelection) -> Result<(), String> {
        let _admission = self.admission.lock().await;
        if let Some(error) = self.failed() {
            return Err(error);
        }
        use std::sync::atomic::Ordering;
        let skipped = self.skipped.load(Ordering::Relaxed);
        if skipped > 0 {
            let marker = HeadlessRecord::Lagged { skipped };
            if selection.required {
                self.send_required(marker, true).await?;
                self.skipped.store(0, Ordering::Relaxed);
            } else {
                match self.tx.try_send(HeadlessEvent { record: marker, selected: true }) {
                    Ok(()) => self.skipped.store(0, Ordering::Relaxed),
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        self.add_skipped();
                        return Ok(());
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        let error = "headless event receiver closed".to_string();
                        self.failure.send_replace(Some(error.clone()));
                        return Err(error);
                    }
                }
            }
        }

        let record = HeadlessRecord::Event(event);
        if selection.required {
            self.send_required(record, selection.selected).await
        } else {
            match self.tx.try_send(HeadlessEvent { record, selected: selection.selected }) {
                Ok(()) => Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    self.add_skipped();
                    Ok(())
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    let error = "headless event receiver closed".to_string();
                    self.failure.send_replace(Some(error.clone()));
                    Err(error)
                }
            }
        }
    }

    async fn flush_lagged(&self) -> Result<(), String> {
        let _admission = self.admission.lock().await;
        if let Some(error) = self.failed() {
            return Err(error);
        }
        use std::sync::atomic::Ordering;
        let skipped = self.skipped.swap(0, Ordering::Relaxed);
        if skipped == 0 {
            return Ok(());
        }
        self.send_required(HeadlessRecord::Lagged { skipped }, true).await
    }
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
    /// Events carrying process-local values or provider-private data are available only to
    /// in-process listeners and never enter frontend taps.
    pub fn is_private_event(event: &str) -> bool {
        matches!(
            event,
            "provider/request"
                | "provider/transport"
                | "provider/event"
                | "jobs/internal-changed"
                | "llm/model-changed"
        )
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

    /// Install a fail-closed, nonblocking subscriber. Overflow or conversion errors are sent
    /// on an independent watch channel, even when the event queue itself is full. The filter
    /// returns None for excluded events, Some(false) for tracking-only events and Some(true)
    /// for selected events; the result is captured once at admission.
    pub fn add_reliable_tap(
        &self,
        tx: tokio::sync::mpsc::Sender<ReliableEvent>,
        max_bytes: usize,
        max_item: usize,
        wants: ReliableFilter,
    ) -> tokio::sync::watch::Receiver<Option<String>> {
        let (failure, rx) = tokio::sync::watch::channel(None);
        let slots = Arc::new(tokio::sync::Semaphore::new(tx.max_capacity()));
        self.st().reliable_taps.push(ReliableTap {
            tx,
            failure,
            budget: Arc::new(tokio::sync::Semaphore::new(max_bytes)),
            slots,
            max_item,
            wants,
        });
        rx
    }

    /// Install the headless event stream. Its bound is a record count only: required records
    /// wait for room, while selected best-effort records are dropped and counted.
    pub fn add_headless_tap(
        &self,
        tx: tokio::sync::mpsc::Sender<HeadlessEvent>,
        wants: HeadlessFilter,
    ) -> HeadlessTapHandle {
        let (failure, rx) = tokio::sync::watch::channel(None);
        let tap = HeadlessTap {
            tx,
            failure,
            skipped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            admission: Arc::new(tokio::sync::Mutex::new(())),
            wants,
        };
        self.st().headless_taps.push(tap.clone());
        HeadlessTapHandle { failure: rx, tap }
    }

    async fn headless_tap(&self, event: &str, args: &MultiValue) {
        if Self::is_private_event(event) {
            return;
        }
        let taps: Vec<(HeadlessTap, HeadlessSelection)> = self
            .st()
            .headless_taps
            .iter()
            .filter(|tap| tap.failure.borrow().is_none() && !tap.tx.is_closed())
            .filter_map(|tap| (tap.wants)(event).map(|selection| (tap.clone(), selection)))
            .collect();
        if taps.is_empty() {
            return;
        }
        let payload = match args.iter().next() {
            Some(mlua::Value::Nil) | None => Ok(serde_json::Value::Null),
            Some(value) => strict_lua_to_json(self.lua(), value.clone()).map_err(|e| e.to_string()),
        };
        let payload = match payload {
            Ok(payload) => payload,
            Err(error) => {
                for (tap, _) in &taps {
                    tap.failure.send_replace(Some(format!("event conversion failed: {error}")));
                }
                self.st().headless_taps.retain(|tap| tap.failure.borrow().is_none() && !tap.tx.is_closed());
                return;
            }
        };
        for (tap, selection) in &taps {
            let event = TapEvent { name: event.into(), payload: payload.clone() };
            let _ = tap.admit(event, *selection).await;
        }
        self.st().headless_taps.retain(|tap| tap.failure.borrow().is_none() && !tap.tx.is_closed());
    }

    fn reliable_tap(&self, event: &str, args: &MultiValue) {
        if Self::is_private_event(event) {
            return;
        }
        let taps: Vec<(ReliableTap, bool)> = self
            .st()
            .reliable_taps
            .iter()
            .filter(|t| t.failure.borrow().is_none())
            .filter_map(|t| (t.wants)(event).map(|selected| (t.clone(), selected)))
            .collect();
        if taps.is_empty() {
            return;
        }
        let payload = match args.iter().next() {
            Some(mlua::Value::Nil) | None => Ok(serde_json::Value::Null),
            Some(v) => strict_lua_to_json(self.lua(), v.clone()).map_err(|e| e.to_string()),
        };
        let payload = match payload {
            Ok(payload) => payload,
            Err(error) => {
                for (tap, _) in &taps {
                    tap.failure.send_replace(Some(format!("event conversion failed: {error}")));
                }
                self.st().reliable_taps.retain(|t| t.failure.borrow().is_none());
                return;
            }
        };
        let size = match serde_json::to_vec(&serde_json::json!({ "type": event, "data": payload })) {
            Ok(bytes) => bytes.len().saturating_add(1),
            Err(error) => {
                for (tap, _) in &taps {
                    tap.failure.send_replace(Some(format!("event serialization failed: {error}")));
                }
                self.st().reliable_taps.retain(|t| t.failure.borrow().is_none());
                return;
            }
        };
        for (tap, selected) in &taps {
            let Ok(slot) = tap.slots.clone().try_acquire_owned() else {
                tap.failure.send_replace(Some("event count budget exceeded".into()));
                continue;
            };
            let permit = u32::try_from(size)
                .ok()
                .filter(|_| size <= tap.max_item)
                .and_then(|n| tap.budget.clone().try_acquire_many_owned(n).ok());
            let Some(permit) = permit else {
                tap.failure.send_replace(Some("event byte budget exceeded".into()));
                continue;
            };
            let record = ReliableEvent {
                event: TapEvent { name: event.into(), payload: payload.clone() },
                selected: *selected,
                _budget: permit,
                _slot: slot,
            };
            if tap.tx.try_send(record).is_err() {
                tap.failure.send_replace(Some("event queue closed or full".into()));
            }
        }
        self.st().reliable_taps.retain(|t| !t.tx.is_closed() && t.failure.borrow().is_none());
    }

    fn tap_payload(&self, event: &str, args: &MultiValue) -> Option<(Vec<Tap>, serde_json::Value)> {
        // Process-local values and provider-private extension points stay with Lua listeners;
        // no frontend tap can subscribe to them.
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
        self.reliable_tap(event, args);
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
        self.headless_tap(event, args).await;
        self.reliable_tap(event, args);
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
        if must_deliver(event) {
            self.tap_wait(event, args).await
        } else {
            self.headless_tap(event, args).await;
            self.tap(event, args);
        }
    }
}
