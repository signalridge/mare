//! Configuration and best-effort startup maintenance for the local recovery backend.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, OwnedRwLockReadGuard, RwLock};

#[derive(Clone, Default)]
pub(super) struct Scope {
    pub policy: Option<crate::ossandbox::Policy>,
    pub cancel: Option<tokio_util::sync::CancellationToken>,
}
impl Scope {
    fn check(&self, path: &Path) -> io::Result<()> {
        if self.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
            return Err(io::Error::other("spill cleanup owner was canceled"));
        }
        if self.policy.as_ref().is_some_and(|policy| !policy.can_read(path) || !policy.can_write_deny_read(path)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "spill cleanup denied by its originating policy",
            ));
        }
        Ok(())
    }
}

pub(super) struct Store {
    pub config: Config,
    closed: AtomicBool,
    started: AtomicBool,
    gate: Arc<RwLock<()>>,
    cleanup: Mutex<Option<tokio::task::JoinHandle<Sweep>>>,
}

impl Store {
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            config,
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            gate: Arc::new(RwLock::new(())),
            cleanup: Mutex::new(None),
        })
    }

    pub async fn start(&self, scope: Scope) {
        // Hold the task slot while publishing started, so dispose can never miss a
        // worker which has started but has not yet published its join handle.
        let mut task = self.cleanup.lock().await;
        if !self.started.swap(true, Ordering::AcqRel) && self.config.cleanup_period_days > 0 {
            let config = self.config.clone();
            *task = Some(tokio::task::spawn_blocking(move || {
                let report = sweep_scoped(&config, SystemTime::now(), &scope);
                for warning in &report.warnings {
                    tracing::warn!("{warning}");
                }
                report
            }));
        }
    }

    pub async fn lease(&self) -> mlua::Result<OwnedRwLockReadGuard<()>> {
        let lease = self.gate.clone().read_owned().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(super::rt_err("spill backend has been disposed"));
        }
        Ok(lease)
    }

    pub async fn dispose(&self) -> mlua::Result<Sweep> {
        self.closed.store(true, Ordering::Release);
        // New calls are refused; existing writes finish before disposal returns.
        let _exclusive = self.gate.write().await;
        let mut cleanup = self.cleanup.lock().await;
        if let Some(task) = cleanup.as_mut() {
            // Borrow the handle across await. If the disposer itself is canceled,
            // a retry still owns and joins the original worker.
            let report = task.await.map_err(super::rt_err)?;
            cleanup.take();
            Ok(report)
        } else {
            Ok(Sweep::default())
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Config {
    pub root: PathBuf,
    pub cleanup_period_days: u32,
}

impl Config {
    pub fn resolve(root: Option<&Path>, cwd: &Path, days: Option<u32>) -> io::Result<Self> {
        if !cwd.is_absolute() {
            return Err(io::Error::other("spill cwd must be absolute"));
        }
        let raw = root.map_or_else(super::root, |p| if p.is_absolute() { p.to_owned() } else { cwd.join(p) });
        let mut resolved = PathBuf::new();
        for part in raw.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                other => resolved.push(other.as_os_str()),
            }
        }
        if resolved.parent().is_none() {
            return Err(io::Error::other("filesystem root cannot be spill storage"));
        }
        Ok(Self { root: resolved, cleanup_period_days: days.unwrap_or(30) })
    }
}

/// Existing roots must be private; ancestors must not permit another user to replace them.
pub(super) fn trusted_directory(path: &Path, private: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other("spill directory is not a plain directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no pointer arguments or preconditions.
        let uid = unsafe { libc::geteuid() };
        let mode = metadata.permissions().mode();
        if private {
            if metadata.uid() != uid || mode & 0o077 != 0 {
                return Err(io::Error::other("spill directory must be private and user owned"));
            }
        } else if (metadata.uid() != uid && metadata.uid() != 0) || (mode & 0o022 != 0 && mode & 0o1000 == 0) {
            return Err(io::Error::other("spill directory has an unsafe ancestor"));
        }
    }
    #[cfg(windows)]
    if private {
        mare_shared::private::check(path).map_err(io::Error::other)?;
    }
    Ok(())
}

pub(super) fn trusted_root(root: &Path) -> io::Result<()> {
    trusted_directory(root, true)?;
    for ancestor in root.ancestors().skip(1) {
        trusted_directory(ancestor, false)?;
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct Sweep {
    pub removed: usize,
    pub warnings: Vec<String>,
}

fn managed_owner(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn managed_file(path: &Path) -> bool {
    matches!(path.extension().and_then(|p| p.to_str()), Some("txt" | "bin"))
        && path.file_stem().and_then(|p| p.to_str()).is_some_and(super::valid_stem)
}

/// No write lock is held: a failed or slow scan never blocks a save. The live root and
/// owner directories are retained, including when temporarily empty during a save.
#[cfg(test)]
pub(super) fn sweep(config: &Config, now: SystemTime) -> Sweep {
    sweep_scoped(config, now, &Scope::default())
}

fn sweep_scoped(config: &Config, now: SystemTime, scope: &Scope) -> Sweep {
    let mut report = Sweep::default();
    if config.cleanup_period_days == 0 {
        return report;
    }
    let Some(cutoff) = now.checked_sub(Duration::from_secs(u64::from(config.cleanup_period_days) * 86400)) else {
        return report;
    };
    let mut run = || -> io::Result<()> {
        scope.check(&config.root)?;
        match trusted_root(&config.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        }
        for entry in fs::read_dir(&config.root)? {
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(managed_owner) {
                continue;
            }
            let owner = entry.path();
            // A hostile entry does not prevent checking other owners.
            if let Err(error) = trusted_directory(&owner, true) {
                report.warnings.push(format!("spill cleanup skipped {}: {error}", owner.display()));
                continue;
            }
            for file in fs::read_dir(&owner)? {
                let path = file?.path();
                if !managed_file(&path) {
                    continue;
                }
                let remove = || -> io::Result<bool> {
                    scope.check(&path)?;
                    trusted_root(&config.root)?;
                    trusted_directory(&owner, true)?;
                    let metadata = fs::symlink_metadata(&path)?;
                    if !metadata.is_file() || metadata.file_type().is_symlink() {
                        return Ok(false);
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::{MetadataExt, PermissionsExt};
                        // SAFETY: geteuid has no preconditions.
                        if metadata.uid() != unsafe { libc::geteuid() }
                            || metadata.permissions().mode() & 0o077 != 0
                            || metadata.nlink() != 1
                        {
                            return Ok(false);
                        }
                    }
                    if metadata.modified()? >= cutoff {
                        return Ok(false);
                    }
                    fs::remove_file(&path)?;
                    Ok(true)
                };
                match remove() {
                    Ok(true) => report.removed += 1,
                    Ok(false) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => report.warnings.push(format!("spill cleanup skipped {}: {error}", path.display())),
                }
            }
        }
        Ok(())
    };
    if let Err(error) = run() {
        report.warnings.push(format!("spill cleanup failed: {error}"));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canceled_origin_does_not_delete_expired_files() {
        let (_tmp, config, owner) = fixture();
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let scope = Scope { policy: None, cancel: Some(cancel) };
        let report = sweep_scoped(&config, SystemTime::now(), &scope);
        assert_eq!(report.removed, 0);
        assert!(!report.warnings.is_empty() && expired.exists());
    }

    #[test]
    fn cleanup_uses_a_frozen_origin_policy_instead_of_a_later_wider_policy() {
        let (_tmp, config, owner) = fixture();
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        let lua = mlua::Lua::new();
        let spec = lua.create_table().unwrap();
        spec.set("level", "read-only").unwrap();
        spec.set("deny_read", vec![config.root.to_string_lossy().into_owned()]).unwrap();
        let mut policy =
            crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(spec), config.root.parent().unwrap())
                .unwrap()
                .unwrap();
        let scope = Scope { policy: Some(policy.clone()), cancel: None };
        policy.deny_read.clear();
        let report = sweep_scoped(&config, SystemTime::now(), &scope);
        assert_eq!(report.removed, 0);
        assert!(!report.warnings.is_empty() && expired.exists());
    }
    #[tokio::test]
    async fn canceled_dispose_can_be_retried_without_losing_the_cleanup_worker() {
        let (_tmp, config, _) = fixture();
        let store = Store::new(config);
        store.started.store(true, Ordering::Release);
        let (release, wait) = tokio::sync::oneshot::channel();
        *store.cleanup.lock().await = Some(tokio::spawn(async {
            wait.await.unwrap();
            Sweep { removed: 7, warnings: vec![] }
        }));
        let closing = store.clone();
        let dispose = tokio::spawn(async move { closing.dispose().await.map_err(|e| e.to_string()) });
        // Observe the disposer holding the cleanup slot across its pending join.
        while store.cleanup.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        dispose.abort();
        assert!(dispose.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        assert_eq!(store.dispose().await.unwrap().removed, 7);
    }
    #[tokio::test]
    async fn dispose_waits_for_operations_and_cleanup_then_refuses_cached_calls() {
        let (_tmp, config, owner) = fixture();
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        let store = Store::new(config);
        store.start(Scope::default()).await;
        let lease = store.lease().await.unwrap();
        let closing = store.clone();
        let dispose = tokio::spawn(async move { closing.dispose().await.map_err(|e| e.to_string()) });
        tokio::task::yield_now().await;
        assert!(!dispose.is_finished());
        drop(lease);
        assert_eq!(dispose.await.unwrap().unwrap().removed, 1);
        assert!(!expired.exists());
        assert!(store.lease().await.is_err());
        assert_eq!(store.dispose().await.unwrap().removed, 0);
    }
    fn fixture() -> (tempfile::TempDir, Config, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config::resolve(Some(Path::new("results")), tmp.path(), None).unwrap();
        let owner = config.root.join("a".repeat(64));
        mare_shared::private::create_dir_all(&owner).unwrap();
        (tmp, config, owner)
    }
    fn file(owner: &Path, age: Duration) -> PathBuf {
        let path = owner.join(format!("{}.txt", uuid::Uuid::new_v4()));
        let f = mare_shared::private::create_new(&path).unwrap();
        f.set_times(fs::FileTimes::new().set_modified(SystemTime::now() - age)).unwrap();
        path
    }
    #[test]
    fn configured_root_and_disabled_cleanup() {
        let (_tmp, mut config, owner) = fixture();
        assert_eq!(config.cleanup_period_days, 30);
        assert!(Config::resolve(Some(Path::new("/")), Path::new("/home"), None).is_err());
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        config.cleanup_period_days = 0;
        assert_eq!(sweep(&config, SystemTime::now()).removed, 0);
        assert!(expired.exists());
    }
    #[test]
    fn only_expired_managed_private_files_are_removed() {
        let (_tmp, config, owner) = fixture();
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        let recent = file(&owner, Duration::ZERO);
        fs::write(owner.join("user-data.txt"), "untouched").unwrap();
        let report = sweep(&config, SystemTime::now());
        assert_eq!(report.removed, 1, "{:?}", report.warnings);
        assert!(!expired.exists());
        assert!(recent.exists() && owner.join("user-data.txt").exists() && owner.exists());
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlink_and_unsafe_ancestor_without_touching_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_tmp, config, owner) = fixture();
        let target = file(&owner, Duration::from_secs(40 * 86400));
        let link = owner.join(format!("{}.txt", uuid::Uuid::new_v4()));
        symlink(&target, &link).unwrap();
        fs::set_permissions(config.root.parent().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();
        let report = sweep(&config, SystemTime::now());
        assert_eq!(report.removed, 0);
        assert!(!report.warnings.is_empty());
        assert!(target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_and_hardlinks_and_continues_after_bad_owner() {
        use std::os::unix::fs::symlink;
        let (_tmp, config, owner) = fixture();
        let shared = file(&owner, Duration::from_secs(40 * 86400));
        let hardlink = owner.join(format!("{}.txt", uuid::Uuid::new_v4()));
        fs::hard_link(&shared, &hardlink).unwrap();
        let link = owner.join(format!("{}.bin", uuid::Uuid::new_v4()));
        symlink(&shared, &link).unwrap();
        symlink(&owner, config.root.join("b".repeat(64))).unwrap();
        let expired = file(&owner, Duration::from_secs(40 * 86400));
        let report = sweep(&config, SystemTime::now());
        assert_eq!(report.removed, 1);
        assert_eq!(report.warnings.len(), 1);
        assert!(shared.exists() && hardlink.exists() && link.symlink_metadata().is_ok());
        assert!(!expired.exists());
    }

    #[test]
    fn concurrent_save_does_not_lose_its_directory_or_new_file() {
        let (_tmp, config, owner) = fixture();
        for _ in 0..20 {
            file(&owner, Duration::from_secs(40 * 86400));
        }
        let base = config.root.clone();
        let writer = std::thread::spawn(move || {
            (0..20).map(|_| super::super::save(&base, "a producer", b"current output").unwrap()).collect::<Vec<_>>()
        });
        let report = sweep(&config, SystemTime::now());
        let saved = writer.join().unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(saved.iter().all(|path| fs::read(path).unwrap() == b"current output"));
        assert!(owner.exists());
    }
}
