//! Root-shared admission and structured lifetime for child VM threads.
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Budget {
    active: usize,
    max_active: usize,
    max_depth: usize,
}
#[derive(Clone)]
pub(crate) struct Scope {
    budget: Arc<Mutex<Budget>>,
    state: Arc<Mutex<usize>>,
    changed: Arc<Notify>,
    pub(crate) cancel: CancellationToken,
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
                depth: self.depth + 1,
            },
            Reservation { parent: self.clone() },
        ))
    }
    pub(crate) fn active_count(&self) -> usize {
        *self.state.lock().unwrap()
    }

    pub(crate) async fn drain(&self) {
        // Serialize cancellation against admission before observing pending children.
        {
            let _budget = self.budget.lock().unwrap();
            self.cancel.cancel();
        }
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
