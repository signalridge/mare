//! Coordinated temporary mount targets for missing protected metadata.
//!
//! The registry is outside sandbox-writable roots. Each call holds a locked lease until its
//! child exits; a target is synthetic only while a live lease and its recorded inode agree.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::Policy;

fn registry() -> Result<PathBuf, String> {
    let tmp = dunce::canonicalize("/tmp").map_err(|e| format!("sandbox: cannot resolve protection registry: {e}"))?;
    Ok(tmp.join(format!("mare-protected-{}", unsafe { libc::geteuid() })))
}

pub(super) fn registry_safe(policy: &Policy) -> bool {
    let Ok(dir) = registry() else { return false };
    !policy.workspace_roots().iter().chain(super::roots::passthrough_dirs().iter()).any(|root| dir.starts_with(root))
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_REGISTRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_PROC_INSPECTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct RegistryLock(File);

impl RegistryLock {
    fn acquire() -> Result<Self, String> {
        #[cfg(test)]
        if FAIL_REGISTRY.with(|flag| flag.get()) {
            return Err("injected registry failure".into());
        }
        let dir = registry()?;
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(format!("sandbox: cannot create protection registry: {e}")),
        }
        let meta = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("sandbox: unsafe protection registry".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.join("lock"))
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!("sandbox: cannot lock protection registry: {}", std::io::Error::last_os_error()));
        }
        Ok(Self(file))
    }
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn entry(path: &Path) -> Result<PathBuf, String> {
    let digest = Sha256::digest(path.as_os_str().as_bytes());
    Ok(registry()?.join(digest.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

type TargetId = (u64, u64, String);

fn open_target(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)
}

fn identity(path: &Path) -> Option<TargetId> {
    let file = open_target(path).ok()?;
    let meta = file.metadata().ok()?;
    let mut value = [0u8; 64];
    let len = unsafe {
        libc::fgetxattr(file.as_raw_fd(), c"user.mare.synthetic".as_ptr(), value.as_mut_ptr().cast(), value.len())
    };
    if len <= 0 {
        return None;
    }
    let token = std::str::from_utf8(&value[..len as usize]).ok()?.to_string();
    Some((meta.dev(), meta.ino(), token))
}

fn mark_target(path: &Path) -> Result<TargetId, String> {
    let file = open_target(path).map_err(|e| e.to_string())?;
    let token = uuid::Uuid::new_v4().to_string();
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"user.mare.synthetic".as_ptr(),
            token.as_ptr().cast(),
            token.len(),
            libc::XATTR_CREATE,
        )
    };
    if result != 0 {
        return Err(format!("sandbox: cannot mark protected mount target: {}", std::io::Error::last_os_error()));
    }
    let meta = file.metadata().map_err(|e| e.to_string())?;
    Ok((meta.dev(), meta.ino(), token))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseState {
    Active,
    Exited,
    Unknown,
}

/// Watch a child with pidfd, or with non-reaping waitid on older kernels.
pub(super) enum ProcessWatch {
    Pidfd { fd: std::os::fd::OwnedFd, pid: u32 },
    Child { pid: u32 },
    Exited { pid: u32 },
}

#[cfg(test)]
fn proc_identity(pid: u32) -> std::io::Result<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let rest = stat.rsplit_once(") ").ok_or_else(|| std::io::Error::other("invalid process stat"))?.1;
    let fields: Vec<_> = rest.split_whitespace().collect();
    let state =
        fields.first().and_then(|s| s.chars().next()).ok_or_else(|| std::io::Error::other("missing process state"))?;
    let started = fields
        .get(19)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other("missing process start time"))?;
    Ok((state, started))
}

/// `None` means still running; ECHILD means this child has already been reaped. PID reuse can
/// make us wait for a newer child, but cannot make a live original child appear reaped.
fn child_wait_status(pid: u32) -> std::io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    };
    if result == 0 {
        return Ok(unsafe { info.si_pid() } != 0);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ECHILD) { Ok(true) } else { Err(e) }
}

impl ProcessWatch {
    pub(super) fn open(pid: u32, force_waitid: bool) -> Result<Self, String> {
        use std::os::fd::FromRawFd;
        let raw = if force_waitid { -1 } else { unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 } };
        if raw >= 0 {
            return Ok(Self::Pidfd { fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) }, pid });
        }
        match child_wait_status(pid) {
            Ok(true) => Ok(Self::Exited { pid }),
            Ok(false) => Ok(Self::Child { pid }),
            Err(e) => Err(format!("sandbox: cannot monitor child process: {e}")),
        }
    }

    pub(super) fn wait(self) {
        let pid = match self {
            Self::Exited { pid } => pid,
            Self::Pidfd { fd, pid } => {
                let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                loop {
                    let ret = unsafe { libc::poll(&mut p, 1, -1) };
                    if ret > 0 && p.revents & libc::POLLIN != 0 {
                        break;
                    }
                    if ret < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    wait_child(pid);
                    break;
                }
                pid
            }
            Self::Child { pid } => {
                wait_child(pid);
                pid
            }
        };
        // Bubblewrap's namespace reaper remains in this group until all namespace descendants,
        // including descendants that called setsid, have stopped. Ignore only zombie members.
        loop {
            if group_has_live_processes(pid).is_ok_and(|live| !live) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

fn wait_child(pid: u32) {
    loop {
        if child_wait_status(pid).is_ok_and(|done| done) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub(crate) fn group_has_live_processes(group: u32) -> std::io::Result<bool> {
    #[cfg(test)]
    if FAIL_PROC_INSPECTION.with(|flag| flag.get()) {
        return Err(std::io::Error::other("injected procfs failure"));
    }
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(s) => s,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => {
                continue;
            }
            Err(e) => return Err(e),
        };
        let Some((_, rest)) = stat.rsplit_once(") ") else { continue };
        let fields: Vec<_> = rest.split_whitespace().collect();
        let Some(state) = fields.first() else { continue };
        let Some(pgrp) = fields.get(2).and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pgrp == group && *state != "Z" && *state != "X" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A stale lease may name a process owned by another host. Never use waitid/ECHILD here.
#[cfg(test)]
fn child_exited_with(pid: u32, force_proc: bool) -> bool {
    use std::os::fd::FromRawFd;
    let raw = if force_proc { -1 } else { unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 } };
    if raw >= 0 {
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        return unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & libc::POLLIN != 0 };
    }
    match proc_identity(pid) {
        Ok((state, _)) => state == 'Z' || state == 'X',
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => proc_identity(std::process::id()).is_ok(),
        Err(_) => false,
    }
}

fn state(entry: &Path, path: &Path) -> Result<LeaseState, String> {
    let Ok(record) = std::fs::read_to_string(entry.join("identity")) else { return Ok(LeaseState::Unknown) };
    let Some(id) = identity(path) else { return Ok(LeaseState::Unknown) };
    if record != format!("{} {} {}", id.0, id.1, id.2) {
        return Ok(LeaseState::Unknown);
    }
    let mut result = LeaseState::Exited;
    for e in std::fs::read_dir(entry).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        if !e.file_name().to_string_lossy().starts_with("lease-") {
            continue;
        }
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(e.path())
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                return Ok(LeaseState::Active);
            }
            return Err("sandbox: cannot inspect protection lease".into());
        }
        // A dead owner or wrapper does not prove that its sandbox descendants exited.
        result = LeaseState::Unknown;
    }
    Ok(result)
}

/// After a trusted user has confirmed that all sandbox processes ended and removed the empty
/// target, clear only unlocked abandoned records. Never disturb a live holder.
fn reset_absent_target(entry: &Path) -> Result<(), String> {
    for e in std::fs::read_dir(entry).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        if !e.file_name().to_string_lossy().starts_with("lease-") {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(e.path())
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("sandbox: an active sandbox still owns the missing protected target".into());
        }
        std::fs::remove_file(e.path()).map_err(|e| e.to_string())?;
    }
    match std::fs::remove_file(entry.join("identity")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn can_inspect_lifecycle() -> bool {
    #[cfg(test)]
    if FAIL_PROC_INSPECTION.with(|flag| flag.get()) {
        return false;
    }
    std::fs::read_dir("/proc").is_ok() && std::fs::read_to_string("/proc/self/stat").is_ok()
}

pub(super) fn is_marked(path: &Path) -> bool {
    identity(path).is_some()
}

/// A marked temporary target is safe only while a coordinated live owner still holds it.
pub(super) fn live_or_unmarked(policy: &Policy, path: &Path) -> bool {
    if identity(path).is_none() {
        return true;
    }
    if !registry_safe(policy) {
        return false;
    }
    let Ok(_lock) = RegistryLock::acquire() else { return false };
    let Ok(dir) = entry(path) else { return false };
    state(&dir, path).ok() == Some(LeaseState::Active)
}

/// An existing target belongs to a live call, or to a known-exited call that can be recovered.
#[cfg(test)]
pub(super) fn synthetic(policy: &Policy, path: &Path) -> bool {
    if !registry_safe(policy) {
        return false;
    }
    let Ok(_lock) = RegistryLock::acquire() else { return false };
    let Ok(dir) = entry(path) else { return false };
    match state(&dir, path) {
        Ok(LeaseState::Active) => true,
        Ok(LeaseState::Exited) if std::fs::remove_dir(path).is_ok() => {
            let _ = std::fs::remove_file(dir.join("identity"));
            true
        }
        _ => false,
    }
}

/// Roll back a newly created target if registration fails before a lease owns it.
struct NewTarget {
    path: PathBuf,
    entry: PathBuf,
    id: TargetId,
    committed: bool,
}

impl Drop for NewTarget {
    fn drop(&mut self) {
        if !self.committed && identity(&self.path).as_ref() == Some(&self.id) && std::fs::remove_dir(&self.path).is_ok()
        {
            let _ = std::fs::remove_file(self.entry.join("identity"));
        }
    }
}

pub(super) struct SyntheticMount {
    path: PathBuf,
    entry: PathBuf,
    lease_path: PathBuf,
    lease: File,
    id: TargetId,
}

impl SyntheticMount {
    pub fn synthetic_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    pub fn valid(&self) -> bool {
        identity(&self.path).as_ref() == Some(&self.id)
    }

    pub fn mark_child(&self, pid: u32) -> Result<(), String> {
        self.lease.set_len(0).map_err(|e| e.to_string())?;
        self.lease.write_all_at(format!("pid {pid}\n").as_bytes(), 0).map_err(|e| e.to_string())
    }
}

impl Drop for SyntheticMount {
    fn drop(&mut self) {
        let Ok(_lock) = RegistryLock::acquire() else { return };
        let _ = std::fs::remove_file(&self.lease_path);
        // Other holders have independent locked lease files. Never remove nonempty/replaced data.
        if state(&self.entry, &self.path).ok() == Some(LeaseState::Exited)
            && identity(&self.path).as_ref() == Some(&self.id)
            && std::fs::remove_dir(&self.path).is_ok()
        {
            let _ = std::fs::remove_file(self.entry.join("identity"));
        }
        let _ = self.lease.as_raw_fd();
    }
}

pub(super) fn prepare(policy: &Policy) -> Result<Vec<SyntheticMount>, String> {
    prepare_paths(policy, &policy.protected_subpaths())
}

pub(super) fn prepare_paths(policy: &Policy, paths: &[PathBuf]) -> Result<Vec<SyntheticMount>, String> {
    let grants: Vec<_> = policy.extra.iter().filter(|g| paths.iter().any(|p| g.starts_with(p))).collect();
    let candidates: Vec<_> = paths
        .iter()
        .filter(|p| {
            if p.file_name().is_none_or(|name| name != ".mare") || grants.iter().any(|g| p.starts_with(g)) {
                return false;
            }
            match std::fs::symlink_metadata(p) {
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                Ok(m) => m.is_dir() && identity(p).is_some(),
            }
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(vec![]);
    }
    // Without procfs we cannot verify that the namespace reaper and its descendants have stopped.
    group_has_live_processes(std::process::id())
        .map_err(|e| format!("sandbox: cannot inspect process lifecycle: {e}"))?;
    if !registry_safe(policy) {
        return Err("sandbox: protection registry is sandbox-writable".into());
    }
    let mut mounts = Vec::new();
    let lock = RegistryLock::acquire()?;
    let result = (|| -> Result<(), String> {
        for path in candidates {
            let dir = entry(&path)?;
            let mut new_target = None;
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let create = match std::fs::symlink_metadata(&path) {
                Ok(_) => match state(&dir, &path)? {
                    LeaseState::Active => false,
                    LeaseState::Exited => {
                        std::fs::remove_dir(&path)
                            .map_err(|e| format!("sandbox: cannot recover protected target: {e}"))?;
                        let _ = std::fs::remove_file(dir.join("identity"));
                        true
                    }
                    LeaseState::Unknown => return Err("sandbox: a protected target was left by an unexpected shutdown; confirm no sandbox processes remain, then remove the empty target to recover".into()),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    reset_absent_target(&dir)?;
                    true
                },
                Err(e) => return Err(e.to_string()),
            };
            if create {
                std::fs::create_dir(&path)
                    .map_err(|e| format!("sandbox: cannot create protected mount target: {e}"))?;
                let id = match mark_target(&path) {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = std::fs::remove_dir(&path);
                        return Err(e);
                    }
                };
                new_target =
                    Some(NewTarget { path: path.clone(), entry: dir.clone(), id: id.clone(), committed: false });
                std::fs::write(dir.join("identity"), format!("{} {} {}", id.0, id.1, id.2))
                    .map_err(|e| e.to_string())?;
            }
            let id = identity(&path).ok_or("sandbox: protected mount target changed")?;
            let mut tmp = tempfile::Builder::new().prefix("lease-").tempfile_in(&dir).map_err(|e| e.to_string())?;
            tmp.write_all(b"active").map_err(|e| e.to_string())?;
            if unsafe { libc::flock(tmp.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("sandbox: cannot acquire protection lease".into());
            }
            let (lease, lease_path) = tmp.keep().map_err(|e| e.to_string())?;
            mounts.push(SyntheticMount { path, entry: dir, lease_path, lease, id });
            if let Some(mut target) = new_target {
                target.committed = true;
            }
        }
        Ok(())
    })();
    drop(lock);
    result?;
    Ok(mounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ossandbox::{Backend, Policy, Prepared, level::Level};
    use mlua::Value;
    use std::time::{Duration, Instant};

    fn policy(root: &Path) -> Policy {
        Policy::build(Level::WorkspaceWrite, root, None, &Value::Boolean(true)).unwrap()
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "condition did not become true");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn process_exit_not_prepared_drop_releases_the_target() {
        if crate::ossandbox::backend::backend() != Backend::Bwrap {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let prepared = Prepared::from_policy(p, dir.path()).unwrap();
        let wrapped = prepared.wrap("sh", &["-c".into(), "echo ready; read x".into()]);
        let monitor = prepared.start_monitor().unwrap().unwrap();
        let mut child = std::process::Command::new(wrapped.prog)
            .args(wrapped.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        monitor.attach(Some(child.id())).unwrap();
        use std::io::{BufRead, BufReader};
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        drop(prepared);
        assert!(dir.path().join(".mare").is_dir(), "a live process retains the target");
        child.kill().unwrap();
        child.wait().unwrap();
        wait_until(|| !dir.path().join(".mare").exists());
    }

    #[test]
    fn registry_visible_to_writable_root_is_a_capability_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = policy(dir.path());
        p.extra.push(registry().unwrap().parent().unwrap().to_path_buf());
        assert!(!registry_safe(&p));
        assert!(p.bwrap_metadata_gap());
        assert!(prepare(&p).is_err());
    }

    #[test]
    fn cleanup_preserves_replaced_target_and_new_contents() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let path = dir.path().join(".mare");
        let guard = prepare(&p).unwrap();
        std::fs::write(path.join("user-data"), "keep").unwrap();
        drop(guard);
        assert_eq!(std::fs::read_to_string(path.join("user-data")).unwrap(), "keep");
        std::fs::remove_dir_all(&path).unwrap();
        let guard = prepare(&p).unwrap();
        std::fs::rename(&path, dir.path().join("old-target")).unwrap();
        std::fs::create_dir(&path).unwrap();
        drop(guard);
        assert!(path.is_dir(), "a replacement must not be deleted");
        assert!(!synthetic(&p, &path), "a replacement must not be treated as synthetic");
    }

    #[test]
    fn failed_preparation_rolls_back_earlier_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = policy(dir.path());
        p.extra.push(dir.path().join("missing-parent"));
        assert!(prepare(&p).is_err());
        assert!(!dir.path().join(".mare").exists());
    }

    #[test]
    fn failed_child_start_releases_target() {
        if crate::ossandbox::backend::backend() != Backend::Bwrap {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let prepared = Prepared::from_policy(policy(dir.path()), dir.path()).unwrap();
        let wrapped = prepared.wrap("/nonexistent/mare-test-command", &[]);
        let monitor = prepared.start_monitor().unwrap().unwrap();
        let mut child = std::process::Command::new(wrapped.prog)
            .args(wrapped.args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        monitor.attach(Some(child.id())).unwrap();
        assert!(!child.wait().unwrap().success());
        wait_until(|| !dir.path().join(".mare").exists());
    }

    #[tokio::test]
    async fn exited_wrapper_retains_target_while_group_member_is_live() {
        use crate::platform::{self, ProcessBackend};
        use tokio::io::{AsyncBufReadExt, BufReader};
        if crate::ossandbox::backend::backend() != Backend::Bwrap {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let prepared = Prepared::from_policy(policy(dir.path()), dir.path()).unwrap();
        let monitor = prepared.start_monitor().unwrap().unwrap();
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 0.7 & echo ready"]).stdout(std::process::Stdio::piped()).kill_on_drop(true);
        <platform::Process as ProcessBackend>::isolate(&mut command);
        let mut child = platform::spawn(&mut command).unwrap();
        let pid = child.id().unwrap();
        monitor.attach(Some(pid)).unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
        assert_eq!(line.trim(), "ready");
        child.wait().await.unwrap();
        assert!(group_has_live_processes(pid).unwrap(), "test requires a surviving group member");
        assert!(dir.path().join(".mare").exists(), "a live group member keeps the target");
        tokio::time::timeout(Duration::from_secs(3), monitor.finished()).await.unwrap();
        assert!(!dir.path().join(".mare").exists());
    }

    #[test]
    fn waitid_reused_pid_case_keeps_a_new_live_child() {
        // If an old PID is reused by another child of this host, the observation is a live
        // child: keep waiting conservatively instead of declaring it exited.
        let mut newer = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = newer.id();
        assert!(!child_wait_status(pid).unwrap());
        newer.kill().unwrap();
        newer.wait().unwrap();
        assert!(child_wait_status(pid).unwrap(), "a reaped or non-child PID is complete");
    }

    #[test]
    fn waitid_fallback_handles_already_reaped_child() {
        let mut child = std::process::Command::new("sleep").arg("0.1").spawn().unwrap();
        let watch = ProcessWatch::open(child.id(), true).unwrap();
        assert!(matches!(watch, ProcessWatch::Child { .. }));
        child.wait().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            watch.wait();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "ECHILD must finish monitoring after another waiter reaps"
        );
    }

    #[test]
    fn stale_lease_requires_manual_recovery_even_after_wrapper_exits() {
        use std::process::{Command, Stdio};
        if let Some(root) = std::env::var_os("MARE_TEST_S7_PROBE_ROOT") {
            let root = PathBuf::from(root);
            let pid: u32 = std::env::var("MARE_TEST_S7_CRASH_PID").unwrap().parse().unwrap();
            // This worker is not a child of this host; ECHILD must not be used to reclaim it.
            assert!(!child_exited_with(pid, true));
            assert!(prepare(&policy(&root)).is_err());
            return;
        }
        if let Some(root) = std::env::var_os("MARE_TEST_S7_CRASH_ROOT") {
            let root = PathBuf::from(root);
            let guard = prepare(&policy(&root)).unwrap();
            if let Ok(pid) = std::env::var("MARE_TEST_S7_CRASH_PID") {
                guard[0].mark_child(pid.parse().unwrap()).unwrap();
            }
            // Exit without running guard destructors, as when the host crashes.
            std::process::exit(0);
        }
        for record_child in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut worker = Command::new("sleep").arg("60").spawn().unwrap();
            let mut owner = Command::new(std::env::current_exe().unwrap());
            owner
                .args([
                    "--exact",
                    "ossandbox::bwrap_guard::tests::stale_lease_requires_manual_recovery_even_after_wrapper_exits",
                ])
                .env("MARE_TEST_S7_CRASH_ROOT", dir.path())
                .stdout(Stdio::null());
            if record_child {
                owner.env("MARE_TEST_S7_CRASH_PID", worker.id().to_string());
            }
            assert!(owner.status().unwrap().success());
            let p = policy(dir.path());
            let target = dir.path().join(".mare");
            assert!(!synthetic(&p, &target), "an unowned running child or unknown child must not be treated as safe");
            assert!(target.exists());
            assert!(prepare(&p).is_err(), "a live or unknown stale child cannot be recovered");
            if record_child {
                let probe = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ossandbox::bwrap_guard::tests::stale_lease_requires_manual_recovery_even_after_wrapper_exits",
                    ])
                    .env("MARE_TEST_S7_PROBE_ROOT", dir.path())
                    .env("MARE_TEST_S7_CRASH_PID", worker.id().to_string())
                    .stdout(Stdio::null())
                    .status()
                    .unwrap();
                assert!(probe.success(), "another host must retain an active non-child lease");
            }
            let pid = worker.id();
            worker.kill().unwrap();
            worker.wait().unwrap();
            assert!(child_exited_with(pid, true), "old-kernel recovery confirms exited children");
            assert!(prepare(&p).is_err(), "a dead wrapper does not prove all descendants exited");
            assert!(target.exists(), "abandoned targets require deliberate recovery");
            // A trusted user first confirms all related sandbox processes have stopped.
            std::fs::remove_dir(&target).unwrap();
            let recovered = prepare(&p).expect("manual cleanup permits a new target");
            assert_eq!(recovered.len(), 1);
            drop(recovered);
            assert!(!target.exists());
        }
    }

    #[test]
    fn independent_processes_share_and_release_owned_target() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        if let Some(root) = std::env::var_os("MARE_TEST_S7_LEASE_ROOT") {
            let root = PathBuf::from(root);
            let p = policy(&root);
            let guard = prepare(&p).unwrap();
            assert!(synthetic(&p, &root.join(".mare")));
            println!("S7_LEASE_READY");
            std::io::stdout().flush().unwrap();
            for _ in 0..500 {
                if root.join("release").exists() {
                    drop(guard);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("parent did not release child");
        }
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let first = prepare(&p).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ossandbox::bwrap_guard::tests::independent_processes_share_and_release_owned_target",
                "--nocapture",
            ])
            .env("MARE_TEST_S7_LEASE_ROOT", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if !sent && line.contains("S7_LEASE_READY") {
                    let _ = tx.send(());
                    sent = true;
                }
            }
        });
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child failed to acquire lease");
        }
        drop(first);
        assert!(dir.path().join(".mare").exists());
        std::fs::write(dir.path().join("release"), "go").unwrap();
        assert!(child.wait().unwrap().success());
        wait_until(|| !dir.path().join(".mare").exists());
    }
}
