//! Unified per-session bounded event log and stream cursors (`SPEC §5.8.3`).
//!
//! Public events enter one in-memory bounded ring per session (`SESSION_LOG_CAPACITY` entries /
//! `SESSION_LOG_MAX_BYTES` encoded bytes), encoded to JSON once at admission and assigned a
//! contiguous `seq` starting at 1 per `(session_id, session_epoch)`.
//!
//! Wire consumers (RPC, headless, ACP, and kernel taps) read by cursor without duplicating logs:
//! - Ordinary cursors receive `Lagged { from_seq, to_seq }` if evicted before reading.
//! - Fixed cursors (`headless`) pin the ring tail: `Required` events wait up to
//!   `TAP_BLOCK_LIMIT` before failing only that lagging stream; `Lossy` events never wait,
//!   updating `retain` latest state or counting `Dropped { count }` for later delivery.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mare_protocol::event_registry::{self, EventDelivery};
use mare_protocol::{EventParams, headless};
use mlua::MultiValue;
use serde_json::Value;
use tokio::sync::{Notify, mpsc, watch};

use crate::Kernel;
use crate::dispatch::runtime_fields::project_tap_arg;

/// Default maximum number of entries retained in a session's in-memory event log.
pub const SESSION_LOG_CAPACITY: usize = 4096;

/// Default maximum encoded JSON bytes retained in a session's in-memory event log (8 MiB).
pub const SESSION_LOG_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum encoded JSON size for a single event envelope (1 MiB).
pub const EVENT_MAX_BYTES: usize = 1024 * 1024;

/// Default maximum time a `required` event waits when a fixed-cursor consumer holds the log full.
pub const TAP_BLOCK_LIMIT: Duration = Duration::from_secs(5);

/// Channel capacity exported for legacy tap channels (`peer`, `acp`, `testkit`).
pub const TAP_CAPACITY: usize = SESSION_LOG_CAPACITY;

/// Configurable bounds for a session event log (production uses the module defaults).
#[derive(Clone, Copy, Debug)]
pub struct EventLogLimits {
    pub capacity: usize,
    pub max_bytes: usize,
    pub max_event_bytes: usize,
    pub block_limit: Duration,
}

impl Default for EventLogLimits {
    fn default() -> Self {
        Self {
            capacity: SESSION_LOG_CAPACITY,
            max_bytes: SESSION_LOG_MAX_BYTES,
            max_event_bytes: EVENT_MAX_BYTES,
            block_limit: TAP_BLOCK_LIMIT,
        }
    }
}

/// An admitted event stored in the session log with its unified envelope metadata.
#[derive(Clone, Debug)]
pub struct TapEvent {
    pub name: String,
    pub payload: Value,
    pub session_id: Option<String>,
    pub session_epoch: String,
    pub seq: u64,
    pub turn_id: Option<String>,
    pub ignorable: bool,
}

impl TapEvent {
    /// Build the wire `EventParams` envelope for RPC notifications and headless JSON lines.
    pub fn to_wire(&self) -> EventParams {
        EventParams {
            kind: self.name.clone(),
            session_id: self.session_id.clone(),
            session_epoch: Some(self.session_epoch.clone()),
            seq: self.seq,
            turn_id: self.turn_id.clone(),
            ignorable: self.ignorable.then_some(true),
            data: self.payload.clone(),
        }
    }
}

/// What a subscriber filter selects for a non-fixed cursor.
#[derive(Clone, Debug)]
pub struct ReliableEvent {
    pub event: TapEvent,
    pub selected: bool,
}

/// Headless filter decision: whether an event is emitted (`selected`) and whether delivery is
/// required (`required`, defaulting from the protocol event registry).
#[derive(Clone, Copy, Debug)]
pub struct HeadlessSelection {
    pub required: bool,
    pub selected: bool,
}

/// A record delivered to the headless `--json` stream consumer.
#[derive(Clone, Debug)]
pub enum HeadlessRecord {
    Event(TapEvent),
    Lagged { from_seq: u64, to_seq: u64 },
    Dropped { count: u64 },
}

#[derive(Clone, Debug)]
pub struct HeadlessEvent {
    pub record: HeadlessRecord,
    pub selected: bool,
}

/// A record read from an ordinary event log cursor.
#[derive(Clone, Debug)]
pub enum CursorRecord {
    Event { event: TapEvent, selected: bool },
    Lagged { from_seq: u64, to_seq: u64 },
    Dropped { count: u64 },
}

pub type TapFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type ReliableFilter = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;
pub type HeadlessFilter = Arc<dyn Fn(&str) -> Option<HeadlessSelection> + Send + Sync>;

#[derive(Clone)]
pub(crate) enum ConsumerFilter {
    All,
    Bool(TapFilter),
    Reliable(ReliableFilter),
    Headless(HeadlessFilter),
}

impl ConsumerFilter {
    fn select(&self, event: &str) -> Option<(bool, Option<bool>)> {
        match self {
            Self::All => Some((true, None)),
            Self::Bool(f) => f(event).then_some((true, None)),
            Self::Reliable(f) => f(event).map(|selected| (selected, None)),
            Self::Headless(f) => f(event).map(|sel| (sel.selected, Some(sel.required))),
        }
    }

    fn is_dynamic(&self) -> bool {
        matches!(self, Self::Bool(_) | Self::Reliable(_) | Self::Headless(_))
    }
}

enum DeliverySink {
    Cursor,
    Plain(mpsc::Sender<TapEvent>),
    Reliable(mpsc::Sender<ReliableEvent>),
}

struct LogEntry {
    offset: u64,
    event: TapEvent,
    encoded_bytes: usize,
}

struct PendingRetained {
    name: String,
    payload: Value,
    session_id: Option<String>,
    session_epoch: String,
    turn_id: Option<String>,
    ignorable: bool,
    encoded_bytes: usize,
}

struct ConsumerSlot {
    id: u64,
    fixed: bool,
    next_offset: u64,
    last_epoch: String,
    last_seq: u64,
    decisions: VecDeque<(u64, Option<bool>)>,
    dropped: u64,
    dropped_at_offset: u64,
    alive: bool,
    error: Option<String>,
    failure_tx: watch::Sender<Option<String>>,
    filter: ConsumerFilter,
    sink: DeliverySink,
    wake: Arc<Notify>,
}

impl ConsumerSlot {
    fn fail(&mut self, reason: String) {
        if self.alive {
            self.alive = false;
            self.error = Some(reason.clone());
            self.failure_tx.send_replace(Some(reason));
            self.wake.notify_waiters();
        }
    }
}

struct EventLogState {
    limits: EventLogLimits,
    public_extra: Vec<String>,
    epoch_counter: u64,
    session_id: Option<String>,
    session_epoch: String,
    next_seq: u64,
    active_turn_id: Option<String>,
    tail_offset: u64,
    total_bytes: usize,
    entries: VecDeque<LogEntry>,
    pending_retained: Vec<PendingRetained>,
    pending_required_waiters: usize,
    last_evicted_seq_by_epoch: HashMap<String, u64>,
    next_consumer_id: u64,
    consumers: Vec<ConsumerSlot>,
}

impl Default for EventLogState {
    fn default() -> Self {
        Self {
            limits: EventLogLimits::default(),
            public_extra: Vec::new(),
            epoch_counter: 1,
            session_id: None,
            session_epoch: "#1".to_string(),
            next_seq: 1,
            active_turn_id: None,
            tail_offset: 0,
            total_bytes: 0,
            entries: VecDeque::new(),
            pending_retained: Vec::new(),
            pending_required_waiters: 0,
            last_evicted_seq_by_epoch: HashMap::new(),
            next_consumer_id: 1,
            consumers: Vec::new(),
        }
    }
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn measure_wire_bytes(
    kind: &str,
    session_id: Option<&str>,
    session_epoch: &str,
    seq: u64,
    turn_id: Option<&str>,
    ignorable: bool,
    data: &Value,
) -> Result<usize, String> {
    let mut counter = ByteCounter(0);
    let write_str = |c: &mut ByteCounter, v: &str| {
        serde_json::to_writer(c, v).map_err(|e| format!("JSON serialization failed: {e}"))
    };
    // Exact byte count of `EventParams` serialization (`{"type":...,"data":...}`).
    counter.0 += 8; // {"type":
    write_str(&mut counter, kind)?;
    if let Some(sid) = session_id {
        counter.0 += 14; // ,"session_id":
        write_str(&mut counter, sid)?;
    }
    counter.0 += 17; // ,"session_epoch":
    write_str(&mut counter, session_epoch)?;
    counter.0 += 7 + seq.max(1).ilog10() as usize + 1; // ,"seq":N
    if let Some(tid) = turn_id {
        counter.0 += 11; // ,"turn_id":
        write_str(&mut counter, tid)?;
    }
    if ignorable {
        counter.0 += 17; // ,"ignorable":true
    }
    counter.0 += 8; // ,"data":
    serde_json::to_writer(&mut counter, data).map_err(|e| format!("JSON serialization failed: {e}"))?;
    counter.0 += 1; // }
    Ok(counter.0)
}

/// Shared bounded per-session event log backing all stream cursors and legacy tap sinks.
#[derive(Clone)]
pub struct EventLog {
    inner: Arc<EventLogInner>,
}

struct EventLogInner {
    state: Mutex<EventLogState>,
    required_gate: tokio::sync::Mutex<()>,
    space_wake: Arc<Notify>,
    dropped_epoch_seq: AtomicU64,
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self::with_limits(EventLogLimits::default())
    }

    pub fn with_limits(limits: EventLogLimits) -> Self {
        Self {
            inner: Arc::new(EventLogInner {
                state: Mutex::new(EventLogState { limits, ..EventLogState::default() }),
                required_gate: tokio::sync::Mutex::new(()),
                space_wake: Arc::new(Notify::new()),
                dropped_epoch_seq: AtomicU64::new(0),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EventLogState> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_limits(&self, limits: EventLogLimits) {
        let mut st = self.lock();
        st.limits = limits;
        drop(st);
        self.inner.space_wake.notify_waiters();
    }

    pub fn limits(&self) -> EventLogLimits {
        self.lock().limits
    }

    pub fn set_public_extra(&self, extra: Vec<String>) {
        self.lock().public_extra = extra;
    }

    /// Update the active session id, rotating `session_epoch` and restarting `seq` at 1 if changed.
    pub fn set_session(&self, session_id: Option<String>) {
        let mut st = self.lock();
        if st.session_id != session_id {
            rotate_epoch(&mut st, session_id);
        }
    }

    pub fn session_identity(&self) -> (Option<String>, String) {
        let st = self.lock();
        (st.session_id.clone(), st.session_epoch.clone())
    }

    pub(crate) fn tapped_status(&self, event: &str) -> (bool, bool) {
        if headless::is_process_only(event) {
            return (false, false);
        }
        let st = self.lock();
        let is_public = headless::is_public_with(event, &st.public_extra);
        if is_public {
            return (true, true);
        }
        (st.consumers.iter().any(|c| c.alive && c.filter.select(event).is_some()), false)
    }

    pub fn tapped(&self, event: &str) -> bool {
        self.tapped_status(event).0
    }

    pub fn taps_dynamic(&self) -> bool {
        let st = self.lock();
        st.consumers.iter().any(|c| c.alive && c.filter.is_dynamic())
    }

    /// Open an ordinary (`fixed = false`) cursor starting at the current log tail.
    pub fn open_cursor(&self, wants: ReliableFilter) -> EventCursor {
        let (cursor, _) = self.register_cursor(false, ConsumerFilter::Reliable(wants), DeliverySink::Cursor);
        cursor
    }

    /// Open a fixed-cursor (`fixed = true`) headless stream starting at the current log tail.
    pub fn open_headless_cursor(&self, wants: HeadlessFilter) -> (HeadlessTapHandle, HeadlessCursor) {
        let (cursor, failure) = self.register_cursor(true, ConsumerFilter::Headless(wants), DeliverySink::Cursor);
        let id = cursor.id;
        let handle = HeadlessTapHandle { failure, log: self.clone(), consumer_id: id };
        let hcursor = HeadlessCursor { inner: cursor };
        (handle, hcursor)
    }

    /// Attach a legacy unfiltered plain `mpsc` tap backed by an ordinary cursor.
    pub fn add_tap(&self, tx: mpsc::Sender<TapEvent>) {
        self.register_cursor(false, ConsumerFilter::All, DeliverySink::Plain(tx));
    }

    /// Attach a legacy filtered plain `mpsc` tap backed by an ordinary cursor.
    pub fn add_tap_filtered(&self, tx: mpsc::Sender<TapEvent>, f: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.register_cursor(false, ConsumerFilter::Bool(Arc::new(f)), DeliverySink::Plain(tx));
    }

    /// Attach a legacy reliable `mpsc` tap backed by an ordinary cursor.
    pub fn add_reliable_tap(
        &self,
        tx: mpsc::Sender<ReliableEvent>,
        wants: ReliableFilter,
    ) -> watch::Receiver<Option<String>> {
        let (_, failure) = self.register_cursor(false, ConsumerFilter::Reliable(wants), DeliverySink::Reliable(tx));
        failure
    }

    fn register_cursor(
        &self,
        fixed: bool,
        filter: ConsumerFilter,
        sink: DeliverySink,
    ) -> (EventCursor, watch::Receiver<Option<String>>) {
        let mut st = self.lock();
        let id = st.next_consumer_id;
        st.next_consumer_id += 1;
        let (failure_tx, failure_rx) = watch::channel(None);
        let wake = Arc::new(Notify::new());
        let next_offset = st.tail_offset;
        let last_epoch = st.session_epoch.clone();
        let last_seq = st.next_seq.saturating_sub(1);
        let active = matches!(sink, DeliverySink::Cursor);
        st.consumers.push(ConsumerSlot {
            id,
            fixed,
            next_offset,
            last_epoch,
            last_seq,
            decisions: VecDeque::new(),
            dropped: 0,
            dropped_at_offset: next_offset,
            alive: true,
            error: None,
            failure_tx,
            filter,
            sink,
            wake: wake.clone(),
        });
        drop(st);
        let cursor = EventCursor { log: self.clone(), id, wake, failure: failure_rx.clone(), active };
        (cursor, failure_rx)
    }

    /// Admit an already-encoded JSON event into the session log.
    ///
    /// Rejects oversized or non-serializable events before assigning `seq` or changing epoch.
    pub async fn admit_json(&self, event: &str, payload: Value) -> Result<(), String> {
        if headless::is_process_only(event) {
            return Ok(());
        }
        let (required, retain, ignorable, encoded_bytes, max_event_bytes) = {
            let st = self.lock();
            let public = headless::is_public_with(event, &st.public_extra);
            let mut filter_wants = false;
            let mut headless_required = false;
            for c in &st.consumers {
                if !c.alive {
                    continue;
                }
                if let Some((_, req_hint)) = c.filter.select(event) {
                    filter_wants = true;
                    if req_hint == Some(true) {
                        headless_required = true;
                    }
                }
            }
            if !public && !filter_wants {
                return Ok(());
            }
            let def = event_registry::find(event);
            let required = def.map(|d| d.delivery == EventDelivery::Required).unwrap_or(headless_required);
            let retain = def.is_some_and(|d| d.retain);
            let ignorable = def.is_some_and(|d| d.ignorable);
            let (tentative_sid, tentative_epoch, tentative_seq, tentative_turn) =
                compute_envelope_fields(&st, event, &payload);
            let encoded_bytes = measure_wire_bytes(
                event,
                tentative_sid.as_deref(),
                &tentative_epoch,
                tentative_seq,
                tentative_turn.as_deref(),
                ignorable,
                &payload,
            )?;
            (required, retain, ignorable, encoded_bytes, st.limits.max_event_bytes)
        };
        if encoded_bytes > max_event_bytes {
            return Err(format!("event_too_large: `{event}` is {encoded_bytes} bytes (max {max_event_bytes})"));
        }

        let delivery = if required { EventDelivery::Required } else { EventDelivery::Lossy };
        if delivery == EventDelivery::Lossy {
            self.admit_lossy(event, payload, encoded_bytes, retain, ignorable)?;
            return Ok(());
        }

        let _req_guard = self.inner.required_gate.lock().await;
        self.admit_required(event, payload, encoded_bytes, retain, ignorable).await
    }

    fn admit_lossy(
        &self,
        event: &str,
        payload: Value,
        encoded_bytes: usize,
        retain: bool,
        ignorable: bool,
    ) -> Result<(), String> {
        let mut st = self.lock();
        let limit_cap = st.limits.capacity;
        let limit_bytes = st.limits.max_bytes;
        if encoded_bytes > limit_bytes {
            return Err(format!("event_too_large: `{event}` is {encoded_bytes} bytes (max {limit_bytes})"));
        }
        evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
        if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
            flush_retained_locked(&mut st, Some(encoded_bytes));
            if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                commit_entry_locked(&mut st, event, payload, encoded_bytes, ignorable);
                return Ok(());
            }
        }
        // Full & pinned by an unread fixed-cursor consumer: never wait and never consume `seq`.
        let (session_id, session_epoch, _, turn_id) = compute_envelope_fields(&st, event, &payload);
        if retain {
            if let Some(existing) = st.pending_retained.iter_mut().find(|r| r.name == event) {
                existing.payload = payload;
                existing.session_id = session_id;
                existing.session_epoch = session_epoch;
                existing.turn_id = turn_id;
                existing.ignorable = ignorable;
                existing.encoded_bytes = encoded_bytes;
            } else {
                st.pending_retained.push(PendingRetained {
                    name: event.to_string(),
                    payload,
                    session_id,
                    session_epoch,
                    turn_id,
                    ignorable,
                    encoded_bytes,
                });
            }
        } else {
            let tail = st.tail_offset;
            for c in &mut st.consumers {
                if !c.alive {
                    continue;
                }
                if c.filter.select(event).is_some_and(|(selected, _)| selected) {
                    if c.dropped == 0 {
                        c.dropped_at_offset = tail;
                    }
                    c.dropped = c.dropped.saturating_add(1);
                    if !c.fixed {
                        c.wake.notify_waiters();
                    }
                }
            }
        }
        let _ = self.inner.dropped_epoch_seq.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn admit_required(
        &self,
        event: &str,
        payload: Value,
        encoded_bytes: usize,
        _retain: bool,
        ignorable: bool,
    ) -> Result<(), String> {
        struct WaiterGuard<'a> {
            log: &'a EventLog,
            active: bool,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut st = self.log.lock();
                    st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                }
            }
        }
        let block_limit = self.lock().limits.block_limit;
        let deadline = tokio::time::Instant::now() + block_limit;
        let mut waiter = WaiterGuard { log: self, active: false };
        loop {
            let notified = self.inner.space_wake.notified();
            {
                let mut st = self.lock();
                let limit_cap = st.limits.capacity;
                let limit_bytes = st.limits.max_bytes;
                if encoded_bytes > limit_bytes {
                    return Err(format!("event_too_large: `{event}` is {encoded_bytes} bytes (max {limit_bytes})"));
                }
                evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    commit_entry_locked(&mut st, event, payload, encoded_bytes, ignorable);
                    flush_retained_locked(&mut st, None);
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    fail_blocking_fixed_consumers(&mut st);
                    evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                    commit_entry_locked(&mut st, event, payload, encoded_bytes, ignorable);
                    flush_retained_locked(&mut st, None);
                    return Ok(());
                }
                if !waiter.active {
                    st.pending_required_waiters += 1;
                    waiter.active = true;
                }
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    fn flush_retained_and_wait(&self, consumer_id: u64) -> Result<(), String> {
        let mut st = self.lock();
        flush_retained_locked(&mut st, None);
        if let Some(c) = st.consumers.iter().find(|c| c.id == consumer_id) {
            if let Some(err) = &c.error {
                return Err(err.clone());
            }
            c.wake.notify_waiters();
        }
        Ok(())
    }

    fn next_for_cursor(&self, consumer_id: u64) -> Result<Option<CursorRecord>, String> {
        let mut st = self.lock();
        // Flush any pending retained state that now has room cleanly.
        flush_retained_locked(&mut st, None);
        let head_offset = st.entries.front().map_or(st.tail_offset, |e| e.offset);
        let head_epoch_seq = st.entries.front().map(|e| (e.event.session_epoch.clone(), e.event.seq));

        let idx = match st.consumers.iter().position(|c| c.id == consumer_id) {
            Some(i) => i,
            None => return Err("consumer closed".to_string()),
        };

        if !st.consumers[idx].alive {
            let err = st.consumers[idx].error.clone().unwrap_or_else(|| "consumer closed".to_string());
            return Err(err);
        }

        // Check if an ordinary cursor fell behind the evicted ring head.
        if !st.consumers[idx].fixed && st.consumers[idx].next_offset < head_offset {
            let (from_seq, to_seq, new_epoch, new_last_seq) =
                compute_lag_range(&st, &st.consumers[idx], head_epoch_seq);
            let c = &mut st.consumers[idx];
            while let Some((off, _)) = c.decisions.front() {
                if *off < head_offset {
                    c.decisions.pop_front();
                } else {
                    break;
                }
            }
            c.next_offset = head_offset;
            c.last_epoch = new_epoch;
            c.last_seq = new_last_seq;
            if from_seq <= to_seq {
                return Ok(Some(CursorRecord::Lagged { from_seq, to_seq }));
            }
        }

        // Check if accumulated unretained drops occurred at or before the current cursor offset.
        if st.consumers[idx].dropped > 0 && st.consumers[idx].next_offset >= st.consumers[idx].dropped_at_offset {
            let count = st.consumers[idx].dropped;
            st.consumers[idx].dropped = 0;
            return Ok(Some(CursorRecord::Dropped { count }));
        }

        let start_offset = st.consumers[idx].next_offset;
        if start_offset >= st.tail_offset {
            return Ok(None);
        }
        let mut scan = (start_offset - head_offset) as usize;
        let mut advanced_fixed = false;
        while scan < st.entries.len() {
            let entry_offset = st.entries[scan].offset;
            let entry_epoch = st.entries[scan].event.session_epoch.clone();
            let entry_seq = st.entries[scan].event.seq;
            let entry_event = st.entries[scan].event.clone();

            let decision = {
                let c = &mut st.consumers[idx];
                let d = pop_decision(c, entry_offset).or_else(|| c.filter.select(&entry_event.name).map(|(s, _)| s));
                c.next_offset = entry_offset + 1;
                c.last_epoch = entry_epoch;
                c.last_seq = entry_seq;
                if c.fixed {
                    advanced_fixed = true;
                }
                d
            };

            if let Some(selected) = decision {
                if advanced_fixed {
                    flush_retained_locked(&mut st, None);
                    self.inner.space_wake.notify_waiters();
                }
                return Ok(Some(CursorRecord::Event { event: entry_event, selected }));
            }
            // Filtered out: if drops were queued at or before the new offset, stop so next poll or now emits Dropped.
            if st.consumers[idx].dropped > 0 && st.consumers[idx].next_offset >= st.consumers[idx].dropped_at_offset {
                let count = st.consumers[idx].dropped;
                st.consumers[idx].dropped = 0;
                if advanced_fixed {
                    flush_retained_locked(&mut st, None);
                    self.inner.space_wake.notify_waiters();
                }
                return Ok(Some(CursorRecord::Dropped { count }));
            }
            scan += 1;
        }

        if advanced_fixed {
            flush_retained_locked(&mut st, None);
            self.inner.space_wake.notify_waiters();
        }
        if st.consumers[idx].dropped > 0 && st.consumers[idx].next_offset >= st.consumers[idx].dropped_at_offset {
            let count = st.consumers[idx].dropped;
            st.consumers[idx].dropped = 0;
            return Ok(Some(CursorRecord::Dropped { count }));
        }
        Ok(None)
    }

    fn close_cursor(&self, consumer_id: u64) {
        let mut st = self.lock();
        if let Some(pos) = st.consumers.iter().position(|c| c.id == consumer_id) {
            let was_fixed = st.consumers[pos].fixed;
            st.consumers.remove(pos);
            if was_fixed {
                flush_retained_locked(&mut st, None);
                self.inner.space_wake.notify_waiters();
            }
        }
    }
}

fn pop_decision(c: &mut ConsumerSlot, offset: u64) -> Option<bool> {
    while let Some((off, dec)) = c.decisions.front().copied() {
        if off < offset {
            c.decisions.pop_front();
        } else if off == offset {
            c.decisions.pop_front();
            return dec;
        } else {
            break;
        }
    }
    None
}

fn compute_lag_range(
    st: &EventLogState,
    c: &ConsumerSlot,
    head_epoch_seq: Option<(String, u64)>,
) -> (u64, u64, String, u64) {
    match head_epoch_seq {
        Some((head_epoch, head_seq)) => {
            if c.last_epoch == head_epoch {
                let from = c.last_seq.saturating_add(1);
                let to = head_seq.saturating_sub(1);
                (from, to, head_epoch, to)
            } else if head_seq > 1 {
                let to = head_seq.saturating_sub(1);
                (1, to, head_epoch, to)
            } else if let Some(&max_old) = st.last_evicted_seq_by_epoch.get(&c.last_epoch) {
                let from = c.last_seq.saturating_add(1);
                (from, max_old, head_epoch, 0)
            } else {
                (1, 0, head_epoch, 0)
            }
        }
        None => {
            let max_old = st.last_evicted_seq_by_epoch.get(&c.last_epoch).copied().unwrap_or(c.last_seq);
            let from = c.last_seq.saturating_add(1);
            (from, max_old, st.session_epoch.clone(), max_old)
        }
    }
}

fn compute_envelope_fields(
    st: &EventLogState,
    event: &str,
    payload: &Value,
) -> (Option<String>, String, u64, Option<String>) {
    let payload_id = payload.get("id").and_then(Value::as_str).map(str::to_string);
    let rotates = matches!(event, "session/changed" | "session/new")
        || (event == "session/start" && payload_id.is_some() && payload_id != st.session_id);
    let (session_id, session_epoch, seq) = if rotates {
        let next_sid = payload_id.or_else(|| st.session_id.clone());
        let next_cnt = st.epoch_counter + 1;
        let next_ep = format!("{}#{next_cnt}", next_sid.as_deref().unwrap_or(""));
        (next_sid, next_ep, 1)
    } else {
        (st.session_id.clone(), st.session_epoch.clone(), st.next_seq)
    };
    let turn_id = payload
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| (!rotates).then(|| st.active_turn_id.clone()).flatten());
    (session_id, session_epoch, seq, turn_id)
}

fn rotate_epoch(st: &mut EventLogState, next_session_id: Option<String>) {
    st.epoch_counter += 1;
    st.session_id = next_session_id;
    st.session_epoch = format!("{}#{}", st.session_id.as_deref().unwrap_or(""), st.epoch_counter);
    st.next_seq = 1;
    st.active_turn_id = None;
    st.pending_retained.clear();
}

fn has_room(st: &EventLogState, needed_bytes: usize, limit_cap: usize, limit_bytes: usize) -> bool {
    st.entries.len() < limit_cap && st.total_bytes.saturating_add(needed_bytes) <= limit_bytes
}

fn evict_unpinned(st: &mut EventLogState, needed_bytes: usize, limit_cap: usize, limit_bytes: usize) {
    while !has_room(st, needed_bytes, limit_cap, limit_bytes) {
        let Some(front) = st.entries.front() else { break };
        let front_offset = front.offset;
        let pinned = st.consumers.iter().any(|c| c.alive && c.fixed && c.next_offset <= front_offset);
        if pinned {
            break;
        }
        let evicted = st.entries.pop_front().expect("checked front");
        st.total_bytes = st.total_bytes.saturating_sub(evicted.encoded_bytes);
        st.last_evicted_seq_by_epoch.insert(evicted.event.session_epoch.clone(), evicted.event.seq);
        for c in &mut st.consumers {
            while let Some((off, _)) = c.decisions.front() {
                if *off <= evicted.offset {
                    c.decisions.pop_front();
                } else {
                    break;
                }
            }
        }
    }
}

fn fail_blocking_fixed_consumers(st: &mut EventLogState) {
    let Some(front_offset) = st.entries.front().map(|e| e.offset) else { return };
    for c in &mut st.consumers {
        if c.alive && c.fixed && c.next_offset <= front_offset {
            c.fail("event stream timed out waiting for slow consumer".to_string());
        }
    }
}

fn flush_retained_locked(st: &mut EventLogState, reserve_bytes: Option<usize>) {
    if st.pending_required_waiters > 0 {
        return;
    }
    let reserve = reserve_bytes.unwrap_or(0);
    let current_epoch = st.session_epoch.clone();
    let limit_cap = st.limits.capacity;
    let limit_bytes = st.limits.max_bytes;
    let i = 0;
    while i < st.pending_retained.len() {
        if st.pending_retained[i].session_epoch != current_epoch {
            st.pending_retained.remove(i);
            continue;
        }
        let needed = st.pending_retained[i].encoded_bytes + reserve;
        let extra_slot = usize::from(reserve_bytes.is_some());
        evict_unpinned(st, needed, limit_cap.saturating_sub(extra_slot), limit_bytes);
        if st.entries.len() + extra_slot < limit_cap && st.total_bytes.saturating_add(needed) <= limit_bytes {
            let item = st.pending_retained.remove(i);
            commit_entry_locked(st, &item.name, item.payload, item.encoded_bytes, item.ignorable);
        } else {
            break;
        }
    }
}

fn commit_entry_locked(st: &mut EventLogState, event: &str, payload: Value, encoded_bytes: usize, ignorable: bool) {
    let payload_id = payload.get("id").and_then(Value::as_str).map(str::to_string);
    let rotates = matches!(event, "session/changed" | "session/new")
        || (event == "session/start" && payload_id.is_some() && payload_id != st.session_id);
    if rotates {
        rotate_epoch(st, payload_id.or_else(|| st.session_id.clone()));
    }
    if event == "agent/start" {
        st.active_turn_id = payload.get("turn_id").and_then(Value::as_str).map(str::to_string);
    }

    let seq = st.next_seq;
    st.next_seq += 1;
    let offset = st.tail_offset;
    st.tail_offset += 1;

    let turn_id =
        payload.get("turn_id").and_then(Value::as_str).map(str::to_string).or_else(|| st.active_turn_id.clone());

    let tap_event = TapEvent {
        name: event.to_string(),
        payload,
        session_id: st.session_id.clone(),
        session_epoch: st.session_epoch.clone(),
        seq,
        turn_id,
        ignorable,
    };

    if event == "agent/end" {
        st.active_turn_id = None;
    }

    st.total_bytes += encoded_bytes;
    st.entries.push_back(LogEntry { offset, event: tap_event.clone(), encoded_bytes });

    // Capture admission-time filter decisions & immediately notify/deliver synchronous sinks.
    for c in &mut st.consumers {
        if !c.alive {
            continue;
        }
        let decision = c.filter.select(event).map(|(sel, _)| sel);
        match &c.sink {
            DeliverySink::Cursor => {
                if let Some(sel) = decision {
                    if c.decisions.len() < st.limits.capacity + 64 {
                        c.decisions.push_back((offset, Some(sel)));
                    }
                    c.wake.notify_waiters();
                } else if c.decisions.len() < st.limits.capacity + 64 {
                    c.decisions.push_back((offset, None));
                }
            }
            DeliverySink::Plain(tx) => {
                if decision == Some(true) {
                    match tx.try_send(tap_event.clone()) {
                        Ok(()) => {
                            c.next_offset = offset + 1;
                            c.last_epoch = tap_event.session_epoch.clone();
                            c.last_seq = seq;
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            c.alive = false;
                        }
                    }
                } else if decision.is_none() && c.next_offset == offset {
                    c.next_offset = offset + 1;
                }
            }
            DeliverySink::Reliable(tx) => {
                if let Some(sel) = decision {
                    match tx.try_send(ReliableEvent { event: tap_event.clone(), selected: sel }) {
                        Ok(()) => {
                            c.next_offset = offset + 1;
                            c.last_epoch = tap_event.session_epoch.clone();
                            c.last_seq = seq;
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            c.alive = false;
                        }
                    }
                } else if c.next_offset == offset {
                    c.next_offset = offset + 1;
                }
            }
        }
    }
    st.consumers.retain(|c| c.alive || !matches!(c.sink, DeliverySink::Plain(_)));
}

/// Cursor reading events, `Lagged`, and `Dropped` notifications from the shared `EventLog`.
pub struct EventCursor {
    log: EventLog,
    id: u64,
    wake: Arc<Notify>,
    failure: watch::Receiver<Option<String>>,
    active: bool,
}

impl EventCursor {
    pub fn failure(&self) -> watch::Receiver<Option<String>> {
        self.failure.clone()
    }

    pub fn close(&mut self) {
        if self.active {
            self.active = false;
            self.log.close_cursor(self.id);
        }
    }

    pub fn try_recv(&mut self) -> Result<Option<CursorRecord>, String> {
        if !self.active {
            return Ok(None);
        }
        self.log.next_for_cursor(self.id)
    }

    pub async fn recv(&mut self) -> Option<CursorRecord> {
        loop {
            if !self.active {
                return None;
            }
            let notified = self.wake.notified();
            match self.log.next_for_cursor(self.id) {
                Ok(Some(rec)) => return Some(rec),
                Ok(None) => {}
                Err(_) => return None,
            }
            notified.await;
        }
    }
}

impl Drop for EventCursor {
    fn drop(&mut self) {
        if self.active {
            self.log.close_cursor(self.id);
        }
    }
}

/// Fixed-cursor headless consumer reading `HeadlessEvent` directly from the shared `EventLog`.
pub struct HeadlessCursor {
    inner: EventCursor,
}

impl HeadlessCursor {
    pub fn close(&mut self) {
        self.inner.close();
    }

    pub fn try_recv(&mut self) -> Option<HeadlessEvent> {
        match self.inner.try_recv().ok().flatten()? {
            CursorRecord::Event { event, selected } => {
                Some(HeadlessEvent { record: HeadlessRecord::Event(event), selected })
            }
            CursorRecord::Lagged { from_seq, to_seq } => {
                Some(HeadlessEvent { record: HeadlessRecord::Lagged { from_seq, to_seq }, selected: true })
            }
            CursorRecord::Dropped { count } => {
                Some(HeadlessEvent { record: HeadlessRecord::Dropped { count }, selected: true })
            }
        }
    }

    pub async fn recv(&mut self) -> Option<HeadlessEvent> {
        match self.inner.recv().await? {
            CursorRecord::Event { event, selected } => {
                Some(HeadlessEvent { record: HeadlessRecord::Event(event), selected })
            }
            CursorRecord::Lagged { from_seq, to_seq } => {
                Some(HeadlessEvent { record: HeadlessRecord::Lagged { from_seq, to_seq }, selected: true })
            }
            CursorRecord::Dropped { count } => {
                Some(HeadlessEvent { record: HeadlessRecord::Dropped { count }, selected: true })
            }
        }
    }
}

/// Handle for a headless stream cursor: failure watch and end-of-turn flush.
#[derive(Clone)]
pub struct HeadlessTapHandle {
    pub failure: watch::Receiver<Option<String>>,
    log: EventLog,
    consumer_id: u64,
}

impl HeadlessTapHandle {
    pub fn failed(&self) -> Option<String> {
        self.failure.borrow().clone()
    }

    pub async fn flush_lagged(&self) -> Result<(), String> {
        self.log.flush_retained_and_wait(self.consumer_id)
    }
}

impl Kernel {
    pub fn event_log(&self) -> &EventLog {
        &self.0.event_log
    }

    pub fn set_event_log_limits(&self, limits: EventLogLimits) {
        self.0.event_log.set_limits(limits);
    }

    pub fn set_session_identity(&self, session_id: Option<String>) {
        self.0.event_log.set_session(session_id);
    }

    pub fn open_cursor(&self, wants: ReliableFilter) -> EventCursor {
        let cursor = self.0.event_log.open_cursor(wants);
        self.taps_changed();
        cursor
    }

    pub fn open_headless_cursor(&self, wants: HeadlessFilter) -> (HeadlessTapHandle, HeadlessCursor) {
        let pair = self.0.event_log.open_headless_cursor(wants);
        self.taps_changed();
        pair
    }

    pub fn add_tap(&self, tx: mpsc::Sender<TapEvent>) {
        self.0.event_log.add_tap(tx);
        self.taps_changed();
    }

    pub fn add_tap_filtered(&self, tx: mpsc::Sender<TapEvent>, f: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.0.event_log.add_tap_filtered(tx, f);
        self.taps_changed();
    }

    /// Add a legacy reliable `mpsc` tap (backed by an ordinary cursor on the shared event log).
    pub fn add_reliable_tap(
        &self,
        tx: mpsc::Sender<ReliableEvent>,
        _max_bytes: usize,
        _max_item: usize,
        wants: ReliableFilter,
    ) -> watch::Receiver<Option<String>> {
        let rx = self.0.event_log.add_reliable_tap(tx, wants);
        self.taps_changed();
        rx
    }

    pub(crate) fn tapped(&self, event: &str) -> bool {
        self.0.event_log.tapped(event)
    }

    pub(crate) fn taps_dynamic(&self) -> bool {
        self.0.event_log.taps_dynamic()
    }

    pub(crate) fn taps_changed(&self) {
        if let Some(f) = self.bus("taps_changed") {
            let _ = f.call::<()>(self.taps_dynamic());
        }
    }

    /// Encode Lua arguments once and admit the event into the bounded session event log.
    ///
    /// Public events propagate entry refusals (`event_too_large` / JSON encode error) back to the
    /// emitter (`SPEC §5.8.3`); non-public events observed by unfiltered internal taps record a
    /// tap problem without aborting internal dispatch.
    pub(crate) async fn tap_event(&self, event: &str, args: &MultiValue) -> mlua::Result<()> {
        let (wanted, is_public) = self.0.event_log.tapped_status(event);
        if !wanted {
            return Ok(());
        }
        let res = match project_tap_arg(self.lua(), args) {
            Ok(payload) => self.0.event_log.admit_json(event, payload).await,
            Err(e) => Err(e.to_string()),
        };
        match res {
            Ok(()) => Ok(()),
            Err(err) if is_public => Err(mlua::Error::runtime(err)),
            Err(err) => {
                self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &err);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod event_log_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn headless_filter_can_select_a_later_event() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let kernel = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let selected = Arc::new(AtomicBool::new(false));
        let filter = selected.clone();
        let (_tap, mut rx) = kernel.open_headless_cursor(Arc::new(move |_| {
            filter.load(Ordering::SeqCst).then_some(HeadlessSelection { selected: true, required: false })
        }));
        assert!(!kernel.tapped("probe/dynamic"));
        assert!(kernel.taps_dynamic(), "the bus must recheck a headless filter on each event");
        selected.store(true, Ordering::SeqCst);
        assert!(kernel.tapped("probe/dynamic"));
        kernel.tap_event("probe/dynamic", &mlua::MultiValue::new()).await.unwrap();
        let event = rx.try_recv().expect("the later event was selected");
        let HeadlessRecord::Event(event) = event.record else { panic!("expected event") };
        assert_eq!(event.name, "probe/dynamic");
    }

    fn poll_once<F: std::future::Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test]
    async fn single_log_assigns_contiguous_seq_and_rotates_epoch_on_session_change() {
        let log = EventLog::new();
        let mut all = log.open_cursor(Arc::new(|_| Some(true)));
        let mut only_end = log.open_cursor(Arc::new(|name| Some(name == "agent/end")));

        log.admit_json("session/start", serde_json::json!({"id": "sess-1", "resumed": false})).await.unwrap();
        log.admit_json("agent/start", serde_json::json!({"turn_id": "t-1", "text": "hi"})).await.unwrap();
        log.admit_json(
            "agent/end",
            serde_json::json!({"text": "done", "messages": [], "usage": {}, "termination_reason": "completed"}),
        )
        .await
        .unwrap();

        let Some(CursorRecord::Event { event: e1, .. }) = all.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { event: e2, .. }) = all.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { event: e3, .. }) = all.try_recv().unwrap() else { panic!() };
        assert_eq!((e1.seq, e2.seq, e3.seq), (1, 2, 3));
        assert_eq!(e1.session_id.as_deref(), Some("sess-1"));
        assert_eq!(e2.turn_id.as_deref(), Some("t-1"));
        assert_eq!(e3.turn_id.as_deref(), Some("t-1"));

        let Some(CursorRecord::Event { selected: s1, .. }) = only_end.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { selected: s2, .. }) = only_end.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { event: s3, selected: sel3 }) = only_end.try_recv().unwrap() else { panic!() };
        assert!(!s1 && !s2 && sel3);
        assert_eq!(s3.seq, 3);

        let ep1 = e1.session_epoch.clone();
        log.admit_json("session/changed", serde_json::json!({"id": "sess-2", "reason": "new"})).await.unwrap();
        let Some(CursorRecord::Event { event: e4, .. }) = all.try_recv().unwrap() else { panic!() };
        assert_ne!(e4.session_epoch, ep1);
        assert_eq!(e4.seq, 1);
        assert_eq!(e4.session_id.as_deref(), Some("sess-2"));
    }

    #[tokio::test]
    async fn lossy_retain_coalesces_while_blocked_and_unretained_counts_dropped() {
        let log = EventLog::with_limits(EventLogLimits {
            capacity: 2,
            max_bytes: 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            block_limit: Duration::from_secs(5),
        });
        let (handle, mut hcursor) =
            log.open_headless_cursor(Arc::new(|_| Some(HeadlessSelection { required: false, selected: true })));

        log.admit_json("agent/start", serde_json::json!({"turn_id": "t1", "text": "a"})).await.unwrap();
        log.admit_json("agent/turn-start", serde_json::json!({"turn": 1})).await.unwrap();
        // Full now (`next_offset == 0`): lossy unretained drops and counts, lossy retain keeps latest.
        log.admit_json("agent/notice", serde_json::json!({"level": "info", "text": "n1"})).await.unwrap();
        log.admit_json("agent/notice", serde_json::json!({"level": "info", "text": "n2"})).await.unwrap();
        log.admit_json(
            "status/changed",
            serde_json::json!({"state": "working", "message": "1", "session": {}, "seq": 1}),
        )
        .await
        .unwrap();
        log.admit_json("status/changed", serde_json::json!({"state": "idle", "message": "2", "session": {}, "seq": 2}))
            .await
            .unwrap();

        let mut req_fut = Box::pin(log.admit_json(
            "agent/end",
            serde_json::json!({"text": "ok", "messages": [], "usage": {}, "termination_reason": "completed"}),
        ));
        assert!(poll_once(req_fut.as_mut()).is_pending(), "required event must wait when fixed cursor stalls");

        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/start"));
        req_fut.await.unwrap();
        assert!(
            matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/turn-start")
        );
        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Dropped { count: 2 }));
        handle.flush_lagged().await.unwrap();
        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/end"));
        let last = hcursor.try_recv().unwrap();
        assert!(
            matches!(last.record, HeadlessRecord::Event(ev) if ev.name == "status/changed" && ev.payload["state"] == "idle")
        );
    }

    #[tokio::test]
    async fn stalled_fixed_cursor_fails_only_itself_while_ordinary_cursor_lags() {
        let log = EventLog::with_limits(EventLogLimits {
            capacity: 2,
            max_bytes: 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            block_limit: Duration::from_millis(5),
        });
        let (handle, mut hcursor) =
            log.open_headless_cursor(Arc::new(|_| Some(HeadlessSelection { required: true, selected: true })));
        let mut ord = log.open_cursor(Arc::new(|_| Some(true)));

        log.admit_json("agent/turn-end", serde_json::json!({"n": 1})).await.unwrap();
        log.admit_json("agent/turn-end", serde_json::json!({"n": 2})).await.unwrap();
        log.admit_json("agent/turn-end", serde_json::json!({"n": 3})).await.unwrap();

        assert!(handle.failed().is_some());
        assert!(hcursor.try_recv().is_none());

        // Add more events so ordinary cursor gets evicted across [1..=2] and receives Lagged {1, 2}.
        log.admit_json("agent/turn-end", serde_json::json!({"n": 4})).await.unwrap();
        assert!(ord.failure().borrow().is_none());
        let lag = ord.try_recv().unwrap().unwrap();
        assert!(matches!(lag, CursorRecord::Lagged { from_seq: 1, to_seq: 2 }), "got {lag:?}");
        let next = ord.try_recv().unwrap().unwrap();
        assert!(matches!(next, CursorRecord::Event { event, .. } if event.seq == 3));
    }
}
