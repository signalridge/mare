//! Root-shared admission and structured lifetime for child VM threads.
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Budget {
    active: usize,
    max_active: usize,
    max_depth: usize,
}
struct CancelNode {
    reason: Mutex<Option<serde_json::Value>>,
    parent: Option<Arc<Self>>,
}

impl CancelNode {
    fn child(parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self { reason: Mutex::new(None), parent: Some(parent.clone()) })
    }
}

#[derive(Clone)]
pub(crate) struct Scope {
    budget: Arc<Mutex<Budget>>,
    state: Arc<Mutex<usize>>,
    changed: Arc<Notify>,
    pub(crate) cancel: CancellationToken,
    reason: Arc<CancelNode>,
    depth: usize,
}
pub(crate) struct Reservation {
    parent: Scope,
}
impl Scope {
    pub(crate) fn root(config: &serde_json::Value) -> Result<Self, &'static str> {
        if config.get("agents").is_some_and(|value| !value.is_object()) {
            return Err("agents must be an object");
        }
        let limit = |key, default| match config.pointer(key) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("agents.max_active and agents.max_depth must be non-negative integers representable as usize"),
        };
        Ok(Self {
            budget: Arc::new(Mutex::new(Budget {
                active: 0,
                max_active: limit("/agents/max_active", 16)?,
                max_depth: limit("/agents/max_depth", 4)?,
            })),
            state: Arc::new(Mutex::new(0)),
            changed: Arc::new(Notify::new()),
            cancel: CancellationToken::new(),
            reason: Arc::new(CancelNode { reason: Mutex::new(None), parent: None }),
            depth: 0,
        })
    }
    pub(crate) fn configure(&self, config: &serde_json::Value) -> Result<(), &'static str> {
        if self.depth == 0 {
            let configured = Self::root(config)?;
            let configured = configured.budget.lock().unwrap();
            let mut budget = self.budget.lock().unwrap();
            budget.max_active = configured.max_active;
            budget.max_depth = configured.max_depth;
        }
        Ok(())
    }

    /// A replaceable session lifetime sharing this host's depth and capacity accounting.
    pub(crate) fn session_scope(&self) -> Self {
        Self {
            budget: self.budget.clone(),
            state: self.state.clone(),
            changed: self.changed.clone(),
            cancel: self.cancel.child_token(),
            reason: CancelNode::child(&self.reason),
            depth: self.depth,
        }
    }
    pub(crate) fn reserve(&self) -> Result<(Self, Reservation), &'static str> {
        let mut budget = self.budget.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Err("agent_tree_closed");
        }
        if self.depth >= budget.max_depth {
            return Err("agent_depth_limit");
        }
        if budget.active >= budget.max_active {
            return Err("agent_capacity_limit");
        }
        budget.active += 1;
        *self.state.lock().unwrap() += 1;
        Ok((
            Self {
                budget: self.budget.clone(),
                state: Arc::new(Mutex::new(0)),
                changed: Arc::new(Notify::new()),
                cancel: self.cancel.child_token(),
                reason: CancelNode::child(&self.reason),
                depth: self.depth + 1,
            },
            Reservation { parent: self.clone() },
        ))
    }
    pub(crate) fn active_count(&self) -> usize {
        *self.state.lock().unwrap()
    }

    /// Record the origin before cancelling, serialized with admission and other cancellations.
    pub(crate) fn cancel_as(&self, source: &'static str) {
        let _budget = self.budget.lock().unwrap();
        if !self.cancel.is_cancelled() {
            *self.reason.reason.lock().unwrap() = Some(serde_json::json!({ "source": source }));
            self.cancel.cancel();
        }
    }

    /// Preserve the causal path through ancestor scopes when cancellation propagates.
    pub(crate) fn cancel_reason(&self) -> serde_json::Value {
        let mut current = Some(self.reason.clone());
        let mut hops = 0;
        while let Some(node) = current {
            if let Some(mut reason) = node.reason.lock().unwrap().clone() {
                for _ in 0..hops {
                    reason = serde_json::json!({ "source": "parent", "cause": reason });
                }
                return reason;
            }
            hops += 1;
            current = node.parent.clone();
        }
        serde_json::json!({ "source": "parent" })
    }

    pub(crate) async fn drain_as(&self, source: &'static str) {
        self.cancel_as(source);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if *self.state.lock().unwrap() == 0 {
                break;
            }
            changed.await;
        }
    }

    pub(crate) async fn drain(&self) {
        self.drain_as("host").await;
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.parent.budget.lock().unwrap().active -= 1;
        *self.parent.state.lock().unwrap() -= 1;
        self.parent.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_limits_are_rejected_without_replacing_the_existing_budget() {
        let root = Scope::root(&serde_json::json!({"agents":{"max_active":0}})).unwrap();
        for invalid in [
            serde_json::json!(null),
            serde_json::json!(false),
            serde_json::json!([]),
            serde_json::json!({"max_active":-1}),
            serde_json::json!({"max_depth":1.5}),
            serde_json::json!({"max_active":"1"}),
            serde_json::json!({"max_depth":null}),
        ] {
            let config = serde_json::json!({"agents":invalid});
            assert!(Scope::root(&config).is_err(), "{config}");
            assert!(root.configure(&config).is_err(), "{config}");
            assert!(
                matches!(root.reserve(), Err("agent_capacity_limit")),
                "invalid configuration must not raise zero capacity"
            );
        }
    }
    #[tokio::test]
    async fn root_capacity_counts_siblings_descendants_and_releases() {
        let root = Scope::root(&serde_json::json!({"agents":{"max_active":2,"max_depth":2}})).unwrap();
        let (child, first) = root.reserve().unwrap();
        let (grandchild, second) = child.reserve().unwrap();
        assert!(matches!(root.reserve(), Err("agent_capacity_limit")));
        assert!(matches!(grandchild.reserve(), Err("agent_depth_limit")));
        drop(second);
        let (_, replacement) = root.reserve().unwrap();
        drop(replacement);
        drop(first);
        root.drain().await;
        assert!(matches!(root.reserve(), Err("agent_tree_closed")));
    }
    #[tokio::test]
    async fn shutdown_cancels_descendants_and_waits_for_startup_reservations() {
        let root = Scope::root(&serde_json::json!({})).unwrap();
        let (child, first) = root.reserve().unwrap();
        let (grandchild, second) = child.reserve().unwrap();
        let drain = root.drain();
        tokio::pin!(drain);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(10), &mut drain).await.is_err());
        assert!(child.cancel.is_cancelled());
        assert!(grandchild.cancel.is_cancelled());
        assert!(matches!(child.reserve(), Err("agent_tree_closed")));
        drop(second);
        drop(first);
        drain.await;
    }
    #[tokio::test]
    async fn cancelling_branch_propagates_without_cancelling_sibling() {
        let root = Scope::root(&serde_json::json!({})).unwrap();
        let (child, first) = root.reserve().unwrap();
        let (sibling, other) = root.reserve().unwrap();
        let (grandchild, second) = child.reserve().unwrap();
        child.cancel.cancel();
        assert!(grandchild.cancel.is_cancelled());
        assert!(!sibling.cancel.is_cancelled());
        assert!(matches!(grandchild.reserve(), Err("agent_tree_closed")));
        drop(second);
        child.drain().await;
        drop(first);
        drop(other);
        root.drain().await;
    }
    #[test]
    fn concurrent_admission_never_exceeds_root_budget() {
        let root = Scope::root(&serde_json::json!({"agents":{"max_active":1}})).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let admitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|threads| {
            for _ in 0..16 {
                let root = root.clone();
                let barrier = barrier.clone();
                let admitted = admitted.clone();
                threads.spawn(move || {
                    barrier.wait();
                    let reservation = root.reserve().ok();
                    if reservation.is_some() {
                        admitted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    barrier.wait();
                    drop(reservation);
                });
            }
        });
        assert_eq!(admitted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
