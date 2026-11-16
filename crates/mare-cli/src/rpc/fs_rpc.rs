//! Policy-constrained `fs.*` RPC handlers (`fs.read/write/list/stat/watch/unwatch`) and
//! connection-scoped `fs/changed` notifications.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mare_binding::fs::{WriteOptions, read_capped, resolve_path, write_file};
use mare_binding::{ossandbox, snapshot};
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

fn timestamp_ms(res: std::io::Result<std::time::SystemTime>) -> i64 {
    res.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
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

pub(super) async fn handle_read(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsReadParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&path);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let shown = req.path.clone();
    let max = req.max_bytes;
    let bytes = tokio::task::spawn_blocking(move || read_capped(&physical, max, &shown))
        .await
        .map_err(|e| ("internal", e.to_string()))?
        .map_err(|e| ("invalid_arguments", format!("fs.read `{}`: {e}", req.path)))?;
    let res = proto::FsReadResult { data_base64: STANDARD.encode(&bytes) };
    Ok(serde_json::to_value(res).unwrap_or(J::Null))
}

pub(super) async fn handle_write(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsWriteParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let bytes =
        STANDARD.decode(&req.data_base64).map_err(|e| ("invalid_arguments", format!("invalid dataBase64: {e}")))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "write", &path, &conn.host.cwd)?;
    let beneath = policy.as_ref().map(|pol| pol.writable.clone());
    let atomic = req.atomic;
    let create_new = req.create_new;
    let written_path = path.clone();
    let snap = snapshot::handle(conn.host.lua());
    tokio::task::spawn_blocking(move || {
        snap.capture(&written_path, Some("rpc.fs.write"));
        write_file(
            &written_path,
            &bytes,
            WriteOptions { atomic, create_new, policy: policy.as_ref(), ..Default::default() },
            &beneath,
        )?;
        snap.after(&written_path);
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|e| ("internal", e.to_string()))?
    .map_err(|e| ("invalid_arguments", format!("fs.write `{}`: {e}", req.path)))?;
    conn.watch_wake.notify_waiters();
    Ok(serde_json::to_value(proto::FsWriteResult {}).unwrap_or(J::Null))
}

pub(super) async fn handle_list(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsListParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let dir = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &dir, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&dir);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let entries = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<proto::FsListEntry>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&physical)? {
            let entry = entry?;
            let entry_path = entry.path();
            if policy.as_ref().is_some_and(|pol| !pol.can_read(&entry_path)) {
                continue;
            }
            let meta = std::fs::metadata(&entry_path).ok();
            let is_directory = meta.as_ref().is_some_and(|m| m.is_dir());
            let is_file = meta.as_ref().is_some_and(|m| m.is_file());
            out.push(proto::FsListEntry {
                file_name: entry.file_name().to_string_lossy().into_owned(),
                is_file,
                is_directory,
            });
        }
        out.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(out)
    })
    .await
    .map_err(|e| ("internal", e.to_string()))?
    .map_err(|e| ("invalid_arguments", format!("fs.list `{}`: {e}", req.path)))?;
    Ok(serde_json::to_value(proto::FsListResult { entries }).unwrap_or(J::Null))
}

pub(super) async fn handle_stat(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (&'static str, String)> {
    let req: proto::FsStatParams = params_req(p).map_err(|e| ("invalid_arguments", e))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&path);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<proto::FsStatResult> {
        let m = std::fs::metadata(&physical)?;
        #[cfg(unix)]
        let (mode, nlink) = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            (Some(m.permissions().mode() & 0o7777), Some(m.nlink()))
        };
        #[cfg(not(unix))]
        let (mode, nlink) = (None, None);
        Ok(proto::FsStatResult {
            is_file: m.is_file(),
            is_directory: m.is_dir(),
            size: m.len(),
            created_at_ms: timestamp_ms(m.created()),
            modified_at_ms: timestamp_ms(m.modified()),
            mode,
            nlink,
        })
    })
    .await
    .map_err(|e| ("internal", e.to_string()))?
    .map_err(|e| ("invalid_arguments", format!("fs.stat `{}`: {e}", req.path)))?;
    Ok(serde_json::to_value(res).unwrap_or(J::Null))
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
