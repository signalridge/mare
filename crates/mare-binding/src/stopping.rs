//! Process trees in the middle of a stop. A stop is polite
//! first — SIGINT, SIGTERM, a grace period — and only then SIGKILL; while one is under way the
//! user can press Ctrl+C again to skip the rest: [`force`] SIGKILLs every tree that is being
//! stopped right now, and trees whose stop starts in the next moments (the interrupt is still
//! reaching them) are killed as soon as they register. Mare keeps its polite-then-forced
//! escalation and makes the forced kill the user's call.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::platform::Signal;
use crate::trees::{TreeIdentity, signal_tree_identity};

/// A forced stop also covers stops that begin this soon after it (the cancellation is still
/// travelling from the agent to the tool).
const FORCE_WINDOW: Duration = Duration::from_secs(3);

struct State {
    /// pid → (tree identity, number of stops in progress for it)
    live: BTreeMap<u32, (TreeIdentity, usize)>,
    forced_at: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State { live: BTreeMap::new(), forced_at: None });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registration of one stop in progress; dropping it ends the registration.
pub struct Guard(Option<TreeIdentity>);

impl Guard {
    /// A stop of the tree identified by `tree_id` begins. Right after a [`force`], the tree is
    /// killed at once instead.
    pub(crate) fn new(tree_id: Option<TreeIdentity>) -> Self {
        let Some(tree_id) = tree_id else { return Self(None) };
        let forced = {
            let mut s = state();
            let entry = s.live.entry(tree_id.pid()).or_insert_with(|| (tree_id.clone(), 0));
            entry.0 = tree_id.clone();
            entry.1 += 1;
            s.forced_at.is_some_and(|t| t.elapsed() < FORCE_WINDOW)
        };
        if forced {
            signal_tree_identity(Some(&tree_id), Signal::Kill);
        }
        Self(Some(tree_id))
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(tree_id) = self.0.take() else { return };
        let mut s = state();
        let pid = tree_id.pid();
        if let Some((existing, n)) = s.live.get_mut(&pid)
            && existing.matches_identity(&tree_id)
        {
            *n -= 1;
            if *n == 0 {
                s.live.remove(&pid);
            }
        }
    }
}

/// Whether any process tree is being stopped.
pub fn active() -> bool {
    !state().live.is_empty()
}

/// SIGKILL (Windows: end the job) every tree being stopped, now and for the next moments.
/// Returns how many were signalled now.
pub fn force() -> usize {
    let ids: Vec<TreeIdentity> = {
        let mut s = state();
        s.forced_at = Some(Instant::now());
        s.live.values().map(|(id, _)| id.clone()).collect()
    };
    for id in &ids {
        signal_tree_identity(Some(id), Signal::Kill);
    }
    ids.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_register_while_alive() {
        // above every platform's pid limit (nothing is signalled here: no force)
        let pid = 1_000_000_007;
        let id = TreeIdentity::capture(pid);
        let g = Guard::new(Some(id.clone()));
        let g2 = Guard::new(Some(id));
        assert!(state().live.contains_key(&pid));
        drop(g);
        assert!(state().live.contains_key(&pid), "a second stop of the same tree still runs");
        drop(g2);
        assert!(!state().live.contains_key(&pid));
        assert!(Guard::new(None).0.is_none());
    }
}
