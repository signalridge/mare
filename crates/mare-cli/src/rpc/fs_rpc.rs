//! Connection-scoped `fs.watch` / `fs.unwatch` RPC handlers and `fs/changed` notifications
//! (awaiting B8b migration).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use mare_binding::fs::resolve_path;
use mare_binding::ossandbox;
use mare_protocol as proto;

use super::*;

const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(25);
const WATCH_MAX_ENTRIES: usize = 8192;
pub(super) const MAX_WATCHES_PER_CONN: usize = 32;

pub(super) fn active_policy(host: &Host) -> Option<ossandbox::Policy> {
    let lua = host.lua();
    ossandbox::enforce_ceiling(lua, ossandbox::current(lua))
}

pub(super) fn check_policy(
    policy: Option<&ossandbox::Policy>,
    op: &str,
    path: &Path,
    cwd: &Path,
) -> Result<(), (&'static str, String)> {
    let Some(policy) = policy else { return Ok(()) };
    policy.check(op, &path.to_string_lossy(), cwd).map_err(|d| {
        let marker = policy.denial_marker(&d);
        let detail = d.path.as_deref().unwrap_or("");
        ("invalid_arguments", if detail.is_empty() { marker } else { format!("{marker}: {detail}") })
    })
}

#[derive(Clone, PartialEq, Eq)]
struct EntryMeta {
    is_dir: bool,
    len: u64,
    modified_ns: u128,
}

fn meta_fingerprint(m: &std::fs::Metadata) -> EntryMeta {
    let modified_ns = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    EntryMeta { is_dir: m.is_dir(), len: m.len(), modified_ns }
}

#[derive(Default)]
struct TreeSnapshot {
    entries: BTreeMap<PathBuf, EntryMeta>,
    truncated: bool,
}

#[cfg(test)]
static ACTIVE_WATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(super) fn active_watch_count() -> usize {
    ACTIVE_WATCHES.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
struct WatchDropGuard;

#[cfg(test)]
impl WatchDropGuard {
    fn new() -> Self {
        ACTIVE_WATCHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for WatchDropGuard {
    fn drop(&mut self) {
        ACTIVE_WATCHES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn snapshot_tree(root: &Path, policy: Option<&ossandbox::Policy>) -> std::io::Result<TreeSnapshot> {
    let mut map = BTreeMap::new();
    if policy.is_some_and(|p| !p.can_read(root)) {
        return Ok(TreeSnapshot::default());
    }
    let meta = std::fs::symlink_metadata(root)?;
    map.insert(root.to_path_buf(), meta_fingerprint(&meta));
    if !meta.is_dir() {
        return Ok(TreeSnapshot { entries: map, truncated: false });
    }
    let mut truncated = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if dir == root => return Err(e),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                truncated = true;
                continue;
            }
        };
        let mut entries = Vec::new();
        for res in rd {
            match res {
                Ok(e) => entries.push(e),
                Err(_) => truncated = true,
            }
        }
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if policy.is_some_and(|pol| !pol.can_read(&p)) {
                continue;
            }
            let m = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            if map.len() >= WATCH_MAX_ENTRIES {
                return Ok(TreeSnapshot { entries: map, truncated: true });
            }
            let is_dir = m.is_dir();
            map.insert(p.clone(), meta_fingerprint(&m));
            if is_dir {
                stack.push(p);
            }
        }
    }
    Ok(TreeSnapshot { entries: map, truncated })
}

fn diff_snapshots(prev: &BTreeMap<PathBuf, EntryMeta>, next: &BTreeMap<PathBuf, EntryMeta>) -> Vec<String> {
    let mut changed = Vec::new();
    for (p, m) in next {
        if prev.get(p) != Some(m) {
            changed.push(p.to_string_lossy().into_owned());
        }
    }
    for p in prev.keys() {
        if !next.contains_key(p) {
            changed.push(p.to_string_lossy().into_owned());
        }
    }
    changed.sort();
    changed
}

pub(super) async fn handle_watch(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsWatchParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let active = conn.fs_watches.borrow().len() + conn.fs_watches_reserved.get();
    if active >= MAX_WATCHES_PER_CONN {
        return Err((
            "busy",
            format!(
                "too many active filesystem watches ({MAX_WATCHES_PER_CONN} max per connection); unwatch one first"
            ),
        ));
    }
    struct WatchSlotGuard<'a>(&'a Conn);
    impl Drop for WatchSlotGuard<'_> {
        fn drop(&mut self) {
            self.0.fs_watches_reserved.set(self.0.fs_watches_reserved.get().saturating_sub(1));
        }
    }
    conn.fs_watches_reserved.set(conn.fs_watches_reserved.get() + 1);
    let slot = WatchSlotGuard(conn);

    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&path);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let watch_target = physical.clone();
    let policy_snap = policy.clone();
    let initial = tokio::task::spawn_blocking(move || snapshot_tree(&watch_target, policy_snap.as_ref()))
        .await
        .map_err(|e| ("internal", e.to_string()))?
        .map_err(|e| ("invalid_arguments", format!("fs.watch `{}`: {e}", req.path)))?;
    if conn.closed.get() {
        return Err(("internal", "connection closed".into()));
    }
    let watch_id = uuid::Uuid::new_v4().to_string();
    let watch_path = physical.to_string_lossy().into_owned();
    let initial_truncated = initial.truncated;
    let w_conn = conn.clone();
    let w_id = watch_id.clone();
    let task = tokio::task::spawn_local(async move {
        #[cfg(test)]
        let _guard = WatchDropGuard::new();
        let mut prev = initial.entries;
        let mut prev_truncated = initial.truncated;
        let mut ticker = tokio::time::interval(WATCH_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = w_conn.watch_wake.notified() => {}
            }
            if w_conn.closed.get() {
                break;
            }
            let current_policy = active_policy(&w_conn.host);
            let target = physical.clone();
            let next = match tokio::task::spawn_blocking(move || snapshot_tree(&target, current_policy.as_ref())).await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    TreeSnapshot { entries: BTreeMap::new(), truncated: e.kind() != std::io::ErrorKind::NotFound }
                }
                Err(_) => break,
            };
            let changed_paths = diff_snapshots(&prev, &next.entries);
            let became_truncated = next.truncated && !prev_truncated;
            prev = next.entries;
            prev_truncated = next.truncated;
            if !changed_paths.is_empty() || became_truncated {
                let note =
                    proto::FsChangedNotification { watch_id: w_id.clone(), changed_paths, truncated: next.truncated };
                w_conn.notify(methods::FS_CHANGED, serde_json::to_value(note).unwrap_or(J::Null));
            }
        }
    });
    conn.fs_watches.borrow_mut().insert(watch_id.clone(), task);
    drop(slot);
    Ok(serde_json::to_value(proto::FsWatchResult { watch_id, path: watch_path, truncated: initial_truncated })
        .unwrap_or(J::Null))
}

pub(super) async fn handle_unwatch(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsUnwatchParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let handle = conn.fs_watches.borrow_mut().remove(&req.watch_id);
    if let Some(handle) = handle {
        handle.abort();
        let _ = handle.await;
    }
    Ok(serde_json::to_value(proto::FsUnwatchResult {}).unwrap_or(J::Null))
}

pub(super) async fn cleanup_watches(conn: &Conn) {
    let handles: Vec<_> = conn.fs_watches.borrow_mut().drain().collect();
    for (_, handle) in handles {
        handle.abort();
        let _ = handle.await;
    }
}
