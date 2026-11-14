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

pub(super) fn active_policy(host: &Host) -> Option<ossandbox::Policy> {
    let lua = host.lua();
    ossandbox::enforce_ceiling(lua, ossandbox::current(lua))
}

pub(super) fn check_policy(
    policy: Option<&ossandbox::Policy>,
    op: &str,
    path: &Path,
    cwd: &Path,
) -> Result<(), (i64, String)> {
    let Some(policy) = policy else { return Ok(()) };
    policy.check(op, &path.to_string_lossy(), cwd).map_err(|d| {
        let marker = policy.denial_marker(&d);
        let detail = d.path.as_deref().unwrap_or("");
        (codes::INVALID_PARAMS, if detail.is_empty() { marker } else { format!("{marker}: {detail}") })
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

fn snapshot_tree(root: &Path, policy: Option<&ossandbox::Policy>) -> TreeSnapshot {
    let mut map = BTreeMap::new();
    if policy.is_some_and(|p| !p.can_read(root)) {
        return TreeSnapshot::default();
    }
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return TreeSnapshot::default();
    };
    map.insert(root.to_path_buf(), meta_fingerprint(&meta));
    if !meta.is_dir() {
        return TreeSnapshot { entries: map, truncated: false };
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if policy.is_some_and(|pol| !pol.can_read(&p)) {
                continue;
            }
            let Ok(m) = entry.metadata() else { continue };
            if map.len() >= WATCH_MAX_ENTRIES {
                return TreeSnapshot { entries: map, truncated: true };
            }
            let is_dir = m.is_dir();
            map.insert(p.clone(), meta_fingerprint(&m));
            if is_dir {
                stack.push(p);
            }
        }
    }
    TreeSnapshot { entries: map, truncated: false }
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

pub(super) async fn handle_read(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsReadParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&path);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let shown = req.path.clone();
    let max = req.max_bytes;
    let bytes = tokio::task::spawn_blocking(move || read_capped(&physical, max, &shown))
        .await
        .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?
        .map_err(|e| (codes::INVALID_PARAMS, format!("fs.read `{}`: {e}", req.path)))?;
    let res = proto::FsReadResult { data_base64: STANDARD.encode(&bytes) };
    Ok(serde_json::to_value(res).unwrap_or(J::Null))
}

pub(super) async fn handle_write(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsWriteParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let bytes =
        STANDARD.decode(&req.data_base64).map_err(|e| (codes::INVALID_PARAMS, format!("invalid dataBase64: {e}")))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "write", &path, &conn.host.cwd)?;
    let beneath = policy.map(|pol| pol.writable);
    let atomic = req.atomic;
    let create_new = req.create_new;
    let written_path = path.clone();
    tokio::task::spawn_blocking(move || {
        snapshot::capture(&written_path, Some("rpc.fs.write"));
        write_file(&written_path, &bytes, WriteOptions { atomic, create_new, ..Default::default() }, &beneath)?;
        snapshot::after(&written_path);
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?
    .map_err(|e| (codes::INVALID_PARAMS, format!("fs.write `{}`: {e}", req.path)))?;
    conn.watch_wake.notify_waiters();
    Ok(serde_json::to_value(proto::FsWriteResult {}).unwrap_or(J::Null))
}

pub(super) async fn handle_list(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsListParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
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
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?
    .map_err(|e| (codes::INVALID_PARAMS, format!("fs.list `{}`: {e}", req.path)))?;
    Ok(serde_json::to_value(proto::FsListResult { entries }).unwrap_or(J::Null))
}

pub(super) async fn handle_stat(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsStatParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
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
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?
    .map_err(|e| (codes::INVALID_PARAMS, format!("fs.stat `{}`: {e}", req.path)))?;
    Ok(serde_json::to_value(res).unwrap_or(J::Null))
}

pub(super) async fn handle_watch(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsWatchParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let path = resolve_path(&conn.host.cwd, &req.path);
    let policy = active_policy(&conn.host);
    check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)?;
    let physical = ossandbox::resolve(&path);
    check_policy(policy.as_ref(), "read", &physical, &conn.host.cwd)?;
    let watch_target = physical.clone();
    let policy_snap = policy.clone();
    let (exists, initial) = tokio::task::spawn_blocking(move || {
        let ok = std::fs::symlink_metadata(&watch_target).is_ok();
        let snap = if ok { snapshot_tree(&watch_target, policy_snap.as_ref()) } else { TreeSnapshot::default() };
        (ok, snap)
    })
    .await
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?;
    if !exists {
        return Err((codes::INVALID_PARAMS, format!("fs.watch `{}`: path does not exist", req.path)));
    }
    let watch_id = uuid::Uuid::new_v4().to_string();
    let watch_path = physical.to_string_lossy().into_owned();
    let initial_truncated = initial.truncated;
    let w_conn = conn.clone();
    let w_id = watch_id.clone();
    let task = tokio::task::spawn_local(async move {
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
                Ok(s) => s,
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
    Ok(serde_json::to_value(proto::FsWatchResult { watch_id, path: watch_path, truncated: initial_truncated })
        .unwrap_or(J::Null))
}

pub(super) async fn handle_unwatch(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, (i64, String)> {
    let req: proto::FsUnwatchParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    if let Some(handle) = conn.fs_watches.borrow_mut().remove(&req.watch_id) {
        handle.abort();
    }
    Ok(serde_json::to_value(proto::FsUnwatchResult {}).unwrap_or(J::Null))
}

pub(super) fn cleanup_watches(conn: &Conn) {
    for (_, handle) in conn.fs_watches.borrow_mut().drain() {
        handle.abort();
    }
}
