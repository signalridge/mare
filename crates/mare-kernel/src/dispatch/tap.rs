//! Unified per-session bounded event log and stream cursors (`SPEC §5.8.3`).
//!
//! Public events enter one in-memory bounded ring per session (`SESSION_LOG_CAPACITY` entries /
//! `SESSION_LOG_MAX_BYTES` encoded bytes), encoded to JSON once at admission and assigned a
//! contiguous `seq` starting at 1 per `(session_id, session_epoch)`.
//!
//! Wire consumers (RPC, headless, ACP, and kernel cursors) read by cursor without duplicating logs:
//! - Ordinary cursors receive `Lagged { from_seq, to_seq }` if evicted before reading.
//! - Fixed cursors (`headless`) pin the ring tail: `Required` events wait up to
//!   `TAP_BLOCK_LIMIT` before failing only that lagging stream; `Lossy` events never wait,
//!   updating `retain` latest state or counting `Dropped { count }` for later delivery.
//! - Oversized (`> EVENT_MAX_BYTES`) or unencodable events never enter the log, take no `seq`,
//!   record `Dropped { count }` on matching external consumers, and never throw to the emitter.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mare_protocol::event_registry::{self, EventDelivery};
use mare_protocol::{EventParams, headless};
use mlua::MultiValue;
use serde_json::Value;
use tokio::sync::{Notify, watch};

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

/// An admitted event materialized for a cursor with both its pre-encoded wire JSON and payload.
#[derive(Clone, Debug)]
pub struct TapEvent {
    pub name: String,
    pub payload: Value,
    pub session_id: Option<String>,
    pub session_epoch: String,
    pub seq: u64,
    pub turn_id: Option<String>,
    pub ignorable: bool,
    /// Serialized [`EventParams`] JSON encoded once at admission.
    pub wire_json: Arc<str>,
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

impl From<CursorRecord> for HeadlessEvent {
    fn from(rec: CursorRecord) -> Self {
        match rec {
            CursorRecord::Event { event, selected } => Self { record: HeadlessRecord::Event(event), selected },
            CursorRecord::Lagged { from_seq, to_seq } => {
                Self { record: HeadlessRecord::Lagged { from_seq, to_seq }, selected: true }
            }
            CursorRecord::Dropped { count } => Self { record: HeadlessRecord::Dropped { count }, selected: true },
        }
    }
}

/// A record read from an ordinary event log cursor.
#[derive(Clone, Debug)]
pub enum CursorRecord {
    Event { event: TapEvent, selected: bool },
    Lagged { from_seq: u64, to_seq: u64 },
    Dropped { count: u64 },
}

pub type ReliableFilter = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;
pub type HeadlessFilter = Arc<dyn Fn(&str) -> Option<HeadlessSelection> + Send + Sync>;

#[derive(Clone)]
enum ConsumerFilter {
    Reliable(ReliableFilter),
    Headless(HeadlessFilter),
}

impl ConsumerFilter {
    fn select(&self, event: &str) -> Option<(bool, Option<bool>)> {
        match self {
            Self::Reliable(f) => f(event).map(|selected| (selected, None)),
            Self::Headless(f) => f(event).map(|sel| (sel.selected, Some(sel.required))),
        }
    }
}

struct LogEntry {
    offset: u64,
    name: String,
    session_id: Option<String>,
    session_epoch: String,
    seq: u64,
    turn_id: Option<String>,
    ignorable: bool,
    wire_json: Arc<str>,
}

impl LogEntry {
    fn encoded_bytes(&self) -> usize {
        self.wire_json.len()
    }

    fn to_tap_event(&self) -> TapEvent {
        let payload = serde_json::from_str::<EventParams>(&self.wire_json).map(|e| e.data).unwrap_or(Value::Null);
        TapEvent {
            name: self.name.clone(),
            payload,
            session_id: self.session_id.clone(),
            session_epoch: self.session_epoch.clone(),
            seq: self.seq,
            turn_id: self.turn_id.clone(),
            ignorable: self.ignorable,
            wire_json: Arc::clone(&self.wire_json),
        }
    }
}

struct PendingRetained {
    name: String,
    payload: Value,
    session_epoch: String,
    turn_id: Option<String>,
    ignorable: bool,
    encoded_bytes: usize,
}

/// Which sessions a stream cursor receives events from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SessionTarget {
    /// Unscoped internal/legacy cursor receiving events from all sessions.
    Any,
    /// Only events belonging to this specific `session_id`.
    Exact(String),
    /// Only events emitted while no session is active (`session_id == None`).
    NoSession,
}

impl SessionTarget {
    pub fn matches(&self, event_session_id: Option<&str>) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(sid) => event_session_id == Some(sid.as_str()),
            Self::NoSession => event_session_id.is_none(),
        }
    }
}

impl From<Option<String>> for SessionTarget {
    fn from(session_id: Option<String>) -> Self {
        match session_id {
            Some(sid) => Self::Exact(sid),
            None => Self::NoSession,
        }
    }
}

/// Result of opening a session-scoped / resumptive event cursor (`SPEC §5.8.3`).
pub struct SubscribeCursorOutcome {
    pub mode: mare_protocol::SubscribeMode,
    pub session_epoch: String,
    pub seq: u64,
    pub cursor: EventCursor,
}

struct ConsumerSlot {
    id: u64,
    fixed: bool,
    target: SessionTarget,
    next_offset: u64,
    last_epoch: String,
    last_seq: u64,
    decisions: VecDeque<(u64, Option<bool>)>,
    pending_lag: Option<(u64, u64)>,
    dropped: u64,
    dropped_at_offset: u64,
    alive: bool,
    error: Option<String>,
    failure_tx: watch::Sender<Option<String>>,
    filter: ConsumerFilter,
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

    fn record_drop(&mut self, at_offset: u64) {
        if self.dropped == 0 {
            self.dropped_at_offset = at_offset;
        }
        self.dropped = self.dropped.saturating_add(1);
        if !self.fixed {
            self.wake.notify_waiters();
        }
    }

    fn take_pending_drop(&mut self) -> Option<CursorRecord> {
        if self.dropped > 0 && self.next_offset >= self.dropped_at_offset {
            let count = self.dropped;
            self.dropped = 0;
            Some(CursorRecord::Dropped { count })
        } else {
            None
        }
    }
}

struct EventLogState {
    limits: EventLogLimits,
    public_extra: Vec<String>,
    wire_projector: mare_shared::wire_projection::WireProjectorSlot,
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
            wire_projector: mare_shared::wire_projection::WireProjectorSlot::default(),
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

fn encode_wire_event(
    st: &EventLogState,
    kind: &str,
    seq: u64,
    turn_id: Option<&str>,
    ignorable: bool,
    data: &Value,
    apply_projector: bool,
) -> Result<Arc<str>, String> {
    let session_id = st.session_id.as_deref();
    let session_epoch = &st.session_epoch;
    let projected_data;
    let data = if apply_projector && let Some(proj) = st.wire_projector.active() {
        let mut copy = data.clone();
        proj.project_json(&mut copy);
        projected_data = copy;
        &projected_data
    } else {
        data
    };
    let mut buf = Vec::with_capacity(128);
    let write_field = |buf: &mut Vec<u8>, key: &str, val: &str| -> Result<(), serde_json::Error> {
        buf.extend_from_slice(key.as_bytes());
        serde_json::to_writer(buf, val)
    };
    (|| -> Result<(), serde_json::Error> {
        buf.push(b'{');
        write_field(&mut buf, "\"type\":", kind)?;
        if let Some(id) = session_id {
            write_field(&mut buf, ",\"session_id\":", id)?;
        }
        write_field(&mut buf, ",\"session_epoch\":", session_epoch)?;
        buf.extend_from_slice(format!(",\"seq\":{seq}").as_bytes());
        if let Some(tid) = turn_id {
            write_field(&mut buf, ",\"turn_id\":", tid)?;
        }
        if ignorable {
            buf.extend_from_slice(b",\"ignorable\":true");
        }
        buf.extend_from_slice(b",\"data\":");
        serde_json::to_writer(&mut buf, data)?;
        buf.push(b'}');
        Ok(())
    })()
    .map_err(|e| format!("JSON serialization failed: {e}"))?;
    let json = String::from_utf8(buf).map_err(|e| format!("UTF-8 serialization failed: {e}"))?;
    Ok(Arc::<str>::from(json))
}

/// Shared bounded per-session event log backing all wire stream cursors.
#[derive(Clone)]
pub struct EventLog {
    inner: Arc<EventLogInner>,
}

struct EventLogInner {
    state: Mutex<EventLogState>,
    required_gate: tokio::sync::Mutex<()>,
    space_wake: Arc<Notify>,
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

    /// Bind a VM-shared projector slot eagerly so pure-Rust `admit_json` calls also project.
    pub(crate) fn set_wire_projector_slot(&self, slot: mare_shared::wire_projection::WireProjectorSlot) {
        self.lock().wire_projector = slot;
    }

    pub fn set_wire_projector(&self, projector: mare_shared::wire_projection::WireProjector) {
        self.lock().wire_projector.set(projector);
    }

    /// Initialize or update session identity at startup (`#1` reused if log is still empty at seq 1).
    pub fn set_session(&self, session_id: Option<String>) {
        let mut st = self.lock();
        if st.entries.is_empty() && st.next_seq == 1 {
            st.session_id = session_id;
            st.session_epoch = format!("{}#{}", st.session_id.as_deref().unwrap_or(""), st.epoch_counter);
        } else if st.session_id != session_id {
            rotate_epoch(&mut st, session_id);
        }
    }

    /// Unconditionally rotate `session_epoch` and reset `seq` to 1 on session create/load/switch.
    pub fn switch_session(&self, session_id: Option<String>) {
        let mut st = self.lock();
        rotate_epoch(&mut st, session_id);
    }

    pub fn session_identity(&self) -> (Option<String>, String) {
        let st = self.lock();
        (st.session_id.clone(), st.session_epoch.clone())
    }

    pub fn session_tail(&self, target: &SessionTarget) -> (String, u64) {
        let st = self.lock();
        latest_session_epoch_and_tail(&st, target)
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
        let current_sid = st.session_id.as_deref();
        (
            st.consumers.iter().any(|c| c.alive && c.target.matches(current_sid) && c.filter.select(event).is_some()),
            false,
        )
    }

    pub fn tapped(&self, event: &str) -> bool {
        self.tapped_status(event).0
    }

    pub fn taps_dynamic(&self) -> bool {
        let st = self.lock();
        st.consumers.iter().any(|c| c.alive)
    }

    /// Open an ordinary (`fixed = false`) cursor starting at the current log tail.
    pub fn open_cursor(&self, wants: ReliableFilter) -> EventCursor {
        let (cursor, _) = self.register_cursor(false, SessionTarget::Any, ConsumerFilter::Reliable(wants), None);
        cursor
    }

    /// Open a cursor with a caller-supplied [`Notify`] (shared across a connection's cursors)
    /// and explicit [`SessionTarget`].
    pub fn open_scoped_cursor(
        &self,
        target: SessionTarget,
        wants: ReliableFilter,
        wake: Option<Arc<Notify>>,
    ) -> EventCursor {
        let (cursor, _) = self.register_cursor(false, target, ConsumerFilter::Reliable(wants), wake);
        cursor
    }

    /// Subscribe to `target` from `requested_epoch` / `last_seq` per `SPEC §5.8.3`.
    /// When `live_only` is true, starts at the current tail in `Live` mode without `lagged`.
    pub fn subscribe_cursor(
        &self,
        target: SessionTarget,
        requested_epoch: Option<&str>,
        last_seq: Option<u64>,
        live_only: bool,
        wants: ReliableFilter,
        wake: Option<Arc<Notify>>,
    ) -> SubscribeCursorOutcome {
        let mut st = self.lock();
        let (session_epoch, tail_seq) = latest_session_epoch_and_tail(&st, &target);
        let (mode, seq, next_offset, pending_lag, start_last_seq) = if live_only {
            (mare_protocol::SubscribeMode::Live, tail_seq + 1, st.tail_offset, None, tail_seq)
        } else if requested_epoch == Some(session_epoch.as_str()) && last_seq == Some(tail_seq) {
            (mare_protocol::SubscribeMode::Live, tail_seq + 1, st.tail_offset, None, tail_seq)
        } else if requested_epoch == Some(session_epoch.as_str())
            && let Some(ls) = last_seq
            && ls < tail_seq
        {
            let first_for_epoch =
                st.entries.iter().find(|e| target.matches(e.session_id.as_deref()) && e.session_epoch == session_epoch);
            if let Some(first) = first_for_epoch
                && first.seq <= ls + 1
                && let Some(replay_entry) = st.entries.iter().find(|e| {
                    target.matches(e.session_id.as_deref()) && e.session_epoch == session_epoch && e.seq == ls + 1
                })
            {
                (mare_protocol::SubscribeMode::Replay, ls + 1, replay_entry.offset, None, ls)
            } else {
                // Interim until api-m4-3 replaces this with a baseline snapshot.
                let from_seq = ls.saturating_add(1).min(tail_seq);
                (
                    mare_protocol::SubscribeMode::Baseline,
                    tail_seq + 1,
                    st.tail_offset,
                    (tail_seq > 0 && from_seq <= tail_seq).then_some((from_seq, tail_seq)),
                    tail_seq,
                )
            }
        } else {
            // Missing `last_seq`, mismatched `session_epoch`, or `last_seq > tail` -> baseline.
            (
                mare_protocol::SubscribeMode::Baseline,
                tail_seq + 1,
                st.tail_offset,
                (tail_seq > 0).then_some((1, tail_seq)),
                tail_seq,
            )
        };

        let (cursor, _) = self.push_consumer_locked(
            &mut st,
            false,
            target,
            next_offset,
            session_epoch.clone(),
            start_last_seq,
            pending_lag,
            ConsumerFilter::Reliable(wants),
            wake,
        );
        drop(st);
        SubscribeCursorOutcome { mode, session_epoch, seq, cursor }
    }

    /// Open a fixed-cursor (`fixed = true`) headless stream starting at the current log tail.
    pub fn open_headless_cursor(&self, wants: HeadlessFilter) -> (HeadlessTapHandle, HeadlessCursor) {
        let (cursor, failure) = self.register_cursor(true, SessionTarget::Any, ConsumerFilter::Headless(wants), None);
        let id = cursor.id;
        let handle = HeadlessTapHandle { failure, log: self.clone(), consumer_id: id };
        let hcursor = HeadlessCursor { inner: cursor };
        (handle, hcursor)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_consumer_locked(
        &self,
        st: &mut EventLogState,
        fixed: bool,
        target: SessionTarget,
        next_offset: u64,
        last_epoch: String,
        last_seq: u64,
        pending_lag: Option<(u64, u64)>,
        filter: ConsumerFilter,
        wake: Option<Arc<Notify>>,
    ) -> (EventCursor, watch::Receiver<Option<String>>) {
        let id = st.next_consumer_id;
        st.next_consumer_id += 1;
        let (failure_tx, failure_rx) = watch::channel(None);
        let wake = wake.unwrap_or_else(|| Arc::new(Notify::new()));
        st.consumers.push(ConsumerSlot {
            id,
            fixed,
            target,
            next_offset,
            last_epoch,
            last_seq,
            decisions: VecDeque::new(),
            pending_lag,
            dropped: 0,
            dropped_at_offset: next_offset,
            alive: true,
            error: None,
            failure_tx,
            filter,
            wake: wake.clone(),
        });
        let cursor = EventCursor { log: self.clone(), id, wake, failure: failure_rx.clone(), active: true };
        (cursor, failure_rx)
    }

    fn register_cursor(
        &self,
        fixed: bool,
        target: SessionTarget,
        filter: ConsumerFilter,
        wake: Option<Arc<Notify>>,
    ) -> (EventCursor, watch::Receiver<Option<String>>) {
        let mut st = self.lock();
        let next_offset = st.tail_offset;
        let (last_epoch, last_seq) = latest_session_epoch_and_tail(&st, &target);
        self.push_consumer_locked(&mut st, fixed, target, next_offset, last_epoch, last_seq, None, filter, wake)
    }

    fn record_refusal_drop(&self, event: &str) {
        let mut st = self.lock();
        record_drop_for_matching_locked(&mut st, event);
    }

    /// Admit a JSON event into the session log, projecting through the VM wire projector if active.
    ///
    /// Oversized or unencodable events never enter the log and take no `seq`: instead every
    /// matching external stream consumer receives `Dropped { count }`, and `Err` is returned only
    /// on JSON serialization failure so the kernel can record a diagnostic without throwing to
    /// the emitter.
    pub async fn admit_json(&self, event: &str, mut payload: Value) -> Result<(), String> {
        if headless::is_process_only(event) {
            return Ok(());
        }
        let encoded = {
            let mut st = self.lock();
            let public = headless::is_public_with(event, &st.public_extra);
            let mut filter_wants = false;
            let mut headless_required = false;
            for c in &st.consumers {
                if !c.alive {
                    continue;
                }
                if c.target.matches(st.session_id.as_deref())
                    && let Some((_, req_hint)) = c.filter.select(event)
                {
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
            if let Some(proj) = st.wire_projector.active() {
                proj.project_json(&mut payload);
            }
            let turn_id = derive_turn_id(&st, event, &payload);
            let wire_json =
                match encode_wire_event(&st, event, st.next_seq, turn_id.as_deref(), ignorable, &payload, false) {
                    Ok(wire_json) => wire_json,
                    Err(err) => {
                        record_drop_for_matching_locked(&mut st, event);
                        return Err(err);
                    }
                };
            if wire_json.len() > st.limits.max_event_bytes {
                record_drop_for_matching_locked(&mut st, event);
                return Ok(());
            }
            (required, retain, ignorable, st.session_epoch.clone(), st.next_seq, wire_json)
        };
        let (required, retain, ignorable, encoded_epoch, encoded_seq, wire_json) = encoded;

        if !required {
            self.admit_lossy(event, payload, wire_json, retain, ignorable);
            return Ok(());
        }

        let _req_guard = self.inner.required_gate.lock().await;
        self.admit_required(event, &payload, wire_json, encoded_epoch, encoded_seq, ignorable).await
    }

    fn admit_lossy(&self, event: &str, payload: Value, wire_json: Arc<str>, retain: bool, ignorable: bool) {
        let mut st = self.lock();
        let encoded_bytes = wire_json.len();
        let limit_cap = st.limits.capacity;
        let limit_bytes = st.limits.max_bytes;
        // S4: yield ring capacity to waiting Required events rather than stealing slots on wake.
        if st.pending_required_waiters == 0 && encoded_bytes <= limit_bytes {
            evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
            if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                flush_retained_locked(&mut st, Some(encoded_bytes));
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    commit_entry_locked(&mut st, event, &payload, ignorable, Some(wire_json));
                    return;
                }
            }
        }
        // Full, pinned, or yielding to Required: never wait and never consume `seq`.
        let session_epoch = st.session_epoch.clone();
        let turn_id = derive_turn_id(&st, event, &payload);
        if retain {
            if let Some(existing) = st.pending_retained.iter_mut().find(|r| r.name == event) {
                existing.payload = payload;
                existing.session_epoch = session_epoch;
                existing.turn_id = turn_id;
                existing.ignorable = ignorable;
                existing.encoded_bytes = encoded_bytes;
            } else {
                st.pending_retained.push(PendingRetained {
                    name: event.to_string(),
                    payload,
                    session_epoch,
                    turn_id,
                    ignorable,
                    encoded_bytes,
                });
            }
        } else {
            record_drop_for_matching_locked(&mut st, event);
        }
    }

    async fn admit_required(
        &self,
        event: &str,
        payload: &Value,
        wire_json: Arc<str>,
        encoded_epoch: String,
        encoded_seq: u64,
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
        let encoded_bytes = wire_json.len();
        loop {
            let notified = self.inner.space_wake.notified();
            {
                let mut st = self.lock();
                let limit_cap = st.limits.capacity;
                let limit_bytes = st.limits.max_bytes;
                if encoded_bytes > limit_bytes {
                    record_drop_for_matching_locked(&mut st, event);
                    return Ok(());
                }
                evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    let pre = (st.session_epoch == encoded_epoch && st.next_seq == encoded_seq).then_some(wire_json);
                    commit_entry_locked(&mut st, event, payload, ignorable, pre);
                    flush_retained_locked(&mut st, None);
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    if waiter.active {
                        st.pending_required_waiters = st.pending_required_waiters.saturating_sub(1);
                        waiter.active = false;
                    }
                    // Fail blocking fixed consumers until unpinned eviction frees enough room.
                    while !has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                        evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                        if has_room(&st, encoded_bytes, limit_cap, limit_bytes)
                            || !fail_next_blocking_fixed_consumer(&mut st)
                        {
                            break;
                        }
                    }
                    evict_unpinned(&mut st, encoded_bytes, limit_cap, limit_bytes);
                    if has_room(&st, encoded_bytes, limit_cap, limit_bytes) {
                        let pre =
                            (st.session_epoch == encoded_epoch && st.next_seq == encoded_seq).then_some(wire_json);
                        commit_entry_locked(&mut st, event, payload, ignorable, pre);
                        flush_retained_locked(&mut st, None);
                    } else {
                        record_drop_for_matching_locked(&mut st, event);
                    }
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
        flush_retained_locked(&mut st, None);
        let head_offset = st.entries.front().map_or(st.tail_offset, |e| e.offset);

        let idx = match st.consumers.iter().position(|c| c.id == consumer_id) {
            Some(i) => i,
            None => return Err("consumer closed".to_string()),
        };

        if !st.consumers[idx].alive {
            let err = st.consumers[idx].error.clone().unwrap_or_else(|| "consumer closed".to_string());
            return Err(err);
        }

        let head_epoch_seq = match &st.consumers[idx].target {
            SessionTarget::Any => st.entries.front(),
            other => st.entries.iter().find(|e| other.matches(e.session_id.as_deref())),
        }
        .map(|e| (e.session_epoch.clone(), e.seq));

        // Ordinary cursor fell behind the evicted ring head -> emit `Lagged { from_seq, to_seq }`.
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

        if let Some((from_seq, to_seq)) = st.consumers[idx].pending_lag.take()
            && from_seq <= to_seq
        {
            return Ok(Some(CursorRecord::Lagged { from_seq, to_seq }));
        }

        if let Some(dropped) = st.consumers[idx].take_pending_drop() {
            return Ok(Some(dropped));
        }

        let start_offset = st.consumers[idx].next_offset;
        if start_offset >= st.tail_offset {
            return Ok(None);
        }
        let mut scan = (start_offset - head_offset) as usize;
        let mut advanced_fixed = false;
        while scan < st.entries.len() {
            let entry_offset = st.entries[scan].offset;
            let entry_name = st.entries[scan].name.clone();
            let entry_session_id = st.entries[scan].session_id.clone();
            let entry_epoch = st.entries[scan].session_epoch.clone();
            let entry_seq = st.entries[scan].seq;

            let decision = {
                let c = &mut st.consumers[idx];
                let matches_session = c.target.matches(entry_session_id.as_deref());
                let d = if matches_session {
                    pop_decision(c, entry_offset).or_else(|| c.filter.select(&entry_name).map(|(s, _)| s))
                } else {
                    let _ = pop_decision(c, entry_offset);
                    None
                };
                c.next_offset = entry_offset + 1;
                if matches_session {
                    c.last_epoch = entry_epoch;
                    c.last_seq = entry_seq;
                }
                if c.fixed {
                    advanced_fixed = true;
                }
                d
            };

            if let Some(selected) = decision {
                let tap_event = st.entries[scan].to_tap_event();
                if advanced_fixed {
                    flush_retained_locked(&mut st, None);
                    self.inner.space_wake.notify_waiters();
                }
                return Ok(Some(CursorRecord::Event { event: tap_event, selected }));
            }
            if let Some(dropped) = st.consumers[idx].take_pending_drop() {
                if advanced_fixed {
                    flush_retained_locked(&mut st, None);
                    self.inner.space_wake.notify_waiters();
                }
                return Ok(Some(dropped));
            }
            scan += 1;
        }

        if advanced_fixed {
            flush_retained_locked(&mut st, None);
            self.inner.space_wake.notify_waiters();
        }
        Ok(st.consumers[idx].take_pending_drop())
    }

    fn clear_cursor_decisions(&self, consumer_id: u64) {
        let mut st = self.lock();
        if let Some(c) = st.consumers.iter_mut().find(|c| c.id == consumer_id) {
            c.decisions.clear();
        }
    }

    fn close_cursor(&self, consumer_id: u64) {
        let mut st = self.lock();
        if let Some(pos) = st.consumers.iter().position(|c| c.id == consumer_id) {
            let was_fixed = st.consumers[pos].fixed;
            st.consumers.remove(pos);
            prune_stale_evicted_epochs(&mut st);
            if was_fixed {
                flush_retained_locked(&mut st, None);
                self.inner.space_wake.notify_waiters();
            }
        }
    }
}

fn record_drop_for_matching_locked(st: &mut EventLogState, event: &str) {
    let tail = st.tail_offset;
    let sid = st.session_id.as_deref();
    for c in &mut st.consumers {
        if c.alive && c.target.matches(sid) && c.filter.select(event).is_some_and(|(selected, _)| selected) {
            c.record_drop(tail);
        }
    }
}

fn latest_session_epoch_and_tail(st: &EventLogState, target: &SessionTarget) -> (String, u64) {
    if target.matches(st.session_id.as_deref()) {
        return (st.session_epoch.clone(), st.next_seq.saturating_sub(1));
    }
    if let Some(last) = st.entries.iter().rev().find(|e| target.matches(e.session_id.as_deref())) {
        return (last.session_epoch.clone(), last.seq);
    }
    match target {
        SessionTarget::Exact(sid) => {
            let prefix = format!("{sid}#");
            if let Some((epoch, seq)) = st
                .last_evicted_seq_by_epoch
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).and_then(|n| n.parse::<u64>().ok()).map(|n| (n, k, *v)))
                .max_by_key(|(n, _, _)| *n)
                .map(|(_, k, v)| (k.clone(), v))
            {
                (epoch, seq)
            } else {
                (format!("{sid}#0"), 0)
            }
        }
        SessionTarget::NoSession => ("#0".to_string(), 0),
        SessionTarget::Any => (st.session_epoch.clone(), st.next_seq.saturating_sub(1)),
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
            let next_epoch = match c.target {
                SessionTarget::Any => st.session_epoch.clone(),
                _ => c.last_epoch.clone(),
            };
            (from, max_old, next_epoch, max_old)
        }
    }
}

fn derive_turn_id(st: &EventLogState, event: &str, payload: &Value) -> Option<String> {
    payload
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| (event != "agent/start").then(|| st.active_turn_id.clone()).flatten())
}

fn rotate_epoch(st: &mut EventLogState, next_session_id: Option<String>) {
    st.epoch_counter += 1;
    st.session_id = next_session_id;
    st.session_epoch = format!("{}#{}", st.session_id.as_deref().unwrap_or(""), st.epoch_counter);
    st.next_seq = 1;
    st.active_turn_id = None;
    st.pending_retained.clear();
    prune_stale_evicted_epochs(st);
}

fn prune_stale_evicted_epochs(st: &mut EventLogState) {
    let mut keep: HashSet<&str> = HashSet::new();
    keep.insert(st.session_epoch.as_str());
    for entry in &st.entries {
        keep.insert(entry.session_epoch.as_str());
    }
    for c in &st.consumers {
        if c.alive {
            keep.insert(c.last_epoch.as_str());
        }
    }
    st.last_evicted_seq_by_epoch.retain(|epoch, _| keep.contains(epoch.as_str()));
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
        st.total_bytes = st.total_bytes.saturating_sub(evicted.encoded_bytes());
        st.last_evicted_seq_by_epoch.insert(evicted.session_epoch, evicted.seq);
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
    prune_stale_evicted_epochs(st);
}

fn fail_next_blocking_fixed_consumer(st: &mut EventLogState) -> bool {
    let Some(front_offset) = st.entries.front().map(|e| e.offset) else { return false };
    let mut failed_any = false;
    for c in &mut st.consumers {
        if c.alive && c.fixed && c.next_offset <= front_offset {
            c.fail("event stream timed out waiting for slow consumer".to_string());
            failed_any = true;
        }
    }
    failed_any
}

fn flush_retained_locked(st: &mut EventLogState, reserve_bytes: Option<usize>) {
    if st.pending_required_waiters > 0 {
        return;
    }
    let reserve = reserve_bytes.unwrap_or(0);
    let current_epoch = st.session_epoch.clone();
    let limit_cap = st.limits.capacity;
    let limit_bytes = st.limits.max_bytes;
    let extra_slot = usize::from(reserve_bytes.is_some());
    while let Some(head) = st.pending_retained.first() {
        if head.session_epoch != current_epoch {
            st.pending_retained.remove(0);
            continue;
        }
        let needed = head.encoded_bytes + reserve;
        evict_unpinned(st, needed, limit_cap.saturating_sub(extra_slot), limit_bytes);
        if st.entries.len() + extra_slot < limit_cap && st.total_bytes.saturating_add(needed) <= limit_bytes {
            let item = st.pending_retained.remove(0);
            commit_entry_locked(st, &item.name, &item.payload, item.ignorable, None);
        } else {
            break;
        }
    }
}

fn commit_entry_locked(
    st: &mut EventLogState,
    event: &str,
    payload: &Value,
    ignorable: bool,
    pre_encoded: Option<Arc<str>>,
) {
    if event == "agent/start" {
        st.active_turn_id = payload.get("turn_id").and_then(Value::as_str).map(str::to_string);
    }

    let seq = st.next_seq;
    let turn_id = derive_turn_id(st, event, payload);
    let wire_json = match pre_encoded {
        Some(wire) => wire,
        None => match encode_wire_event(st, event, seq, turn_id.as_deref(), ignorable, payload, true) {
            Ok(wire) => wire,
            Err(_) => {
                record_drop_for_matching_locked(st, event);
                return;
            }
        },
    };

    st.next_seq += 1;
    let offset = st.tail_offset;
    st.tail_offset += 1;
    if event == "agent/end" {
        st.active_turn_id = None;
    }

    st.total_bytes += wire_json.len();
    st.entries.push_back(LogEntry {
        offset,
        name: event.to_string(),
        session_id: st.session_id.clone(),
        session_epoch: st.session_epoch.clone(),
        seq,
        turn_id,
        ignorable,
        wire_json,
    });

    let current_sid = st.session_id.as_deref();
    for c in &mut st.consumers {
        if !c.alive {
            continue;
        }
        let decision = c.target.matches(current_sid).then(|| c.filter.select(event).map(|(sel, _)| sel)).flatten();
        if c.decisions.len() < st.limits.capacity + 64 {
            c.decisions.push_back((offset, decision));
        }
        if decision.is_some() {
            c.wake.notify_waiters();
        }
    }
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

    pub fn clear_decisions(&self) {
        if self.active {
            self.log.clear_cursor_decisions(self.id);
        }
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
        self.inner.try_recv().ok().flatten().map(HeadlessEvent::from)
    }

    pub async fn recv(&mut self) -> Option<HeadlessEvent> {
        self.inner.recv().await.map(HeadlessEvent::from)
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

    pub fn switch_session_identity(&self, session_id: Option<String>) {
        self.0.event_log.switch_session(session_id);
    }

    pub fn open_cursor(&self, wants: ReliableFilter) -> EventCursor {
        let cursor = self.0.event_log.open_cursor(wants);
        self.taps_changed();
        cursor
    }

    pub fn open_scoped_cursor(
        &self,
        target: SessionTarget,
        wants: ReliableFilter,
        wake: Option<Arc<Notify>>,
    ) -> EventCursor {
        let cursor = self.0.event_log.open_scoped_cursor(target, wants, wake);
        self.taps_changed();
        cursor
    }

    pub fn subscribe_cursor(
        &self,
        target: SessionTarget,
        requested_epoch: Option<&str>,
        last_seq: Option<u64>,
        live_only: bool,
        wants: ReliableFilter,
        wake: Option<Arc<Notify>>,
    ) -> SubscribeCursorOutcome {
        let outcome = self.0.event_log.subscribe_cursor(target, requested_epoch, last_seq, live_only, wants, wake);
        self.taps_changed();
        outcome
    }

    pub fn open_headless_cursor(&self, wants: HeadlessFilter) -> (HeadlessTapHandle, HeadlessCursor) {
        let pair = self.0.event_log.open_headless_cursor(wants);
        self.taps_changed();
        pair
    }

    pub(crate) fn tapped(&self, event: &str) -> bool {
        self.0.event_log.tapped(event)
    }

    pub(crate) fn taps_dynamic(&self) -> bool {
        self.0.event_log.taps_dynamic()
    }

    pub fn taps_changed(&self) {
        if let Some(f) = self.bus("taps_changed") {
            let _ = f.call::<()>(self.taps_dynamic());
        }
    }

    /// Encode Lua arguments once and admit the event into the bounded session event log.
    ///
    /// Oversized or unencodable events never enter the log and take no `seq`: instead matching
    /// external stream consumers record `Dropped`, and errors are never thrown back to the emitter.
    pub(crate) async fn tap_event(&self, event: &str, args: &MultiValue) {
        if !self.0.event_log.tapped(event) {
            return;
        }
        let payload = match project_tap_arg(self.lua(), args) {
            Ok(payload) => payload,
            Err(err) => {
                self.0.event_log.record_refusal_drop(event);
                self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &err.to_string());
                return;
            }
        };
        if let Err(err) = self.0.event_log.admit_json(event, payload).await {
            self.handler_failed("kernel", &format!("event tap for `{event}`"), None, &err);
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
        kernel.tap_event("probe/dynamic", &mlua::MultiValue::new()).await;
        let event = rx.try_recv().expect("the later event was selected");
        let HeadlessRecord::Event(event) = event.record else { panic!("expected event") };
        assert_eq!(event.name, "probe/dynamic");
    }

    fn poll_once<F: std::future::Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test]
    async fn single_log_assigns_contiguous_seq_and_rotates_epoch_on_session_switch() {
        let log = EventLog::new();
        let mut all = log.open_cursor(Arc::new(|_| Some(true)));
        let mut only_end = log.open_cursor(Arc::new(|name| Some(name == "agent/end")));

        log.set_session(Some("sess-1".into()));
        log.admit_json("agent/start", serde_json::json!({"turn_id": "t-1", "text": "hi"})).await.unwrap();
        log.admit_json(
            "agent/end",
            serde_json::json!({"text": "done", "messages": [], "usage": {}, "termination_reason": "completed"}),
        )
        .await
        .unwrap();

        let Some(CursorRecord::Event { event: e1, .. }) = all.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { event: e2, .. }) = all.try_recv().unwrap() else { panic!() };
        assert_eq!((e1.seq, e2.seq), (1, 2));
        assert_eq!(e1.session_id.as_deref(), Some("sess-1"));
        assert_eq!(e1.turn_id.as_deref(), Some("t-1"));
        assert_eq!(e2.turn_id.as_deref(), Some("t-1"));
        assert_eq!(e1.session_epoch, "sess-1#1");

        let Some(CursorRecord::Event { selected: s1, .. }) = only_end.try_recv().unwrap() else { panic!() };
        let Some(CursorRecord::Event { event: s2, selected: sel2 }) = only_end.try_recv().unwrap() else { panic!() };
        assert!(!s1 && sel2);
        assert_eq!(s2.seq, 2);

        log.switch_session(Some("sess-2".into()));
        log.admit_json("session/changed", serde_json::json!({"id": "sess-2", "reason": "new"})).await.unwrap();
        let Some(CursorRecord::Event { event: e3, .. }) = all.try_recv().unwrap() else { panic!() };
        assert_ne!(e3.session_epoch, e1.session_epoch);
        assert_eq!(e3.seq, 1);
        assert_eq!(e3.session_id.as_deref(), Some("sess-2"));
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

        // While Required waits, a concurrent Lossy event must yield and count Dropped instead of stealing the slot.
        log.admit_json("agent/notice", serde_json::json!({"level": "info", "text": "yield-to-req"})).await.unwrap();

        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/start"));
        req_fut.await.unwrap();
        assert!(
            matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/turn-start")
        );
        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Dropped { count: 3 }));
        handle.flush_lagged().await.unwrap();
        assert!(matches!(hcursor.try_recv().unwrap().record, HeadlessRecord::Event(ev) if ev.name == "agent/end"));
        let last = hcursor.try_recv().unwrap();
        assert!(
            matches!(last.record, HeadlessRecord::Event(ev) if ev.name == "status/changed" && ev.payload["state"] == "idle")
        );
    }

    #[tokio::test]
    async fn stalled_fixed_cursor_fails_only_itself_while_ordinary_cursor_lags_and_prunes_epochs() {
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

        log.admit_json("agent/turn-end", serde_json::json!({"n": 4})).await.unwrap();
        assert!(ord.failure().borrow().is_none());
        let lag = ord.try_recv().unwrap().unwrap();
        assert!(matches!(lag, CursorRecord::Lagged { from_seq: 1, to_seq: 2 }), "got {lag:?}");
        let next = ord.try_recv().unwrap().unwrap();
        assert!(matches!(next, CursorRecord::Event { event, .. } if event.seq == 3));
        let last = ord.try_recv().unwrap().unwrap();
        assert!(matches!(last, CursorRecord::Event { event, .. } if event.seq == 4));

        // Rotating away and flushing entries prunes unreachable evicted epochs cleanly.
        log.switch_session(Some("s2".into()));
        log.admit_json("agent/turn-end", serde_json::json!({"n": 5})).await.unwrap();
        log.admit_json("agent/turn-end", serde_json::json!({"n": 6})).await.unwrap();
        while let Ok(Some(_)) = ord.try_recv() {}
        assert!(log.lock().last_evicted_seq_by_epoch.len() <= 2);
    }

    #[tokio::test]
    async fn wire_projector_skips_when_inactive_and_redacts_tap_payload_when_active() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let log = EventLog::new();
        let has_entries = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_json = Arc::clone(&calls);
        let projector = mare_shared::wire_projection::WireProjector::new(
            Arc::clone(&has_entries),
            Arc::new(move |val| {
                calls_json.fetch_add(1, Ordering::SeqCst);
                if let Some(obj) = val.as_object_mut()
                    && let Some(Value::String(s)) = obj.get_mut("text")
                {
                    *s = s.replace("RAW_SECRET_99", "[[mare-value:redacted]]");
                }
            }),
            Arc::new(|s| s.to_owned()),
            Arc::new(|b| b.to_vec()),
            Arc::new(|| {
                struct NoopStream;
                impl mare_shared::wire_projection::ByteStreamProjector for NoopStream {
                    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
                        chunk.to_vec()
                    }
                    fn finish(&mut self) -> Vec<u8> {
                        Vec::new()
                    }
                }
                Box::new(NoopStream)
            }),
        );
        log.set_wire_projector(projector);
        let mut cursor = log.open_cursor(Arc::new(|_| Some(true)));

        // Inactive: zero projector invocations.
        log.admit_json("agent/tool-start", serde_json::json!({ "text": "plain" })).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "inactive registry must not invoke projector");
        let _ = cursor.try_recv().unwrap().unwrap();

        // Active: both `wire_json` and ACP-consumed `TapEvent.payload` carry the projected value.
        has_entries.store(true, Ordering::Release);
        log.admit_json("agent/tool-start", serde_json::json!({ "text": "leak RAW_SECRET_99 here" })).await.unwrap();
        assert!(calls.load(Ordering::SeqCst) >= 1);
        let Some(CursorRecord::Event { event, .. }) = cursor.try_recv().unwrap() else {
            panic!("expected event");
        };
        assert!(!event.wire_json.contains("RAW_SECRET_99"));
        assert!(!event.payload.to_string().contains("RAW_SECRET_99"));
        assert_eq!(event.payload["text"], "leak [[mare-value:redacted]] here");
    }

    #[tokio::test]
    async fn kernel_binds_projector_slot_eagerly_for_pure_rust_admit_and_pending_retained_flush() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct NoopByteStream;
        impl mare_shared::wire_projection::ByteStreamProjector for NoopByteStream {
            fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
                chunk.to_vec()
            }
            fn finish(&mut self) -> Vec<u8> {
                Vec::new()
            }
        }

        // Kernel::new before wire_projection::install must still project pure-Rust admit_json calls.
        let kernel = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        mare_shared::wire_projection::install(
            kernel.lua(),
            mare_shared::wire_projection::WireProjector::new(
                Arc::clone(&flag),
                Arc::new(|val| {
                    if let Some(obj) = val.as_object_mut()
                        && let Some(Value::String(s)) = obj.get_mut("message")
                    {
                        *s = s.replace("PURE_RUST_SEC", "[[mare-value:rust]]");
                    }
                }),
                Arc::new(|s| s.to_owned()),
                Arc::new(|b| b.to_vec()),
                Arc::new(|| Box::new(NoopByteStream)),
            ),
        );

        let log = kernel.event_log();
        log.set_limits(EventLogLimits { capacity: 1, ..EventLogLimits::default() });
        let (_tap, mut hcursor) = log.open_headless_cursor(Arc::new(|name| {
            Some(HeadlessSelection { selected: true, required: name == "agent/start" })
        }));

        // Pin capacity=1 with a required entry so `status/changed` is deferred into `pending_retained`,
        // then register the secret before draining and committing the retained entry.
        log.admit_json("agent/start", serde_json::json!({ "turn_id": "t1" })).await.unwrap();
        log.admit_json("status/changed", serde_json::json!({ "message": "deferred PURE_RUST_SEC" })).await.unwrap();
        flag.store(true, Ordering::Release);
        let first = hcursor.recv().await.unwrap();
        assert!(matches!(first.record, HeadlessRecord::Event(_)));

        // Direct pure-Rust `admit_json` without any prior Lua `tap_event` projects both entries.
        log.admit_json("status/changed", serde_json::json!({ "message": "direct PURE_RUST_SEC" })).await.unwrap();
        let flushed = hcursor.recv().await.unwrap();
        let HeadlessRecord::Event(ev1) = flushed.record else { panic!("expected retained event") };
        assert!(!ev1.wire_json.contains("PURE_RUST_SEC"), "retained wire leaked: {}", ev1.wire_json);
        assert!(ev1.wire_json.contains("[[mare-value:rust]]"), "retained wire not projected: {}", ev1.wire_json);

        let direct = hcursor.recv().await.unwrap();
        let HeadlessRecord::Event(ev2) = direct.record else { panic!("expected direct event") };
        assert!(!ev2.wire_json.contains("PURE_RUST_SEC"), "direct wire leaked: {}", ev2.wire_json);
        assert!(ev2.wire_json.contains("[[mare-value:rust]]"), "direct wire not projected: {}", ev2.wire_json);
    }

    #[tokio::test]
    async fn subscribe_cursor_handles_evicted_boundary_and_cross_session_tail() {
        let log = EventLog::with_limits(EventLogLimits {
            capacity: 3,
            max_bytes: 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            block_limit: Duration::from_secs(5),
        });
        log.switch_session(Some("s1".into()));
        let (_, epoch) = log.session_identity();
        for n in 1..=5 {
            log.admit_json("agent/turn-end", serde_json::json!({"n": n})).await.unwrap();
        }
        // Ring holds seq 3..=5 (1 and 2 evicted): last_seq = 2 -> replay from 3; last_seq = 1 -> baseline + lagged.
        let mut at_boundary = log.subscribe_cursor(
            SessionTarget::Exact("s1".into()),
            Some(&epoch),
            Some(2),
            false,
            Arc::new(|_| Some(true)),
            None,
        );
        assert_eq!(at_boundary.mode, mare_protocol::SubscribeMode::Replay);
        assert_eq!(at_boundary.seq, 3);
        let Some(CursorRecord::Event { event: first, .. }) = at_boundary.cursor.try_recv().unwrap() else { panic!() };
        assert_eq!(first.seq, 3);

        let mut evicted = log.subscribe_cursor(
            SessionTarget::Exact("s1".into()),
            Some(&epoch),
            Some(1),
            false,
            Arc::new(|_| Some(true)),
            None,
        );
        assert_eq!(evicted.mode, mare_protocol::SubscribeMode::Baseline);
        assert_eq!(evicted.seq, 6);
        let Some(CursorRecord::Lagged { from_seq, to_seq }) = evicted.cursor.try_recv().unwrap() else { panic!() };
        assert_eq!((from_seq, to_seq), (2, 5));

        // Even after switching to s2 (only s2#3 fits with capacity 3 after one event), reading at_boundary gets 4,5
        // and does not get s2 events.
        log.switch_session(Some("s2".into()));
        log.admit_json("agent/turn-end", serde_json::json!({"n": 6})).await.unwrap();
        while let Ok(Some(rec)) = at_boundary.cursor.try_recv() {
            if let CursorRecord::Event { event, .. } = rec {
                assert_eq!(event.session_id.as_deref(), Some("s1"));
            }
        }
    }
}
