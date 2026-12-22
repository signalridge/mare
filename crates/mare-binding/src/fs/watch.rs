//! Policy-filtered filesystem watcher backing `mare.fs.watch`: connection-scoped over RPC,
//! caller-owned in Lua.

use std::cell::RefCell;
use std::collections::{BTreeMap, BinaryHeap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use mlua::{Function, Lua, Table};

use crate::ossandbox;

use super::resolve;

const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(25);
const WATCH_IDLE_MAX_POLL_INTERVAL: Duration = Duration::from_millis(300);
const WATCH_POLICY_CHECK_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(target_os = "linux")]
const WATCH_SAFETY_NET_INTERVAL: Duration = Duration::from_millis(2000);
const WATCH_MAX_ENTRIES: usize = 8192;
pub const MAX_WATCHES_PER_CONN: usize = 32;

static ACTIVE_WATCHES: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static SNAPSHOT_TREE_CALLS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
type SnapshotStatHook = Box<dyn Fn(&Path) + Send + Sync>;
#[cfg(test)]
static BEFORE_SNAPSHOT_STAT: std::sync::Mutex<Option<SnapshotStatHook>> = std::sync::Mutex::new(None);

/// Number of live background filesystem watcher tasks (used by RPC teardown/limit tests).
pub fn active_watch_count() -> usize {
    ACTIVE_WATCHES.load(Ordering::SeqCst)
}

struct WatchDropGuard;

impl WatchDropGuard {
    fn new() -> Self {
        ACTIVE_WATCHES.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for WatchDropGuard {
    fn drop(&mut self) {
        ACTIVE_WATCHES.fetch_sub(1, Ordering::SeqCst);
    }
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

fn effective_policy(lua: &Lua, reg_ceiling: Option<&ossandbox::Policy>) -> Option<ossandbox::Policy> {
    let session_pol = ossandbox::enforce_ceiling(lua, ossandbox::current(lua));
    let live_exec = crate::exec_ctx::active(lua).ok().flatten().map(|a| a.policy);
    let combined = match (session_pol, reg_ceiling.cloned()) {
        (Some(a), Some(b)) => Some(a.intersect(&b)),
        (a, b) => a.or(b),
    };
    match (combined, live_exec) {
        (Some(a), Some(b)) => Some(a.intersect(&b)),
        (a, b) => a.or(b),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WatchPolicyStamp {
    generation: u64,
    read_sig: Option<ossandbox::PolicyReadSig>,
}

fn policy_stamp(lua: &Lua, policy: Option<&ossandbox::Policy>) -> WatchPolicyStamp {
    WatchPolicyStamp { generation: ossandbox::generation(lua), read_sig: policy.map(ossandbox::Policy::read_sig) }
}

pub fn check_policy(policy: Option<&ossandbox::Policy>, op: &str, path: &Path, cwd: &Path) -> Result<(), String> {
    let Some(policy) = policy else { return Ok(()) };
    policy.check(op, &path.to_string_lossy(), cwd).map_err(|d| {
        let marker = policy.denial_marker(&d);
        let detail = d.path.as_deref().unwrap_or("");
        if detail.is_empty() { marker } else { format!("{marker}: {detail}") }
    })
}

struct OrderedDirEntry {
    name: OsString,
    path: PathBuf,
}

impl PartialEq for OrderedDirEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for OrderedDirEntry {}

impl PartialOrd for OrderedDirEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedDirEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

fn dir_has_more_readable_entries(
    rd: std::fs::ReadDir,
    after: Option<&OsString>,
    matcher: Option<&ossandbox::access::PolicyReadMatcher>,
    truncated: &mut bool,
) -> bool {
    for res in rd {
        let entry = match res {
            Ok(e) => e,
            Err(_) => {
                *truncated = true;
                continue;
            }
        };
        if after.is_some_and(|cutoff| entry.file_name() <= *cutoff) {
            continue;
        }
        let p = entry.path();
        if matcher.is_some_and(|m| !m.can_read(&p)) {
            continue;
        }
        // Query live filesystem metadata rather than `DirEntry::metadata()`, which on Windows
        // returns cached `WIN32_FIND_DATA` from `FindNextFileW` and misses mid-scan deletions.
        match std::fs::symlink_metadata(&p) {
            Ok(_) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                *truncated = true;
                continue;
            }
        }
    }
    false
}

fn snapshot_tree(root: &Path, policy: Option<&ossandbox::Policy>) -> std::io::Result<TreeSnapshot> {
    #[cfg(test)]
    SNAPSHOT_TREE_CALLS.fetch_add(1, Ordering::Relaxed);
    snapshot_tree_with_limit(root, policy, WATCH_MAX_ENTRIES)
}

fn snapshot_tree_with_limit(
    root: &Path,
    policy: Option<&ossandbox::Policy>,
    max_entries: usize,
) -> std::io::Result<TreeSnapshot> {
    let matcher = policy.map(ossandbox::Policy::read_matcher);
    let mut map = BTreeMap::new();
    if matcher.as_ref().is_some_and(|m| !m.can_read(root)) {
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
        let mut initial_rd = match std::fs::read_dir(&dir) {
            Ok(rd) => Some(rd),
            Err(e) if dir == root => return Err(e),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                truncated = true;
                continue;
            }
        };

        // Once the entry budget is full, only probe remaining directories for whether another
        // policy-readable entry exists so `truncated` stays accurate without statting subtrees.
        if map.len() >= max_entries {
            if dir_has_more_readable_entries(initial_rd.take().unwrap(), None, matcher.as_ref(), &mut truncated) {
                return Ok(TreeSnapshot { entries: map, truncated: true });
            }
            continue;
        }

        // Maintain a bounded max-heap of the lexicographically smallest `cap = remaining + 1`
        // policy-readable entries so memory and heap-sort stay O(cap log cap) rather than sorting
        // unbounded directory entries (while directory enumeration itself still iterates `read_dir`).
        let mut dir_subdirs = Vec::new();
        let mut after_cutoff: Option<OsString> = None;
        loop {
            let rd = match initial_rd.take() {
                Some(rd) => rd,
                None => match std::fs::read_dir(&dir) {
                    Ok(rd) => rd,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(_) => {
                        truncated = true;
                        break;
                    }
                },
            };
            let cap = (max_entries - map.len()).saturating_add(1);
            let mut heap: BinaryHeap<OrderedDirEntry> = BinaryHeap::with_capacity(cap.min(1024));
            let mut had_overflow = false;
            for res in rd {
                let entry = match res {
                    Ok(e) => e,
                    Err(_) => {
                        truncated = true;
                        continue;
                    }
                };
                if after_cutoff.as_ref().is_some_and(|c| entry.file_name() <= *c) {
                    continue;
                }
                let p = entry.path();
                if matcher.as_ref().is_some_and(|m| !m.can_read(&p)) {
                    continue;
                }
                heap.push(OrderedDirEntry { name: entry.file_name(), path: p });
                if heap.len() > cap {
                    had_overflow = true;
                    heap.pop();
                }
            }

            #[cfg(test)]
            if let Some(hook) = BEFORE_SNAPSHOT_STAT.lock().unwrap().as_ref() {
                hook(&dir);
            }

            let sorted = heap.into_sorted_vec();
            let pass_cutoff = sorted.last().map(|item| item.name.clone());
            let mut skipped_vanished = false;
            for item in sorted {
                let p = item.path;
                // Query live metadata instead of `DirEntry::metadata()` so Windows detects
                // entries unlinked between `read_dir` and stat rather than reading stale `FindNextFileW` cache.
                let m = match std::fs::symlink_metadata(&p) {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        skipped_vanished = true;
                        continue;
                    }
                    Err(_) => {
                        truncated = true;
                        continue;
                    }
                };
                if map.len() >= max_entries {
                    return Ok(TreeSnapshot { entries: map, truncated: true });
                }
                let is_dir = m.is_dir();
                map.insert(p.clone(), meta_fingerprint(&m));
                if is_dir {
                    dir_subdirs.push(p);
                }
            }

            // If overflow evicted entries > `pass_cutoff` and kept entries vanished before `metadata()`,
            // re-pass strictly `> pass_cutoff` so neither remaining capacity nor `truncated` goes stale.
            if !(had_overflow && skipped_vanished) {
                break;
            }
            if map.len() >= max_entries {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    if dir_has_more_readable_entries(rd, pass_cutoff.as_ref(), matcher.as_ref(), &mut truncated) {
                        return Ok(TreeSnapshot { entries: map, truncated: true });
                    }
                } else {
                    truncated = true;
                }
                break;
            }
            let Some(next_cutoff) = pass_cutoff else {
                break;
            };
            after_cutoff = Some(next_cutoff);
        }
        // Push subdirs in reverse lexicographical order so DFS visits them in sorted order.
        stack.extend(dir_subdirs.into_iter().rev());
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

#[cfg(target_os = "linux")]
mod os_watch {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    use super::{EntryMeta, WATCH_MAX_ENTRIES};

    const WATCH_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_MOVE_SELF
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_CLOSE_WRITE;

    pub(super) struct SyncOutcome {
        pub(super) all_watched: bool,
        pub(super) added_new: bool,
    }

    pub(super) struct LinuxWatcher {
        fd: AsyncFd<OwnedFd>,
        path_to_wd: HashMap<PathBuf, i32>,
        wd_to_paths: HashMap<i32, Vec<PathBuf>>,
    }

    impl LinuxWatcher {
        pub(super) fn new() -> std::io::Result<Self> {
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: `owned` is uniquely owned by `AsyncFd` until `AsyncFd` is dropped.
            let fd = unsafe { AsyncFd::register_with_interest(owned, Interest::READABLE) }?;
            Ok(Self { fd, path_to_wd: HashMap::new(), wd_to_paths: HashMap::new() })
        }

        pub(super) fn sync(&mut self, root: &Path, entries: &BTreeMap<PathBuf, EntryMeta>) -> SyncOutcome {
            let mut desired: HashSet<PathBuf> =
                entries.iter().filter(|(_, m)| m.is_dir).map(|(p, _)| p.clone()).collect();
            desired.insert(root.to_path_buf());

            let stale: Vec<PathBuf> = self.path_to_wd.keys().filter(|p| !desired.contains(*p)).cloned().collect();
            for p in stale {
                self.remove_path(&p);
            }

            let mut all_watched = true;
            let mut added_new = false;
            for dir in desired {
                if self.path_to_wd.contains_key(&dir) {
                    continue;
                }
                if self.path_to_wd.len() >= WATCH_MAX_ENTRIES {
                    all_watched = false;
                    break;
                }
                let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
                    all_watched = false;
                    continue;
                };
                let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_path.as_ptr(), WATCH_MASK) };
                if wd < 0 {
                    all_watched = false;
                    continue;
                }
                self.path_to_wd.insert(dir.clone(), wd);
                self.wd_to_paths.entry(wd).or_default().push(dir);
                added_new = true;
            }
            SyncOutcome { all_watched, added_new }
        }

        pub(super) async fn wait_for_change(&mut self) -> Result<(), ()> {
            let mut buf = [0u8; 4096];
            let header_size = std::mem::size_of::<libc::inotify_event>();
            loop {
                let mut ignored_wds = Vec::new();
                let mut got_event = false;
                let mut fatal = false;
                {
                    let mut guard = self.fd.readable().await.map_err(|_| ())?;
                    let raw_fd = guard.get_inner().as_raw_fd();
                    loop {
                        let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
                        if n > 0 {
                            got_event = true;
                            let n = n as usize;
                            let mut offset = 0;
                            while offset + header_size <= n {
                                let ev = unsafe {
                                    std::ptr::read_unaligned(buf[offset..].as_ptr().cast::<libc::inotify_event>())
                                };
                                if (ev.mask & libc::IN_IGNORED) != 0 {
                                    ignored_wds.push(ev.wd);
                                }
                                let step = header_size.saturating_add(ev.len as usize);
                                if step == 0 {
                                    break;
                                }
                                offset = offset.saturating_add(step);
                            }
                            continue;
                        }
                        if n == 0 {
                            fatal = true;
                            break;
                        }
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            guard.clear_ready();
                            break;
                        }
                        fatal = true;
                        break;
                    }
                }
                for wd in ignored_wds {
                    self.remove_wd(wd);
                }
                if fatal {
                    return Err(());
                }
                if got_event {
                    return Ok(());
                }
            }
        }

        fn remove_path(&mut self, path: &Path) {
            let Some(wd) = self.path_to_wd.remove(path) else {
                return;
            };
            if let Some(paths) = self.wd_to_paths.get_mut(&wd) {
                paths.retain(|p| p != path);
                if paths.is_empty() {
                    self.wd_to_paths.remove(&wd);
                    unsafe {
                        libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
                    }
                }
            }
        }

        fn remove_wd(&mut self, wd: i32) {
            if let Some(paths) = self.wd_to_paths.remove(&wd) {
                for p in paths {
                    self.path_to_wd.remove(&p);
                }
            }
        }
    }
}

fn watch_root_allowed(
    policy: Option<&ossandbox::Policy>,
    path: &Path,
    physical: &Path,
    cwd: &Path,
) -> Result<(), String> {
    check_policy(policy, "read", path, cwd)?;
    check_policy(policy, "read", physical, cwd)
}

#[cfg(test)]
#[derive(Clone)]
struct WatchScanGate {
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

async fn scan_with_stable_policy(
    lua: &Lua,
    reg_ceiling: Option<&ossandbox::Policy>,
    path: &Path,
    physical: &Path,
    cwd: &Path,
    max_entries: usize,
) -> Result<Option<(TreeSnapshot, Option<ossandbox::Policy>, WatchPolicyStamp)>, String> {
    for _ in 0..8 {
        let scan_policy = effective_policy(lua, reg_ceiling);
        watch_root_allowed(scan_policy.as_ref(), path, physical, cwd)?;
        let before_stamp = policy_stamp(lua, scan_policy.as_ref());
        let target = physical.to_path_buf();
        let pol_for_scan = scan_policy.clone();
        let snap_res = tokio::task::spawn_blocking(move || {
            if max_entries == WATCH_MAX_ENTRIES {
                snapshot_tree(&target, pol_for_scan.as_ref())
            } else {
                snapshot_tree_with_limit(&target, pol_for_scan.as_ref(), max_entries)
            }
        })
        .await
        .map_err(|e| format!("watch scan task failed: {e}"))?;
        #[cfg(test)]
        if let Some(gate) = lua.app_data_ref::<WatchScanGate>().map(|g| (*g).clone()) {
            let _ = lua.remove_app_data::<WatchScanGate>();
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let after_policy = effective_policy(lua, reg_ceiling);
        let after_stamp = policy_stamp(lua, after_policy.as_ref());
        if after_stamp != before_stamp {
            watch_root_allowed(after_policy.as_ref(), path, physical, cwd)?;
            continue;
        }
        let snap = match snap_res {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TreeSnapshot::default(),
            Err(e) => return Err(e.to_string()),
        };
        return Ok(Some((snap, after_policy, after_stamp)));
    }
    Ok(None)
}

/// Start a policy-filtered watch on `raw_path`, returning a Lua handle `{ truncated, stop }`.
/// Uses kernel `inotify` + in-memory sandbox policy checks on Linux and falls back to adaptive
/// backoff polling when OS watches cannot cover the full tree or on other platforms.
pub(super) async fn start_watch(lua: &Lua, cwd: &Path, raw_path: &str, on_change: Function) -> mlua::Result<Table> {
    start_watch_with_limit(lua, cwd, raw_path, on_change, WATCH_MAX_ENTRIES).await
}

pub(super) async fn start_watch_with_limit(
    lua: &Lua,
    cwd: &Path,
    raw_path: &str,
    on_change: Function,
    max_entries: usize,
) -> mlua::Result<Table> {
    let path = resolve(cwd, raw_path);
    crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
    let reg_ceiling = crate::exec_ctx::registration_ceiling(lua)?;
    let policy = effective_policy(lua, reg_ceiling.as_ref());
    check_policy(policy.as_ref(), "read", &path, cwd).map_err(mlua::Error::runtime)?;
    let physical = ossandbox::resolve(&path).map_err(mlua::Error::external)?;
    crate::exec_ctx::check(lua, "read", &physical.to_string_lossy())?;
    check_policy(policy.as_ref(), "read", &physical, cwd).map_err(mlua::Error::runtime)?;

    let (initial, initial_policy, initial_stamp) =
        match scan_with_stable_policy(lua, reg_ceiling.as_ref(), &path, &physical, cwd, max_entries).await {
            Ok(Some(v)) => v,
            Ok(None) => {
                return Err(mlua::Error::runtime(format!("fs.watch `{raw_path}`: policy changed continuously")));
            }
            Err(e) => return Err(mlua::Error::runtime(format!("fs.watch `{raw_path}`: {e}"))),
        };
    watch_root_allowed(initial_policy.as_ref(), &path, &physical, cwd).map_err(mlua::Error::runtime)?;

    let weak_lua = lua.weak();
    let cwd_owned = cwd.to_path_buf();
    let path_owned = path.clone();
    let initial_truncated = initial.truncated;
    #[cfg(target_os = "linux")]
    let mut os_watcher = os_watch::LinuxWatcher::new().ok();
    #[cfg(target_os = "linux")]
    let mut all_watched =
        os_watcher.as_mut().is_some_and(|w| !initial_truncated && w.sync(&physical, &initial.entries).all_watched);
    let guard = WatchDropGuard::new();
    let task = tokio::task::spawn_local(async move {
        let _guard = guard;
        let mut prev = initial.entries;
        let mut prev_truncated = initial_truncated;
        if initial_truncated
            && let Some(lua) = weak_lua.try_upgrade()
            && watch_root_allowed(
                effective_policy(&lua, reg_ceiling.as_ref()).as_ref(),
                &path_owned,
                &physical,
                &cwd_owned,
            )
            .is_ok()
            && let Ok(ev) = lua.create_table()
            && let Ok(paths) = lua.create_sequence_from(Vec::<String>::new())
            && ev.set("changed_paths", paths).is_ok()
            && ev.set("truncated", true).is_ok()
            && let Err(err) = on_change.call_async::<()>(ev).await
        {
            tracing::warn!("fs.watch initial callback error: {err}");
            return;
        }
        let mut last_policy_stamp = initial_stamp;
        let mut force_rescan_at: Option<tokio::time::Instant> = None;
        let mut poll_delay = WATCH_IDLE_MAX_POLL_INTERVAL;
        loop {
            let now = tokio::time::Instant::now();
            #[cfg(target_os = "linux")]
            let mut wait_until = if all_watched { now + WATCH_SAFETY_NET_INTERVAL } else { now + poll_delay };
            #[cfg(not(target_os = "linux"))]
            let mut wait_until = now + poll_delay;

            if let Some(deadline) = force_rescan_at
                && deadline < wait_until
            {
                wait_until = deadline;
            }

            let mut policy_ticker = tokio::time::interval(WATCH_POLICY_CHECK_INTERVAL);
            policy_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            policy_ticker.tick().await;

            loop {
                #[cfg(target_os = "linux")]
                if all_watched && let Some(w) = os_watcher.as_mut() {
                    tokio::select! {
                        res = w.wait_for_change() => {
                            if res.is_err() {
                                all_watched = false;
                                os_watcher = None;
                            } else {
                                // Brief coalesce window for back-to-back file writes/moves.
                                tokio::time::sleep(Duration::from_millis(15)).await;
                            }
                            break;
                        }
                        _ = tokio::time::sleep_until(wait_until) => {
                            break;
                        }
                        _ = policy_ticker.tick() => {
                            let Some(lua) = weak_lua.try_upgrade() else { return; };
                            let cur = effective_policy(&lua, reg_ceiling.as_ref());
                            let next_stamp = policy_stamp(&lua, cur.as_ref());
                            if next_stamp != last_policy_stamp {
                                break;
                            }
                        }
                    }
                    continue;
                }

                tokio::select! {
                    _ = tokio::time::sleep_until(wait_until) => {
                        break;
                    }
                    _ = policy_ticker.tick() => {
                        let Some(lua) = weak_lua.try_upgrade() else { return; };
                        let cur = effective_policy(&lua, reg_ceiling.as_ref());
                        let next_stamp = policy_stamp(&lua, cur.as_ref());
                        if next_stamp != last_policy_stamp {
                            break;
                        }
                    }
                }
            }

            force_rescan_at = None;
            let Some(lua) = weak_lua.try_upgrade() else {
                break;
            };
            let (next, scan_policy, next_stamp) = match scan_with_stable_policy(
                &lua,
                reg_ceiling.as_ref(),
                &path_owned,
                &physical,
                &cwd_owned,
                max_entries,
            )
            .await
            {
                Ok(Some(v)) => v,
                Ok(None) => {
                    force_rescan_at = Some(tokio::time::Instant::now() + WATCH_POLL_INTERVAL);
                    continue;
                }
                Err(_) => break,
            };
            last_policy_stamp = next_stamp;

            // Silently drop paths forbidden by the current policy ceiling before diffing so
            // tightening policy never emits spurious `"removed"` diff events for newly denied files.
            if let Some(matcher) = scan_policy.as_ref().map(ossandbox::Policy::read_matcher) {
                prev.retain(|p, _| matcher.can_read(p));
            }
            let mut changed_paths = diff_snapshots(&prev, &next.entries);
            let truncated_changed = next.truncated != prev_truncated;
            let activity = !changed_paths.is_empty() || truncated_changed;
            prev = next.entries;
            prev_truncated = next.truncated;

            #[cfg(target_os = "linux")]
            if let Some(w) = os_watcher.as_mut() {
                if next.truncated {
                    all_watched = false;
                } else {
                    let sync_res = w.sync(&physical, &prev);
                    all_watched = sync_res.all_watched;
                    if sync_res.added_new {
                        // Rescan once shortly after attaching a watch to a newly created directory
                        // so files written in the mkdir-to-watch window are not missed.
                        force_rescan_at = Some(tokio::time::Instant::now() + WATCH_POLL_INTERVAL);
                    }
                }
            }

            poll_delay = if activity {
                WATCH_POLL_INTERVAL
            } else {
                poll_delay.saturating_mul(2).min(WATCH_IDLE_MAX_POLL_INTERVAL)
            };

            if !changed_paths.is_empty() || truncated_changed {
                let live_policy = effective_policy(&lua, reg_ceiling.as_ref());
                if watch_root_allowed(live_policy.as_ref(), &path_owned, &physical, &cwd_owned).is_err() {
                    break;
                }
                if let Some(matcher) = live_policy.as_ref().map(ossandbox::Policy::read_matcher) {
                    changed_paths.retain(|p| matcher.can_read(Path::new(p)));
                    prev.retain(|p, _| matcher.can_read(p));
                }
                if changed_paths.is_empty() && !truncated_changed {
                    continue;
                }
                let Ok(ev) = lua.create_table() else { break };
                let Ok(paths) = lua.create_sequence_from(changed_paths) else { break };
                if ev.set("changed_paths", paths).is_err() {
                    break;
                }
                if ev.set("truncated", next.truncated).is_err() {
                    break;
                }
                if let Err(err) = on_change.call_async::<()>(ev).await {
                    tracing::warn!("fs.watch callback error: {err}");
                    break;
                }
            }
        }
    });

    let task_slot: Rc<RefCell<Option<tokio::task::JoinHandle<()>>>> = Rc::new(RefCell::new(Some(task)));
    let handle = lua.create_table()?;
    handle.set("truncated", initial_truncated)?;
    let stop_slot = Rc::clone(&task_slot);
    handle.set(
        "stop",
        mare_shared::lua::reg::async_fn(lua, "mare.FsWatchHandle:stop", move |_, ()| {
            let slot = Rc::clone(&stop_slot);
            async move {
                let handle = slot.borrow_mut().take();
                if let Some(handle) = handle {
                    handle.abort();
                    let _ = handle.await;
                }
                Ok(())
            }
        })?,
    )?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_watch_does_not_scan_repeatedly_every_25ms() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("a.txt"), "hello").unwrap();

                let lua = Lua::new();
                let changes = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
                let changes_cb = Rc::clone(&changes);
                let cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                    let paths: Vec<String> = ev.get("changed_paths")?;
                    changes_cb.borrow_mut().push(paths);
                    Ok(())
                })
                .unwrap();

                let handle = start_watch(&lua, dir.path(), ".", cb).await.unwrap();
                SNAPSHOT_TREE_CALLS.store(0, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                let idle_scans = SNAPSHOT_TREE_CALLS.load(Ordering::SeqCst);
                // 25ms ticker previously did ~12 full scans in 300ms while idle; should be <= 2.
                assert!(idle_scans <= 2, "idle watch scanned {idle_scans} times in 300ms");

                // Modifications are still observed promptly.
                std::fs::write(dir.path().join("b.txt"), "world").unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while changes.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(
                    changes.borrow().iter().flatten().any(|p| p.ends_with("b.txt")),
                    "expected b.txt change notification, got: {:?}",
                    *changes.borrow()
                );

                handle.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();
                assert_eq!(active_watch_count(), 0);
            })
            .await;
    }

    #[test]
    fn snapshot_tree_caps_deterministically_across_large_directories() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big");
        let extra = dir.path().join("zzz_extra");
        std::fs::create_dir_all(&big).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        for i in 0..(WATCH_MAX_ENTRIES + 200) {
            std::fs::write(big.join(format!("f_{i:05}.txt")), "").unwrap();
        }
        std::fs::write(extra.join("never.txt"), "").unwrap();

        let snap = snapshot_tree(dir.path(), None).unwrap();
        assert!(snap.truncated);
        assert_eq!(snap.entries.len(), WATCH_MAX_ENTRIES);
        assert!(!snap.entries.keys().any(|p| p.ends_with("never.txt")));
    }

    #[test]
    fn snapshot_tree_repasses_after_mid_scan_deletions_without_false_untruncated() {
        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                *BEFORE_SNAPSHOT_STAT.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let _hook_guard = HookGuard;

        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        // Budget = 4 total (root + 3 files); cap = 4 (`a`, `b`, `c`, `d`) evicts `e.txt`.
        // Deleting `a.txt` and `b.txt` after heap selection leaves 2 vanishing (`c`, `d` remain)
        // plus evicted `e.txt`, so the re-pass must pick up `e.txt` and reach exact full budget,
        // and deleting `b.txt` alone must STILL report `truncated = true` because `d` + `e` overflow.
        let target_b = dir.path().join("b.txt");
        let once = std::sync::atomic::AtomicBool::new(false);
        *BEFORE_SNAPSHOT_STAT.lock().unwrap() = Some(Box::new(move |_| {
            if !once.swap(true, Ordering::SeqCst) {
                let _ = std::fs::remove_file(&target_b);
            }
        }));
        let snap = snapshot_tree_with_limit(dir.path(), None, 4).unwrap();
        *BEFORE_SNAPSHOT_STAT.lock().unwrap() = None;
        assert_eq!(snap.entries.len(), 4);
        assert!(snap.truncated, "evicted e.txt must keep truncated=true when one kept entry vanished");
        assert!(snap.entries.keys().any(|p| p.ends_with("a.txt")));
        assert!(snap.entries.keys().any(|p| p.ends_with("c.txt")));
        assert!(snap.entries.keys().any(|p| p.ends_with("d.txt")));

        // Delete two kept entries (`a` and `c`) mid-scan on another directory so only `d` fits in
        // pass 1 (< cap) and pass 2 (> cutoff) picks up `e` and `f` and reports `truncated = true`.
        let dir2 = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"] {
            std::fs::write(dir2.path().join(name), "").unwrap();
        }
        let target_a2 = dir2.path().join("a.txt");
        let target_b2 = dir2.path().join("b.txt");
        let once2 = std::sync::atomic::AtomicBool::new(false);
        *BEFORE_SNAPSHOT_STAT.lock().unwrap() = Some(Box::new(move |_| {
            if !once2.swap(true, Ordering::SeqCst) {
                let _ = std::fs::remove_file(&target_a2);
                let _ = std::fs::remove_file(&target_b2);
            }
        }));
        let snap2 = snapshot_tree_with_limit(dir2.path(), None, 4).unwrap();
        *BEFORE_SNAPSHOT_STAT.lock().unwrap() = None;
        assert_eq!(snap2.entries.len(), 4);
        assert!(snap2.truncated, "re-pass must discover e.txt and f.txt and report truncated=true");
        assert!(snap2.entries.keys().any(|p| p.ends_with("e.txt")));
    }

    #[tokio::test]
    async fn watch_retains_registration_exec_ceiling_drops_forbidden_diffs_and_alerts_truncation_recovery() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let ws = dunce::canonicalize(dir.path()).unwrap();
                let visible = ws.join("visible.txt");
                let exec_secret = ws.join("exec_secret.txt");
                let dyn_secret = ws.join("dyn_secret.txt");
                std::fs::write(&visible, "v1").unwrap();
                std::fs::write(&exec_secret, "s1").unwrap();
                std::fs::write(&dyn_secret, "d1").unwrap();

                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                mare.set("cwd", ws.to_string_lossy().into_owned()).unwrap();
                crate::exec_ctx::install(&lua, &mare).unwrap();
                crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
                lua.globals().set("mare", mare).unwrap();

                // 1. Register watch inside a narrower ExecCtx ceiling (`deny_read = { "exec_secret.txt" }`)
                // while session sandbox is off; ExecCtx ceiling must persist after `exec.run` exits!
                type WatchEvents = Rc<RefCell<Vec<(Vec<String>, bool)>>>;
                let events: WatchEvents = Rc::new(RefCell::new(Vec::new()));
                let events_cb = Rc::clone(&events);
                let exec_cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                    let paths: Vec<String> = ev.get("changed_paths")?;
                    let trunc: bool = ev.get("truncated")?;
                    events_cb.borrow_mut().push((paths, trunc));
                    Ok(())
                })
                .unwrap();

                let start_fn = mare_shared::lua::reg::test_async_fn(&lua, {
                    let ws = ws.clone();
                    move |lua, cb: Function| {
                        let ws = ws.clone();
                        async move { start_watch(&lua, &ws, ".", cb).await }
                    }
                })
                .unwrap();
                lua.globals().set("START_WATCH", start_fn).unwrap();
                lua.globals().set("EXEC_CB", exec_cb).unwrap();
                let handle: Table = lua
                    .load(
                        r#"
                        local h
                        mare.exec.run({
                            tool = "watch",
                            sandbox = { level = "workspace-write", deny_read = { "exec_secret.txt" }, accept_partial = { "fs_deny_read" } },
                        }, function()
                            h = START_WATCH(EXEC_CB)
                        end)
                        return h
                        "#,
                    )
                    .eval_async()
                    .await
                    .unwrap();

                // Mutate `exec_secret.txt` AFTER exiting `mare.exec.run`: the watch must STILL ignore it,
                // while reporting `visible.txt`.
                std::fs::write(&exec_secret, "s2-should-be-hidden").unwrap();
                std::fs::write(&visible, "v2-updated").unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(
                    events.borrow().iter().any(|(ps, _)| ps.iter().any(|p| p.ends_with("visible.txt"))),
                    "expected visible.txt update, got {:?}",
                    *events.borrow()
                );
                assert!(
                    !events.borrow().iter().any(|(ps, _)| ps.iter().any(|p| p.ends_with("exec_secret.txt"))),
                    "narrower ExecCtx ceiling must persist after registration: {:?}",
                    *events.borrow()
                );

                // 2. Hold an in-flight background scan across policy tightening (`deny_read = { "dyn_secret.txt" }`):
                // newly forbidden path must be neither delivered nor emitted as a `"removed"` diff.
                events.borrow_mut().clear();
                let entered = std::sync::Arc::new(tokio::sync::Notify::new());
                let release = std::sync::Arc::new(tokio::sync::Notify::new());
                lua.set_app_data(WatchScanGate {
                    entered: std::sync::Arc::clone(&entered),
                    release: std::sync::Arc::clone(&release),
                });
                std::fs::write(&dyn_secret, "d2-before-tighten").unwrap();
                entered.notified().await;
                lua.load(
                    r#"
                    mare.proc.sandbox.set_current({
                        level = "workspace-write",
                        deny_read = { "dyn_secret.txt" },
                        accept_partial = { "fs_deny_read" },
                    })
                    "#,
                )
                .eval::<()>()
                .unwrap();
                release.notify_one();
                std::fs::write(&visible, "v3").unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let seen_dyn = events
                    .borrow()
                    .iter()
                    .any(|(ps, _)| ps.iter().any(|p| p.ends_with("dyn_secret.txt")));
                assert!(!seen_dyn, "newly forbidden dyn_secret.txt must not appear in diffs: {:?}", *events.borrow());
                handle.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();

                // 3. Truncation recovery (`true -> false`) notifies `on_change` with `truncated = false`
                // even when all kept entries below the cap remain identical.
                let trunc_dir = ws.join("trunc_sub");
                std::fs::create_dir_all(&trunc_dir).unwrap();
                // With max_entries = 3: entries kept are `[trunc_sub, a.txt, b.txt]`; `c.txt` overflows!
                std::fs::write(trunc_dir.join("a.txt"), "1").unwrap();
                std::fs::write(trunc_dir.join("b.txt"), "2").unwrap();
                std::fs::write(trunc_dir.join("c.txt"), "3").unwrap();
                let rec_events: WatchEvents = Rc::new(RefCell::new(Vec::new()));
                let rec_cb_ref = Rc::clone(&rec_events);
                let rec_cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                    let paths: Vec<String> = ev.get("changed_paths")?;
                    let trunc: bool = ev.get("truncated")?;
                    rec_cb_ref.borrow_mut().push((paths, trunc));
                    Ok(())
                })
                .unwrap();
                lua.load("mare.proc.sandbox.set_current(false)").eval::<()>().unwrap();
                let h_trunc = start_watch_with_limit(&lua, &ws, "trunc_sub", rec_cb, 3).await.unwrap();
                assert!(h_trunc.get::<bool>("truncated").unwrap());
                let init_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                while !rec_events.borrow().iter().any(|(_, t)| *t) && tokio::time::Instant::now() < init_deadline {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(rec_events.borrow().iter().any(|(_, t)| *t));
                rec_events.borrow_mut().clear();

                // Hide overflowing `c.txt` via policy without touching directory mtimes (`changed_paths` is empty).
                lua.load(
                    r#"
                    mare.proc.sandbox.set_current({
                        level = "workspace-write",
                        deny_read = { "trunc_sub/c.txt" },
                        accept_partial = { "fs_deny_read" },
                    })
                    "#,
                )
                .eval::<()>()
                .unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while rec_events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(
                    rec_events.borrow().iter().any(|(ps, t)| ps.is_empty() && !*t),
                    "expected truncation recovery alert truncated=false with empty changed_paths, got {:?}",
                    *rec_events.borrow()
                );
                h_trunc.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();

                // 4. Compiled matcher reuse: scanning 50 files compiles `PolicyReadMatcher` ONCE per scan.
                let perf_dir = ws.join("perf_many");
                std::fs::create_dir_all(&perf_dir).unwrap();
                for i in 0..50 {
                    std::fs::write(perf_dir.join(format!("f_{i:02}.txt")), "x").unwrap();
                }
                let pol_val: mlua::Value = lua.load("{ level = 'workspace-write' }").eval().unwrap();
                let pol = ossandbox::Policy::from_lua(&lua, &pol_val, &ws).unwrap().unwrap();
                let _ = ossandbox::access::take_read_matcher_build_count();
                let snap_perf = snapshot_tree(&perf_dir, Some(&pol)).unwrap();
                let builds = ossandbox::access::take_read_matcher_build_count();
                assert_eq!(snap_perf.entries.len(), 51);
                assert_eq!(builds, 1, "snapshot_tree must compile PolicyReadMatcher once per scan, got {builds}");
            })
            .await;
    }
}
