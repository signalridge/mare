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

struct RegistryLock(File);

impl RegistryLock {
    fn acquire() -> Result<Self, String> {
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

/// A stale lease is recoverable only when the recorded child is known to have exited. PID
/// reuse can postpone recovery, but cannot cause a still-running original child to be removed.
fn child_exited(pid: u32) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
    if raw < 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & libc::POLLIN != 0 }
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
        let pid = std::fs::read_to_string(e.path()).ok().and_then(|s| s.strip_prefix("pid ")?.trim().parse().ok());
        if pid.is_some_and(child_exited) {
            let _ = std::fs::remove_file(e.path());
        } else {
            result = LeaseState::Unknown;
        }
    }
    Ok(result)
}

/// An existing target belongs to a live call, or to a known-exited call that can be recovered.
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
    if !registry_safe(policy) {
        return Err("sandbox: protection registry is sandbox-writable".into());
    }
    let mut mounts = Vec::new();
    let lock = RegistryLock::acquire()?;
    let result = (|| -> Result<(), String> {
        let grants = policy.granted_in_protected();
        for path in policy.protected_subpaths() {
            if path.file_name().is_none_or(|name| name != ".mare") || grants.iter().any(|g| path.starts_with(g)) {
                continue;
            }
            let dir = entry(&path)?;
            let mut new_target = None;
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            match std::fs::symlink_metadata(&path) {
                Ok(_) if state(&dir, &path)? != LeaseState::Active => continue,
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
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
                Err(e) => return Err(e.to_string()),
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
        let mut child = std::process::Command::new(wrapped.prog)
            .args(wrapped.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        prepared.protect_process(Some(child.id())).unwrap();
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
        let mut child = std::process::Command::new(wrapped.prog)
            .args(wrapped.args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        prepared.protect_process(Some(child.id())).unwrap();
        assert!(!child.wait().unwrap().success());
        wait_until(|| !dir.path().join(".mare").exists());
    }

    #[test]
    fn stale_lease_is_recovered_only_after_recorded_child_exits() {
        use std::process::{Command, Stdio};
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
                    "ossandbox::bwrap_guard::tests::stale_lease_is_recovered_only_after_recorded_child_exits",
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
            worker.kill().unwrap();
            worker.wait().unwrap();
            if record_child {
                assert!(synthetic(&p, &target), "an exited recorded child can be recovered");
                assert!(!target.exists());
            } else {
                assert!(!synthetic(&p, &target), "a missing child record remains uncertain");
                assert!(target.exists());
            }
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
