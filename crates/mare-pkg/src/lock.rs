//! The lock file (`mare-lock.json`): its entries, atomic reads and writes, cross-process file
//! locks, and the lock shared by parallel workers.

use crate::*;

/// Exclusive cross-process file lock guard (`File::try_lock`, released on drop).
pub(crate) struct ProcessLockGuard(Option<std::fs::File>);

impl Drop for ProcessLockGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = f.unlock();
        }
    }
}

fn sibling_lock_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

pub(crate) fn checkout_lock_path(checkout_dir: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(checkout_dir.to_string_lossy().as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    mare_shared::paths::packages_dir().join(".locks").join(format!("{hex}.lock"))
}

/// Acquire a cross-process exclusive lock on `path`, polling `File::try_lock` so cancellation
/// stops the wait promptly.
pub(crate) fn acquire_file_lock(path: &Path) -> Result<ProcessLockGuard> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        mare_shared::private::create_dir_all(dir)?;
    }
    let f = mare_shared::private::open(
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false),
        path,
    )
    .with_context(|| format!("opening lock {}", path.display()))?;
    loop {
        if cancelled() {
            return Err(crate::git::AbortError::Cancelled { what: None }.into());
        }
        match f.try_lock() {
            Ok(()) => return Ok(ProcessLockGuard(Some(f))),
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(15)),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}

pub(crate) fn lockfile_guard() -> Result<ProcessLockGuard> {
    acquire_file_lock(&sibling_lock_path(&mare_shared::paths::lock_file()))
}

pub(crate) fn extras_lock_guard() -> Result<ProcessLockGuard> {
    acquire_file_lock(&sibling_lock_path(&extras_path()))
}

pub(crate) fn checkout_lock(checkout_dir: &Path) -> Result<ProcessLockGuard> {
    acquire_file_lock(&checkout_lock_path(checkout_dir))
}

pub const LOCK_VERSION: u32 = 1;

/// Parse a JSON document enforcing an object root and an explicit integer `version` field
/// (`CorruptPolicy::Refuse` forbids serde seq `[1]`/`[]` or missing-version `{}` coercions).
pub(crate) fn parse_versioned_json_object<T: serde::de::DeserializeOwned>(s: &str, path: &Path) -> Result<T> {
    let val: serde_json::Value = serde_json::from_str(s)?;
    let obj = val.as_object().ok_or_else(|| anyhow::anyhow!("{} must be a JSON object", path.display()))?;
    if !obj.get("version").is_some_and(|v| v.is_u64()) {
        anyhow::bail!("{} is missing an integer `version` field", path.display());
    }
    Ok(serde_json::from_value(val)?)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LockFile {
    pub version: u32,
    #[serde(default)]
    pub packages: BTreeMap<String, LockEntry>,
}

impl Default for LockFile {
    fn default() -> Self {
        Self { version: LOCK_VERSION, packages: BTreeMap::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LockEntry {
    pub url: String,
    pub commit: String,
    /// the constraint from init.lua this entry was locked for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// the branch the package follows (the declared one, else the default branch; lazy.nvim
    /// `lock.lua` records it too)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `sha256:<hex>` of the checkout's files when it was locked (Yazi `hash.rs`), verified by
    /// `restore` and at startup ([`problems`]); an older lock without one is accepted as is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// The lock file. Missing → empty. Unparseable or unsupported version → an error: every
/// `mare pkg` command stops without touching anything (Yazi `package.rs`; never silently empty
/// like lazy.nvim).
pub fn read_lock() -> Result<LockFile> {
    read_lock_at(&mare_shared::paths::lock_file())
}

fn read_lock_at(p: &Path) -> Result<LockFile> {
    match std::fs::read_to_string(p) {
        Ok(s) => {
            let lock: LockFile = parse_versioned_json_object(&s, p).map_err(|e| {
                anyhow::anyhow!(
                    "lock file {} is corrupt ({e}); nothing was changed — fix it, or delete it and run `mare pkg upgrade` to rebuild",
                    p.display()
                )
            })?;
            if lock.version != LOCK_VERSION {
                anyhow::bail!(
                    "lock file {} has unsupported version {} (expected {LOCK_VERSION}); nothing was changed — fix it, or delete it and run `mare pkg upgrade` to rebuild",
                    p.display(),
                    lock.version
                );
            }
            Ok(lock)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LockFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Atomic replace via [`mare_shared::paths::write_atomic`].
pub(crate) fn write_json_atomic<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        mare_shared::private::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(v)? + "\n";
    mare_shared::paths::write_atomic(p, json.as_bytes(), mare_shared::paths::WriteMode::Private)?;
    Ok(())
}

#[cfg(test)]
pub(crate) type BeforeLockCommitHook = Box<dyn FnOnce() -> Result<()> + Send>;

#[cfg(test)]
/// Test seam: runs inside `SharedLock::commit` right before writing `mare-lock.json`.
pub(crate) static BEFORE_LOCK_COMMIT: std::sync::Mutex<Option<BeforeLockCommitHook>> = std::sync::Mutex::new(None);

pub(crate) fn write_lock(l: &LockFile) -> Result<()> {
    write_json_atomic(&mare_shared::paths::lock_file(), l)
}

/// The lock shared by parallel workers: each finished package is merged into the on-disk lock
/// under a cross-process file lock as soon as it is done.
///
/// Lock order: always acquire `self.0` (in-process mutex) BEFORE [`lockfile_guard`] (cross-process
/// file lock) so concurrent `refresh_get` and `commit` calls cannot deadlock.
pub(crate) struct SharedLock(pub(crate) Mutex<LockFile>);

impl SharedLock {
    pub(crate) fn refresh_get(&self, name: &str) -> Result<Option<LockEntry>> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard()?;
        let disk = read_lock()?;
        let entry = disk.packages.get(name).cloned();
        *l = disk;
        Ok(entry)
    }

    pub(crate) fn commit(&self, name: &str, e: LockEntry) -> Result<()> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard()?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_LOCK_COMMIT.lock().unwrap_or_else(|e| e.into_inner()).take() {
            hook()?;
        }
        let mut disk = read_lock()?;
        if disk.packages.get(name) == Some(&e) {
            *l = disk;
            return Ok(());
        }
        disk.packages.insert(name.to_string(), e);
        write_lock(&disk).context("writing the lock file")?;
        *l = disk;
        Ok(())
    }

    pub(crate) fn prune_undeclared(&self, keep: &BTreeSet<String>) -> Result<()> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard()?;
        let mut disk = read_lock()?;
        let before = disk.packages.len();
        disk.packages.retain(|k, _| keep.contains(k));
        if disk.packages.len() != before || !lock_file_exists() {
            write_lock(&disk)?;
        }
        *l = disk;
        Ok(())
    }

    pub(crate) fn ensure_exists(&self) -> Result<()> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard()?;
        if !lock_file_exists() {
            let disk = read_lock()?;
            write_lock(&disk)?;
            *l = disk;
        }
        Ok(())
    }
}

pub(crate) fn lock_file_exists() -> bool {
    mare_shared::paths::lock_file().exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn lock_creates_private_parent_and_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("packages/.locks");
        let path = dir.join("checkout.lock");
        let _guard = acquire_file_lock(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(dir.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn read_lock_rejects_missing_or_unsupported_version() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mare-lock.json");

        // Missing file -> default v1
        assert_eq!(read_lock_at(&p).unwrap().version, LOCK_VERSION);

        // Missing version field or non-object payload -> rejected
        for bad in ["[1]", "[]", "{}", r#"{"packages":{}}"#] {
            std::fs::write(&p, bad).unwrap();
            assert!(read_lock_at(&p).is_err(), "expected {bad} to fail");
        }

        // Unsupported version -> rejected
        std::fs::write(&p, r#"{"version":99,"packages":{}}"#).unwrap();
        let err = read_lock_at(&p).unwrap_err();
        assert!(err.to_string().contains("unsupported version 99"), "{err}");

        // Valid v1 -> accepted
        write_json_atomic(&p, &LockFile::default()).unwrap();
        assert_eq!(read_lock_at(&p).unwrap().version, LOCK_VERSION);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
