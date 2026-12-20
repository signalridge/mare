//! Host-owned registry of spawned child subagents, shared by Lua (`mare.subagent.*`) and the `subagent` contract service.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub const STEER_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentInfo {
    pub subagent_id: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub status: AgentStatus,
    pub started_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<mare_protocol::events::EventError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentWaitResult {
    pub subagent_id: String,
    pub status: AgentStatus,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<mare_protocol::events::EventError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_status: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SteerReceipt {
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildTranscriptSnapshot {
    pub subagent_id: String,
    pub live: bool,
    pub status: AgentStatus,
    pub has_session_file: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_items: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_info: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<mare_protocol::events::EventError>,
}

pub(crate) struct ChildTranscriptAttached {
    pub snapshot: ChildTranscriptSnapshot,
    pub cursor: mare_kernel::EventCursor,
}

pub(crate) enum ChildTranscriptCmd {
    Attach { reply: tokio::sync::oneshot::Sender<Result<ChildTranscriptAttached, String>> },
}

pub(crate) enum ChildTranscriptOpen {
    Live(ChildTranscriptAttached),
    Finished(ChildTranscriptSnapshot),
}

pub(crate) fn parse_event_error(
    value: &serde_json::Value,
    fallback_code: Option<&str>,
) -> Option<mare_protocol::events::EventError> {
    let raw = value.get("error")?;
    if raw.is_null() {
        return None;
    }
    if let Ok(err) = serde_json::from_value::<mare_protocol::events::EventError>(raw.clone()) {
        return Some(err);
    }
    if let Some(msg) = raw.as_str() {
        let code = fallback_code
            .filter(|c| !c.is_empty())
            .or_else(|| value.get("error_kind").and_then(|v| v.as_str()).filter(|c| !c.is_empty()))
            .unwrap_or("error")
            .to_string();
        return Some(mare_protocol::events::EventError { code, message: msg.to_string(), data: None });
    }
    Some(mare_protocol::events::EventError {
        code: fallback_code.filter(|c| !c.is_empty()).unwrap_or("error").to_string(),
        message: raw.to_string(),
        data: None,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct PermissionSync {
    pub preset: Option<String>,
    pub policy: Option<mare_binding::ossandbox::Policy>,
    pub expected_tighten_seq: u64,
}

#[derive(Debug)]
pub(crate) struct SteerMessage {
    pub text: String,
    pub source: Option<String>,
    pub client_id: Option<String>,
    pub permission_sync: Option<PermissionSync>,
    pub receipt: Option<tokio::sync::oneshot::Sender<Result<SteerReceipt, String>>>,
}

#[derive(Clone)]
pub(crate) struct ResumeSpec {
    pub raw_spec: serde_json::Value,
    pub cwd: std::path::PathBuf,
    pub transcript_path: Option<std::path::PathBuf>,
    pub last_model: Option<String>,
    pub last_effort: Option<String>,
}

#[derive(Debug)]
pub(crate) enum BeginResumeError {
    Unknown,
    Rejected(String),
}

pub(crate) struct ResumeSeed {
    pub id: String,
    pub info: AgentInfo,
    pub spec: ResumeSpec,
    pub retained_messages: Option<Vec<serde_json::Value>>,
    pub has_session_file: bool,
}

pub(crate) struct ResumeGuard {
    registry: AgentRegistry,
    id: Option<String>,
}

impl Drop for ResumeGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(mut inner) = self.registry.inner.lock()
            && let Some(entry) = inner.entries.get_mut(&id)
        {
            entry.resuming = false;
        }
    }
}

impl ResumeGuard {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit(
        mut self,
        info: AgentInfo,
        result_rx: watch::Receiver<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
        cancel: CancellationToken,
        cancel_scope: Option<crate::agent_tree::Scope>,
        inherits_parent_preset: bool,
        steer: mpsc::Sender<SteerMessage>,
        transcript_cmd: Option<mpsc::UnboundedSender<ChildTranscriptCmd>>,
        resume_spec: ResumeSpec,
    ) -> Option<AgentEntry> {
        let id = self.id.take()?;
        let mut inner = self.registry.inner.lock().unwrap();
        let entry = inner.entries.get_mut(&id)?;
        let mut prior = entry.clone();
        prior.resuming = false;
        entry.info = info;
        entry.result_rx = result_rx;
        entry.cancel = cancel;
        entry.cancel_scope = cancel_scope;
        entry.inherits_parent_preset = inherits_parent_preset;
        entry.steer = steer;
        entry.transcript_cmd = transcript_cmd;
        entry.retained_messages = None;
        entry.final_status = None;
        entry.collected = false;
        entry.resume_spec = Some(resume_spec);
        entry.resuming = false;
        Some(prior)
    }
}

#[derive(Clone)]
pub(crate) struct AgentEntry {
    pub info: AgentInfo,
    pub parent_session_epoch: Option<String>,
    pub result_rx: watch::Receiver<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
    pub cancel: CancellationToken,
    pub cancel_scope: Option<crate::agent_tree::Scope>,
    pub inherits_parent_preset: bool,
    pub steer: mpsc::Sender<SteerMessage>,
    pub transcript_cmd: Option<mpsc::UnboundedSender<ChildTranscriptCmd>>,
    pub has_session_file: bool,
    pub retained_messages: Option<Vec<serde_json::Value>>,
    pub final_status: Option<serde_json::Value>,
    pub collected: bool,
    pub resume_spec: Option<ResumeSpec>,
    pub resuming: bool,
}

#[derive(Default)]
struct RegistryInner {
    order: Vec<String>,
    entries: HashMap<String, AgentEntry>,
    lookup_names: HashMap<String, String>,
    reserved_names: HashSet<(Option<(String, String)>, String)>,
}

#[derive(Clone, Default)]
pub struct AgentRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    scope: Option<(String, String)>,
    scoped: bool,
}

pub(crate) struct NameReservation {
    registry: AgentRegistry,
    name: Option<(Option<(String, String)>, String)>,
}

impl Drop for NameReservation {
    fn drop(&mut self) {
        if let Some(name) = self.name.take()
            && let Ok(mut inner) = self.registry.inner.lock()
        {
            inner.reserved_names.remove(&name);
        }
    }
}

/// Maximum number of finished agent entries retained in memory; finished entries beyond this cap
/// are pruned (collected first, then oldest-first) while running entries are always kept.
const MAX_ENTRIES: usize = 64;

pub(crate) fn try_send_steer(
    tx: &mpsc::Sender<SteerMessage>,
    text: String,
    source: Option<String>,
    permission_sync: Option<PermissionSync>,
) -> Result<bool, String> {
    match tx.try_send(SteerMessage { text, source, client_id: None, permission_sync, receipt: None }) {
        Ok(()) => Ok(true),
        Err(mpsc::error::TrySendError::Closed(_)) => Ok(false),
        Err(mpsc::error::TrySendError::Full(_)) => {
            Err(format!("steer queue is full (capacity {STEER_QUEUE_CAPACITY})"))
        }
    }
}

pub(crate) async fn send_steer_with_receipt(
    tx: &mpsc::Sender<SteerMessage>,
    text: String,
    source: Option<String>,
    client_id: Option<String>,
    permission_sync: Option<PermissionSync>,
) -> Result<SteerReceipt, String> {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    match tx.try_send(SteerMessage {
        text,
        source,
        client_id: client_id.clone(),
        permission_sync,
        receipt: Some(reply_tx),
    }) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Closed(_)) => {
            return Ok(SteerReceipt { accepted: false, input_id: None, client_id, error: None });
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            return Err(format!("steer queue is full (capacity {STEER_QUEUE_CAPACITY})"));
        }
    }
    match reply_rx.await {
        Ok(Ok(receipt)) => Ok(receipt),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(SteerReceipt { accepted: false, input_id: None, client_id, error: None }),
    }
}

impl AgentRegistry {
    pub(crate) fn for_session(&self, scope: Option<(String, String)>) -> Self {
        Self { inner: self.inner.clone(), scope, scoped: true }
    }

    fn accepts(&self, entry: &AgentEntry) -> bool {
        if !self.scoped {
            return true;
        }
        match &self.scope {
            Some((session, session_epoch)) => {
                entry.info.parent_session_id.as_deref() == Some(session)
                    && entry.parent_session_epoch.as_deref() == Some(session_epoch)
            }
            None => entry.info.parent_session_id.is_none(),
        }
    }

    fn prune_locked(inner: &mut RegistryInner) {
        const MAX_UNCOLLECTED_FINISHED: usize = 256;
        let finished_count = inner.entries.values().filter(|e| e.info.status != AgentStatus::Running).count();
        if finished_count <= MAX_ENTRIES {
            return;
        }
        let mut dropped = HashSet::new();
        let mut collected: Vec<(String, i64, usize)> = inner
            .order
            .iter()
            .enumerate()
            .filter_map(|(idx, id)| {
                let e = inner.entries.get(id)?;
                if e.info.status == AgentStatus::Running || e.resuming || !e.collected {
                    return None;
                }
                Some((id.clone(), e.info.ended_at_ms.unwrap_or(e.info.started_at_ms), idx))
            })
            .collect();
        let mut remaining_finished = finished_count;
        if !collected.is_empty() {
            let excess = (remaining_finished - MAX_ENTRIES).min(collected.len());
            collected.sort_by_key(|(_, ts, idx)| (*ts, *idx));
            for (id, _, _) in collected.into_iter().take(excess) {
                inner.entries.remove(&id);
                inner.lookup_names.remove(&id);
                dropped.insert(id);
                remaining_finished -= 1;
            }
        }
        // High-water cap for uncollected finished entries (e.g. remote `subagent.start` callers
        // that never call `wait`): evict oldest finished entries so host memory stays bounded.
        if remaining_finished > MAX_UNCOLLECTED_FINISHED {
            let mut uncollected: Vec<(String, i64, usize)> = inner
                .order
                .iter()
                .enumerate()
                .filter_map(|(idx, id)| {
                    let e = inner.entries.get(id)?;
                    if e.info.status == AgentStatus::Running || e.resuming {
                        return None;
                    }
                    Some((id.clone(), e.info.ended_at_ms.unwrap_or(e.info.started_at_ms), idx))
                })
                .collect();
            let excess = (remaining_finished - MAX_UNCOLLECTED_FINISHED).min(uncollected.len());
            uncollected.sort_by_key(|(_, ts, idx)| (*ts, *idx));
            for (id, _, _) in uncollected.into_iter().take(excess) {
                inner.entries.remove(&id);
                inner.lookup_names.remove(&id);
                dropped.insert(id);
            }
        }
        if !dropped.is_empty() {
            inner.order.retain(|id| !dropped.contains(id));
        }
    }

    pub(crate) fn reserve_name(&self, name: Option<&str>) -> Result<NameReservation, String> {
        let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(NameReservation { registry: self.clone(), name: None });
        };
        let mut inner = self.inner.lock().unwrap();
        if inner
            .reserved_names
            .iter()
            .any(|(scope, reserved)| reserved == name && (!self.scoped || scope == &self.scope))
            || inner.entries.iter().any(|(id, e)| {
                self.accepts(e)
                    && (inner.lookup_names.get(id).map(String::as_str) == Some(name)
                        || e.info.name.as_deref() == Some(name))
            })
        {
            return Err(format!("duplicate subagent name: {name}"));
        }
        let key = (self.scope.clone(), name.to_string());
        inner.reserved_names.insert(key.clone());
        Ok(NameReservation { registry: self.clone(), name: Some(key) })
    }

    pub(crate) fn insert(&self, mut reservation: NameReservation, entry: AgentEntry) {
        let session_id = entry.info.subagent_id.clone();
        let mut inner = self.inner.lock().unwrap();
        if let Some(key) = reservation.name.take() {
            inner.reserved_names.remove(&key);
            inner.lookup_names.insert(session_id.clone(), key.1);
        } else {
            inner.lookup_names.remove(&session_id);
        }
        if !inner.entries.contains_key(&session_id) {
            inner.order.push(session_id.clone());
        }
        inner.entries.insert(session_id, entry);
        Self::prune_locked(&mut inner);
    }

    pub(crate) fn set_final_snapshot(
        &self,
        session_id: &str,
        messages: Option<Vec<serde_json::Value>>,
        final_status: Option<serde_json::Value>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.entries.get_mut(session_id) {
            if messages.is_some() {
                entry.retained_messages = messages;
            }
            if final_status.is_some() {
                entry.final_status = final_status;
            }
        }
    }

    pub(crate) fn update_resume_model(&self, session_id: &str, model: Option<String>, effort: Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.entries.get_mut(session_id)
            && let Some(spec) = entry.resume_spec.as_mut()
        {
            if model.is_some() {
                spec.last_model = model;
            }
            if effort.is_some() {
                spec.last_effort = effort;
            }
        }
    }

    pub(crate) fn begin_resume(&self, id_or_name: &str) -> Result<(ResumeSeed, ResumeGuard), BeginResumeError> {
        let mut inner = self.inner.lock().unwrap();
        let Some(id) = self.resolve_id_locked(&inner, id_or_name).map(str::to_owned) else {
            return Err(BeginResumeError::Unknown);
        };
        let entry = inner.entries.get_mut(&id).expect("resolved id exists");
        if entry.resuming {
            return Err(BeginResumeError::Rejected(format!("subagent is already resuming: {id}")));
        }
        match entry.info.status {
            AgentStatus::Running => {
                return Err(BeginResumeError::Rejected(format!("subagent is still running: {id}")));
            }
            AgentStatus::Failed => {
                return Err(BeginResumeError::Rejected(format!("cannot resume subagent with status 'failed': {id}")));
            }
            AgentStatus::Cancelled => {
                return Err(BeginResumeError::Rejected(format!(
                    "cannot resume subagent with status 'cancelled': {id}"
                )));
            }
            AgentStatus::Completed => {}
        }
        let Some(spec) = entry.resume_spec.clone() else {
            return Err(BeginResumeError::Rejected(format!("subagent cannot be resumed: {id}")));
        };
        entry.resuming = true;
        let seed = ResumeSeed {
            id: id.clone(),
            info: entry.info.clone(),
            spec,
            retained_messages: entry.retained_messages.clone(),
            has_session_file: entry.has_session_file,
        };
        Ok((seed, ResumeGuard { registry: self.clone(), id: Some(id) }))
    }

    pub(crate) fn mark_finished(
        &self,
        session_id: &str,
        status: AgentStatus,
        error: Option<mare_protocol::events::EventError>,
        error_kind: Option<String>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.entries.get_mut(session_id) {
            entry.info.status = status;
            entry.info.ended_at_ms = Some(mare_shared::time::now_ms());
            entry.info.error = error;
            entry.info.error_kind = error_kind;
            entry.transcript_cmd = None;
        }
        Self::prune_locked(&mut inner);
    }

    pub(crate) fn restore_entry(&self, mut entry: AgentEntry) {
        let id = entry.info.subagent_id.clone();
        entry.resuming = false;
        let mut inner = self.inner.lock().unwrap();
        if let Some(name) = entry.info.name.as_ref().filter(|n| !n.is_empty()) {
            inner.lookup_names.insert(id.clone(), name.clone());
        }
        if !inner.entries.contains_key(&id) {
            inner.order.push(id.clone());
        }
        inner.entries.insert(id, entry);
    }

    pub(crate) fn remove_entry(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.entries.remove(session_id);
        inner.lookup_names.remove(session_id);
        inner.order.retain(|id| id != session_id);
    }

    fn resolve_id_locked<'a>(&self, inner: &'a RegistryInner, session_id_or_name: &str) -> Option<&'a str> {
        if inner.entries.get(session_id_or_name).is_some_and(|entry| self.accepts(entry)) {
            return inner.entries.get_key_value(session_id_or_name).map(|(k, _)| k.as_str());
        }
        let mut matches = inner
            .entries
            .iter()
            .filter(|(id, e)| {
                self.accepts(e)
                    && (inner.lookup_names.get(*id).map(String::as_str) == Some(session_id_or_name)
                        || e.info.name.as_deref() == Some(session_id_or_name))
            })
            .map(|(k, _)| k.as_str());
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first)
    }

    pub fn list(&self) -> Vec<AgentInfo> {
        let inner = self.inner.lock().unwrap();
        inner
            .order
            .iter()
            .filter_map(|id| inner.entries.get(id).filter(|e| self.accepts(e)).map(|e| e.info.clone()))
            .collect()
    }

    pub fn get(&self, id_or_name: &str) -> Option<AgentInfo> {
        let inner = self.inner.lock().unwrap();
        let id = self.resolve_id_locked(&inner, id_or_name)?;
        inner.entries.get(id).map(|e| e.info.clone())
    }

    pub fn steer(&self, id_or_name: &str, text: String) -> Result<bool, String> {
        self.steer_with(id_or_name, text, None)
    }

    pub fn steer_with(&self, id_or_name: &str, text: String, source: Option<String>) -> Result<bool, String> {
        self.steer_with_sync(id_or_name, text, source, |_| Ok(None))
    }

    pub(crate) fn steer_with_sync(
        &self,
        id_or_name: &str,
        text: String,
        source: Option<String>,
        build_sync: impl FnOnce(&crate::agent_tree::Scope) -> Result<Option<PermissionSync>, String>,
    ) -> Result<bool, String> {
        let (sender, sync_scope) = {
            let inner = self.inner.lock().unwrap();
            let id =
                self.resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown subagent: {id_or_name}"))?;
            let entry = &inner.entries[id];
            if entry.info.status != AgentStatus::Running {
                return Ok(false);
            }
            let sync_scope = entry.inherits_parent_preset.then(|| entry.cancel_scope.clone()).flatten();
            (entry.steer.clone(), sync_scope)
        };
        let permission_sync = match sync_scope.as_ref() {
            Some(scope) => build_sync(scope)?,
            None => None,
        };
        try_send_steer(&sender, text, source, permission_sync)
    }

    pub(crate) async fn steer_with_receipt(
        &self,
        id_or_name: &str,
        text: String,
        source: Option<String>,
        client_id: Option<String>,
        build_sync: impl FnOnce(&crate::agent_tree::Scope) -> Result<Option<PermissionSync>, String>,
    ) -> Result<SteerReceipt, String> {
        let (sender, sync_scope) = {
            let inner = self.inner.lock().unwrap();
            let id =
                self.resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown subagent: {id_or_name}"))?;
            let entry = &inner.entries[id];
            if entry.info.status != AgentStatus::Running {
                return Ok(SteerReceipt { accepted: false, input_id: None, client_id, error: None });
            }
            let sync_scope = entry.inherits_parent_preset.then(|| entry.cancel_scope.clone()).flatten();
            (entry.steer.clone(), sync_scope)
        };
        let permission_sync = match sync_scope.as_ref() {
            Some(scope) => build_sync(scope)?,
            None => None,
        };
        send_steer_with_receipt(&sender, text, source, client_id, permission_sync).await
    }

    pub(crate) async fn open_transcript(&self, id_or_name: &str) -> Result<ChildTranscriptOpen, String> {
        let cmd = {
            let inner = self.inner.lock().unwrap();
            let id =
                self.resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown subagent: {id_or_name}"))?;
            let entry = &inner.entries[id];
            if entry.info.status == AgentStatus::Running { entry.transcript_cmd.clone() } else { None }
        };
        if let Some(cmd) = cmd {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            if cmd.send(ChildTranscriptCmd::Attach { reply: reply_tx }).is_ok()
                && let Ok(Ok(attached)) = reply_rx.await
            {
                return Ok(ChildTranscriptOpen::Live(attached));
            }
        }
        let inner = self.inner.lock().unwrap();
        let id = self.resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown subagent: {id_or_name}"))?;
        let entry = &inner.entries[id];
        Ok(ChildTranscriptOpen::Finished(ChildTranscriptSnapshot {
            subagent_id: entry.info.subagent_id.clone(),
            live: false,
            status: entry.info.status.clone(),
            has_session_file: entry.has_session_file,
            session_epoch: None,
            seq: None,
            messages: entry.retained_messages.clone(),
            state: None,
            queue: None,
            active_turn: None,
            active_items: None,
            status_info: entry.final_status.clone(),
            error: entry.info.error.clone(),
        }))
    }

    pub fn cancel(&self, id_or_name: &str) -> Result<bool, String> {
        let inner = self.inner.lock().unwrap();
        let id = self.resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown subagent: {id_or_name}"))?;
        let entry = &inner.entries[id];
        let was_running = entry.info.status == AgentStatus::Running && !entry.cancel.is_cancelled();
        if let Some(scope) = &entry.cancel_scope {
            scope.cancel_as("parent");
        } else {
            entry.cancel.cancel();
        }
        Ok(was_running)
    }

    pub async fn wait(
        &self,
        id_or_name: &str,
        timeout_ms: Option<u64>,
        cancel: Option<CancellationToken>,
    ) -> Result<AgentWaitResult, String> {
        let (id, mut rx, agent_cancel) = {
            let inner = self.inner.lock().unwrap();
            let id = self
                .resolve_id_locked(&inner, id_or_name)
                .ok_or_else(|| format!("unknown subagent: {id_or_name}"))?
                .to_string();
            let entry = &inner.entries[&id];
            (id, entry.result_rx.clone(), entry.cancel.clone())
        };

        if let Some(0) = timeout_ms {
            if let Some(done) = rx.borrow().clone() {
                let (status, final_status) = self.record_collected_locked(&id);
                return Ok(Self::build_wait_result(id, done, status, final_status, &agent_cancel));
            }
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Ok(self.cancelled_result(&id));
            }
            return Ok(self.timed_out_result(&id));
        }

        let wait_fut = async {
            rx.wait_for(Option::is_some)
                .await
                .map(|value| value.clone().unwrap())
                .unwrap_or_else(|_| Err(crate::agent::ChildError::Failed("agent task dropped".into())))
        };

        let outcome = match (timeout_ms, cancel) {
            (Some(ms), Some(tok)) => {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Ok(self.cancelled_result(&id)),
                    res = tokio::time::timeout(Duration::from_millis(ms), wait_fut) => match res {
                        Ok(r) => r,
                        Err(_) => return Ok(self.timed_out_result(&id)),
                    },
                }
            }
            (Some(ms), None) => match tokio::time::timeout(Duration::from_millis(ms), wait_fut).await {
                Ok(r) => r,
                Err(_) => return Ok(self.timed_out_result(&id)),
            },
            (None, Some(tok)) => {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Ok(self.cancelled_result(&id)),
                    res = wait_fut => res,
                }
            }
            (None, None) => wait_fut.await,
        };

        let (info_status, final_status) = self.record_collected_locked(&id);
        Ok(Self::build_wait_result(id, outcome, info_status, final_status, &agent_cancel))
    }

    fn record_collected_locked(&self, id: &str) -> (Option<AgentStatus>, Option<serde_json::Value>) {
        let mut inner = self.inner.lock().unwrap();
        let (status, final_status) = if let Some(entry) = inner.entries.get_mut(id) {
            entry.collected = true;
            (Some(entry.info.status.clone()), entry.final_status.clone())
        } else {
            (None, None)
        };
        Self::prune_locked(&mut inner);
        (status, final_status)
    }

    fn build_wait_result(
        id: String,
        outcome: Result<serde_json::Value, crate::agent::ChildError>,
        info_status: Option<AgentStatus>,
        final_status: Option<serde_json::Value>,
        agent_cancel: &CancellationToken,
    ) -> AgentWaitResult {
        match outcome {
            Ok(value) => {
                let error_kind = value.get("error_kind").and_then(|v| v.as_str()).map(str::to_string);
                let err = parse_event_error(&value, error_kind.as_deref());
                let stop_reason = value.get("stop_reason").and_then(|v| v.as_str()).map(str::to_string);
                let truncated = value.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false);
                let status = info_status.filter(|s| *s != AgentStatus::Running).unwrap_or_else(|| {
                    if agent_cancel.is_cancelled() {
                        AgentStatus::Cancelled
                    } else if err.is_some() {
                        AgentStatus::Failed
                    } else {
                        AgentStatus::Completed
                    }
                });
                AgentWaitResult {
                    subagent_id: id,
                    status,
                    timed_out: false,
                    cancelled: false,
                    text: value.get("text").and_then(|v| v.as_str()).map(str::to_string),
                    messages: value.get("messages").and_then(|v| v.as_array()).cloned(),
                    usage: value.get(mare_shared::USAGE_KEY).filter(|v| v.is_object()).cloned(),
                    error: err,
                    error_kind,
                    truncated,
                    stop_reason,
                    final_status,
                }
            }
            Err(err) => {
                // Classify from the child's own outcome, not the shared cancel token: the runtime
                // drains (and thereby cancels) the child scope before publishing the result.
                let status = info_status.filter(|s| *s != AgentStatus::Running).unwrap_or(
                    if matches!(err, crate::agent::ChildError::Cancelled) {
                        AgentStatus::Cancelled
                    } else {
                        AgentStatus::Failed
                    },
                );
                let cancelled = status == AgentStatus::Cancelled;
                let code = if cancelled { "cancelled" } else { "error" };
                let kind = if cancelled { "aborted" } else { "error" };
                AgentWaitResult {
                    subagent_id: id,
                    status,
                    timed_out: false,
                    cancelled: false,
                    text: None,
                    messages: None,
                    usage: None,
                    error: Some(mare_protocol::events::EventError {
                        code: code.into(),
                        message: err.to_string(),
                        data: None,
                    }),
                    error_kind: Some(kind.into()),
                    truncated: false,
                    stop_reason: None,
                    final_status,
                }
            }
        }
    }

    fn timed_out_result(&self, id: &str) -> AgentWaitResult {
        let info = self.get(id);
        AgentWaitResult {
            subagent_id: id.to_string(),
            status: info.as_ref().map(|i| i.status.clone()).unwrap_or(AgentStatus::Running),
            timed_out: true,
            cancelled: false,
            text: None,
            messages: None,
            usage: None,
            error: None,
            error_kind: None,
            truncated: false,
            stop_reason: None,
            final_status: None,
        }
    }

    fn cancelled_result(&self, id: &str) -> AgentWaitResult {
        let info = self.get(id);
        AgentWaitResult {
            subagent_id: id.to_string(),
            status: info.as_ref().map(|i| i.status.clone()).unwrap_or(AgentStatus::Running),
            timed_out: false,
            cancelled: true,
            text: None,
            messages: None,
            usage: None,
            error: None,
            error_kind: None,
            truncated: false,
            stop_reason: None,
            final_status: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type DummyEntry = (
        AgentEntry,
        watch::Sender<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
        mpsc::Receiver<SteerMessage>,
    );

    fn dummy_entry(id_num: u64, name: Option<&str>) -> DummyEntry {
        let (res_tx, res_rx) = watch::channel(None);
        let (steer_tx, steer_rx) = mpsc::channel(STEER_QUEUE_CAPACITY);
        let session_id = format!("child-{id_num}");
        let entry = AgentEntry {
            info: AgentInfo {
                subagent_id: session_id,
                agent_type: None,
                name: name.map(str::to_string),
                label: name.map(str::to_string),
                run_id: Some("run-1".into()),
                seq: Some(1),
                task: Some("test task".into()),
                parent_session_id: Some("sess-p".into()),
                status: AgentStatus::Running,
                started_at_ms: mare_shared::time::now_ms(),
                ended_at_ms: None,
                error: None,
                error_kind: None,
            },
            parent_session_epoch: Some("gen-p".into()),
            result_rx: res_rx,
            cancel: CancellationToken::new(),
            cancel_scope: None,
            inherits_parent_preset: false,
            steer: steer_tx,
            transcript_cmd: None,
            has_session_file: false,
            retained_messages: None,
            final_status: None,
            collected: false,
            resume_spec: None,
            resuming: false,
        };
        (entry, res_tx, steer_rx)
    }

    #[test]
    fn duplicate_name_is_rejected_and_reservation_releases_on_drop() {
        let reg = AgentRegistry::default();
        let res1 = reg.reserve_name(Some("worker")).unwrap();
        assert!(reg.reserve_name(Some("worker")).is_err());
        drop(res1);
        let res2 = reg.reserve_name(Some("worker")).unwrap();
        let (entry, _, _) = dummy_entry(1, Some("worker"));
        reg.insert(res2, entry);
        assert!(reg.reserve_name(Some("worker")).is_err());
        assert_eq!(reg.get("worker").unwrap().subagent_id, "child-1");
        assert_eq!(reg.get("child-1").unwrap().subagent_id, "child-1");
        assert!(reg.get("1").is_none(), "numeric aliases must be removed");
        assert!(reg.get("agent-1").is_none(), "synthetic agent-N aliases must be removed");
    }

    #[tokio::test]
    async fn wait_timeout_and_cancel_do_not_cancel_child_and_steer_delivers() {
        let reg = AgentRegistry::default();
        let res = reg.reserve_name(Some("alpha")).unwrap();
        let (entry, res_tx, mut steer_rx) = dummy_entry(7, Some("alpha"));
        let child_cancel = entry.cancel.clone();
        reg.insert(res, entry);

        // Timed out wait does not cancel child
        let timed = reg.wait("alpha", Some(5), None).await.unwrap();
        assert!(timed.timed_out);
        assert_eq!(timed.status, AgentStatus::Running);
        assert!(!child_cancel.is_cancelled());

        // Cancelled wait token does not cancel child and reports cancelled (not timed_out)
        let wait_tok = CancellationToken::new();
        wait_tok.cancel();
        let cancelled_wait = reg.wait("child-7", None, Some(wait_tok.clone())).await.unwrap();
        assert!(cancelled_wait.cancelled && !cancelled_wait.timed_out, "{cancelled_wait:?}");
        assert_eq!(cancelled_wait.status, AgentStatus::Running);
        assert!(!child_cancel.is_cancelled());

        // Simultaneous timeout_ms = 0 and cancelled wait token still reports cancelled
        let cancelled_zero = reg.wait("child-7", Some(0), Some(wait_tok)).await.unwrap();
        assert!(cancelled_zero.cancelled && !cancelled_zero.timed_out, "{cancelled_zero:?}");
        assert!(!child_cancel.is_cancelled());

        // Steer delivers
        assert!(reg.steer("alpha", "focus on tests".into()).unwrap());
        let delivered = steer_rx.recv().await.unwrap();
        assert_eq!((delivered.text.as_str(), delivered.source.as_deref()), ("focus on tests", None));

        // Completion delivers to wait
        res_tx.send(Some(Ok(serde_json::json!({"text": "done!", "usage": {"input": 10}})))).unwrap();
        reg.mark_finished("child-7", AgentStatus::Completed, None, None);
        let done = reg.wait("child-7", None, None).await.unwrap();
        assert!(!done.timed_out);
        assert_eq!(done.status, AgentStatus::Completed);
        assert_eq!(done.text.as_deref(), Some("done!"));
    }

    #[tokio::test]
    async fn finished_entries_are_pruned_beyond_cap_while_running_stay() {
        let reg = AgentRegistry::default();
        // Insert one running agent that must never be pruned.
        let r0 = reg.reserve_name(Some("keeper")).unwrap();
        let (e0, _, _) = dummy_entry(1000, Some("keeper"));
        reg.insert(r0, e0);

        for i in 1..=(MAX_ENTRIES + 5) {
            let name = format!("w-{i}");
            let res = reg.reserve_name(Some(&name)).unwrap();
            let (entry, tx, _) = dummy_entry(i as u64, Some(&name));
            reg.insert(res, entry);
            let _ = tx.send(Some(Ok(serde_json::json!({ "text": format!("done-{i}") }))));
            reg.mark_finished(&format!("child-{i}"), AgentStatus::Completed, None, None);
            if i <= 5 {
                reg.wait(&format!("child-{i}"), Some(100), None).await.unwrap();
            }
        }

        let listed = reg.list();
        assert_eq!(listed.len(), MAX_ENTRIES + 1);
        assert!(reg.get("keeper").is_some(), "running entry must not be pruned");
        assert!(reg.get("w-1").is_none(), "oldest collected finished entry should be pruned");
        assert!(reg.reserve_name(Some("w-1")).is_ok(), "pruned name can be reused");
    }

    /// Item 5 (self-written): with >64 concurrent agents running, all 65 finishing before any
    /// `subagent.wait` must still preserve the first (and last) uncollected result for `subagent.wait`.
    #[tokio::test]
    async fn concurrent_agents_above_cap_preserve_first_finisher_for_wait() {
        let reg = AgentRegistry::default();
        let total = MAX_ENTRIES + 1; // 65 concurrent agents
        let mut senders = Vec::with_capacity(total);
        for i in 1..=total {
            let name = format!("conc-{i}");
            let res = reg.reserve_name(Some(&name)).unwrap();
            let (entry, res_tx, _steer_rx) = dummy_entry(i as u64, Some(&name));
            reg.insert(res, entry);
            senders.push(res_tx);
        }
        assert_eq!(reg.list().len(), total);

        // All 65 agents finish before any `subagent.wait` is called.
        for (idx, tx) in senders.into_iter().enumerate() {
            let i = idx + 1;
            let id = format!("child-{i}");
            reg.mark_finished(&id, AgentStatus::Completed, None, None);
            tx.send(Some(Ok(serde_json::json!({ "text": format!("done-{i}") })))).unwrap();
        }

        assert!(reg.get("child-1").is_some(), "first uncollected finisher must not be pruned");
        let waited = reg.wait("child-1", Some(1000), None).await.unwrap();
        assert!(!waited.timed_out);
        assert_eq!(waited.status, AgentStatus::Completed);
        assert_eq!(waited.text.as_deref(), Some("done-1"));

        let waited_last = reg.wait(&format!("child-{total}"), Some(1000), None).await.unwrap();
        assert!(!waited_last.timed_out);
        assert_eq!(waited_last.status, AgentStatus::Completed);
        assert_eq!(waited_last.text.as_deref(), Some("done-65"));
    }

    #[tokio::test]
    async fn steer_queue_enforces_capacity_rejects_full_recovers_on_drain_and_stops_on_cancel() {
        let reg = AgentRegistry::default();
        let res = reg.reserve_name(Some("worker")).unwrap();
        let (entry, _res_tx, mut steer_rx) = dummy_entry(10, Some("worker"));
        reg.insert(res, entry);

        for i in 0..64 {
            assert!(reg.steer("worker", format!("msg-{i}")).unwrap(), "expected steer {i} to succeed");
        }
        let full_err = reg.steer("worker", "overflow".into()).unwrap_err();
        assert!(full_err.contains("full"), "expected full-queue error, got: {full_err}");

        // Draining one message frees capacity for a subsequent steer.
        let drained = steer_rx.recv().await.unwrap();
        assert_eq!((drained.text.as_str(), drained.source.as_deref()), ("msg-0", None));
        assert!(reg.steer("worker", "recovered".into()).unwrap());

        // Dropping receiver (or cancelling/finishing) stops delivery without panicking or blocking.
        drop(steer_rx);
        assert!(!reg.steer("worker", "after-close".into()).unwrap());
    }

    #[tokio::test]
    async fn zero_timeout_returns_immediately_when_running_and_filters_null_usage() {
        let reg = AgentRegistry::default();
        let res = reg.reserve_name(Some("z-worker")).unwrap();
        let (entry, res_tx, _steer_rx) = dummy_entry(11, Some("z-worker"));
        reg.insert(res, entry);

        let running = reg.wait("z-worker", Some(0), None).await.unwrap();
        assert!(running.timed_out);
        assert_eq!(running.status, AgentStatus::Running);

        reg.mark_finished("child-11", AgentStatus::Completed, None, None);
        res_tx.send(Some(Ok(serde_json::json!({ "text": "ok", "usage": null })))).unwrap();
        let done = reg.wait("z-worker", Some(0), None).await.unwrap();
        assert!(!done.timed_out);
        assert_eq!(done.status, AgentStatus::Completed);
        assert_eq!(done.usage, None, "null usage must be filtered to None");
    }

    #[tokio::test]
    async fn uncollected_finished_entries_are_bounded_at_high_water_mark() {
        let reg = AgentRegistry::default();
        let total = 300usize;
        for i in 1..=total {
            let (entry, res_tx, _steer_rx) = dummy_entry(i as u64, None);
            let res = reg.reserve_name(None).unwrap();
            reg.insert(res, entry);
            let id = format!("child-{i}");
            reg.mark_finished(&id, AgentStatus::Completed, None, None);
            res_tx.send(Some(Ok(serde_json::json!({ "text": format!("payload-{i}") })))).unwrap();
        }
        let count = reg.list().len();
        assert!(count <= 256, "uncollected finished entries must be bounded by high-water cap (<= 256), got {count}");
        // Most recent uncollected entries remain retrievable.
        assert!(reg.get(&format!("child-{total}")).is_some());
    }

    #[tokio::test]
    async fn wait_preserves_output_truncation_and_omits_when_false() {
        let reg = AgentRegistry::default();
        let res1 = reg.reserve_name(Some("trunc-worker")).unwrap();
        let (entry1, tx1, _steer1) = dummy_entry(21, Some("trunc-worker"));
        reg.insert(res1, entry1);
        reg.mark_finished("child-21", AgentStatus::Completed, None, None);
        tx1.send(Some(Ok(serde_json::json!({
            "text": "partial child output",
            "stop_reason": "length",
            "truncated": true
        }))))
        .unwrap();

        let waited = reg.wait("trunc-worker", Some(1000), None).await.unwrap();
        assert_eq!(waited.status, AgentStatus::Completed);
        assert_eq!(waited.text.as_deref(), Some("partial child output"));
        assert!(waited.truncated);
        assert_eq!(waited.stop_reason.as_deref(), Some("length"));
        let serialized = serde_json::to_value(&waited).unwrap();
        assert_eq!(serialized["truncated"], true);
        assert_eq!(serialized["stop_reason"], "length");

        let res2 = reg.reserve_name(Some("clean-worker")).unwrap();
        let (entry2, tx2, _steer2) = dummy_entry(22, Some("clean-worker"));
        reg.insert(res2, entry2);
        reg.mark_finished("child-22", AgentStatus::Completed, None, None);
        tx2.send(Some(Ok(serde_json::json!({
            "text": "full child output",
            "stop_reason": "stop"
        }))))
        .unwrap();

        let clean = reg.wait("clean-worker", Some(1000), None).await.unwrap();
        assert!(!clean.truncated);
        assert_eq!(clean.stop_reason.as_deref(), Some("stop"));
        let clean_json = serde_json::to_value(&clean).unwrap();
        assert!(clean_json.get("truncated").is_none(), "non-truncated wait result must omit truncated: {clean_json}");
    }

    #[tokio::test]
    async fn wait_reports_host_failure_as_failed_even_after_scope_drain_cancelled_token() {
        // The runtime drains (cancels) the child scope before publishing its result, so the
        // shared cancel token is always cancelled by the time a failure reaches wait().
        for (num, finalized) in [(31, false), (32, true)] {
            let (reg, id) = insert_failed_child(num, finalized);
            let waited = reg.wait(&id, Some(1000), None).await.unwrap();
            assert_eq!(waited.status, AgentStatus::Failed, "{waited:?}");
            let err = waited.error.as_ref().expect("failure carries an error");
            assert_eq!((err.code.as_str(), err.message.as_str()), ("error", "provider exploded"));
            assert_eq!(waited.error_kind.as_deref(), Some("error"));
        }

        let reg = AgentRegistry::default();
        let res = reg.reserve_name(None).unwrap();
        let (entry, tx, _steer) = dummy_entry(33, None);
        entry.cancel.cancel();
        reg.insert(res, entry);
        tx.send(Some(Err(crate::agent::ChildError::Cancelled))).unwrap();
        let cancelled = reg.wait("child-33", Some(1000), None).await.unwrap();
        assert_eq!(cancelled.status, AgentStatus::Cancelled);
        assert_eq!(cancelled.error.as_ref().map(|e| e.code.as_str()), Some("cancelled"));
        assert_eq!(cancelled.error_kind.as_deref(), Some("aborted"));
    }

    fn insert_failed_child(num: u64, finalized: bool) -> (AgentRegistry, String) {
        let reg = AgentRegistry::default();
        let res = reg.reserve_name(None).unwrap();
        let (entry, tx, _steer) = dummy_entry(num, None);
        entry.cancel.cancel();
        reg.insert(res, entry);
        let id = format!("child-{num}");
        if finalized {
            reg.mark_finished(&id, AgentStatus::Failed, None, None);
        }
        tx.send(Some(Err(crate::agent::ChildError::Failed("provider exploded".into())))).unwrap();
        (reg, id)
    }

    #[test]
    fn projected_public_name_preserves_original_uniqueness_and_unambiguous_lookup() {
        let reg = AgentRegistry::default();
        let res1 = reg.reserve_name(Some("  SECRET_NAME_1  ")).unwrap();
        let (entry1, _tx1, mut steer1) = dummy_entry(31, Some("[REDACTED]"));
        reg.insert(res1, entry1);

        // Duplicate original name (with or without whitespace) is rejected.
        assert!(reg.reserve_name(Some("SECRET_NAME_1")).is_err());
        // Duplicate projected public name is also rejected.
        assert!(reg.reserve_name(Some("[REDACTED]")).is_err());

        // A second distinct original name that also projects to `[REDACTED]` is admitted.
        let res2 = reg.reserve_name(Some("SECRET_NAME_2")).unwrap();
        let (entry2, _tx2, mut steer2) = dummy_entry(32, Some("[REDACTED]"));
        reg.insert(res2, entry2);
        assert!(reg.reserve_name(Some("SECRET_NAME_2")).is_err());

        // Lookup by original name or subagent_id resolves uniquely without ambiguity, while
        // lookup by the colliding public display name `[REDACTED]` must be refused.
        assert_eq!(reg.get("SECRET_NAME_1").unwrap().subagent_id, "child-31");
        assert_eq!(reg.get("SECRET_NAME_2").unwrap().subagent_id, "child-32");
        assert_eq!(reg.get("child-31").unwrap().subagent_id, "child-31");
        assert!(reg.get("[REDACTED]").is_none(), "ambiguous display name lookup must return None");
        assert!(reg.steer("[REDACTED]", "ambiguous".into()).is_err(), "ambiguous display name steer must fail");
        assert!(reg.cancel("[REDACTED]").is_err(), "ambiguous display name cancel must fail");
        assert!(reg.steer("SECRET_NAME_1", "ping-1".into()).unwrap());
        assert!(reg.steer("SECRET_NAME_2", "ping-2".into()).unwrap());
        assert_eq!(steer1.try_recv().unwrap().text, "ping-1");
        assert_eq!(steer2.try_recv().unwrap().text, "ping-2");
        assert!(reg.cancel("child-32").unwrap());
        assert!(reg.cancel("SECRET_NAME_1").unwrap());

        // `list()` exposes only the projected public `info.name`, never the raw lookup name.
        let listed = reg.list();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|info| info.name.as_deref() == Some("[REDACTED]")));
        let serialized = serde_json::to_string(&listed).unwrap();
        assert!(!serialized.contains("SECRET_NAME_1"));
        assert!(!serialized.contains("SECRET_NAME_2"));
    }

    #[test]
    fn literal_reference_name_colliding_with_projected_name_requires_subagent_id() {
        let reg = AgentRegistry::default();
        // Child 1 is literally named "ref_alpha" (e.g. an opaque reference string).
        let res1 = reg.reserve_name(Some("ref_alpha")).unwrap();
        let (entry1, _tx1, mut steer1) = dummy_entry(41, Some("ref_alpha"));
        reg.insert(res1, entry1);

        // Child 2 is named "secret_alpha" which projects to "ref_alpha", so both list under "ref_alpha".
        let res2 = reg.reserve_name(Some("secret_alpha")).unwrap();
        let (entry2, _tx2, mut steer2) = dummy_entry(42, Some("ref_alpha"));
        reg.insert(res2, entry2);

        let listed = reg.list();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|info| info.name.as_deref() == Some("ref_alpha")));

        // Ambiguous name across private lookup_names and display info.name must be refused.
        assert!(reg.get("ref_alpha").is_none(), "ambiguous name lookup must return None");
        assert!(reg.steer("ref_alpha", "ambiguous".into()).is_err(), "ambiguous name steer must fail");
        assert!(reg.cancel("ref_alpha").is_err(), "ambiguous name cancel must fail");

        // Unique subagent_id (and unique uncollided original lookup name) still resolves uniquely.
        assert_eq!(reg.get("child-41").unwrap().subagent_id, "child-41");
        assert_eq!(reg.get("child-42").unwrap().subagent_id, "child-42");
        assert_eq!(reg.get("secret_alpha").unwrap().subagent_id, "child-42");

        assert!(reg.steer("child-41", "msg-1".into()).unwrap());
        assert!(reg.steer("child-42", "msg-2".into()).unwrap());
        assert_eq!(steer1.try_recv().unwrap().text, "msg-1");
        assert_eq!(steer2.try_recv().unwrap().text, "msg-2");

        assert!(reg.cancel("child-41").unwrap());
        assert!(reg.cancel("child-42").unwrap());
    }

    #[tokio::test]
    async fn begin_resume_validates_state_commits_updates_and_rolls_back_on_drop() {
        let reg = AgentRegistry::default();
        assert!(matches!(reg.begin_resume("missing"), Err(BeginResumeError::Unknown)));

        let res = reg.reserve_name(Some("resumable")).unwrap();
        let (mut entry, res_tx1, _steer_rx1) = dummy_entry(51, Some("resumable"));
        entry.has_session_file = false;
        entry.resume_spec = Some(ResumeSpec {
            raw_spec: serde_json::json!({ "type": "general" }),
            cwd: std::path::PathBuf::from("/tmp"),
            transcript_path: None,
            last_model: Some("openai/gpt-5".into()),
            last_effort: Some("medium".into()),
        });
        reg.insert(res, entry);

        // Running subagents cannot be resumed.
        assert!(matches!(reg.begin_resume("resumable"), Err(BeginResumeError::Rejected(_))));

        // Failed / Cancelled subagents cannot be resumed.
        let r_fail = reg.reserve_name(Some("failed-one")).unwrap();
        let (e_fail, _, _) = dummy_entry(52, Some("failed-one"));
        reg.insert(r_fail, e_fail);
        reg.mark_finished(
            "child-52",
            AgentStatus::Failed,
            Some(mare_protocol::events::EventError { code: "failed".into(), message: "boom".into(), data: None }),
            None,
        );
        assert!(matches!(reg.begin_resume("failed-one"), Err(BeginResumeError::Rejected(_))));

        let r_canc = reg.reserve_name(Some("cancelled-one")).unwrap();
        let (e_canc, _, _) = dummy_entry(53, Some("cancelled-one"));
        reg.insert(r_canc, e_canc);
        reg.mark_finished("child-53", AgentStatus::Cancelled, None, None);
        assert!(matches!(reg.begin_resume("cancelled-one"), Err(BeginResumeError::Rejected(_))));

        // Complete child-51 and verify guard drop rollback, concurrent rejection, and commit.
        let _ = res_tx1.send(Some(Ok(serde_json::json!({ "text": "turn1" }))));
        reg.set_final_snapshot("child-51", Some(vec![serde_json::json!({ "role": "user", "content": "hi" })]), None);
        reg.mark_finished("child-51", AgentStatus::Completed, None, None);

        let (seed, guard) = reg.begin_resume("resumable").expect("completed entry should open for resume");
        assert_eq!(seed.id, "child-51");
        assert_eq!(seed.retained_messages.as_ref().map(Vec::len), Some(1));
        // Concurrent resume attempt while guard is held must be rejected.
        assert!(matches!(reg.begin_resume("child-51"), Err(BeginResumeError::Rejected(_))));
        // Dropping guard without commit rolls `resuming` back cleanly.
        drop(guard);

        let (_seed2, guard2) = reg.begin_resume("child-51").expect("dropped guard must release resuming flag");
        let (res_tx2, _res_rx2) = watch::channel(None);
        let (steer_tx2, _steer_rx2) = mpsc::channel(STEER_QUEUE_CAPACITY);
        let mut new_info = reg.get("child-51").unwrap();
        new_info.status = AgentStatus::Running;
        new_info.ended_at_ms = None;
        guard2.commit(
            new_info,
            _res_rx2,
            CancellationToken::new(),
            None,
            true,
            steer_tx2,
            None,
            ResumeSpec {
                raw_spec: serde_json::json!({ "type": "general" }),
                cwd: std::path::PathBuf::from("/tmp"),
                transcript_path: None,
                last_model: None,
                last_effort: None,
            },
        );
        assert_eq!(reg.get("child-51").unwrap().status, AgentStatus::Running);

        reg.update_resume_model("child-51", Some("anthropic/claude-4".into()), Some("high".into()));
        let _ = res_tx2.send(Some(Ok(serde_json::json!({ "text": "turn2" }))));
        reg.mark_finished("child-51", AgentStatus::Completed, None, None);
        let (seed3, _guard3) = reg.begin_resume("resumable").expect("second resume should succeed");
        assert_eq!(seed3.spec.last_model.as_deref(), Some("anthropic/claude-4"));
        assert_eq!(seed3.spec.last_effort.as_deref(), Some("high"));
    }
}
