//! The process trees mare starts end with it. Every child spawn path —
//! `mare.proc.run` / `spawn` / `start`, PTYs, MCP stdio servers — makes its child the root of
//! its own tree (Unix process group / Windows job, [`crate::platform`]) and holds a [`Tree`]
//! for it while the tree may run:
//! - the tree belongs to its host's Lua state ([`Owner`]): [`end_all`] (`Host::shutdown`, after
//!   the plugins were disposed) ends every tree still running — whatever a plugin left behind,
//!   and whatever Lua keeps alive until garbage collection;
//! - a [`Tree`] dropped while its tree runs (the object holding it collected, the task or call
//!   holding it dropped with the runtime) ends the whole tree. The child's own `kill_on_drop`
//!   ends only the root: the rest of the tree keeps the output pipes open, and on Windows (where
//!   tokio reads child pipes with blocking reads on the blocking pool) the runtime's shutdown
//!   then waits for that read forever;
//! - process-wide, trees still running at a normal exit are ended (Unix `atexit`; Windows jobs
//!   are KILL_ON_JOB_CLOSE), and on macOS they are in the crash registry ([`crate::pgroups`]).

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use mlua::Lua;

use super::platform::{self, ProcessBackend, Signal};

/// Persistent OS process identity bound to a process-tree root at spawn/registration time so
/// delayed polling, cleanup, and signaling cannot retarget an unrelated process that recycled the
/// numeric PID.
#[derive(Clone, Debug)]
pub(crate) struct TreeIdentity {
    pid: u32,
    #[cfg(unix)]
    start_time: Option<u64>,
    #[cfg(target_os = "linux")]
    pidfd: Option<Arc<OwnedFd>>,
    #[cfg(windows)]
    job: Option<Arc<crate::platform::JobHandle>>,
    confirmed_dead: Arc<AtomicBool>,
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> Option<Arc<OwnedFd>> {
    let raw_pid = libc::pid_t::try_from(pid).ok()?;
    if raw_pid <= 0 {
        return None;
    }
    // SAFETY: `SYS_pidfd_open` takes scalar `pid` and `flags=0` and returns a new `O_CLOEXEC` fd.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0 as libc::c_uint) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd >= 0` is a newly created uniquely owned file descriptor.
    Some(Arc::new(unsafe { OwnedFd::from_raw_fd(fd as std::os::fd::RawFd) }))
}

#[cfg(target_os = "linux")]
pub(crate) fn pidfd_send_signal_raw(fd: &OwnedFd, sig: libc::c_int) -> std::io::Result<()> {
    // SAFETY: `fd` is an open pidfd; null siginfo uses default kernel siginfo.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdentityStatus {
    /// The originally spawned root process is still present (running or unwaited zombie).
    RootPresent,
    /// The root process exited and has been reaped without being replaced; original descendants
    /// in its group/session may still be running.
    RootGone,
    /// Neither pidfd nor start_time was captured/available to verify whether the PID belongs
    /// to the original process tree.
    Unknown,
    /// The PID now belongs to another process, or the tree has already been confirmed dead.
    RecycledOrDead,
}

impl TreeIdentity {
    pub(crate) fn capture(pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        {
            let pidfd = open_pidfd(pid);
            let start_time = super::peers::start_time(pid);
            Self { pid, start_time, pidfd, confirmed_dead: Arc::new(AtomicBool::new(false)) }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let start_time = super::peers::start_time(pid);
            Self { pid, start_time, confirmed_dead: Arc::new(AtomicBool::new(false)) }
        }
        #[cfg(windows)]
        {
            let job = crate::platform::job_handle(pid);
            Self { pid, job, confirmed_dead: Arc::new(AtomicBool::new(false)) }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self { pid, confirmed_dead: Arc::new(AtomicBool::new(false)) }
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    #[cfg(unix)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn start_time(&self) -> Option<u64> {
        self.start_time
    }

    pub(crate) fn matches_identity(&self, other: &Self) -> bool {
        let base = self.pid == other.pid && Arc::ptr_eq(&self.confirmed_dead, &other.confirmed_dead);
        #[cfg(windows)]
        {
            base && match (&self.job, &other.job) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        }
        #[cfg(not(windows))]
        base
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pidfd(&self) -> Option<&OwnedFd> {
        self.pidfd.as_deref()
    }

    #[cfg(unix)]
    fn has_identity_token(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.pidfd.is_some() {
            return true;
        }
        self.start_time.is_some()
    }

    #[cfg(unix)]
    pub(crate) fn identity_status(&self) -> IdentityStatus {
        if self.confirmed_dead.load(Ordering::Acquire) {
            return IdentityStatus::RecycledOrDead;
        }
        let Ok(raw_pid) = libc::pid_t::try_from(self.pid) else {
            return IdentityStatus::RecycledOrDead;
        };
        if raw_pid <= 0 {
            return IdentityStatus::RecycledOrDead;
        }
        #[cfg(target_os = "linux")]
        if let Some(fd) = self.pidfd.as_deref() {
            let pid_exists = || {
                let rc = unsafe { libc::kill(raw_pid, 0) };
                rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            };
            match pidfd_send_signal_raw(fd, 0) {
                Ok(()) => return IdentityStatus::RootPresent,
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => return IdentityStatus::RootPresent,
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                    if pid_exists() || super::peers::start_time(self.pid).is_some() {
                        self.confirmed_dead.store(true, Ordering::Release);
                        return IdentityStatus::RecycledOrDead;
                    }
                    return IdentityStatus::RootGone;
                }
                Err(_) => {}
            }
        }
        if let Some(expected) = self.start_time {
            match super::peers::start_time(self.pid) {
                Some(actual) if actual == expected => IdentityStatus::RootPresent,
                Some(_) => {
                    self.confirmed_dead.store(true, Ordering::Release);
                    IdentityStatus::RecycledOrDead
                }
                None => {
                    // On Unix (e.g. macOS) `proc_pidinfo` fails with EPERM for another user's
                    // recycled PID while `kill(pid, 0)` reports EPERM; treat an inaccessible live
                    // PID as recycled rather than our own child.
                    let rc = unsafe { libc::kill(raw_pid, 0) };
                    if rc == -1 {
                        let err = std::io::Error::last_os_error().raw_os_error();
                        if err == Some(libc::EPERM) {
                            self.confirmed_dead.store(true, Ordering::Release);
                            return IdentityStatus::RecycledOrDead;
                        }
                        if err == Some(libc::ESRCH) {
                            return IdentityStatus::RootGone;
                        }
                    }
                    if let Some(actual) = super::peers::start_time(self.pid) {
                        if actual == expected {
                            IdentityStatus::RootPresent
                        } else {
                            self.confirmed_dead.store(true, Ordering::Release);
                            IdentityStatus::RecycledOrDead
                        }
                    } else {
                        IdentityStatus::RootGone
                    }
                }
            }
        } else {
            IdentityStatus::Unknown
        }
    }

    #[cfg(unix)]
    pub(crate) fn is_root_present(&self) -> bool {
        self.identity_status() == IdentityStatus::RootPresent
    }

    pub(crate) fn tree_alive(&self) -> bool {
        #[cfg(unix)]
        match self.identity_status() {
            IdentityStatus::RecycledOrDead | IdentityStatus::Unknown => false,
            IdentityStatus::RootPresent => platform::tree_alive(Some(self.pid)),
            IdentityStatus::RootGone => {
                let alive = platform::tree_alive(Some(self.pid));
                if !alive && self.has_identity_token() {
                    self.confirmed_dead.store(true, Ordering::Release);
                }
                alive
            }
        }
        #[cfg(windows)]
        {
            if self.confirmed_dead.load(Ordering::Acquire) {
                return false;
            }
            let Some(job) = self.job.as_ref() else {
                return false;
            };
            let alive = job.is_alive();
            if !alive {
                self.confirmed_dead.store(true, Ordering::Release);
                platform::prune_job_if_same(self.pid, job);
            }
            alive
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    pub(crate) fn tree_has_live_member(&self) -> bool {
        #[cfg(unix)]
        match self.identity_status() {
            IdentityStatus::RecycledOrDead | IdentityStatus::Unknown => false,
            IdentityStatus::RootPresent => tree_has_live_member(self.pid),
            IdentityStatus::RootGone => {
                let alive = tree_has_live_member(self.pid);
                if !alive && self.has_identity_token() {
                    self.confirmed_dead.store(true, Ordering::Release);
                }
                alive
            }
        }
        #[cfg(not(unix))]
        {
            self.tree_alive()
        }
    }

    pub(crate) fn signal_tree(&self, sig: Signal) {
        #[cfg(unix)]
        {
            let verify = || !matches!(self.identity_status(), IdentityStatus::RecycledOrDead | IdentityStatus::Unknown);
            let signal_root = |s: libc::c_int| {
                #[cfg(target_os = "linux")]
                if let Some(fd) = self.pidfd.as_deref() {
                    return pidfd_send_signal_raw(fd, s).is_ok();
                }
                let _ = s;
                false
            };
            match self.identity_status() {
                IdentityStatus::RecycledOrDead | IdentityStatus::Unknown => {}
                IdentityStatus::RootPresent => {
                    let _ = platform::signal_tree_verified(self.pid, sig, verify, signal_root);
                }
                IdentityStatus::RootGone => {
                    if platform::tree_alive(Some(self.pid)) {
                        let _ = platform::signal_tree_verified(self.pid, sig, verify, |_| false);
                    } else if self.has_identity_token() {
                        self.confirmed_dead.store(true, Ordering::Release);
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            if self.confirmed_dead.load(Ordering::Acquire) {
                return;
            }
            if let Some(job) = self.job.as_ref() {
                let _ = job.terminate();
            }
            let _ = sig;
        }
        #[cfg(not(any(unix, windows)))]
        let _ = sig;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn is_confirmed_dead_for_test(&self) -> bool {
        self.confirmed_dead.load(Ordering::Acquire)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_start_time_for_test(pid: u32, start_time: Option<u64>) -> Self {
        Self {
            pid,
            start_time,
            #[cfg(target_os = "linux")]
            pidfd: None,
            confirmed_dead: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_parts_for_test(pid: u32, start_time: Option<u64>, pidfd: Option<Arc<OwnedFd>>) -> Self {
        Self { pid, start_time, pidfd, confirmed_dead: Arc::new(AtomicBool::new(false)) }
    }
}

pub(crate) fn tree_alive_identity(id: Option<&TreeIdentity>) -> bool {
    id.is_some_and(TreeIdentity::tree_alive)
}

pub(crate) fn signal_tree_identity(id: Option<&TreeIdentity>, sig: Signal) {
    if let Some(id) = id {
        id.signal_tree(sig);
    }
}

pub(crate) fn tree_has_live_member_identity(id: Option<&TreeIdentity>) -> bool {
    id.is_some_and(TreeIdentity::tree_has_live_member)
}

/// The trees one Lua state (one host) started and that may still run.
#[derive(Clone, Default)]
pub struct Owner(Arc<Mutex<HashMap<u32, TreeIdentity>>>);

impl Owner {
    /// The owner of everything `lua` starts.
    pub fn of(lua: &Lua) -> Self {
        if let Some(o) = lua.app_data_ref::<Self>() {
            return o.clone();
        }
        let o = Self::default();
        lua.set_app_data(o.clone());
        o
    }

    pub(crate) fn register(&self, id: &TreeIdentity, live: bool) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if live {
            g.insert(id.pid(), id.clone());
        } else if g.get(&id.pid()).is_some_and(|existing| existing.matches_identity(id)) {
            g.remove(&id.pid());
        }
    }

    #[cfg(all(test, unix))]
    fn set(&self, pid: u32, live: bool) {
        if live {
            self.register(&TreeIdentity::capture(pid), true);
        } else {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&pid);
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
}

/// End every tree `lua` started that is still running. Not waited for: a root nobody reaped yet
/// keeps its group in existence, and SIGKILL / TerminateJobObject need no grace.
pub fn end_all(lua: &Lua) {
    let Some(owner) = lua.app_data_ref::<Owner>().map(|o| o.clone()) else { return };
    let entries: Vec<TreeIdentity> = owner.0.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    for id in entries {
        if id.tree_alive() {
            id.signal_tree(Signal::Kill);
        }
    }
}

#[cfg(target_os = "linux")]
fn proc_stat_state_and_pgrp(pid: u32) -> Option<(char, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
pub(crate) fn tree_has_live_member(pid: u32) -> bool {
    if !platform::tree_alive(Some(pid)) {
        return false;
    }
    // Check all process groups in the PTY session first; inspection failure returns true
    // so an unreadable /proc is never misreported as cleanly stopped.
    if platform::session_alive(pid) {
        return true;
    }
    if let Some((state, _)) = proc_stat_state_and_pgrp(pid)
        && state != 'Z'
    {
        return true;
    }
    let target_pgrp = pid as i32;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        let Ok(other_pid) = name.parse::<u32>() else { continue };
        if other_pid == pid {
            continue;
        }
        if let Some((state, pgrp)) = proc_stat_state_and_pgrp(other_pid)
            && pgrp == target_pgrp
            && state != 'Z'
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "macos")]
pub(crate) fn tree_has_live_member(pid: u32) -> bool {
    if !platform::tree_alive(Some(pid)) {
        return false;
    }
    let Ok(target_sid) = i32::try_from(pid) else {
        return true;
    };
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count < 0 {
        return true;
    }
    let mut pids = vec![0i32; count as usize + 1024];
    let got = unsafe {
        libc::proc_listallpids(pids.as_mut_ptr().cast(), std::mem::size_of_val(pids.as_slice()) as libc::c_int)
    };
    if got < 0 || got as usize >= pids.len() {
        return true;
    }
    let info_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    for other_pid in pids.into_iter().take(got as usize) {
        if other_pid <= 0 {
            continue;
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let n = unsafe {
            libc::proc_pidinfo(
                other_pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                info_size,
            )
        };
        if n != info_size {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            if unsafe { libc::getsid(other_pid) } == target_sid || unsafe { libc::getpgid(other_pid) } == target_sid {
                return true;
            }
            continue;
        }
        // Zombies (SZOMB) are already terminated and awaiting parent wait(); on macOS both
        // `kill(-pgid, 0)` and `getsid()` still succeed on zombies, which would otherwise
        // report a stopped child as live until its handle is dropped.
        if info.pbi_status == libc::SZOMB {
            continue;
        }
        if info.pbi_pgid == pid || unsafe { libc::getsid(other_pid) } == target_sid {
            return true;
        }
    }
    false
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn tree_has_live_member(pid: u32) -> bool {
    platform::tree_alive(Some(pid))
}

async fn stop_registered_tree(id: &TreeIdentity) -> Option<u32> {
    if !id.tree_has_live_member() {
        return None;
    }
    id.signal_tree(Signal::Term);
    let grace_deadline = tokio::time::Instant::now() + super::proc::STOP_GRACE;
    while id.tree_has_live_member() && tokio::time::Instant::now() < grace_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if id.tree_has_live_member() {
        id.signal_tree(Signal::Kill);
        let reap_deadline = tokio::time::Instant::now() + super::proc::REAP_TIMEOUT;
        while id.tree_has_live_member() && tokio::time::Instant::now() < reap_deadline {
            id.signal_tree(Signal::Kill);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let confirm_deadline = tokio::time::Instant::now() + super::proc::REAP_TIMEOUT;
    while id.tree_has_live_member() && tokio::time::Instant::now() < confirm_deadline {
        id.signal_tree(Signal::Kill);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if id.tree_has_live_member() { Some(id.pid()) } else { None }
}

/// Gracefully stop every process tree `lua` started using the `proc/mod.rs` sequence
/// (`STOP_GRACE` SIGTERM -> `SIGKILL` -> `REAP_TIMEOUT` confirm), returning PIDs whose
/// exit could not be confirmed (`stop_unconfirmed`). Confirmed-dead trees are immediately
/// unregistered from the owner, global live set, and macOS crash-recovery registry so
/// `Host::shutdown` leaves no stale `pgroups/<pid>` file behind while lingering tasks wake.
pub async fn end_all_graceful(lua: &Lua) -> Vec<u32> {
    let Some(owner) = lua.app_data_ref::<Owner>().map(|o| o.clone()) else {
        return Vec::new();
    };
    let entries: Vec<TreeIdentity> = owner.0.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    let results = futures_util::future::join_all(entries.into_iter().map(|id| async move {
        let still_alive = stop_registered_tree(&id).await;
        (id, still_alive)
    }))
    .await;
    let mut unconfirmed = Vec::new();
    for (id, still_alive) in results {
        if let Some(pid) = still_alive {
            unconfirmed.push(pid);
        } else {
            track_identity(&id, false);
            owner.register(&id, false);
            super::pgroups::set_identity(&id, false);
        }
    }
    unconfirmed
}

// ---- trees still running, ended when mare exits -------------------------------------------
struct LiveEntry {
    id: TreeIdentity,
    owners: usize,
}

static LIVE: Mutex<Option<HashMap<u32, LiveEntry>>> = Mutex::new(None);
static STOPPING: AtomicBool = AtomicBool::new(false);
static ATEXIT: Once = Once::new();

extern "C" fn end_live_trees() {
    if let Ok(g) = LIVE.lock()
        && let Some(map) = g.as_ref()
    {
        for entry in map.values() {
            entry.id.signal_tree(Signal::Kill);
        }
    }
    super::pgroups::clear();
}

/// Force-shutdown hook for the existing native shutdown supervisor. Call outside signal
/// handlers: it takes the same registry lock as spawn/registration. Closing admission first
/// prevents a tool, PTY or MCP server from escaping between the snapshot and process exit.
/// Signals whole process groups with SIGKILL; no plugin-specific process list.
pub fn force_cleanup() {
    STOPPING.store(true, Ordering::SeqCst);
    let registry = LIVE.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(trees) = registry.as_ref() {
        for entry in trees.values() {
            entry.id.signal_tree(Signal::Kill);
        }
    }
}

/// Unix spawn + adoption + global registration is atomic with force_cleanup. The child may
/// execute immediately, but the supervisor cannot finish its snapshot until it is registered.
#[cfg(unix)]
fn admit_into<T>(
    live: &Mutex<Option<HashMap<u32, LiveEntry>>>,
    stopping: &AtomicBool,
    spawn: impl FnOnce() -> std::io::Result<(T, Option<u32>)>,
) -> std::io::Result<T> {
    let mut registry = live.lock().unwrap_or_else(|error| error.into_inner());
    if stopping.load(Ordering::SeqCst) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "process tree shutdown has begun"));
    }
    let (child, pid) = spawn()?;
    if let Some(pid) = pid {
        registry.get_or_insert_with(HashMap::new).insert(pid, LiveEntry { id: TreeIdentity::capture(pid), owners: 0 });
        #[cfg(test)]
        record_registered_pid_for_test(pid);
    }
    Ok(child)
}

#[cfg(unix)]
fn with_spawn_admission<T>(spawn: impl FnOnce() -> std::io::Result<(T, Option<u32>)>) -> std::io::Result<T> {
    ATEXIT.call_once(|| <platform::Process as ProcessBackend>::at_exit(end_live_trees));
    admit_into(&LIVE, &STOPPING, spawn)
}

#[cfg(unix)]
pub(crate) fn spawn_registered(command: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    with_spawn_admission(|| {
        let child = command.spawn()?;
        if let Err(error) = <platform::Process as ProcessBackend>::adopt(&child) {
            if let Some(pid) = child.id() {
                let _ = <platform::Process as ProcessBackend>::signal_tree(pid, Signal::Kill);
            }
            return Err(error);
        }
        let pid = child.id();
        Ok((child, pid))
    })
}

/// Same admission gate for `std::process::Command` callers that already isolate themselves in
/// `pre_exec` (Unix `Terminal` via `setsid`).
#[cfg(unix)]
pub(crate) fn spawn_std_registered(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    with_spawn_admission(|| {
        let child = command.spawn()?;
        let pid = Some(child.id());
        Ok((child, pid))
    })
}

#[cfg(all(test, unix))]
thread_local! {
    static RECORDED_PIDS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(all(test, unix))]
fn record_registered_pid_for_test(pid: u32) {
    RECORDED_PIDS.with(|cell| {
        let mut pids = cell.borrow_mut();
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    });
}

#[cfg(all(test, unix))]
pub(crate) fn clear_recorded_pids_for_test() {
    RECORDED_PIDS.with(|cell| cell.borrow_mut().clear());
}

#[cfg(all(test, unix))]
pub(crate) fn take_recorded_pids_for_test() -> Vec<u32> {
    RECORDED_PIDS.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

#[cfg(all(test, unix))]
pub(crate) fn live_snapshot() -> Vec<u32> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().flat_map(|m| m.keys().copied()).collect()
}

pub(crate) fn identity_for_registered_pid(pid: u32) -> TreeIdentity {
    if let Ok(g) = LIVE.lock()
        && let Some(existing) = g.as_ref().and_then(|m| m.get(&pid))
    {
        #[cfg(unix)]
        if existing.id.identity_status() == IdentityStatus::RootPresent {
            return existing.id.clone();
        }
        #[cfg(not(unix))]
        if !existing.id.confirmed_dead.load(Ordering::Acquire) {
            return existing.id.clone();
        }
    }
    TreeIdentity::capture(pid)
}

/// RAII owner of an early `LIVE` registration (e.g. `Terminal` without an outer `Tree`).
/// Ends and unregisters the tree on drop if no other owner (`Tree`) holds the same identity.
#[cfg(unix)]
pub(crate) struct LiveGuard(Option<TreeIdentity>);

#[cfg(unix)]
impl LiveGuard {
    pub(crate) fn acquire(id: TreeIdentity) -> Self {
        track_identity(&id, true);
        Self(Some(id))
    }

    fn is_last_owner(id: &TreeIdentity) -> bool {
        LIVE.lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|m| m.get(&id.pid()))
            .is_some_and(|e| e.id.matches_identity(id) && e.owners <= 1)
    }
}

#[cfg(unix)]
impl Drop for LiveGuard {
    fn drop(&mut self) {
        let Some(id) = self.0.take() else { return };
        if Self::is_last_owner(&id) && id.tree_alive() {
            id.signal_tree(Signal::Kill);
        }
        track_identity(&id, false);
    }
}

pub(crate) fn unregister_if_unowned(id: Option<&TreeIdentity>) {
    let Some(id) = id else { return };
    let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = g.as_mut()
        && map.get(&id.pid()).is_some_and(|existing| existing.owners == 0 && existing.id.matches_identity(id))
    {
        map.remove(&id.pid());
    }
}

pub(crate) fn unregister_failed_spawn(id: &TreeIdentity) {
    {
        let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = g.as_mut()
            && map.get(&id.pid()).is_some_and(|existing| existing.id.matches_identity(id))
        {
            map.remove(&id.pid());
        }
    }
    super::pgroups::set_identity(id, false);
}

fn track_identity(id: &TreeIdentity, live: bool) {
    ATEXIT.call_once(|| <platform::Process as ProcessBackend>::at_exit(end_live_trees));
    let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if live {
        match map.get_mut(&id.pid()) {
            Some(existing) if existing.id.matches_identity(id) => existing.owners += 1,
            _ => {
                map.insert(id.pid(), LiveEntry { id: id.clone(), owners: 1 });
            }
        }
        #[cfg(all(test, unix))]
        record_registered_pid_for_test(id.pid());
        if STOPPING.load(Ordering::SeqCst) {
            id.signal_tree(Signal::Kill);
        }
    } else if let Some(existing) = map.get_mut(&id.pid())
        && existing.id.matches_identity(id)
    {
        if existing.owners > 1 {
            existing.owners -= 1;
        } else {
            map.remove(&id.pid());
        }
    }
}

/// A process tree mare started (rooted at `pid`), registered for as long as this value lives;
/// created right after the spawn. Dropped while the tree still runs, it ends the whole tree.
pub struct Tree {
    identity: Option<TreeIdentity>,
    owner: Option<Owner>,
}

impl Tree {
    pub(crate) fn from_identity(identity: Option<TreeIdentity>, owner: Option<Owner>) -> Self {
        if let Some(id) = &identity {
            track_identity(id, true);
            if let Some(o) = &owner {
                o.register(id, true);
            }
            super::pgroups::set_identity(id, true);
        }
        Self { identity, owner }
    }

    pub fn new(pid: Option<u32>, owner: Option<Owner>) -> Self {
        let identity = pid.map(identity_for_registered_pid);
        Self::from_identity(identity, owner)
    }

    pub(crate) fn identity(&self) -> Option<&TreeIdentity> {
        self.identity.as_ref()
    }

    pub fn pid(&self) -> Option<u32> {
        self.identity.as_ref().map(TreeIdentity::pid)
    }

    pub fn is_alive(&self) -> bool {
        tree_alive_identity(self.identity.as_ref())
    }

    pub(crate) fn signal(&self, sig: Signal) {
        signal_tree_identity(self.identity.as_ref(), sig);
    }

    /// Keep the tree registered until it is empty, then let it go: what a command left running
    /// in the background (its root already exited) still ends with the host, the runtime or
    /// mare.
    pub fn linger(self) {
        if !self.is_alive() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        rt.spawn(async move {
            while self.is_alive() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            drop(self);
        });
    }
}

impl Tree {
    /// After a stop: a confirmed stop releases the tree; an unconfirmed one keeps it registered
    /// (with its owner and mare's exit registry) while any member lives, so the host's shutdown
    /// still sees it, stops it and reports `stop_unconfirmed` if it cannot.
    pub fn settle(self, confirmed: bool) {
        if confirmed {
            drop(self);
        } else {
            self.linger();
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let Some(id) = self.identity.take() else { return };
        // the tree check comes first: without a live tree (Windows: its job, Unix: verified
        // process identity) a pid may already name another process
        if id.tree_alive() {
            id.signal_tree(Signal::Kill);
        }
        track_identity(&id, false);
        if let Some(o) = &self.owner {
            o.register(&id, false);
        }
        // macOS: a group still dying stays in the crash registry; the next mare ends it if this
        // one is killed first
        if !id.tree_alive() {
            super::pgroups::set_identity(&id, false);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// b7b M8-CG #7: an unconfirmed stop must not drop the tree's registration, or the host's
    /// shutdown would no longer see a process group that is still alive.
    #[tokio::test]
    async fn an_unconfirmed_stop_keeps_the_tree_registered_for_shutdown() {
        use std::os::unix::process::CommandExt;
        let lua = Lua::new();
        let owner = Owner::of(&lua);
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30").process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let tree = Tree::new(Some(pid), Some(owner.clone()));
        tree.settle(false);
        assert!(
            owner.0.lock().unwrap().contains_key(&pid),
            "a live tree whose stop was not confirmed stays registered"
        );
        let unconfirmed = end_all_graceful(&lua).await;
        assert!(unconfirmed.is_empty(), "shutdown stopped it: {unconfirmed:?}");
        let _ = child.wait();
        assert!(!platform::tree_alive(Some(pid)), "the lingering tree was ended by shutdown");
        assert!(
            !owner.0.lock().unwrap().contains_key(&pid),
            "confirmed-stopped tree must be removed from owner registry by end_all_graceful"
        );
        assert!(
            LIVE.lock().unwrap().as_ref().is_none_or(|map| !map.contains_key(&pid)),
            "confirmed-stopped tree must be removed from global LIVE set by end_all_graceful"
        );
    }

    #[test]
    fn admission_registers_on_success_and_rejects_after_stopping() {
        let live: Mutex<Option<HashMap<u32, LiveEntry>>> = Mutex::new(None);
        let stopping = AtomicBool::new(false);

        let admitted = admit_into(&live, &stopping, || Ok(("child", Some(4242)))).unwrap();
        assert_eq!(admitted, "child");
        assert!(live.lock().unwrap().as_ref().is_some_and(|map| map.contains_key(&4242)));

        let err = admit_into::<()>(&live, &stopping, || Err(std::io::Error::other("adopt failed"))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(live.lock().unwrap().as_ref().map(HashMap::len), Some(1));

        stopping.store(true, Ordering::SeqCst);
        let stopped = admit_into::<()>(&live, &stopping, || unreachable!("spawn must not run after stop")).unwrap_err();
        assert_eq!(stopped.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn tree_drop_removes_early_registration_on_setup_error() {
        let pid = 999_999_u32;
        {
            let _tree = Tree::new(Some(pid), None);
            assert!(LIVE.lock().unwrap().as_ref().is_some_and(|map| map.contains_key(&pid)));
        }
        assert!(LIVE.lock().unwrap().as_ref().is_none_or(|map| !map.contains_key(&pid)));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn end_all_graceful_kills_other_pgrp_in_session_after_leader_exits() {
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(
                r#"python3 -c 'import os, signal, sys, time; os.setpgid(0, 0); signal.signal(signal.SIGTERM, signal.SIG_IGN); f = open(sys.argv[1], "w"); f.write(f"{os.getpid()}\n"); f.close(); time.sleep(30)' "$1" &"#,
            )
            .arg("_")
            .arg(&pid_file);
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = cmd.spawn().unwrap();
        let leader_pid = leader.id();
        let lua = Lua::new();
        Owner::of(&lua).set(leader_pid, true);
        let _ = leader.wait().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let child_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && text.ends_with('\n')
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for child pid");
            // sleep-ok: poll interval while the child writes its pid file; bounded by `deadline`
            std::thread::sleep(Duration::from_millis(10));
        };

        struct KillOnDrop(i32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }
        let _guard = KillOnDrop(child_pid as i32);

        // Ensure child is alive in the same session (leader_pid) but a different process group.
        assert_eq!(unsafe { libc::kill(child_pid as i32, 0) }, 0);
        let child_pgid = unsafe { libc::getpgid(child_pid as i32) };
        let child_sid = unsafe { libc::getsid(child_pid as i32) };
        assert_eq!(child_sid, leader_pid as i32);
        assert_ne!(child_pgid, leader_pid as i32);

        let unconfirmed = end_all_graceful(&lua).await;
        assert!(unconfirmed.is_empty(), "expected clean shutdown, got unconfirmed: {unconfirmed:?}");
        assert_ne!(
            unsafe { libc::kill(child_pid as i32, 0) },
            0,
            "job in another process group of the PTY session survived shutdown"
        );
    }

    #[test]
    fn end_all_is_safe_without_owner_and_kills_owned_live_tree() {
        let empty = Lua::new();
        end_all(&empty);

        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();

        let lua = Lua::new();
        Owner::of(&lua).set(pid, true);
        end_all(&lua);
        let _ = child.wait();
        assert!(!platform::tree_alive(Some(pid)));
    }

    struct ResponsiveChild {
        child: std::process::Child,
        stdin: std::process::ChildStdin,
        stdout: std::io::BufReader<std::process::ChildStdout>,
    }
    impl ResponsiveChild {
        fn spawn() -> Self {
            use std::io::{BufRead, BufReader};
            use std::os::unix::process::CommandExt;
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", "echo READY; while IFS= read -r line; do echo \"ACK:$line\"; done"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .process_group(0);
            let mut child = cmd.spawn().unwrap();
            let stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "READY");
            Self { child, stdin, stdout }
        }
        fn pid(&self) -> u32 {
            self.child.id()
        }
        fn assert_alive_and_responsive(&mut self, msg: &str) {
            use std::io::{BufRead, Write};
            assert!(self.child.try_wait().unwrap().is_none(), "{msg}: child exited");
            writeln!(self.stdin, "PING").unwrap();
            self.stdin.flush().unwrap();
            let mut line = String::new();
            self.stdout.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "ACK:PING", "{msg}: child did not respond");
        }
    }
    impl Drop for ResponsiveChild {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[tokio::test]
    async fn mismatched_start_time_does_not_poll_or_signal_unrelated_process() {
        let mut unrelated = ResponsiveChild::spawn();
        let pid = unrelated.pid();

        let actual_start = crate::peers::start_time(pid).expect("responsive child start_time");
        let stale = TreeIdentity::with_start_time_for_test(pid, Some(actual_start.wrapping_add(1)));

        let lua = Lua::new();
        let owner = Owner::of(&lua);
        let tree = Tree::from_identity(Some(stale), Some(owner));
        assert!(!tree.is_alive(), "recycled PID with mismatched start_time must not appear alive");
        end_all(&lua);
        unrelated.assert_alive_and_responsive("end_all must not signal unrelated process");
        let unconfirmed = end_all_graceful(&lua).await;
        assert!(unconfirmed.is_empty(), "end_all_graceful must treat recycled PID as gone: {unconfirmed:?}");
        unrelated.assert_alive_and_responsive("end_all_graceful must not signal unrelated process");
        drop(tree);
        unrelated.assert_alive_and_responsive("Tree::drop must not signal unrelated process");

        // Unknown identity (neither pidfd nor start_time) must also never poll/signal a PID.
        let unknown = TreeIdentity::with_start_time_for_test(pid, None);
        assert_eq!(unknown.identity_status(), IdentityStatus::Unknown);
        let tree_unknown = Tree::from_identity(Some(unknown), None);
        assert!(!tree_unknown.is_alive());
        tree_unknown.signal(Signal::Kill);
        drop(tree_unknown);
        unrelated.assert_alive_and_responsive("Unknown identity must not signal unrelated process");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exited_pidfd_with_same_start_time_blocks_recycled_pid_signaling() {
        use std::os::unix::process::CommandExt;
        let mut exited_cmd = std::process::Command::new("true");
        exited_cmd.process_group(0);
        let mut exited_child = exited_cmd.spawn().unwrap();
        let exited_pidfd = open_pidfd(exited_child.id()).expect("pidfd_open");
        let _ = exited_child.wait();

        let mut unrelated = ResponsiveChild::spawn();
        let pid = unrelated.pid();

        let actual_start = crate::peers::start_time(pid).expect("responsive child start_time");
        let stale = TreeIdentity::with_parts_for_test(pid, Some(actual_start), Some(exited_pidfd));
        let tree = Tree::from_identity(Some(stale), None);
        assert!(!tree.is_alive(), "exited pidfd + live PID must be recognized as recycled PID");
        tree.signal(Signal::Kill);
        drop(tree);
        unrelated.assert_alive_and_responsive("exited pidfd must block signaling unrelated process");
    }

    #[tokio::test]
    async fn surviving_descendant_remains_pollable_and_killable_after_root_reap() {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(r#"sleep 30 & echo $! > "$1""#).arg("_").arg(&pid_file).stdout(std::process::Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = cmd.spawn().unwrap();
        let mut stdout = leader.stdout.take().unwrap();
        let leader_pid = leader.id();
        let tree = Tree::new(Some(leader_pid), None);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let child_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for descendant pid");
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = leader.wait().unwrap();

        assert!(tree.is_alive(), "surviving original descendant must keep Tree alive after root reap");
        drop(tree);

        // Descendant inherited stdout; EOF proves the descendant itself actually terminated and closed its fd.
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = eof_tx.send(());
        });
        let closed = eof_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        if !closed {
            unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
        }
        assert!(closed, "Tree::drop must terminate surviving original descendants and close their stdout");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn matches_identity_rejects_same_start_time_reuse_in_live_and_owner() {
        let mut exited = std::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
        let pid = exited.id();
        let _ = exited.wait().unwrap();

        let live_proc = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _guard = KillOnDrop(live_proc);
        let live_pid = _guard.0.id();
        let live_pidfd = TreeIdentity::capture(live_pid).pidfd.expect("linux pidfd");

        let id_old = TreeIdentity::with_parts_for_test(pid, Some(12345), None);
        let id_new = TreeIdentity::with_parts_for_test(pid, Some(12345), Some(live_pidfd));

        assert!(id_old.matches_identity(&id_old), "cloned TreeIdentity must match itself");
        assert!(id_new.matches_identity(&id_new), "cloned TreeIdentity with pidfd must match itself");
        assert!(!id_new.matches_identity(&id_old), "different captures with equal (pid, start_time) must not match");
        assert!(!id_old.matches_identity(&id_new), "older identity without pidfd must not match newer pidfd identity");

        let owner = Owner::default();
        let tree_old = Tree::from_identity(Some(id_old), Some(owner.clone()));
        let tree_new = Tree::from_identity(Some(id_new), Some(owner.clone()));
        assert!(live_snapshot().contains(&pid));
        assert!(!owner.is_empty());

        drop(tree_old);
        assert!(
            live_snapshot().contains(&pid),
            "dropping old Tree must not remove newer live identity at same (pid, start_time) from LIVE"
        );
        assert!(
            !owner.is_empty(),
            "dropping old Tree must not remove newer live identity at same (pid, start_time) from Owner"
        );

        drop(tree_new);
        assert!(!live_snapshot().contains(&pid));
        assert!(owner.is_empty());
    }

    #[test]
    fn matches_identity_rejects_distinct_captures_without_pidfd() {
        let mut exited = std::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
        let pid = exited.id();
        let _ = exited.wait().unwrap();

        let cap_a = TreeIdentity::with_start_time_for_test(pid, Some(12345));
        let cap_b = TreeIdentity::with_start_time_for_test(pid, Some(12345));
        assert!(cap_a.matches_identity(&cap_a));
        assert!(!cap_a.matches_identity(&cap_b));
        assert!(!cap_b.matches_identity(&cap_a));
    }
}
