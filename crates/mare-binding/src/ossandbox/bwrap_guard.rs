//! Coordinated temporary mount targets for missing protected metadata.
//!
//! The registry is outside sandbox-writable roots. Each call holds a locked lease until its
//! child exits; a target is synthetic only while a live lease and its recorded inode agree.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::Policy;

fn registry() -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(path) = TEST_REGISTRY.with(|value| value.borrow().clone()) {
        return Ok(path);
    }
    let tmp = dunce::canonicalize("/tmp").map_err(|e| format!("sandbox: cannot resolve protection registry: {e}"))?;
    Ok(tmp.join(format!("mare-protected-{}", unsafe { libc::geteuid() })))
}

fn writable_roots(policy: &Policy) -> Vec<PathBuf> {
    let mut roots = policy.workspace_roots();
    roots.extend(super::roots::passthrough_dirs());
    roots
}

pub(super) fn metadata_mounts_safe(policy: &Policy) -> bool {
    super::mount_inspection::writable_mounts_safe(&writable_roots(policy), None).unwrap_or(false)
}

pub(super) fn registry_safe(policy: &Policy) -> bool {
    let Ok(dir) = registry() else { return false };
    let roots = writable_roots(policy);
    if roots.iter().any(|root| dir.starts_with(root)) {
        return false;
    }
    super::mount_inspection::writable_mounts_safe(&roots, Some(&dir)).unwrap_or(false)
}

pub(super) fn registry_usable(policy: &Policy) -> bool {
    if !registry_safe(policy) {
        return false;
    }
    let Ok(dir) = registry() else { return false };
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(meta) if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 => {
            return false;
        }
        Ok(_) => (),
    }
    match std::fs::symlink_metadata(dir.join("lock")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) => safe_file_metadata(&meta),
    }
}

#[cfg(test)]
thread_local! {
    static AFTER_MARKER_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
    static FORCE_SCAN_ENOENT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TEST_REGISTRY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    pub(super) static FAIL_REGISTRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_PROC_INSPECTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn safe_file_metadata(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1 && meta.mode() & 0o077 == 0
}

fn validate_file(file: &File) -> Result<(), String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if safe_file_metadata(&meta) { Ok(()) } else { Err("sandbox: unsafe protection registry file".into()) }
}

fn read_identity(dir: &Path) -> Result<String, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("identity"))
        .map_err(|e| e.to_string())?;
    validate_file(&file)?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| e.to_string())?;
    Ok(text)
}

fn write_identity(dir: &Path, text: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("identity"))
        .map_err(|e| e.to_string())?;
    validate_file(&file)?;
    file.set_len(0).map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())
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
        validate_file(&file)?;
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
    Orphan,
    Unknown,
}

/// Watch a child with pidfd, or with non-reaping waitid on older kernels.
pub(super) enum ProcessWatch {
    Pidfd { fd: std::os::fd::OwnedFd, pid: u32 },
    Child { pid: u32 },
    Exited { pid: u32 },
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

const MAX_PROC_OBSERVATIONS: usize = 256;

pub(crate) fn group_has_live_processes(group: u32) -> std::io::Result<bool> {
    #[cfg(test)]
    if FAIL_PROC_INSPECTION.with(|flag| flag.get()) {
        return Err(std::io::Error::other("injected procfs failure"));
    }
    // A process can disappear between readdir and stat. Restart the entire observation; a
    // persistent ENOENT (including one disguised by access policy) remains an error.
    for _ in 0..MAX_PROC_OBSERVATIONS {
        super::mount_inspection::visible_proc()?;
        match scan_process_group(Path::new("/proc"), group) {
            Ok(live) => {
                if !live {
                    super::mount_inspection::visible_proc()?;
                }
                return Ok(live);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::thread::yield_now(),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("process visibility remained unstable"))
}

fn scan_process_group(proc_root: &Path, group: u32) -> std::io::Result<bool> {
    #[cfg(test)]
    let force_enoent = FORCE_SCAN_ENOENT.with(|count| {
        let n = count.get();
        if n > 0 {
            count.set(n - 1);
            true
        } else {
            false
        }
    });
    for entry in std::fs::read_dir(proc_root)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        // ENOENT can be produced by access policy as well as process exit. Retry the whole
        // observation instead of treating any unreadable numeric entry as absent.
        // comm is an arbitrary byte sequence, not necessarily UTF-8. Only the numeric fields
        // after the final closing parenthesis are interpreted as ASCII.
        let stat = std::fs::read(entry.path().join("stat"))?;
        let end = stat
            .windows(2)
            .rposition(|bytes| bytes == b") ")
            .ok_or_else(|| std::io::Error::other("invalid process stat"))?;
        let fields: Vec<_> = stat[end + 2..].split(|b| b.is_ascii_whitespace()).filter(|f| !f.is_empty()).collect();
        let state = fields.first().ok_or_else(|| std::io::Error::other("missing process state"))?;
        let pgrp = fields
            .get(2)
            .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u32>().ok())
            .ok_or_else(|| std::io::Error::other("missing process group"))?;
        if pgrp == group {
            if *state != b"Z" && *state != b"X" {
                #[cfg(test)]
                if force_enoent {
                    continue;
                }
                return Ok(true);
            }
            // A thread-group leader can be a zombie while sibling threads still run. Only a
            // one-thread zombie group is conclusively inert; missing data is never assumed safe.
            let threads = fields
                .get(17)
                .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u32>().ok())
                .ok_or_else(|| std::io::Error::other("missing process thread count"))?;
            if threads != 1 {
                #[cfg(test)]
                if force_enoent {
                    continue;
                }
                return Ok(true);
            }
        }
    }
    #[cfg(test)]
    if force_enoent {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    Ok(false)
}

/// A stale lease may name a process owned by another host. Never use waitid/ECHILD here.
fn state(entry: &Path, path: &Path) -> Result<LeaseState, String> {
    let Ok(record) = read_identity(entry) else { return Ok(LeaseState::Unknown) };
    let Some(id) = identity(path) else { return Ok(LeaseState::Unknown) };
    if record != format!("{} {} {}", id.0, id.1, id.2) {
        return Ok(LeaseState::Unknown);
    }
    let orphan_file = entry.join("orphan");
    let mut result = if orphan_file.exists() { LeaseState::Orphan } else { LeaseState::Exited };
    for e in std::fs::read_dir(entry).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        if !e.file_name().to_string_lossy().starts_with("lease-") {
            continue;
        }
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(e.path())
            .map_err(|e| e.to_string())?;
        validate_file(&f)?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                return Ok(LeaseState::Active);
            }
            return Err("sandbox: cannot inspect protection lease".into());
        }
        let mut record = String::new();
        f.read_to_string(&mut record).map_err(|e| e.to_string())?;
        if let Some(pid) =
            record.strip_prefix("pid ").and_then(|s| s.trim().parse::<libc::pid_t>().ok()).filter(|p| *p > 0)
        {
            let alive = unsafe { libc::kill(pid, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            if alive {
                return Ok(LeaseState::Active);
            }
        }
        // Persist abandonment even if another live lease is encountered later. Otherwise
        // that last holder could delete a target that has become an ordinary existing path.
        let marker = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&orphan_file)
            .map_err(|e| e.to_string())?;
        validate_file(&marker)?;
        std::fs::remove_file(e.path()).map_err(|e| e.to_string())?;
        result = LeaseState::Orphan;
    }
    Ok(result)
}

/// A target is absent: clear unlocked abandoned records before creating a new target.
/// Never disturb a live holder.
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
        validate_file(&file)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("sandbox: an active sandbox still owns the missing protected target".into());
        }
        std::fs::remove_file(e.path()).map_err(|e| e.to_string())?;
    }
    match std::fs::remove_file(entry.join("orphan")) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.to_string()),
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
    if super::bwrap_lifecycle::supported() {
        super::mount_inspection::visible_proc().is_ok()
    } else {
        group_has_live_processes(std::process::id()).is_ok()
    }
}

pub(super) fn is_marked(path: &Path) -> bool {
    identity(path).is_some()
}

/// A marked target can be mounted read-only whether actively coordinated or abandoned.
pub(super) fn live_or_unmarked(policy: &Policy, path: &Path) -> bool {
    if identity(path).is_none() {
        return true;
    }
    #[cfg(test)]
    AFTER_MARKER_CHECK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    if !registry_safe(policy) {
        return false;
    }
    let Ok(_lock) = RegistryLock::acquire() else { return false };
    // The last holder can finish between the initial marker read and this lock. Once locked,
    // disappearance is the ordinary missing-target case, not an abandoned lease.
    if identity(path).is_none() {
        return match std::fs::symlink_metadata(path) {
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            Ok(meta) => !meta.file_type().is_symlink(),
        };
    }
    let Ok(dir) = entry(path) else { return false };
    matches!(state(&dir, path), Ok(LeaseState::Active | LeaseState::Exited | LeaseState::Orphan | LeaseState::Unknown))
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
        validate_file(&self.lease)?;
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
    if !can_inspect_lifecycle() {
        return Err("sandbox: cannot inspect process lifecycle".into());
    }
    if !registry_safe(policy) {
        return Err(
            "sandbox: cannot exclude writable mount aliases to protected paths or the protection registry".into()
        );
    }
    let mut mounts = Vec::new();
    let lock = RegistryLock::acquire()?;
    let result = (|| -> Result<(), String> {
        for path in candidates {
            let dir = entry(&path)?;
            let mut new_target = None;
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.to_string()),
            }
            let meta = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
            if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
                return Err("sandbox: unsafe protection registry entry".into());
            }
            let create = match std::fs::symlink_metadata(&path) {
                Ok(_) => match state(&dir, &path)? {
                    LeaseState::Active => false,
                    LeaseState::Exited | LeaseState::Orphan | LeaseState::Unknown => {
                        // The abandoned target is an existing path from now on. Invalidate the
                        // identity so no subsequent holder can remove it as synthetic.
                        let _ = std::fs::remove_file(dir.join("identity"));
                        continue;
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    reset_absent_target(&dir)?;
                    true
                }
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
                write_identity(&dir, &format!("{} {} {}", id.0, id.1, id.2))?;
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
    fn unrelated_process_churn_does_not_report_a_lifecycle_gap_with_pidfd_monitoring() {
        if crate::ossandbox::backend::backend() != Backend::Bwrap || !super::super::bwrap_lifecycle::supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let policy = policy(dir.path());
        FORCE_SCAN_ENOENT.with(|count| count.set(MAX_PROC_OBSERVATIONS));
        assert!(
            !policy.missing(Backend::Bwrap).contains(&super::super::Cap::FsProtect),
            "unrelated process exits must not report a protection gap"
        );
        let prepared =
            Prepared::from_policy(policy, dir.path()).expect("preparation must not require a full proc scan");
        drop(prepared);
        assert!(!dir.path().join(".mare").exists());
        FORCE_SCAN_ENOENT.with(|count| count.set(0));
    }

    #[test]
    fn process_exit_not_prepared_drop_releases_the_target() {
        if crate::ossandbox::backend::backend() != Backend::Bwrap {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let prepared = Prepared::from_policy(p, dir.path()).unwrap();
        let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "echo ready; read x".into()]);
        let monitor = prepared.start_monitor().unwrap().unwrap();
        let mut command = std::process::Command::new(wrapped.prog);
        command.args(wrapped.args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        if let Some(fds) = wrapped.lifecycle_fds {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(move || super::super::bwrap_lifecycle::inherit(fds));
            }
        }
        let mut child = command.spawn().unwrap();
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
    fn finishing_last_holder_during_status_check_is_not_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let target = dir.path().join(".mare");
        let held = prepare(&p).unwrap();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let check_target = target.clone();
        let worker = std::thread::spawn(move || {
            AFTER_MARKER_CHECK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    arrived_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                }))
            });
            live_or_unmarked(&p, &check_target)
        });
        arrived_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(held);
        assert!(!target.exists());
        resume_tx.send(()).unwrap();
        assert!(worker.join().unwrap(), "a normally removed target is safe to recreate");
    }

    #[test]
    fn hardlinked_registry_files_are_refused_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("ordinary");
        std::fs::write(&original, "keep").unwrap();
        let mut mode = std::fs::metadata(&original).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        mode.set_mode(0o600);
        std::fs::set_permissions(&original, mode).unwrap();
        std::fs::hard_link(&original, dir.path().join("identity")).unwrap();
        assert!(write_identity(dir.path(), "replacement").is_err());
        assert_eq!(std::fs::read_to_string(original).unwrap(), "keep");
    }

    #[test]
    fn stat_scanner_treats_comm_as_bytes_but_rejects_bad_numeric_fields() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("123");
        std::fs::create_dir(&pid).unwrap();
        let record = |group: &[u8], threads: &[u8]| {
            let mut fields = vec![b"0".as_slice(); 18];
            fields[0] = b"Z";
            fields[2] = group;
            fields[17] = threads;
            let mut data = b"123 (a) \xff name) ".to_vec();
            for field in fields {
                data.extend_from_slice(field);
                data.push(b' ');
            }
            data
        };
        std::fs::write(pid.join("stat"), record(b"123", b"1")).unwrap();
        assert!(!scan_process_group(dir.path(), 123).unwrap());
        std::fs::write(pid.join("stat"), record(b"123", b"2")).unwrap();
        assert!(scan_process_group(dir.path(), 123).unwrap());
        std::fs::write(pid.join("stat"), record(b"\xff", b"1")).unwrap();
        assert!(scan_process_group(dir.path(), 123).is_err());
        std::fs::write(pid.join("stat"), record(b"123", b"\xff")).unwrap();
        assert!(scan_process_group(dir.path(), 123).is_err());
    }

    #[test]
    fn real_non_utf8_process_name_is_scanned_without_utf8_decoding() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        struct Cleanup(Child);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        if Command::new("python3").arg("--version").output().is_err() || !can_inspect_lifecycle() {
            eprintln!("skipped: python3 or complete procfs visibility is unavailable");
            return;
        }
        let code = r#"import ctypes,time; assert ctypes.CDLL(None).prctl(15,b'\xff\xfe',0,0,0)==0; print('ready',flush=True); time.sleep(30)"#;
        let mut command = Command::new("python3");
        command.args(["-c", code]).stdout(Stdio::piped()).process_group(0);
        let mut child = Cleanup(command.spawn().unwrap());
        let mut line = String::new();
        BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        let pid = child.0.id();
        let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
        assert!(std::str::from_utf8(&stat).is_err(), "fixture must use a non-UTF-8 process name");
        // Scan this real kernel stat record through an isolated proc root. Reading the entire
        // host /proc here made the assertion depend on unrelated processes not exiting mid-scan.
        let proc_root = tempfile::tempdir().unwrap();
        let proc_entry = proc_root.path().join(pid.to_string());
        std::fs::create_dir(&proc_entry).unwrap();
        std::fs::write(proc_entry.join("stat"), stat).unwrap();
        assert!(scan_process_group(proc_root.path(), pid).unwrap(), "the isolated child is live");
    }

    #[test]
    fn zombie_leader_with_live_thread_keeps_group_live() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let code = "import ctypes,threading,time; threading.Thread(target=lambda:time.sleep(2)).start(); print('ready',flush=True); ctypes.CDLL(None).pthread_exit(None)";
        let mut command = Command::new("python3");
        command.args(["-c", code]).stdout(Stdio::piped()).process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let fields: Vec<_> = stat.rsplit_once(") ").unwrap().1.split_whitespace().collect();
            if fields[0] == "Z" {
                assert!(fields[17].parse::<u32>().unwrap() > 1);
                break;
            }
            assert!(Instant::now() < deadline, "leader did not enter zombie state");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(group_has_live_processes(pid).unwrap(), "a live sibling thread must keep the group live");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn scan_retry_exhaustion_remains_unknown_and_keeps_target() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let held = prepare(&p).unwrap();
        let mut samples = Vec::new();
        for _ in 0..20 {
            let started = Instant::now();
            let result = group_has_live_processes(u32::MAX);
            samples.push((started.elapsed().as_micros(), result.is_ok()));
        }
        eprintln!("normal observations (microseconds, success): {samples:?}");
        assert!(samples.iter().all(|(_, ok)| *ok), "normal observations must complete");
        FORCE_SCAN_ENOENT.with(|count| count.set(3));
        assert!(group_has_live_processes(u32::MAX).is_ok(), "transient ENOENT is retried");
        FORCE_SCAN_ENOENT.with(|count| count.set(MAX_PROC_OBSERVATIONS));
        let started = Instant::now();
        let result = group_has_live_processes(u32::MAX);
        eprintln!("exhausted {} observations in {:?}", MAX_PROC_OBSERVATIONS, started.elapsed());
        assert!(result.is_err(), "exhaustion must never be treated as an empty group");
        assert!(dir.path().join(".mare").exists(), "unknown state must retain protection");
        drop(held);
        assert!(!dir.path().join(".mare").exists());
    }

    #[test]
    fn unreadable_or_malformed_process_stat_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("123");
        std::fs::create_dir(&pid).unwrap();
        std::fs::write(pid.join("stat"), "malformed").unwrap();
        assert!(scan_process_group(dir.path(), 123).is_err());
        std::fs::remove_file(pid.join("stat")).unwrap();
        std::fs::create_dir(pid.join("stat")).unwrap();
        assert!(scan_process_group(dir.path(), 123).is_err());
        std::fs::remove_dir_all(&pid).unwrap();
        let live = dir.path().join(std::process::id().to_string());
        std::fs::create_dir(&live).unwrap();
        assert!(scan_process_group(dir.path(), 123).is_err(), "ENOENT for a live PID is not proof of exit");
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
        let wrapped = prepared.wrap_monitored("/nonexistent/mare-test-command", &[]);
        let monitor = prepared.start_monitor().unwrap().unwrap();
        let mut command = std::process::Command::new(wrapped.prog);
        command.args(wrapped.args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if let Some(fds) = wrapped.lifecycle_fds {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(move || super::super::bwrap_lifecycle::inherit(fds));
            }
        }
        let mut child = command.spawn().unwrap();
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
        // This fixture runs a plain shell, not bubblewrap; exercise the legacy group watcher.
        prepared.use_legacy_lifecycle_for_test();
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
    fn stale_leases_preserve_targets_as_existing_paths() {
        use std::process::{Command, Stdio};
        if let Some(root) = std::env::var_os("MARE_TEST_S7_CRASH_ROOT") {
            let guard = prepare(&policy(&PathBuf::from(root))).unwrap();
            if let Ok(pid) = std::env::var("MARE_TEST_S7_CRASH_PID") {
                guard[0].mark_child(pid.parse().unwrap()).unwrap();
            }
            std::process::exit(0);
        }
        for record_child in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut worker = Command::new("sleep").arg("60").spawn().unwrap();
            let mut owner = Command::new(std::env::current_exe().unwrap());
            owner
                .args(["--exact", "ossandbox::bwrap_guard::tests::stale_leases_preserve_targets_as_existing_paths"])
                .env("MARE_TEST_S7_CRASH_ROOT", dir.path())
                .stdout(Stdio::null());
            if record_child {
                owner.env("MARE_TEST_S7_CRASH_PID", worker.id().to_string());
            }
            assert!(owner.status().unwrap().success());
            let p = policy(dir.path());
            let target = dir.path().join(".mare");
            if record_child {
                let live = prepare(&p).unwrap();
                assert_eq!(live.len(), 1, "live child keeps its target coordinated");
                drop(live);
                assert!(target.exists());
            }
            worker.kill().unwrap();
            worker.wait().unwrap();
            for _ in 0..2 {
                let recovered = prepare(&p).unwrap();
                assert!(recovered.is_empty(), "abandoned target becomes an ordinary existing path");
                assert!(target.exists());
                drop(recovered);
                assert!(target.exists(), "ordinary targets are never removed");
            }
            if super::super::backend() == Backend::Bwrap {
                let prepared = Prepared::from_policy(p, dir.path()).unwrap();
                let wrapped = prepared.wrap("sh", &["-c".into(), "echo denied > .mare/escape".into()]);
                assert!(!Command::new(wrapped.prog).args(wrapped.args).status().unwrap().success());
                assert!(!target.join("escape").exists());
                drop(prepared);
                assert!(target.exists());
            }
        }
    }

    #[test]
    fn orphan_record_survives_other_live_holders() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let guard = prepare(&p).unwrap();
        let target = dir.path().join(".mare");
        let entry = entry(&target).unwrap();
        let abandoned = entry.join("lease-abandoned");
        std::fs::write(&abandoned, b"pid 2147483647\n").unwrap();
        std::fs::set_permissions(&abandoned, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        // Temporarily remove our live entry from the scan while keeping its lock alive, to
        // force the abandoned record to be observed before another live lease.
        std::fs::rename(&guard[0].lease_path, entry.join("held")).unwrap();
        {
            let _lock = RegistryLock::acquire().unwrap();
            assert!(state(&entry, &target).unwrap() == LeaseState::Orphan);
        }
        std::fs::rename(entry.join("held"), &guard[0].lease_path).unwrap();
        {
            let _lock = RegistryLock::acquire().unwrap();
            assert!(state(&entry, &target).unwrap() == LeaseState::Active);
        }
        drop(guard);
        assert!(target.exists(), "last live holder must preserve the abandoned target");
        assert!(prepare(&p).unwrap().is_empty());
        assert!(target.exists());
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
