//! Update: move packages to the newest allowed revision, with cross-process locking and
//! automatic rollback on failure.

use super::runner::{failures, run_each};
use crate::effective::health::blocked;
use crate::effective::specs::validate_checkout_constraints;
use crate::lock::{
    SharedLock, acquire_file_lock, checkout_lock, lock_path, register_checkout_reference, spec_lock_path,
    write_json_atomic,
};
use crate::repo::checkout::{
    PreCheckout, branch_of, checkout, ensure_clone, ensure_other_scopes_allow, new_commits, remote_error, resolve,
    short, stop_if_cancelled, worktree_status,
};
use crate::repo::hash::lock_hash;
use crate::*;

/// Fetch and move every (or the named) package to its newest allowed revision; the new commits
/// are listed (update log). Any failure rolls the package's checkout back to its pre-update
/// state without updating `mare-lock.json`.
pub fn update(cfg: &serde_json::Value, only: Option<&str>, stash: bool, log: Log) -> Result<()> {
    if mare_shared::env::is_offline_env() {
        bail!("offline mode is active (MARE_OFFLINE); cannot update plugins");
    }
    let o = PkgOptions::from_config(cfg);
    let specs = specs(cfg);
    validate_checkout_constraints(&specs)?;
    let lock = SharedLock::new(cfg)?;
    let user_lock = SharedLock::new(&serde_json::json!({}))?;
    let todo: Vec<PackageSpec> =
        specs.into_iter().filter(|s| only.is_none_or(|n| n == s.name) && s.dir.is_none()).collect();
    if let Some(n) = only
        && todo.is_empty()
    {
        bail!("no installed package named {n} (local directories aren't updated)");
    }
    let results = run_each(&o, &todo, log, |s, log| {
        update_one(&o, s, if s.project_lock { &lock } else { &user_lock }, stash, log)
    });
    if todo.iter().any(|s| s.project_lock) {
        lock.ensure_exists()?;
    }
    if todo.iter().any(|s| !s.project_lock) {
        user_lock.ensure_exists()?;
    }
    failures(results)
}

fn update_one(o: &PkgOptions, s: &PackageSpec, lock: &SharedLock, stash: bool, log: Log) -> Result<()> {
    stop_if_cancelled()?;
    let target_dir = checkout_dir(&s.url);
    let _pkg_lock = checkout_lock(&target_dir)?;
    let locked = lock.refresh_get(&s.name)?;
    let lock_url = source::strip_url_credentials(&s.url);
    if s.exact_pin() && locked.as_ref().is_some_and(|e| e.url == lock_url) {
        log("  ⎿ pinned (commit / rev = \"=…\" / pin = true): skipped".into());
        return Ok(());
    }
    let pre = PreCheckout::capture(o, target_dir);
    let res = (|| -> Result<()> {
        let (dir, _changed) = ensure_clone(o, s, log)?;
        let state = worktree_status(o, &dir);
        if let Some(err) = &state.error {
            bail!("cannot inspect local changes in {}: {err}", dir.display());
        }
        if state.has_changes() && !stash {
            bail!("{} has local changes or untracked files; update refused (use --stash)", dir.display());
        }
        o.git(Some(&dir), &["fetch", "--quiet", "--tags", "--", "origin"]).map_err(|e| remote_error(e, &s.url))?;
        let target = resolve(o, &dir, &s.target)?;
        ensure_other_scopes_allow(o, s, &dir, lock.path(), &target)?;
        if state.has_changes() {
            o.git(Some(&dir), &["stash", "push", "--include-untracked", "--message", "mare plugin update"])
                .context("stashing local changes before update")?;
            crate::repo::hash::invalidate_checkout(&dir);
            let after = worktree_status(o, &dir);
            if after.has_changes() {
                bail!("{} still has local changes after stashing; update refused", dir.display());
            }
            log("  ⎿ local changes saved in git stash".into());
        }
        let old = locked.as_ref().filter(|e| e.url == lock_url).map(|e| e.commit.clone());
        let commit = match checkout(o, &dir, &target, s.submodules) {
            Ok(c) => c,
            Err(e) => {
                stop_if_cancelled()?;
                bail!("{e:#} (resolve the local changes, then update again)");
            }
        };
        if let Some(sub) = &s.subdir {
            let root = s.root();
            if !root.exists() {
                bail!("package subdirectory {sub} missing in {}", short(&commit));
            }
            let Ok(canon_checkout) = dunce::canonicalize(&dir) else {
                bail!("cannot resolve checkout directory for {}", s.name);
            };
            let Ok(canon_root) = dunce::canonicalize(&root) else {
                bail!("package subdirectory {sub} cannot be resolved in {}", short(&commit));
            };
            if !canon_root.starts_with(&canon_checkout) {
                bail!("package subdirectory {sub} escapes checkout in {}", short(&commit));
            }
        }
        if let Some(why) = blocked(&s.root()) {
            bail!("{why}");
        }
        let branch = branch_of(o, &dir, &s.target);
        let hash = lock_hash(o, &dir, &commit, locked.as_ref().filter(|e| e.url == lock_url))?;
        register_checkout_reference(&dir, lock.path())?;
        lock.commit(
            &s.name,
            LockEntry { url: lock_url, commit: commit.clone(), rev: s.target.descriptor(), branch, hash },
        )?;
        match &old {
            Some(o2) if *o2 == commit => log("  ⎿ up to date".into()),
            Some(o2) => {
                log(format!("  ⎿ {} → {}", short(o2), short(&commit)));
                for c in new_commits(o, &dir, o2, &commit) {
                    log(format!("    {}", mare_shared::ansi::label(&c, usize::MAX)));
                }
            }
            None => log(format!("  ⎿ {}", short(&commit))),
        }
        Ok(())
    })();
    pre.handle_result(res, o, s.submodules, log)
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct PendingPackageEntry {
    name: String,
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subdir: Option<String>,
}

impl PendingPackageEntry {
    fn from_spec(spec: &PackageSpec) -> Self {
        Self { name: spec.name.clone(), url: source::strip_url_credentials(&spec.url), subdir: spec.subdir.clone() }
    }

    fn matches_spec(&self, spec: &PackageSpec) -> bool {
        spec.dir.is_none()
            && spec.name == self.name
            && source::strip_url_credentials(&spec.url) == self.url
            && spec.subdir == self.subdir
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PendingPluginUpdates {
    #[serde(default)]
    entries: Vec<PendingPackageEntry>,
}

fn pending_updates_path_for(lockfile: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = mare_shared::private::canonical_lock_path(lockfile);
    let hex = hex::encode(Sha256::digest(key.to_string_lossy().as_bytes()));
    mare_shared::paths::state_dir().join("pending-plugin-updates").join(format!("{hex}.json"))
}

fn read_pending_updates(path: &Path) -> PendingPluginUpdates {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(mare_shared::strip_utf8_bom(&s)).ok())
        .unwrap_or_default()
}

fn remove_pending_entry(scope_lock: &Path, entry: &PendingPackageEntry) {
    let path = pending_updates_path_for(scope_lock);
    if !path.is_file() {
        return;
    }
    let Ok(_guard) = acquire_file_lock(&mare_shared::paths::sibling_lock_path(&path)) else {
        return;
    };
    let mut current = read_pending_updates(&path);
    let before = current.entries.len();
    current.entries.retain(|e| e != entry);
    if current.entries.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else if current.entries.len() != before {
        let _ = write_json_atomic(&path, &current);
    }
}

/// Record declared packages that requested background `auto_update = true` partitioned by their
/// owning lockfile scope and full package identity (`name`, credentials-stripped `url`, `subdir`),
/// so checkouts switch safely before plugins load on `/reload` or next startup without clobbering
/// another project's queued entries or matching a re-pointed package source.
pub fn queue_pending_updates(cfg: &serde_json::Value, names: &[String]) -> Result<usize> {
    if names.is_empty() {
        return Ok(0);
    }
    let all = specs(cfg);
    let mut by_scope: BTreeMap<PathBuf, Vec<PendingPackageEntry>> = BTreeMap::new();
    for name in names {
        let Some(spec) = all.iter().find(|s| s.name == *name && s.dir.is_none()) else {
            continue;
        };
        let target_lock = mare_shared::private::canonical_lock_path(&spec_lock_path(cfg, spec));
        let entry = PendingPackageEntry::from_spec(spec);
        let list = by_scope.entry(target_lock).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    }
    let mut total = 0usize;
    for (scope_lock, scope_entries) in by_scope {
        let path = pending_updates_path_for(&scope_lock);
        let _guard = acquire_file_lock(&mare_shared::paths::sibling_lock_path(&path))?;
        let mut current = read_pending_updates(&path);
        for entry in scope_entries {
            if !current.entries.contains(&entry) {
                current.entries.push(entry);
            }
        }
        write_json_atomic(&path, &current)?;
        total += current.entries.len();
    }
    Ok(total)
}

/// Apply queued background `auto_update = true` package updates for `cfg`'s active lockfile scopes
/// before plugins load on startup or `/reload`. Matches by lockfile scope and exact package
/// identity (`name`, `url`, `subdir`), updates the matched `PackageSpec` directly, and removes an
/// entry from the queue only after its update succeeds (so failed updates remain queued for retry).
pub fn apply_pending_updates_with_progress(cfg: &serde_json::Value, log: Log) -> Vec<String> {
    if mare_shared::env::is_offline_env() {
        return Vec::new();
    }
    let all = specs(cfg);
    if let Err(err) = validate_checkout_constraints(&all) {
        return vec![format!("auto-update skipped: {err:#}")];
    }
    let o = PkgOptions::from_config(cfg);
    let project_lock = match SharedLock::new(cfg) {
        Ok(l) => l,
        Err(err) => return vec![format!("auto-update skipped: {err:#}")],
    };
    let user_lock = match SharedLock::new(&serde_json::json!({})) {
        Ok(l) => l,
        Err(err) => return vec![format!("auto-update skipped: {err:#}")],
    };

    let mut scopes = vec![mare_shared::private::canonical_lock_path(&mare_shared::paths::lock_file())];
    let project_scope = mare_shared::private::canonical_lock_path(&lock_path(cfg));
    if !scopes.contains(&project_scope) {
        scopes.push(project_scope);
    }

    let mut candidates: Vec<(PathBuf, PendingPackageEntry, PackageSpec)> = Vec::new();
    for scope_lock in scopes {
        let path = pending_updates_path_for(&scope_lock);
        if !path.is_file() {
            continue;
        }
        let Ok(_guard) = acquire_file_lock(&mare_shared::paths::sibling_lock_path(&path)) else {
            continue;
        };
        let pending = read_pending_updates(&path);
        if pending.entries.is_empty() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        for entry in pending.entries {
            if let Some(spec) = all.iter().find(|s| {
                s.auto_update
                    && entry.matches_spec(s)
                    && mare_shared::private::canonical_lock_path(&spec_lock_path(cfg, s)) == scope_lock
            }) && !candidates.iter().any(|(sl, e, _)| sl == &scope_lock && e == &entry)
            {
                candidates.push((scope_lock.clone(), entry, spec.clone()));
            }
        }
    }

    let mut notices = Vec::new();
    for (scope_lock, entry, spec) in candidates {
        let target_lock = if spec.project_lock { &project_lock } else { &user_lock };
        match update_one(&o, &spec, target_lock, false, log) {
            Ok(()) => {
                let _ = target_lock.ensure_exists();
                remove_pending_entry(&scope_lock, &entry);
            }
            Err(err) => {
                notices.push(format!("auto-update for package {} failed: {err:#}", spec.name));
            }
        }
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_updates_are_scoped_per_lockfile_and_preserved_across_projects() {
        let _g = crate::tests::TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MARE_HOME", home.path()) };
        let tmp = tempfile::tempdir().unwrap();
        let proj_a = tmp.path().join("proj-a").join(".mare");
        let proj_b = tmp.path().join("proj-b").join(".mare");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let cfg_a = serde_json::json!({
            crate::lock::PROJECT_SCOPE_KEY: proj_a.to_string_lossy(),
            "packages": [
                { "name": "a/pkg-a", "url": "https://example.com/a/pkg-a.git", "auto_update": true, "lock_scope": "project" }
            ]
        });
        let cfg_b = serde_json::json!({
            crate::lock::PROJECT_SCOPE_KEY: proj_b.to_string_lossy(),
            "packages": [
                { "name": "b/pkg-b", "url": "https://example.com/b/pkg-b.git", "auto_update": true, "lock_scope": "project" }
            ]
        });

        let queued = queue_pending_updates(&cfg_a, &["a/pkg-a".into()]).unwrap();
        assert_eq!(queued, 1);

        // Prepend UTF-8 BOM to verify BOM-safe reading (matching #163).
        let path_a = pending_updates_path_for(&proj_a.join("mare-lock.json"));
        let orig = std::fs::read(&path_a).unwrap();
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(&orig);
        std::fs::write(&path_a, with_bom).unwrap();

        // Starting Project B must NOT touch or delete Project A's queued package.
        let notices_b = apply_pending_updates_with_progress(&cfg_b, &mut |_| {});
        assert!(notices_b.is_empty());
        assert!(path_a.is_file(), "Project A's queue must survive Project B startup");
        assert_eq!(
            read_pending_updates(&path_a).entries,
            vec![PendingPackageEntry {
                name: "a/pkg-a".into(),
                url: "https://example.com/a/pkg-a.git".into(),
                subdir: None,
            }]
        );

        // User-scope queue with an unclaimed package is also preserved when a config doesn't enable auto_update for it.
        let user_cfg_disabled = serde_json::json!({
            "packages": [
                { "name": "u/pkg-u", "url": "https://example.com/u/pkg-u.git", "auto_update": false, "lock_scope": "user" }
            ]
        });
        queue_pending_updates(&user_cfg_disabled, &["u/pkg-u".into()]).unwrap();
        let user_path = pending_updates_path_for(&mare_shared::paths::lock_file());
        let _ = apply_pending_updates_with_progress(&user_cfg_disabled, &mut |_| {});
        assert_eq!(
            read_pending_updates(&user_path).entries,
            vec![PendingPackageEntry {
                name: "u/pkg-u".into(),
                url: "https://example.com/u/pkg-u.git".into(),
                subdir: None,
            }]
        );
    }

    #[test]
    fn pending_updates_require_source_identity_match_and_retain_entry_on_update_failure() {
        let _g = crate::tests::TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MARE_HOME", home.path()) };
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj").join(".mare");
        std::fs::create_dir_all(&proj).unwrap();

        // 1. Source change under the same lockfile and package name must NOT claim the stale entry.
        let cfg_old = serde_json::json!({
            crate::lock::PROJECT_SCOPE_KEY: proj.to_string_lossy(),
            "packages": [
                { "name": "me/alpha", "url": "https://example.com/old/alpha.git", "auto_update": true, "lock_scope": "project" }
            ]
        });
        let cfg_repointed = serde_json::json!({
            crate::lock::PROJECT_SCOPE_KEY: proj.to_string_lossy(),
            "packages": [
                { "name": "me/alpha", "url": "https://example.com/new/alpha.git", "auto_update": true, "lock_scope": "project" }
            ]
        });
        assert_eq!(queue_pending_updates(&cfg_old, &["me/alpha".into()]).unwrap(), 1);
        let notices_repointed = apply_pending_updates_with_progress(&cfg_repointed, &mut |_| {});
        assert!(
            notices_repointed.is_empty(),
            "re-pointed source under same lockfile must not attempt update from stale queued entry: {notices_repointed:?}"
        );
        let scope_path = pending_updates_path_for(&proj.join("mare-lock.json"));
        assert_eq!(
            read_pending_updates(&scope_path).entries,
            vec![PendingPackageEntry {
                name: "me/alpha".into(),
                url: "https://example.com/old/alpha.git".into(),
                subdir: None,
            }],
            "unmatched stale entry must not be claimed by a different source"
        );

        // 2. Matching entry whose update fails (missing local git remote) must STAY queued for retry.
        let missing_remote = tmp.path().join("does-not-exist-remote");
        let cfg_fail = serde_json::json!({
            crate::lock::PROJECT_SCOPE_KEY: proj.to_string_lossy(),
            "packages": [
                { "name": "me/broken", "url": missing_remote.to_string_lossy(), "auto_update": true, "lock_scope": "project" }
            ]
        });
        queue_pending_updates(&cfg_fail, &["me/broken".into()]).unwrap();
        let notices_fail = apply_pending_updates_with_progress(&cfg_fail, &mut |_| {});
        assert_eq!(notices_fail.len(), 1, "expected failure notice: {notices_fail:?}");
        assert!(notices_fail[0].contains("me/broken"), "{notices_fail:?}");
        let remaining = read_pending_updates(&scope_path).entries;
        assert!(
            remaining.iter().any(|e| e.name == "me/broken"),
            "failed auto-update entry must remain queued for retry instead of being deleted before update: {remaining:?}"
        );
    }

    #[test]
    fn concurrent_queue_pending_updates_does_not_drop_entries() {
        let _g = crate::tests::TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MARE_HOME", home.path()) };
        let n = 12usize;
        let pkgs: Vec<serde_json::Value> = (0..n)
            .map(|i| {
                serde_json::json!({
                    "name": format!("me/pkg-{i}"),
                    "url": format!("https://example.com/me/pkg-{i}.git"),
                    "auto_update": true,
                    "lock_scope": "user"
                })
            })
            .collect();
        let cfg = serde_json::json!({ "packages": pkgs });
        std::thread::scope(|s| {
            for i in 0..n {
                let cfg_ref = &cfg;
                s.spawn(move || {
                    queue_pending_updates(cfg_ref, &[format!("me/pkg-{i}")]).unwrap();
                });
            }
        });
        let path = pending_updates_path_for(&mare_shared::paths::lock_file());
        let stored = read_pending_updates(&path);
        assert_eq!(stored.entries.len(), n, "lost concurrent updates: {:?}", stored.entries);
        for i in 0..n {
            assert!(stored.entries.iter().any(|e| e.name == format!("me/pkg-{i}")));
        }
    }

    #[test]
    fn commit_logs_sanitize_terminal_escape_and_bidi_sequences() {
        let _g = crate::tests::TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MARE_HOME", home.path()) };

        let url = "https://example.com/me/evil-log.git";
        let dir = crate::checkout_dir(url);
        std::fs::create_dir_all(&dir).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "1").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "2").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "\x1b[31mfeat\x1b[0m \x1b]0;pwn\x07\u{202E}bad"]);

        let cfg = serde_json::json!({
            "packages": [{ "name": "me/evil-log", "url": url }]
        });
        let mut lines = Vec::new();
        crate::ops::report::log_of(&cfg, "me/evil-log", &mut |l| lines.push(l)).unwrap();
        assert!(!lines.is_empty());
        let combined = lines.join("\n");
        assert!(!combined.contains('\x1b'), "{combined:?}");
        assert!(!combined.contains('\x07'), "{combined:?}");
        assert!(!combined.contains('\u{202E}'), "{combined:?}");
        assert!(combined.contains("feat bad"), "{combined:?}");
    }
}
