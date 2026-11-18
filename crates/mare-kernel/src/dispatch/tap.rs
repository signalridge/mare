//! Frontend taps: the bounded event stream each frontend reads.

use std::sync::Arc;

use mlua::MultiValue;

use crate::Kernel;
use crate::dispatch::runtime_fields::project_tap_arg;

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
    required: bool,
    selected: bool,
    committed: bool,
}

impl Drop for RequiredAdmission {
    fn drop(&mut self) {
        if !self.committed && self.tap.failure.borrow().is_none() {
            if self.required {
                self.tap.failure.send_replace(Some("required headless event admission was cancelled".into()));
            } else if self.selected {
                self.tap.add_skipped();
            }
        }
    }
}

impl ReliableTap {
    /// How this live tap takes `event`: `None` excluded, `Some(selected)` (false: tracking only).
    /// The one selection rule for delivery ([`Kernel::reliable_tap`]) and the bus's quiet check.
    fn select(&self, event: &str) -> Option<bool> {
        if self.failure.borrow().is_some() {
            return None;
        }
        (self.wants)(event)
    }
}

impl HeadlessTap {
    /// How this live tap takes `event` (`None`: excluded). The one selection rule for delivery
    /// ([`Kernel::headless_tap`]) and the bus's quiet check.
    fn select(&self, event: &str) -> Option<HeadlessSelection> {
        if self.failure.borrow().is_some() || self.tx.is_closed() {
            return None;
        }
        (self.wants)(event)
    }

    fn add_skipped(&self) {
        self.add_skipped_n(1);
    }

    fn add_skipped_n(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        use std::sync::atomic::Ordering;
        let _ = self.skipped.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(delta)));
    }

    fn failed(&self) -> Option<String> {
        self.failure.borrow().clone()
    }

    async fn send_required(&self, record: HeadlessRecord, selected: bool) -> Result<(), String> {
        let mut admission = RequiredAdmission { tap: self.clone(), required: true, selected: true, committed: false };
        if self.tx.send(HeadlessEvent { record, selected }).await.is_err() {
            let error = "headless event receiver closed".to_string();
            self.failure.send_replace(Some(error.clone()));
            return Err(error);
        }
        admission.committed = true;
        Ok(())
    }

    async fn admit(&self, event: TapEvent, selection: HeadlessSelection) -> Result<(), String> {
        // Ownership begins before the first await, including time spent behind another
        // producer's admission lock. Cancellation must either fail the stream or count loss.
        let mut pending = RequiredAdmission {
            tap: self.clone(),
            required: selection.required,
            selected: selection.selected,
            committed: false,
        };
        let _admission = self.admission.lock().await;
        let result = self.admit_locked(event, selection).await;
        pending.committed = result.is_ok();
        result
    }

    async fn admit_locked(&self, event: TapEvent, selection: HeadlessSelection) -> Result<(), String> {
        if let Some(error) = self.failed() {
            return Err(error);
        }
        use std::sync::atomic::Ordering;
        let skipped = self.skipped.swap(0, Ordering::AcqRel);
        if skipped > 0 {
            let marker = HeadlessRecord::Lagged { skipped };
            if selection.required {
                self.send_required(marker, true).await?;
            } else {
                match self.tx.try_send(HeadlessEvent { record: marker, selected: true }) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        self.add_skipped_n(skipped.saturating_add(u64::from(selection.selected)));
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
                    if selection.selected {
                        self.add_skipped();
                    }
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
        let mut pending = RequiredAdmission { tap: self.clone(), required: true, selected: true, committed: false };
        let _admission = self.admission.lock().await;
        if let Some(error) = self.failed() {
            return Err(error);
        }
        use std::sync::atomic::Ordering;
        let skipped = self.skipped.swap(0, Ordering::AcqRel);
        if skipped == 0 {
            pending.committed = true;
            return Ok(());
        }
        self.send_required(HeadlessRecord::Lagged { skipped }, true).await?;
        pending.committed = true;
        Ok(())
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

/// Events a tap never drops: public events read their `delivery` class from `protocol_events!`,
/// and non-registry events fall back to the policy below (approvals, turn/session boundaries,
/// shutdown). Everything else is dropped when the tap is full and coalesced into one
/// `kernel/tap-dropped {count}` event.
fn must_deliver(event: &str) -> bool {
    if let Some(delivery) = mare_protocol::event_registry::delivery_of(event) {
        return delivery == mare_protocol::event_registry::EventDelivery::Required;
    }
    matches!(event, "approval/requested" | "approval/resolved")
        || event.ends_with("/approval")
        || matches!(event, "tool/before" | "tool/rewrite" | "app/shutdown" | "trust/changed")
        || event.starts_with("session/")
}

impl Kernel {
    /// Subscribe a frontend to every kernel event. The channel is bounded (create it with
    /// [`TAP_CAPACITY`]); when it is full, policy-dispatched and other must-deliver events
    /// (approvals and their results, turn / session boundaries, shutdown) wait for room — the
    /// producer blocks, up to 5 s — while the rest are dropped and reported as one
    /// `kernel/tap-dropped {count}` event once there is room again.
    pub fn add_tap(&self, tx: tokio::sync::mpsc::Sender<TapEvent>) {
        self.st().taps.push(Tap { tx, dropped: Default::default(), wants: None });
        self.taps_changed();
    }

    /// [`Kernel::add_tap`] for a frontend that reads only some events: `wants(name)` picks
    /// them, and an event no tap wants is never converted to JSON. Same bounds and must-deliver
    /// rules for the events it gets (`kernel/tap-dropped` counts only those).
    pub fn add_tap_filtered(&self, tx: tokio::sync::mpsc::Sender<TapEvent>, wants: fn(&str) -> bool) {
        self.st().taps.push(Tap { tx, dropped: Default::default(), wants: Some(wants) });
        self.taps_changed();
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
        self.taps_changed();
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
        self.taps_changed();
        HeadlessTapHandle { failure: rx, tap }
    }

    /// Whether an event stream would take `event` now: a headless, reliable or plain tap whose
    /// filter selects it (or tracks it). The bus's quiet check (`bus.quiet`) skips the Rust entry
    /// only when no tap does and nothing listens on the tree.
    pub(crate) fn tapped(&self, event: &str) -> bool {
        if mare_protocol::headless::is_process_only(event) {
            return false;
        }
        let st = self.st();
        st.headless_taps.iter().any(|t| t.select(event).is_some())
            || st.reliable_taps.iter().any(|t| t.select(event).is_some())
            || st.taps.iter().any(|t| t.wants(event))
    }

    /// Whether a tap's filter may answer differently over time (reliable and headless taps use
    /// closures): the bus then asks
    /// [`Self::tapped`] every time instead of caching the answer per event name.
    pub(crate) fn taps_dynamic(&self) -> bool {
        let st = self.st();
        !st.reliable_taps.is_empty() || !st.headless_taps.is_empty()
    }

    /// A tap was added: the bus forgets the per-event answers it cached (a new tap may want an
    /// event no tap wanted). A removed tap needs nothing for correctness: a stale "wanted" (or a
    /// stale dynamic flag) may keep that event on the full path until the next change.
    fn taps_changed(&self) {
        if let Some(f) = self.bus("taps_changed") {
            let _ = f.call::<()>(self.taps_dynamic());
        }
    }

    async fn headless_tap(&self, event: &str, args: &MultiValue) {
        let taps: Vec<(HeadlessTap, HeadlessSelection)> = self
            .st()
            .headless_taps
            .iter()
            .filter_map(|tap| tap.select(event).map(|selection| (tap.clone(), selection)))
            .collect();
        if taps.is_empty() {
            return;
        }
        let payload = project_tap_arg(self.lua(), args).map_err(|e| e.to_string());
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
        let taps: Vec<(ReliableTap, bool)> = self
            .st()
            .reliable_taps
            .iter()
            .filter_map(|t| t.select(event).map(|selected| (t.clone(), selected)))
            .collect();
        if taps.is_empty() {
            return;
        }
        let payload = project_tap_arg(self.lua(), args).map_err(|e| e.to_string());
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
        let taps: Vec<Tap> = self.st().taps.iter().filter(|t| t.wants(event)).cloned().collect();
        if taps.is_empty() {
            return None;
        }
        let payload = match project_tap_arg(self.lua(), args) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(event, error = %e, "tap event conversion failed");
                self.handler_failed("tap", &format!("event tap for `{event}`"), Some(event), &e.to_string());
                return None;
            }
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
        if mare_protocol::headless::is_process_only(event) {
            return;
        }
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
        // a process-only event (the former local channel's) reaches no tap, in process or not
        if mare_protocol::headless::is_process_only(event) {
            return;
        }
        if must_deliver(event) {
            self.tap_wait(event, args).await
        } else {
            self.headless_tap(event, args).await;
            self.tap(event, args);
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn headless_filter_can_select_a_later_event() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let kernel = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let selected = Arc::new(AtomicBool::new(false));
        let filter = selected.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let _tap = kernel.add_headless_tap(
            tx,
            Arc::new(move |_| {
                filter.load(Ordering::SeqCst).then_some(HeadlessSelection { selected: true, required: false })
            }),
        );
        assert!(!kernel.tapped("probe/dynamic"));
        assert!(kernel.taps_dynamic(), "the bus must recheck a headless filter on each event");
        selected.store(true, Ordering::SeqCst);
        assert!(kernel.tapped("probe/dynamic"));
        kernel.tap_event("probe/dynamic", &mlua::MultiValue::new()).await;
        let event = rx.try_recv().expect("the later event was selected");
        let HeadlessRecord::Event(event) = event.record else { panic!("expected event") };
        assert_eq!(event.name, "probe/dynamic");
    }

    fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    async fn cancel_waiting_for_admission(required: bool) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (failure, failure_rx) = tokio::sync::watch::channel(None);
        let tap = HeadlessTap {
            tx,
            failure,
            skipped: Default::default(),
            admission: Default::default(),
            wants: Arc::new(|_| None),
        };
        let event = || TapEvent { name: "agent/message".into(), payload: serde_json::json!({}) };
        let selected = HeadlessSelection { required: true, selected: true };
        tap.admit(event(), selected).await.unwrap();
        let mut queue_waiter = Box::pin(tap.admit(event(), selected));
        assert!(
            poll_once(queue_waiter.as_mut()).is_pending(),
            "producer B must hold the lock while waiting for queue room"
        );
        assert!(tap.admission.try_lock().is_err());
        let mut lock_waiter = Box::pin(tap.admit(event(), HeadlessSelection { required, selected: true }));
        assert!(poll_once(lock_waiter.as_mut()).is_pending(), "producer C must wait for B's admission lock");
        drop(lock_waiter);
        if required {
            assert!(failure_rx.borrow().as_ref().is_some_and(|reason| reason.contains("cancelled")));
            drop(queue_waiter);
        } else {
            assert!(failure_rx.borrow().is_none());
            rx.recv().await.unwrap();
            queue_waiter.await.unwrap();
            rx.recv().await.unwrap();
            tap.flush_lagged().await.unwrap();
            assert!(matches!(rx.recv().await.unwrap().record, HeadlessRecord::Lagged { skipped: 1 }));
            assert!(failure_rx.borrow().is_none());
        }
    }

    #[tokio::test]
    async fn required_event_cancelled_before_admission_lock_fails_stream() {
        cancel_waiting_for_admission(true).await;
    }

    #[tokio::test]
    async fn observation_cancelled_before_admission_lock_is_counted() {
        cancel_waiting_for_admission(false).await;
    }

    #[tokio::test]
    async fn skipped_count_added_while_sending_lagged_is_not_lost() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (failure, failure_rx) = tokio::sync::watch::channel(None);
        let tap = HeadlessTap {
            tx,
            failure,
            skipped: Default::default(),
            admission: Default::default(),
            wants: Arc::new(|_| None),
        };
        let event = || TapEvent { name: "agent/message".into(), payload: serde_json::json!({}) };
        let required = HeadlessSelection { required: true, selected: true };
        let best_effort = HeadlessSelection { required: false, selected: true };

        // Fill the capacity-1 channel and seed an existing skipped count.
        tap.admit(event(), required).await.unwrap();
        tap.admit(event(), best_effort).await.unwrap();
        assert_eq!(tap.skipped.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Producer B acquires the admission lock and blocks sending Lagged { skipped: 1 }.
        let mut producer_b = Box::pin(tap.admit(event(), required));
        assert!(poll_once(producer_b.as_mut()).is_pending());
        assert!(tap.admission.try_lock().is_err());

        // Producer C waits for the admission lock and is cancelled while B is sending Lagged.
        let mut lock_waiter = Box::pin(tap.admit(event(), best_effort));
        assert!(poll_once(lock_waiter.as_mut()).is_pending());
        drop(lock_waiter);

        // Drain the initial event so B sends Lagged { skipped: 1 }, then drain Lagged so B finishes.
        assert!(matches!(rx.recv().await.unwrap().record, HeadlessRecord::Event(_)));
        assert!(poll_once(producer_b.as_mut()).is_pending());
        assert!(matches!(rx.recv().await.unwrap().record, HeadlessRecord::Lagged { skipped: 1 }));
        producer_b.await.unwrap();
        assert!(matches!(rx.recv().await.unwrap().record, HeadlessRecord::Event(_)));

        // The drop from C while B was sending Lagged must still be flushed.
        tap.flush_lagged().await.unwrap();
        assert!(matches!(rx.recv().await.unwrap().record, HeadlessRecord::Lagged { skipped: 1 }));
        assert!(failure_rx.borrow().is_none());
    }
}
