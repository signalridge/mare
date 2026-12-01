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

pub(crate) fn checkout_lock_path(checkout_dir: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = checkout_identity_key(checkout_dir);
    let hex = hex::encode(Sha256::digest(key.to_string_lossy().as_bytes()));
    mare_shared::paths::packages_dir().join(".locks").join(format!("{hex}.lock"))
}

#[cfg(test)]
static TEST_CASE_INSENSITIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) struct CaseInsensitiveOverrideGuard(bool);

#[cfg(test)]
impl Drop for CaseInsensitiveOverrideGuard {
    fn drop(&mut self) {
        TEST_CASE_INSENSITIVE.store(self.0, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) fn set_case_insensitive_for_test(enabled: bool) -> CaseInsensitiveOverrideGuard {
    let prev = TEST_CASE_INSENSITIVE.swap(enabled, std::sync::atomic::Ordering::SeqCst);
    CaseInsensitiveOverrideGuard(prev)
}

fn deepest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.is_dir() {
            return Some(p.to_path_buf());
        }
        cur = p.parent().filter(|parent| !parent.as_os_str().is_empty());
    }
    None
}

fn probe_case_insensitive_dir(dir: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Ok(c_path) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) {
            let val = unsafe { libc::pathconf(c_path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
            if val == 0 {
                return true;
            }
            if val > 0 {
                return false;
            }
        }
    }
    // Check an existing child entry whose name contains ASCII letters before touching disk.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten().take(32) {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !name_str.bytes().any(|b| b.is_ascii_alphabetic()) {
                continue;
            }
            let flipped: String = name_str
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() {
                        c.to_ascii_uppercase()
                    } else if c.is_ascii_uppercase() {
                        c.to_ascii_lowercase()
                    } else {
                        c
                    }
                })
                .collect();
            if flipped != name_str {
                return same_fs_entry(&entry.path(), &dir.join(flipped));
            }
        }
    }
    // Fallback probe if directory has no ASCII-alphabetic entries yet.
    static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lower = dir.join(format!(".mare-case-probe-{}-{seq}", std::process::id()));
    let upper = dir.join(format!(".MARE-CASE-PROBE-{}-{seq}", std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&lower) {
        Ok(_) => {
            let insensitive = same_fs_entry(&lower, &upper);
            let _ = std::fs::remove_file(&lower);
            insensitive
        }
        Err(_) => cfg!(any(windows, target_os = "macos")),
    }
}

pub(crate) fn is_case_insensitive_path(path: &Path) -> bool {
    #[cfg(test)]
    if TEST_CASE_INSENSITIVE.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    let Some(existing) = deepest_existing_dir(path) else {
        return cfg!(any(windows, target_os = "macos"));
    };
    let canon = mare_shared::paths::resolve_path(&existing).map(|r| r.physical).unwrap_or(existing);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BTreeMap<PathBuf, bool>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    if let Some(&cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&canon) {
        return cached;
    }
    let detected = probe_case_insensitive_dir(&canon);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.clear();
    }
    guard.insert(canon, detected);
    detected
}

pub(crate) fn same_fs_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
            return false;
        };
        (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            GetFileInformationByHandle,
        };
        let open_id = |p: &Path| -> Option<(u32, u32, u32)> {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(p)
                .ok()?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).ok()? };
            Some((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
        };
        matches!((open_id(a), open_id(b)), (Some(ia), Some(ib)) if ia == ib)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        false
    }
}

fn identity_key_for(path: &Path, case_root: &Path) -> PathBuf {
    let resolved = mare_shared::paths::resolve_path(path)
        .map(|r| r.physical)
        .unwrap_or_else(|_| mare_shared::paths::lexical(path));
    if is_case_insensitive_path(case_root) {
        let s = resolved.to_string_lossy();
        let folded = if cfg!(windows) { s.replace('\\', "/").to_lowercase() } else { s.to_lowercase() };
        PathBuf::from(folded)
    } else {
        resolved
    }
}

/// Consistent filesystem-identity key for a checkout directory without lowercasing remote URLs.
pub(crate) fn checkout_identity_key(checkout_dir: &Path) -> PathBuf {
    let root = mare_shared::paths::packages_dir();
    let case_root = if checkout_dir.starts_with(&root) { &root } else { checkout_dir };
    identity_key_for(checkout_dir, case_root)
}

/// Consistent filesystem-identity key for a lockfile path.
pub(crate) fn lockfile_identity_key(lockfile: &Path) -> PathBuf {
    identity_key_for(lockfile, lockfile)
}

pub(crate) fn same_checkout_dir(a: &Path, b: &Path) -> bool {
    checkout_identity_key(a) == checkout_identity_key(b) || (a.exists() && b.exists() && same_fs_entry(a, b))
}

pub(crate) fn checkout_contains(parent: &Path, child: &Path) -> bool {
    checkout_identity_key(child).starts_with(checkout_identity_key(parent))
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

pub(crate) fn lockfile_guard(path: &Path) -> Result<ProcessLockGuard> {
    acquire_file_lock(&mare_shared::paths::sibling_lock_path(path))
}

pub(crate) fn checkout_lock(checkout_dir: &Path) -> Result<ProcessLockGuard> {
    acquire_file_lock(&checkout_lock_path(checkout_dir))
}

fn sha256_hex(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()))
}

fn checkout_reference_dir(checkout_dir: &Path) -> PathBuf {
    checkout_lock_path(checkout_dir).with_extension("refs")
}

fn legacy_checkout_reference_dir(checkout_dir: &Path) -> PathBuf {
    mare_shared::paths::packages_dir().join(".locks").join(format!("{}.refs", sha256_hex(checkout_dir)))
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
}

/// Canonical `.refs` directory plus known pre-upgrade raw-path `.refs` directories that may
/// hold references written before volume-aware identity normalization.
pub(crate) fn checkout_reference_dirs(checkout_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    push_unique_path(&mut dirs, checkout_reference_dir(checkout_dir));
    push_unique_path(&mut dirs, legacy_checkout_reference_dir(checkout_dir));
    if checkout_dir.exists()
        && let Ok(canon) = dunce::canonicalize(checkout_dir)
    {
        push_unique_path(&mut dirs, legacy_checkout_reference_dir(&canon));
        let pkg_root = mare_shared::paths::packages_dir();
        if let Ok(canon_root) = dunce::canonicalize(&pkg_root)
            && let Ok(rel) = canon.strip_prefix(&canon_root)
        {
            push_unique_path(&mut dirs, legacy_checkout_reference_dir(&pkg_root.join(rel)));
        }
    }
    dirs
}

#[cfg(test)]
pub(crate) type BeforeFallbackRefLockHook = Box<dyn FnMut(&Path) + Send>;

#[cfg(test)]
pub(crate) static BEFORE_FALLBACK_REF_LOCK: std::sync::Mutex<Option<BeforeFallbackRefLockHook>> =
    std::sync::Mutex::new(None);

fn fallback_ref_dirs(known: &[PathBuf]) -> Vec<PathBuf> {
    let locks_dir = mare_shared::paths::packages_dir().join(".locks");
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&locks_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && path.extension().is_some_and(|ext| ext == "refs")
            && !known.contains(&path)
        {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn read_lock_cached<'a>(
    lockfile: &Path,
    cache: &'a mut std::collections::HashMap<PathBuf, Option<LockFile>>,
) -> Option<&'a LockFile> {
    let key = lockfile_identity_key(lockfile);
    if !cache.contains_key(&key) {
        let loaded = match std::fs::metadata(lockfile) {
            Ok(meta) if meta.is_file() => read_lock_at(lockfile).ok(),
            _ => None,
        };
        cache.insert(key.clone(), loaded);
    }
    cache.get(&key).and_then(Option::as_ref)
}

fn is_canonical_ref_dir_for_other_checkout(other_dir: &Path, lock: &LockFile, target_checkout: &Path) -> bool {
    lock.packages.values().any(|entry| {
        let entry_dir = checkout_dir(&entry.url);
        !same_checkout_dir(&entry_dir, target_checkout) && checkout_reference_dir(&entry_dir) == other_dir
    })
}

pub(crate) const CHECKOUT_REFERENCE_VERSION: u32 = 1;

pub(crate) fn is_valid_commit_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn checkout_reference_file(checkout_dir: &Path, lockfile: &Path) -> PathBuf {
    checkout_reference_dir(checkout_dir).join(sha256_hex(&lockfile_identity_key(lockfile)))
}

fn checkout_reference_file_names(lockfile: &Path) -> Vec<String> {
    let mut names = vec![sha256_hex(&lockfile_identity_key(lockfile))];
    let raw = sha256_hex(lockfile);
    if !names.contains(&raw) {
        names.push(raw);
    }
    if let Ok(canon) = dunce::canonicalize(lockfile) {
        let canon_hex = sha256_hex(&canon);
        if !names.contains(&canon_hex) {
            names.push(canon_hex);
        }
    }
    names
}

/// Non-blocking cross-checkout lock probe for `.locks/*.refs` directories so fallback cleanup
/// skips directories actively held by another process without risking ABBA deadlocks.
fn try_checkout_lock_for_refs(refs_dir: &Path) -> Option<ProcessLockGuard> {
    let lock_path = refs_dir.with_extension("lock");
    let f = mare_shared::private::open(
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false),
        &lock_path,
    )
    .ok()?;
    match f.try_lock() {
        Ok(()) => Some(ProcessLockGuard(Some(f))),
        Err(std::fs::TryLockError::WouldBlock) | Err(_) => None,
    }
}

fn read_checkout_ref_lockfile(path: &Path) -> Option<PathBuf> {
    let data = std::fs::read_to_string(path).ok()?;
    let record = parse_versioned_json_object::<serde_json::Value>(&data, path).ok()?;
    if record["version"].as_u64() != Some(u64::from(CHECKOUT_REFERENCE_VERSION)) {
        return None;
    }
    record.get("lockfile").and_then(serde_json::Value::as_str).map(PathBuf::from)
}

fn has_known_checkout_ref(checkout_dir: &Path, names: &[String], own_key: &Path) -> bool {
    for refs in checkout_reference_dirs(checkout_dir) {
        if names.iter().any(|name| refs.join(name).is_file()) {
            return true;
        }
        if let Ok(entries) = std::fs::read_dir(&refs)
            && entries
                .flatten()
                .filter_map(|e| read_checkout_ref_lockfile(&e.path()))
                .any(|rec| lockfile_identity_key(&rec) == own_key)
        {
            return true;
        }
    }
    false
}

/// Record the lock file using this checkout while the caller holds its checkout lock.
pub(crate) fn register_checkout_reference(checkout_dir: &Path, lockfile: &Path) -> Result<()> {
    let path = checkout_reference_file(checkout_dir, lockfile);
    write_json_atomic(&path, &serde_json::json!({ "version": CHECKOUT_REFERENCE_VERSION, "lockfile": lockfile }))
}

/// Remove a single scope's checkout reference file while holding the checkout lock.
pub(crate) fn unregister_checkout_reference(checkout: &Path, lockfile: &Path) {
    let names = checkout_reference_file_names(lockfile);
    let own_key = lockfile_identity_key(lockfile);
    let known = checkout_reference_dirs(checkout);
    for refs in &known {
        for name in &names {
            let _ = std::fs::remove_file(refs.join(name));
        }
        // Also remove legacy files whose recorded `lockfile` resolves to `own_key` under another alias.
        if let Ok(entries) = std::fs::read_dir(refs) {
            for entry in entries.flatten() {
                let path = entry.path();
                if read_checkout_ref_lockfile(&path).is_some_and(|rec| lockfile_identity_key(&rec) == own_key) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let _ = std::fs::remove_dir(refs);
    }
    // Check fallback `.locks/*.refs` dirs for any historical pre-upgrade raw alias of `checkout`.
    for other in fallback_ref_dirs(&known) {
        #[cfg(test)]
        if let Some(hook) = BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            hook(&other);
        }
        let Some(_other_lock) = try_checkout_lock_for_refs(&other) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&other) else {
            continue;
        };
        let mut lock_cache = std::collections::HashMap::new();
        let mut canonical_for_other = false;
        let mut to_remove = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(rec_path) = read_checkout_ref_lockfile(&path) else {
                continue;
            };
            let Some(lock) = read_lock_cached(&rec_path, &mut lock_cache) else {
                continue;
            };
            if is_canonical_ref_dir_for_other_checkout(&other, lock, checkout) {
                canonical_for_other = true;
                break;
            }
            if lockfile_identity_key(&rec_path) != own_key {
                continue;
            }
            let collides_with_other_legacy = lock.packages.values().any(|entry| {
                let entry_dir = checkout_dir(&entry.url);
                !same_checkout_dir(&entry_dir, checkout)
                    && checkout_reference_dir(&entry_dir) != other
                    && !has_known_checkout_ref(&entry_dir, &names, &own_key)
            });
            if !collides_with_other_legacy {
                to_remove.push(path);
            }
        }
        if !canonical_for_other {
            for path in to_remove {
                let _ = std::fs::remove_file(&path);
            }
            let _ = std::fs::remove_dir(&other);
        }
    }
}

/// Re-check the lockfile under lock ordering (`checkout_lock` -> `lockfile_guard`) before removing
/// a scope's checkout reference so concurrent installs/updates are never unregistered.
pub(crate) fn unregister_checkout_reference_if_unused(checkout: &Path, lockfile: &Path) -> Result<()> {
    let _pkg_lock = checkout_lock(checkout)?;
    let _guard = lockfile_guard(lockfile)?;
    let disk = read_lock_at(lockfile)?;
    let still_used = disk.packages.values().any(|entry| same_checkout_dir(&checkout_dir(&entry.url), checkout));
    if !still_used {
        unregister_checkout_reference(checkout, lockfile);
    }
    Ok(())
}

/// Remove all checkout reference records when a checkout is deleted, including any pre-delete
/// directory-alias snapshot and fallback historical legacy `.refs` entries.
pub(crate) fn remove_all_checkout_references_with(checkout: &Path, pre_delete_dirs: &[PathBuf]) {
    let mut known = checkout_reference_dirs(checkout);
    for dir in pre_delete_dirs {
        push_unique_path(&mut known, dir.clone());
    }
    for refs in &known {
        let _ = std::fs::remove_dir_all(refs);
    }
    for other in fallback_ref_dirs(&known) {
        #[cfg(test)]
        if let Some(hook) = BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            hook(&other);
        }
        let Some(_other_lock) = try_checkout_lock_for_refs(&other) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&other) else {
            continue;
        };
        let mut lock_cache = std::collections::HashMap::new();
        let mut canonical_for_other = false;
        let mut to_remove = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(rec_path) = read_checkout_ref_lockfile(&path) else {
                continue;
            };
            match std::fs::metadata(&rec_path) {
                Ok(meta) if meta.is_file() => {
                    if let Some(lock) = read_lock_cached(&rec_path, &mut lock_cache) {
                        if is_canonical_ref_dir_for_other_checkout(&other, lock, checkout) {
                            canonical_for_other = true;
                            break;
                        }
                        if !lock.packages.values().any(|e| !same_checkout_dir(&checkout_dir(&e.url), checkout)) {
                            to_remove.push(path);
                        }
                    }
                }
                Ok(_) => to_remove.push(path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => to_remove.push(path),
                Err(_) => {}
            }
        }
        if !canonical_for_other {
            for path in to_remove {
                let _ = std::fs::remove_file(&path);
            }
            let _ = std::fs::remove_dir(&other);
        }
    }
}

/// A checkout referenced by another scope's lock cannot be removed by this scope.
/// When `prune_stale` is true (caller holds `checkout_lock`), confirmed-missing lockfiles or
/// lockfiles that no longer reference `checkout` have their `.refs` entry removed.
pub(crate) fn other_scope_reference(
    checkout: &Path,
    own_lockfile: &Path,
    desired_commit: Option<&str>,
    prune_stale: bool,
) -> Result<Option<PathBuf>> {
    let own_key = lockfile_identity_key(own_lockfile);
    let known = checkout_reference_dirs(checkout);
    for refs in &known {
        let entries = match std::fs::read_dir(refs) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("reading {}", refs.display())),
        };
        for entry in entries {
            let path = entry?.path();
            let data = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let record: serde_json::Value = parse_versioned_json_object(&data, &path)?;
            if record["version"].as_u64() != Some(u64::from(CHECKOUT_REFERENCE_VERSION)) {
                bail!("{} has an unsupported checkout reference version", path.display());
            }
            let lockfile = record
                .get("lockfile")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .with_context(|| format!("{} has no lockfile", path.display()))?;
            if lockfile_identity_key(&lockfile) == own_key {
                continue;
            }
            match std::fs::metadata(&lockfile) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    if prune_stale {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if prune_stale {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                Err(err) => return Err(err).with_context(|| format!("checking {}", lockfile.display())),
            }
            let lock = read_lock_at(&lockfile)?;
            let matching: Vec<_> =
                lock.packages.values().filter(|entry| same_checkout_dir(&checkout_dir(&entry.url), checkout)).collect();
            if matching.is_empty() {
                if prune_stale {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if matching.iter().any(|entry| desired_commit.is_none_or(|commit| entry.commit != commit)) {
                return Ok(Some(lockfile));
            }
        }
        if prune_stale {
            let _ = std::fs::remove_dir(refs);
        }
    }

    // Fallback scan across other `.locks/*.refs` directories to catch pre-upgrade legacy aliases
    // written under arbitrary historical raw paths before volume-aware identity normalization.
    // Always read-only: fallback directories belong to arbitrary checkouts whose `checkout_lock`
    // is not held here.
    let mut lock_cache = std::collections::HashMap::new();
    for other in fallback_ref_dirs(&known) {
        let Ok(entries) = std::fs::read_dir(&other) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(lockfile) = read_checkout_ref_lockfile(&path) else {
                continue;
            };
            if !std::fs::metadata(&lockfile).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let Some(lock) = read_lock_cached(&lockfile, &mut lock_cache) else {
                continue;
            };
            if is_canonical_ref_dir_for_other_checkout(&other, lock, checkout) {
                break;
            }
            if lockfile_identity_key(&lockfile) == own_key {
                continue;
            }
            let matching: Vec<_> =
                lock.packages.values().filter(|entry| same_checkout_dir(&checkout_dir(&entry.url), checkout)).collect();
            if matching.is_empty() {
                continue;
            }
            if matching.iter().any(|entry| desired_commit.is_none_or(|commit| entry.commit != commit)) {
                return Ok(Some(lockfile));
            }
        }
    }
    Ok(None)
}

pub const LOCK_VERSION: u32 = 1;

/// Parse a JSON document enforcing an object root and an explicit integer `version` field
/// (`CorruptPolicy::Refuse` forbids serde seq `[1]`/`[]` or missing-version `{}` coercions).
pub(crate) fn parse_versioned_json_object<T: serde::de::DeserializeOwned>(s: &str, path: &Path) -> Result<T> {
    let val: serde_json::Value = serde_json::from_str(mare_shared::strip_utf8_bom(s))?;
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
/// `mare plugin` command stops without touching anything (Yazi `package.rs`; never silently empty
/// like lazy.nvim).
/// Carry the trusted project location with the effective configuration used by package operations.
pub const PROJECT_SCOPE_KEY: &str = "__plugin_project_dir";

pub fn set_project_scope(cfg: &mut serde_json::Value, cwd: &Path, trusted: bool) {
    let Some(root) = cfg.as_object_mut() else { return };
    root.remove(PROJECT_SCOPE_KEY);
    if !trusted {
        return;
    }
    if let Some(dir) = mare_shared::project::resource_root(cwd).mare_dir()
        && (dir.join("init.lua").is_file() || dir.join("plugins.json").is_file())
    {
        root.insert(PROJECT_SCOPE_KEY.into(), dir.to_string_lossy().into_owned().into());
    }
}

pub fn lock_path(cfg: &serde_json::Value) -> PathBuf {
    cfg.get(PROJECT_SCOPE_KEY)
        .and_then(serde_json::Value::as_str)
        .map(|dir| PathBuf::from(dir).join("mare-lock.json"))
        .unwrap_or_else(mare_shared::paths::lock_file)
}

pub fn read_lock(cfg: &serde_json::Value) -> Result<LockFile> {
    read_lock_at(&lock_path(cfg))
}

pub(crate) fn spec_lock_path(cfg: &serde_json::Value, spec: &PackageSpec) -> PathBuf {
    if spec.project_lock { lock_path(cfg) } else { mare_shared::paths::lock_file() }
}

pub(crate) fn read_spec_lock(cfg: &serde_json::Value, spec: &PackageSpec) -> Result<LockFile> {
    read_lock_at(&spec_lock_path(cfg, spec))
}

pub(crate) fn read_lock_at(p: &Path) -> Result<LockFile> {
    match std::fs::read_to_string(p) {
        Ok(s) => {
            let lock: LockFile = parse_versioned_json_object(&s, p).map_err(|e| {
                anyhow::anyhow!(
                    "lock file {} is corrupt ({e}); nothing was changed — fix it, or delete it and run `mare plugin update` to rebuild",
                    p.display()
                )
            })?;
            if lock.version != LOCK_VERSION {
                anyhow::bail!(
                    "lock file {} has unsupported version {} (expected {LOCK_VERSION}); nothing was changed — fix it, or delete it and run `mare plugin update` to rebuild",
                    p.display(),
                    lock.version
                );
            }
            for (name, entry) in &lock.packages {
                if !is_valid_commit_sha(&entry.commit) {
                    anyhow::bail!(
                        "lock file {} has invalid commit for {name} (expected 40 or 64 hex chars); nothing was changed — fix it, or delete it and run `mare plugin update` to rebuild",
                        p.display()
                    );
                }
                if source::has_url_credentials(&entry.url) {
                    anyhow::bail!(
                        "lock file {} contains URL credentials for {name}; remove credentials from the lock file and run `mare plugin update`",
                        p.display()
                    );
                }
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

pub(crate) fn write_lock(path: &Path, l: &LockFile) -> Result<()> {
    write_json_atomic(path, l)
}

/// The lock shared by parallel workers: each finished package is merged into the on-disk lock
/// under a cross-process file lock as soon as it is done.
///
/// Lock order: always acquire `self.0` (in-process mutex) BEFORE [`lockfile_guard`] (cross-process
/// file lock) so concurrent `refresh_get` and `commit` calls cannot deadlock.
pub(crate) struct SharedLock {
    data: Mutex<LockFile>,
    path: PathBuf,
}

impl SharedLock {
    pub(crate) fn new(cfg: &serde_json::Value) -> Result<Self> {
        let path = lock_path(cfg);
        Ok(Self { data: Mutex::new(read_lock_at(&path)?), path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn refresh_get(&self, name: &str) -> Result<Option<LockEntry>> {
        let mut l = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard(&self.path)?;
        let disk = read_lock_at(&self.path)?;
        let entry = disk.packages.get(name).cloned();
        *l = disk;
        Ok(entry)
    }

    pub(crate) fn commit(&self, name: &str, e: LockEntry) -> Result<()> {
        let mut l = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard(&self.path)?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_LOCK_COMMIT.lock().unwrap_or_else(|e| e.into_inner()).take() {
            hook()?;
        }
        let mut disk = read_lock_at(&self.path)?;
        if disk.packages.get(name) == Some(&e) {
            *l = disk;
            return Ok(());
        }
        disk.packages.insert(name.to_string(), e);
        write_lock(&self.path, &disk).context("writing the lock file")?;
        *l = disk;
        Ok(())
    }

    pub(crate) fn prune_undeclared(&self, keep: &BTreeSet<String>) -> Result<Vec<PathBuf>> {
        let mut l = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard(&self.path)?;
        let mut disk = read_lock_at(&self.path)?;
        let before = disk.packages.len();
        let mut removed_checkouts = Vec::new();
        let mut retained = BTreeMap::new();
        for (k, v) in disk.packages {
            if keep.contains(&k) {
                retained.insert(k, v);
            } else {
                removed_checkouts.push(checkout_dir(&v.url));
            }
        }
        disk.packages = retained;
        let active_checkouts: BTreeSet<PathBuf> =
            disk.packages.values().map(|e| checkout_identity_key(&checkout_dir(&e.url))).collect();
        removed_checkouts.retain(|d| !active_checkouts.contains(&checkout_identity_key(d)));
        let mut seen_keys = BTreeSet::new();
        removed_checkouts.retain(|d| seen_keys.insert(checkout_identity_key(d)));
        if disk.packages.len() != before || !self.path.exists() {
            write_lock(&self.path, &disk)?;
        }
        *l = disk;
        Ok(removed_checkouts)
    }

    pub(crate) fn ensure_exists(&self) -> Result<()> {
        let mut l = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lockfile_guard(&self.path)?;
        if !self.path.exists() {
            let disk = read_lock_at(&self.path)?;
            write_lock(&self.path, &disk)?;
            *l = disk;
        }
        Ok(())
    }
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
