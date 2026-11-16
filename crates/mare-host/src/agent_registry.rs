//! Host-owned registry of spawned child agents, shared by Lua (`mare.agent.*`) and RPC (`agent.*`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: String,
    pub numeric_id: u64,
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
    pub parent_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    pub status: AgentStatus,
    pub started_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentWaitResult {
    pub id: String,
    pub status: AgentStatus,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub(crate) struct AgentEntry {
    pub info: AgentInfo,
    pub result_rx: watch::Receiver<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
    pub cancel: CancellationToken,
    pub steer: mpsc::Sender<(String, Option<String>)>,
    pub collected: bool,
}

#[derive(Default)]
struct RegistryInner {
    order: Vec<String>,
    entries: HashMap<String, AgentEntry>,
    reserved_names: HashSet<String>,
}

#[derive(Clone, Default)]
pub struct AgentRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}

pub(crate) struct NameReservation {
    registry: AgentRegistry,
    name: Option<String>,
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

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Maximum number of finished agent entries retained in memory; finished entries beyond this cap
/// are pruned (collected first, then oldest-first) while running entries are always kept.
const MAX_ENTRIES: usize = 64;

impl AgentRegistry {
    fn prune_locked(inner: &mut RegistryInner) {
        let finished_count = inner.entries.values().filter(|e| e.info.status != AgentStatus::Running).count();
        if finished_count <= MAX_ENTRIES {
            return;
        }
        let mut collected: Vec<(String, i64, usize)> = inner
            .order
            .iter()
            .enumerate()
            .filter_map(|(idx, id)| {
                let e = inner.entries.get(id)?;
                if e.info.status == AgentStatus::Running || !e.collected {
                    return None;
                }
                Some((id.clone(), e.info.ended_at_ms.unwrap_or(e.info.started_at_ms), idx))
            })
            .collect();
        if collected.is_empty() {
            return;
        }
        let excess = (finished_count - MAX_ENTRIES).min(collected.len());
        collected.sort_by_key(|(_, ts, idx)| (*ts, *idx));
        let mut dropped = HashSet::new();
        for (id, _, _) in collected.into_iter().take(excess) {
            inner.entries.remove(&id);
            dropped.insert(id);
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
        if inner.reserved_names.contains(name) || inner.entries.values().any(|e| e.info.name.as_deref() == Some(name)) {
            return Err(format!("duplicate agent name: {name}"));
        }
        inner.reserved_names.insert(name.to_string());
        Ok(NameReservation { registry: self.clone(), name: Some(name.to_string()) })
    }

    pub(crate) fn insert(&self, mut reservation: NameReservation, entry: AgentEntry) {
        let id = entry.info.id.clone();
        let mut inner = self.inner.lock().unwrap();
        if let Some(name) = reservation.name.take() {
            inner.reserved_names.remove(&name);
        }
        if !inner.entries.contains_key(&id) {
            inner.order.push(id.clone());
        }
        inner.entries.insert(id, entry);
        Self::prune_locked(&mut inner);
    }

    pub(crate) fn mark_finished(&self, id: &str, status: AgentStatus, error: Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.entries.get_mut(id) {
            entry.info.status = status;
            entry.info.ended_at_ms = Some(now_ms());
            entry.info.error = error;
        }
        Self::prune_locked(&mut inner);
    }

    fn resolve_id_locked<'a>(inner: &'a RegistryInner, id_or_name: &str) -> Option<&'a str> {
        if inner.entries.contains_key(id_or_name) {
            return inner.entries.get_key_value(id_or_name).map(|(k, _)| k.as_str());
        }
        if let Ok(num) = id_or_name.parse::<u64>() {
            let canonical = format!("agent-{num}");
            if let Some((k, _)) = inner.entries.get_key_value(&canonical) {
                return Some(k.as_str());
            }
        }
        inner
            .entries
            .iter()
            .find(|(_, e)| {
                e.info.name.as_deref() == Some(id_or_name) || e.info.child_session_id.as_deref() == Some(id_or_name)
            })
            .map(|(k, _)| k.as_str())
    }

    pub fn list(&self) -> Vec<AgentInfo> {
        let inner = self.inner.lock().unwrap();
        inner.order.iter().filter_map(|id| inner.entries.get(id).map(|e| e.info.clone())).collect()
    }

    pub fn get(&self, id_or_name: &str) -> Option<AgentInfo> {
        let inner = self.inner.lock().unwrap();
        let id = Self::resolve_id_locked(&inner, id_or_name)?;
        inner.entries.get(id).map(|e| e.info.clone())
    }

    pub fn steer(&self, id_or_name: &str, text: String) -> Result<bool, String> {
        self.steer_with(id_or_name, text, None)
    }

    pub fn steer_with(&self, id_or_name: &str, text: String, source: Option<String>) -> Result<bool, String> {
        let sender = {
            let inner = self.inner.lock().unwrap();
            let id =
                Self::resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown agent: {id_or_name}"))?;
            let entry = &inner.entries[id];
            if entry.info.status != AgentStatus::Running {
                return Ok(false);
            }
            entry.steer.clone()
        };
        match sender.try_send((text, source)) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Closed(_)) => Ok(false),
            Err(mpsc::error::TrySendError::Full(_)) => {
                Err(format!("steer queue is full (capacity {STEER_QUEUE_CAPACITY})"))
            }
        }
    }

    pub fn cancel(&self, id_or_name: &str) -> Result<bool, String> {
        let inner = self.inner.lock().unwrap();
        let id = Self::resolve_id_locked(&inner, id_or_name).ok_or_else(|| format!("unknown agent: {id_or_name}"))?;
        let entry = &inner.entries[id];
        let was_running = entry.info.status == AgentStatus::Running;
        entry.cancel.cancel();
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
            let id = Self::resolve_id_locked(&inner, id_or_name)
                .ok_or_else(|| format!("unknown agent: {id_or_name}"))?
                .to_string();
            let entry = &inner.entries[&id];
            (id, entry.result_rx.clone(), entry.cancel.clone())
        };

        let wait_fut = async {
            rx.wait_for(Option::is_some)
                .await
                .map(|value| value.clone().unwrap())
                .unwrap_or_else(|_| Err(crate::agent::ChildError::Failed("agent task dropped".into())))
        };

        let outcome = match (timeout_ms.filter(|ms| *ms > 0), cancel) {
            (Some(ms), Some(tok)) => {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Ok(self.timed_out_result(&id)),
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
                    _ = tok.cancelled() => return Ok(self.timed_out_result(&id)),
                    res = wait_fut => res,
                }
            }
            (None, None) => wait_fut.await,
        };

        let info_status = {
            let mut inner = self.inner.lock().unwrap();
            let status = if let Some(entry) = inner.entries.get_mut(&id) {
                entry.collected = true;
                Some(entry.info.status.clone())
            } else {
                None
            };
            Self::prune_locked(&mut inner);
            status
        };
        Ok(match outcome {
            Ok(value) => {
                let err = value.get("error").and_then(|v| v.as_str()).map(str::to_string);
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
                    id,
                    status,
                    timed_out: false,
                    text: value.get("text").and_then(|v| v.as_str()).map(str::to_string),
                    messages: value.get("messages").and_then(|v| v.as_array()).cloned(),
                    usage: value.get("usage").cloned(),
                    error: err,
                }
            }
            Err(err) => {
                let status = info_status.filter(|s| *s != AgentStatus::Running).unwrap_or_else(|| {
                    if agent_cancel.is_cancelled() || matches!(err, crate::agent::ChildError::Cancelled) {
                        AgentStatus::Cancelled
                    } else {
                        AgentStatus::Failed
                    }
                });
                AgentWaitResult {
                    id,
                    status,
                    timed_out: false,
                    text: None,
                    messages: None,
                    usage: None,
                    error: Some(err.to_string()),
                }
            }
        })
    }

    fn timed_out_result(&self, id: &str) -> AgentWaitResult {
        let info = self.get(id);
        AgentWaitResult {
            id: id.to_string(),
            status: info.as_ref().map(|i| i.status.clone()).unwrap_or(AgentStatus::Running),
            timed_out: true,
            text: None,
            messages: None,
            usage: None,
            error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type DummyEntry = (
        AgentEntry,
        watch::Sender<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
        mpsc::Receiver<(String, Option<String>)>,
    );

    fn dummy_entry(id_num: u64, name: Option<&str>) -> DummyEntry {
        let (res_tx, res_rx) = watch::channel(None);
        let (steer_tx, steer_rx) = mpsc::channel(STEER_QUEUE_CAPACITY);
        let id = format!("agent-{id_num}");
        let entry = AgentEntry {
            info: AgentInfo {
                id,
                numeric_id: id_num,
                name: name.map(str::to_string),
                label: name.map(str::to_string),
                run_id: Some("run-1".into()),
                seq: Some(1),
                task: Some("test task".into()),
                parent_session: Some("sess-p".into()),
                parent_generation: Some("gen-1".into()),
                child_session_id: Some(format!("child-{id_num}")),
                status: AgentStatus::Running,
                started_at_ms: now_ms(),
                ended_at_ms: None,
                error: None,
            },
            result_rx: res_rx,
            cancel: CancellationToken::new(),
            steer: steer_tx,
            collected: false,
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
        assert_eq!(reg.get("worker").unwrap().id, "agent-1");
        assert_eq!(reg.get("1").unwrap().id, "agent-1");
        assert_eq!(reg.get("child-1").unwrap().id, "agent-1");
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

        // Cancelled wait token does not cancel child
        let wait_tok = CancellationToken::new();
        wait_tok.cancel();
        let cancelled_wait = reg.wait("agent-7", None, Some(wait_tok)).await.unwrap();
        assert!(cancelled_wait.timed_out);
        assert!(!child_cancel.is_cancelled());

        // Steer delivers
        assert!(reg.steer("alpha", "focus on tests".into()).unwrap());
        assert_eq!(steer_rx.recv().await, Some(("focus on tests".into(), None)));

        // Completion delivers to wait
        res_tx.send(Some(Ok(serde_json::json!({"text": "done!", "usage": {"input": 10}})))).unwrap();
        reg.mark_finished("agent-7", AgentStatus::Completed, None);
        let done = reg.wait("agent-7", None, None).await.unwrap();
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
            reg.mark_finished(&format!("agent-{i}"), AgentStatus::Completed, None);
            if i <= 5 {
                reg.wait(&format!("agent-{i}"), Some(100), None).await.unwrap();
            }
        }

        let listed = reg.list();
        assert_eq!(listed.len(), MAX_ENTRIES + 1);
        assert!(reg.get("keeper").is_some(), "running entry must not be pruned");
        assert!(reg.get("w-1").is_none(), "oldest collected finished entry should be pruned");
        assert!(reg.reserve_name(Some("w-1")).is_ok(), "pruned name can be reused");
    }

    /// Item 5 (self-written): with >64 concurrent agents running, all 65 finishing before any
    /// `agent.wait` must still preserve the first (and last) uncollected result for `agent.wait`.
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

        // All 65 agents finish before any `agent.wait` is called.
        for (idx, tx) in senders.into_iter().enumerate() {
            let i = idx + 1;
            let id = format!("agent-{i}");
            reg.mark_finished(&id, AgentStatus::Completed, None);
            tx.send(Some(Ok(serde_json::json!({ "text": format!("done-{i}") })))).unwrap();
        }

        assert!(reg.get("agent-1").is_some(), "first uncollected finisher must not be pruned");
        let waited = reg.wait("agent-1", Some(1000), None).await.unwrap();
        assert!(!waited.timed_out);
        assert_eq!(waited.status, AgentStatus::Completed);
        assert_eq!(waited.text.as_deref(), Some("done-1"));

        let waited_last = reg.wait(&format!("agent-{total}"), Some(1000), None).await.unwrap();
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
        assert_eq!(steer_rx.recv().await, Some(("msg-0".into(), None)));
        assert!(reg.steer("worker", "recovered".into()).unwrap());

        // Dropping receiver (or cancelling/finishing) stops delivery without panicking or blocking.
        drop(steer_rx);
        assert!(!reg.steer("worker", "after-close".into()).unwrap());
    }
}
