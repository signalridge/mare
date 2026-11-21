//! In-memory ring buffer storage, wire JSON encoding, epoch rotation, and eviction.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use mare_protocol::EventParams;
use serde_json::Value;
use tokio::sync::Notify;

use super::cursors::ConsumerSlot;
use super::{EventLogLimits, SessionTarget, TapEvent};
use crate::dispatch::contract_events::EventRetain;

pub(super) struct LogEntry {
    pub(super) offset: u64,
    pub(super) name: String,
    pub(super) session_id: Option<String>,
    pub(super) session_epoch: String,
    pub(super) seq: u64,
    pub(super) turn_id: Option<String>,
    pub(super) ignorable: bool,
    pub(super) wire_json: Arc<str>,
}

impl LogEntry {
    pub(super) fn encoded_bytes(&self) -> usize {
        self.wire_json.len()
    }

    pub(super) fn to_tap_event(&self) -> TapEvent {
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

pub(super) struct PendingRetained {
    pub(super) name: String,
    pub(super) payload: Value,
    pub(super) session_epoch: String,
    pub(super) key: Option<String>,
    pub(super) ignorable: bool,
    pub(super) encoded_bytes: usize,
    pub(super) projected: Option<ProjectedPayload>,
}

/// Identity fixed at emission, before admission can wait on backpressure.
#[derive(Clone)]
pub(super) struct EventIdentity {
    pub(super) session_id: Option<String>,
    pub(super) session_epoch: String,
    pub(super) epoch_counter: u64,
    // Shared with in-flight emissions so the old epoch's counter outlives a switch.
    // Reads and increments occur under the log mutex; the atomic only provides shared ownership.
    next_seq: Arc<AtomicU64>,
}

impl EventIdentity {
    pub(super) fn current(st: &EventLogState) -> Self {
        Self {
            session_id: st.session_id.clone(),
            session_epoch: st.session_epoch.clone(),
            epoch_counter: st.epoch_counter,
            next_seq: st.next_seq.clone(),
        }
    }

    pub(super) fn next_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub(super) struct ProjectedPayload {
    pub(super) value: Value,
    projector: Option<mare_shared::wire_projection::WireProjector>,
    revision: u64,
    active: bool,
}

/// Contract-declared tap delivery metadata synced from loaded service contracts.
#[derive(Clone, Debug)]
pub struct ContractTapMeta {
    pub expose_both: bool,
    pub scope: mare_protocol::EventScope,
    pub delivery: mare_protocol::EventDelivery,
    pub ignorable: bool,
    pub retain: Option<EventRetain>,
}

pub(super) enum RetainedPayload {
    Last(ProjectedPayload),
    Keyed(std::collections::BTreeMap<String, ProjectedPayload>),
}

pub(super) struct EventLogState {
    pub(super) limits: EventLogLimits,
    pub(super) wire_projector: mare_shared::wire_projection::WireProjectorSlot,
    pub(super) epoch_nonce: String,
    pub(super) epoch_counter: u64,
    pub(super) session_id: Option<String>,
    pub(super) session_epoch: String,
    pub(super) next_seq: Arc<AtomicU64>,
    pub(super) tail_offset: u64,
    pub(super) total_bytes: usize,
    pub(super) entries: VecDeque<LogEntry>,
    pub(super) pending_retained: Vec<PendingRetained>,
    pub(super) pending_required_waiters: usize,
    pub(super) last_evicted_seq_by_epoch: HashMap<String, u64>,
    pub(super) retained_by_session:
        HashMap<Option<String>, (String, std::collections::BTreeMap<String, RetainedPayload>)>,
    pub(super) epoch_meta: HashMap<String, (Option<String>, u64)>,
    pub(super) next_consumer_id: u64,
    pub(super) consumers: Vec<ConsumerSlot>,
}

impl EventLogState {
    pub(super) fn next_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Relaxed)
    }

    pub(super) fn reset_sequence(&mut self) {
        self.next_seq = Arc::new(AtomicU64::new(1));
    }
}

fn new_epoch_nonce() -> String {
    use std::hash::BuildHasher as _;
    let a = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let b = std::collections::hash_map::RandomState::new().hash_one(nanos);
    format!("{a:08x}{b:08x}")
}

pub(super) fn format_session_epoch(session_id: Option<&str>, nonce: &str, counter: u64) -> String {
    format!("{}#{nonce}:{counter}", session_id.unwrap_or(""))
}

pub(super) fn set_current_epoch(st: &mut EventLogState, session_id: Option<String>) {
    st.session_id = session_id;
    st.session_epoch = format_session_epoch(st.session_id.as_deref(), &st.epoch_nonce, st.epoch_counter);
    st.epoch_meta.insert(st.session_epoch.clone(), (st.session_id.clone(), st.epoch_counter));
}

impl Default for EventLogState {
    fn default() -> Self {
        let epoch_nonce = new_epoch_nonce();
        let session_epoch = format_session_epoch(None, &epoch_nonce, 1);
        let mut epoch_meta = HashMap::new();
        epoch_meta.insert(session_epoch.clone(), (None, 1));
        Self {
            limits: EventLogLimits::default(),
            wire_projector: mare_shared::wire_projection::WireProjectorSlot::default(),
            epoch_nonce,
            epoch_counter: 1,
            session_id: None,
            session_epoch,
            next_seq: Arc::new(AtomicU64::new(1)),
            tail_offset: 0,
            total_bytes: 0,
            entries: VecDeque::new(),
            pending_retained: Vec::new(),
            pending_required_waiters: 0,
            last_evicted_seq_by_epoch: HashMap::new(),
            retained_by_session: HashMap::new(),
            epoch_meta,
            next_consumer_id: 1,
            consumers: Vec::new(),
        }
    }
}

pub(super) fn is_external_in_map(contract_events: &HashMap<String, ContractTapMeta>, event: &str) -> bool {
    !mare_protocol::headless::is_process_only(event)
        && (mare_protocol::event_registry::is_protocol_event(event)
            || contract_events.get(event).is_some_and(|m| m.expose_both))
}

pub(super) fn clear_rules_in_map<'a>(
    contract_events: &'a HashMap<String, ContractTapMeta>,
    event: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    contract_events.iter().filter_map(move |(name, meta)| match &meta.retain {
        Some(EventRetain::Key { key, cleared_by }) if cleared_by == event => Some((name.as_str(), key.as_str())),
        _ => None,
    })
}

pub(super) struct EventLogInner {
    pub(super) state: Mutex<EventLogState>,
    pub(super) contract_events: RwLock<HashMap<String, ContractTapMeta>>,
    pub(super) required_gate: tokio::sync::Mutex<()>,
    pub(super) space_wake: Arc<Notify>,
}

pub(super) fn encode_wire_event(
    identity: &EventIdentity,
    kind: &str,
    seq: u64,
    turn_id: Option<&str>,
    ignorable: bool,
    data: &Value,
) -> Result<Arc<str>, String> {
    let session_id = identity.session_id.as_deref();
    let session_epoch = &identity.session_epoch;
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

pub(super) fn record_drop_for_identity_locked(st: &mut EventLogState, event: &str, identity: &EventIdentity) {
    let tail = st.tail_offset;
    let sid = identity.session_id.as_deref();
    for c in &mut st.consumers {
        if c.alive && c.target.matches(sid) && c.filter.select(event).is_some_and(|(selected, _)| selected) {
            c.record_drop(tail);
        }
    }
}

pub(super) fn latest_session_epoch_and_tail(st: &EventLogState, target: &SessionTarget) -> (String, u64) {
    if target.matches(st.session_id.as_deref()) {
        return (st.session_epoch.clone(), st.next_seq().saturating_sub(1));
    }
    if let Some(last) = st.entries.iter().rev().find(|e| target.matches(e.session_id.as_deref())) {
        return (last.session_epoch.clone(), last.seq);
    }
    match target {
        SessionTarget::Exact(sid) => {
            if let Some((epoch, seq)) = st
                .last_evicted_seq_by_epoch
                .iter()
                .filter_map(|(epoch, &seq)| {
                    let (entry_sid, counter) = st.epoch_meta.get(epoch)?;
                    (entry_sid.as_deref() == Some(sid.as_str())).then_some((*counter, epoch, seq))
                })
                .max_by_key(|(counter, _, _)| *counter)
                .map(|(_, epoch, seq)| (epoch.clone(), seq))
            {
                (epoch, seq)
            } else {
                (format!("{sid}#0"), 0)
            }
        }
        SessionTarget::NoSession => ("#0".to_string(), 0),
        SessionTarget::Any => (st.session_epoch.clone(), st.next_seq().saturating_sub(1)),
    }
}

pub(super) fn payload_turn_id(payload: &Value) -> Option<String> {
    payload.get("turn_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string)
}

pub(super) fn target_session_id(st: &EventLogState, target: &SessionTarget) -> Option<String> {
    match target {
        SessionTarget::Exact(sid) => Some(sid.clone()),
        SessionTarget::NoSession => None,
        SessionTarget::Any => st.session_id.clone(),
    }
}

pub(super) fn collect_retained_locked(
    st: &mut EventLogState,
    session_id: Option<&String>,
    session_epoch: &str,
    retain_filter: &dyn Fn(&str) -> bool,
) -> std::collections::BTreeMap<String, Value> {
    let key = session_id.cloned();
    let projector = st.wire_projector.get();
    let Some((epoch, map)) = st.retained_by_session.get_mut(&key) else {
        return std::collections::BTreeMap::new();
    };
    if epoch != session_epoch {
        return std::collections::BTreeMap::new();
    }
    map.iter_mut()
        .filter(|(name, _)| retain_filter(name))
        .map(|(name, retained)| {
            let value = match retained {
                RetainedPayload::Last(cached) => {
                    refresh_projected_payload(projector.as_ref(), cached);
                    cached.value.clone()
                }
                RetainedPayload::Keyed(values) => Value::Array(
                    values
                        .values_mut()
                        .map(|cached| {
                            refresh_projected_payload(projector.as_ref(), cached);
                            cached.value.clone()
                        })
                        .collect(),
                ),
            };
            (name.clone(), value)
        })
        .collect()
}

pub(super) fn record_retained_locked(
    st: &mut EventLogState,
    event: &str,
    key: &Option<String>,
    payload: &ProjectedPayload,
) {
    let session_id = st.session_id.clone();
    let epoch = st.session_epoch.clone();
    let entry = st.retained_by_session.entry(session_id).or_insert_with(|| (epoch.clone(), Default::default()));
    if entry.0 != epoch {
        entry.0 = epoch;
        entry.1.clear();
    }
    if let Some(key) = key {
        let retained = entry.1.entry(event.to_string()).or_insert_with(|| RetainedPayload::Keyed(Default::default()));
        if let RetainedPayload::Keyed(values) = retained {
            values.insert(key.clone(), payload.clone());
        } else {
            *retained = RetainedPayload::Keyed([(key.clone(), payload.clone())].into_iter().collect());
        }
    } else {
        entry.1.insert(event.to_string(), RetainedPayload::Last(payload.clone()));
    }
}

pub(super) fn clear_retained_locked(st: &mut EventLogState, event: &str, key: &str) {
    if let Some((_, retained)) = st.retained_by_session.get_mut(&st.session_id)
        && let Some(RetainedPayload::Keyed(values)) = retained.get_mut(event)
    {
        values.remove(key);
        if values.is_empty() {
            retained.remove(event);
        }
    }
    st.pending_retained.retain(|pending| !(pending.name == event && pending.key.as_deref() == Some(key)));
}

pub(super) fn rotate_epoch(st: &mut EventLogState, next_session_id: Option<String>) {
    st.epoch_counter += 1;
    set_current_epoch(st, next_session_id);
    st.reset_sequence();
    st.pending_retained.clear();
    let current_sid = st.session_id.clone();
    st.retained_by_session
        .retain(|sid, _| *sid == current_sid || st.entries.iter().any(|entry| entry.session_id == *sid));
    st.retained_by_session.insert(current_sid, (st.session_epoch.clone(), Default::default()));
    prune_stale_evicted_epochs(st);
}

pub(super) fn prune_stale_evicted_epochs(st: &mut EventLogState) {
    let mut keep: HashSet<String> = HashSet::new();
    keep.insert(st.session_epoch.clone());
    for entry in &st.entries {
        keep.insert(entry.session_epoch.clone());
    }
    for c in &st.consumers {
        if c.alive {
            keep.insert(c.last_epoch.clone());
        }
    }
    st.last_evicted_seq_by_epoch.retain(|epoch, _| keep.contains(epoch.as_str()));
    st.epoch_meta.retain(|epoch, _| keep.contains(epoch.as_str()));
}

pub(super) fn has_room(st: &EventLogState, needed_bytes: usize, limit_cap: usize, limit_bytes: usize) -> bool {
    st.entries.len() < limit_cap && st.total_bytes.saturating_add(needed_bytes) <= limit_bytes
}

pub(super) fn evict_unpinned(st: &mut EventLogState, needed_bytes: usize, limit_cap: usize, limit_bytes: usize) {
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

pub(super) fn fail_next_blocking_fixed_consumer(st: &mut EventLogState) -> bool {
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

pub(super) fn flush_retained_locked(st: &mut EventLogState, reserve_bytes: Option<usize>) {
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
            let mut item = st.pending_retained.remove(0);
            let identity = EventIdentity::current(st);
            if let CommitOutcome::Full(needed) = commit_entry_locked(
                st,
                &identity,
                &item.name,
                &item.payload,
                item.ignorable,
                reserve_bytes,
                &mut item.projected,
            ) {
                item.encoded_bytes = needed;
                st.pending_retained.insert(0, item);
                break;
            }
        } else {
            break;
        }
    }
}

pub(super) enum CommitOutcome {
    Committed(u64),
    Full(usize),
    Dropped,
}

pub(super) fn project_payload(st: &EventLogState, payload: &Value, cache: &mut Option<ProjectedPayload>) {
    let projector = st.wire_projector.get();
    let cached = cache.get_or_insert_with(|| ProjectedPayload {
        value: payload.clone(),
        projector: None,
        revision: 0,
        active: false,
    });
    refresh_projected_payload(projector.as_ref(), cached);
}

fn refresh_projected_payload(
    projector: Option<&mare_shared::wire_projection::WireProjector>,
    cached: &mut ProjectedPayload,
) {
    let revision = projector.map_or(0, |p| p.revision());
    let active = projector.is_some_and(|p| p.is_active());
    let current = cached.revision == revision
        && cached.active == active
        && match (&cached.projector, projector) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_registry(new),
            _ => false,
        };
    if !current {
        if let Some(proj) = projector.filter(|_| active) {
            proj.project_json(&mut cached.value);
        }
        cached.projector = projector.cloned();
        cached.revision = revision;
        cached.active = active;
    }
}

/// Project only when an event can be committed, so deferred events see current registrations.
pub(super) fn commit_entry_locked(
    st: &mut EventLogState,
    identity: &EventIdentity,
    event: &str,
    payload: &Value,
    ignorable: bool,
    reserve_bytes: Option<usize>,
    cache: &mut Option<ProjectedPayload>,
) -> CommitOutcome {
    project_payload(st, payload, cache);
    let payload = &cache.as_ref().expect("projection cache initialized").value;
    let seq = identity.next_seq();
    let turn_id = payload_turn_id(payload);
    let wire_json = match encode_wire_event(identity, event, seq, turn_id.as_deref(), ignorable, payload) {
        Ok(wire) => wire,
        Err(_) => {
            record_drop_for_identity_locked(st, event, identity);
            return CommitOutcome::Dropped;
        }
    };
    let needed = wire_json.len();
    if needed > st.limits.max_event_bytes || needed > st.limits.max_bytes {
        record_drop_for_identity_locked(st, event, identity);
        return CommitOutcome::Dropped;
    }
    let extra_slot = usize::from(reserve_bytes.is_some());
    let reserved = reserve_bytes.unwrap_or(0);
    let capacity = st.limits.capacity.saturating_sub(extra_slot);
    let max_bytes = st.limits.max_bytes;
    evict_unpinned(st, needed.saturating_add(reserved), capacity, max_bytes);
    if !has_room(st, needed.saturating_add(reserved), capacity, max_bytes) {
        return CommitOutcome::Full(needed);
    }

    identity.next_seq.fetch_add(1, Ordering::Relaxed);
    let offset = st.tail_offset;
    st.tail_offset += 1;

    st.total_bytes += wire_json.len();
    st.entries.push_back(LogEntry {
        offset,
        name: event.to_string(),
        session_id: identity.session_id.clone(),
        session_epoch: identity.session_epoch.clone(),
        seq,
        turn_id,
        ignorable,
        wire_json,
    });

    st.epoch_meta
        .entry(identity.session_epoch.clone())
        .or_insert((identity.session_id.clone(), identity.epoch_counter));
    let current_sid = identity.session_id.as_deref();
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
    CommitOutcome::Committed(seq)
}
