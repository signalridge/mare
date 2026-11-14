//! The lock file (`mare-lock.json`): its entries, atomic reads and writes, the lock shared by
//! parallel workers.

use crate::*;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LockFile {
    #[serde(default = "lock_version")]
    pub version: u32,
    #[serde(default)]
    pub packages: BTreeMap<String, LockEntry>,
}

pub(crate) fn lock_version() -> u32 {
    1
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

/// The lock file. Missing → empty. Unparseable → an error: every `mare pkg` command stops
/// without touching anything (Yazi `package.rs`; never silently empty like lazy.nvim).
pub fn read_lock() -> Result<LockFile> {
    let p = mare_shared::paths::lock_file();
    match std::fs::read_to_string(&p) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| {
            anyhow::anyhow!(
                "lock file {} is corrupt ({e}); nothing was changed — fix it, or delete it and run `mare pkg upgrade` to rebuild",
                p.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LockFile { version: 1, ..Default::default() }),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Atomic replace via [`mare_shared::paths::write_atomic`].
pub(crate) fn write_json_atomic<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(v)? + "\n";
    mare_shared::paths::write_atomic(p, json.as_bytes(), None)?;
    Ok(())
}

pub(crate) fn write_lock(l: &LockFile) -> Result<()> {
    write_json_atomic(&mare_shared::paths::lock_file(), l)
}

/// The lock shared by parallel workers: each finished package is written at once.
pub(crate) struct SharedLock(pub(crate) Mutex<LockFile>);

impl SharedLock {
    pub(crate) fn get(&self, name: &str) -> Option<LockEntry> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).packages.get(name).cloned()
    }
    pub(crate) fn commit(&self, name: &str, e: LockEntry) -> Result<()> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if l.packages.get(name) == Some(&e) {
            return Ok(());
        }
        l.packages.insert(name.to_string(), e);
        write_lock(&l).context("writing the lock file")
    }
    pub(crate) fn into_inner(self) -> LockFile {
        self.0.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) fn lock_file_exists() -> bool {
    mare_shared::paths::lock_file().exists()
}
