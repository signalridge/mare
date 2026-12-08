//! The content hash of a checkout (Yazi `hash.rs`): taking it, locking it, verifying it.

use super::checkout::{WorktreeStatus, cached_worktree_status, short, status_cache_key};
use crate::*;

/// Every file under `dir` (symlinks not followed, `.git` skipped) as (`/`-separated relative
/// path, full path), sorted by the relative path.
pub(crate) fn walk_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = walkdir::WalkDir::new(dir)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .filter_map(std::result::Result::ok)
        .filter(|e| !e.file_type().is_dir())
        .map(|e| {
            let p = e.into_path();
            let rel = p.strip_prefix(dir).unwrap_or(&p);
            let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            (rel.join("/"), p)
        })
        .collect::<Vec<_>>();
    out.sort();
    out
}

/// `sha256:<hex>` over a checkout's files (paths and contents; a symlink by its target; `.git`
/// left out): what the lock records next to the commit.
pub fn content_hash(dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for (rel, p) in walk_files(dir) {
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&p)?;
            h.update(b"L\0");
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update(target.to_string_lossy().replace('\\', "/").as_bytes());
        } else {
            let bytes = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
            h.update(b"F\0");
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
        h.update(b"\0");
    }
    Ok(format!("sha256:{}", hex::encode(h.finalize())))
}

/// Nothing in the checkout differs from its HEAD per git: no edits, no untracked or ignored
/// files (a hash taken then is the commit's content).
fn pristine(o: &PkgOptions, dir: &Path) -> bool {
    cached_worktree_status(o, dir).is_clean()
}

/// The hash to lock for a checkout at `commit`: taken when the checkout is pristine (and then it
/// must match the previous entry's hash for the same commit — never silently re-locked);
/// otherwise the previous entry's hash for the same commit is kept (none for a new commit).
pub(crate) fn lock_hash(o: &PkgOptions, dir: &Path, commit: &str, prev: Option<&LockEntry>) -> Result<Option<String>> {
    let prev = prev.filter(|e| e.commit == commit).and_then(|e| e.hash.clone());
    if !pristine(o, dir) {
        return Ok(prev);
    }
    let have = content_hash(dir)?;
    if let Some(want) = prev
        && want != have
    {
        bail!(
            "content hash mismatch at the locked commit {} (lock {want}, checkout {have}): its files differ from what was locked — delete {} and run `mare plugin sync` to reinstall",
            short(commit),
            dir.display()
        );
    }
    Ok(Some(have))
}

#[derive(Clone)]
pub(crate) enum HashCheck {
    /// matches, or there's no hash to compare (an older lock)
    Ok,
    /// not comparable: local edits / untracked files / another commit checked out
    Skipped(String),
    Mismatch(String),
}

#[derive(Default)]
struct IntegrityCacheInner {
    heads: BTreeMap<PathBuf, Option<String>>,
    hashes: BTreeMap<(PathBuf, String, String), HashCheck>,
    statuses: BTreeMap<PathBuf, WorktreeStatus>,
}

/// Scoped cache reusing checkout `HEAD`, `worktree_status`, and content-hash integrity checks
/// within a single startup, reload, or multi-phase package operation. Invalidated automatically
/// whenever `mare_plugin_manager` mutates a checkout.
#[derive(Clone, Default)]
pub struct IntegrityCache(std::sync::Arc<std::sync::Mutex<IntegrityCacheInner>>);

impl IntegrityCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get_head(&self, key: &Path) -> Option<Option<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).heads.get(key).cloned()
    }

    pub(crate) fn set_head(&self, key: PathBuf, value: Option<String>) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).heads.insert(key, value);
    }

    pub(crate) fn get_hash(&self, key: &(PathBuf, String, String)) -> Option<HashCheck> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).hashes.get(key).cloned()
    }

    pub(crate) fn set_hash(&self, key: (PathBuf, String, String), result: HashCheck) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).hashes.insert(key, result);
    }

    pub(crate) fn get_status(&self, key: &Path) -> Option<WorktreeStatus> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).statuses.get(key).cloned()
    }

    pub(crate) fn set_status(&self, key: PathBuf, result: WorktreeStatus) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).statuses.insert(key, result);
    }

    pub fn invalidate_checkout(&self, dir: &Path) {
        let key = crate::lock::checkout_identity_key(dir);
        let status_key = status_cache_key(dir);
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.heads.remove(&key);
        inner.heads.remove(&status_key);
        inner.statuses.remove(&key);
        inner.statuses.remove(&status_key);
        inner.hashes.retain(|(d, _, _), _| d != &key);
    }
}

thread_local! {
    static INTEGRITY_CACHE: std::cell::RefCell<Option<IntegrityCache>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` on this thread reusing `HEAD`, `worktree_status`, and content-hash integrity checks stored in `cache`.
pub fn with_integrity_cache<R>(cache: &IntegrityCache, f: impl FnOnce() -> R) -> R {
    let prev = INTEGRITY_CACHE.with(|c| c.replace(Some(cache.clone())));
    struct Restore(Option<IntegrityCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            INTEGRITY_CACHE.with(|c| *c.borrow_mut() = prev);
        }
    }
    let _restore = Restore(prev);
    f()
}

pub(crate) fn current_integrity_cache() -> Option<IntegrityCache> {
    INTEGRITY_CACHE.with(|c| c.borrow().clone())
}

/// Run `f` inside the active thread-local [`IntegrityCache`], or create a scoped one for `f`.
pub fn ensure_integrity_cache<R>(f: impl FnOnce() -> R) -> R {
    if current_integrity_cache().is_some() {
        f()
    } else {
        let cache = IntegrityCache::new();
        with_integrity_cache(&cache, f)
    }
}

pub(crate) fn invalidate_checkout(dir: &Path) {
    if let Some(cache) = current_integrity_cache() {
        cache.invalidate_checkout(dir);
    }
}

#[cfg(any(test, feature = "test-support"))]
static VERIFY_HASH_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number of actual `verify_hash` content-hash computations performed in this process.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn verify_hash_call_count() -> u64 {
    VERIFY_HASH_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

fn compute_verify_hash(o: &PkgOptions, dir: &Path, e: &LockEntry, want: &str) -> HashCheck {
    #[cfg(any(test, feature = "test-support"))]
    VERIFY_HASH_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let have = match content_hash(dir) {
        Ok(h) => h,
        Err(err) => return HashCheck::Mismatch(format!("content hash not computed: {err:#}")),
    };
    if have == want {
        return HashCheck::Ok;
    }
    if super::checkout::cached_head(o, dir).as_deref() != Some(e.commit.as_str()) {
        return HashCheck::Skipped("not at the locked commit".into());
    }
    if !pristine(o, dir) {
        return HashCheck::Skipped("local changes or untracked files".into());
    }
    HashCheck::Mismatch(format!(
        "content hash mismatch at the locked commit {} (lock {want}, checkout {have}): its files differ from what was locked — delete {} and run `mare plugin sync` to reinstall",
        short(&e.commit),
        dir.display()
    ))
}

pub(crate) fn verify_hash(o: &PkgOptions, dir: &Path, e: &LockEntry) -> HashCheck {
    let Some(want) = &e.hash else { return HashCheck::Ok };
    if let Some(cache) = current_integrity_cache() {
        let key = (crate::lock::checkout_identity_key(dir), e.commit.clone(), want.clone());
        if let Some(cached) = cache.get_hash(&key) {
            return cached;
        }
        let result = compute_verify_hash(o, dir, e, want);
        cache.set_hash(key, result.clone());
        return result;
    }
    compute_verify_hash(o, dir, e, want)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_includes_symlinks_and_verify_hash_skips_mismatched_head() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", dir.path().join("link.txt")).unwrap();
        let h1 = content_hash(dir.path()).unwrap();
        assert!(h1.starts_with("sha256:"));

        #[cfg(unix)]
        {
            std::fs::remove_file(dir.path().join("link.txt")).unwrap();
            std::os::unix::fs::symlink("other.txt", dir.path().join("link.txt")).unwrap();
            let h2 = content_hash(dir.path()).unwrap();
            assert_ne!(h1, h2, "changing symlink target must change content hash");
        }

        // verify_hash returns Skipped when directory HEAD does not match locked commit.
        let o = PkgOptions::from_config(&serde_json::json!({}));
        let entry = LockEntry {
            url: "https://example.com/a/b.git".into(),
            commit: "0000000000000000000000000000000000000000".into(),
            rev: None,
            branch: None,
            hash: Some("sha256:deadbeef".into()),
        };
        assert!(matches!(verify_hash(&o, dir.path(), &entry), HashCheck::Skipped(_)));

        // Unreadable file inside checkout triggers content_hash Err -> HashCheck::Mismatch.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret = dir.path().join("unreadable.txt");
            std::fs::write(&secret, "x").unwrap();
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
            let res = verify_hash(&o, dir.path(), &entry);
            let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600));
            if unsafe { libc::geteuid() } != 0 {
                assert!(matches!(res, HashCheck::Mismatch(_)));
            }
        }
    }

    #[test]
    fn walk_files_skips_git_and_symlink_cycles_and_sorts_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("z/sub")).unwrap();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join("z/sub/file.lua"), "return 1\n").unwrap();
        std::fs::write(root.join("a/init.lua"), "return 2\n").unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join(".git/objects/obj"), "ignored\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root, root.join("loop_dir")).unwrap();

        let rels: Vec<String> = walk_files(root).into_iter().map(|(rel, _)| rel).collect();
        #[cfg(unix)]
        assert_eq!(rels, vec!["a/init.lua", "loop_dir", "z/sub/file.lua"]);
        #[cfg(not(unix))]
        assert_eq!(rels, vec!["a/init.lua", "z/sub/file.lua"]);

        let h_before = content_hash(root).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
        assert_eq!(content_hash(root).unwrap(), h_before, ".git changes must not affect content hash");
        assert!(walk_files(&root.join("does-not-exist")).is_empty());
    }
}
