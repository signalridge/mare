//! Upgrade: move packages to the newest allowed revision, with cross-process locking and
//! automatic rollback on failure.

use super::runner::{failures, run_each};
use crate::effective::health::blocked;
use crate::lock::{SharedLock, checkout_lock};
use crate::repo::checkout::{
    PreCheckout, branch_of, checkout, ensure_clone, flag_local_changes, local_changes, new_commits, remote_error,
    resolve, short, stop_if_cancelled,
};
use crate::repo::hash::lock_hash;
use crate::repo::legacy::migrate_legacy;
use crate::*;

/// Fetch and move every (or the named) package to its newest allowed revision; the new commits
/// are listed (update log). Any failure rolls the package's checkout back to its pre-upgrade
/// state without updating `mare-lock.json`.
pub fn upgrade(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let lock = SharedLock(Mutex::new(read_lock()?));
    let specs = specs(cfg);
    migrate_legacy(&specs);
    let todo: Vec<PackageSpec> =
        specs.into_iter().filter(|s| only.is_none_or(|n| n == s.name) && s.dir.is_none()).collect();
    if let Some(n) = only
        && todo.is_empty()
    {
        bail!("no installed package named {n} (local directories aren't upgraded)");
    }
    let results = run_each(&o, &todo, log, |s, log| upgrade_one(&o, s, &lock, log));
    lock.ensure_exists()?;
    failures(results)
}

fn upgrade_one(o: &PkgOptions, s: &PackageSpec, lock: &SharedLock, log: Log) -> Result<()> {
    stop_if_cancelled()?;
    let target_dir = checkout_dir(&s.url);
    let _pkg_lock = checkout_lock(&target_dir)?;
    let locked = lock.refresh_get(&s.name)?;
    if s.exact_pin() && locked.as_ref().is_some_and(|e| e.url == s.url) {
        log("  ⎿ pinned (commit / rev = \"=…\" / pin = true): skipped".into());
        return Ok(());
    }
    let pre = PreCheckout::capture(o, target_dir);
    let res = (|| -> Result<()> {
        let (dir, _changed) = ensure_clone(o, s, log)?;
        o.git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"]).map_err(|e| remote_error(e, &s.url))?;
        let target = resolve(o, &dir, &s.target)?;
        let old = locked.as_ref().filter(|e| e.url == s.url).map(|e| e.commit.clone());
        if !local_changes(o, &dir).is_empty() {
            flag_local_changes(o, &dir, log);
        }
        let commit = match checkout(o, &dir, &target, s.submodules) {
            Ok(c) => c,
            Err(e) => {
                stop_if_cancelled()?;
                bail!("{e:#} (resolve the local changes, then upgrade again)");
            }
        };
        if let Some(sub) = &s.subdir
            && !s.root().exists()
        {
            bail!("package subdirectory {sub} missing in {}", short(&commit));
        }
        if let Some(why) = blocked(&s.root()) {
            bail!("{why}");
        }
        let branch = branch_of(o, &dir, &s.target);
        let hash = lock_hash(o, &dir, &commit, locked.as_ref().filter(|e| e.url == s.url))?;
        lock.commit(
            &s.name,
            LockEntry { url: s.url.clone(), commit: commit.clone(), rev: s.target.descriptor(), branch, hash },
        )?;
        match &old {
            Some(o2) if *o2 == commit => log("  ⎿ up to date".into()),
            Some(o2) => {
                log(format!("  ⎿ {} → {}", short(o2), short(&commit)));
                for c in new_commits(o, &dir, o2, &commit) {
                    log(format!("    {c}"));
                }
            }
            None => log(format!("  ⎿ {}", short(&commit))),
        }
        Ok(())
    })();
    if let Err(err) = res {
        if let Err(rb_err) = pre.rollback(o, s.submodules, log) {
            return Err(anyhow::anyhow!("{err:#}; rollback failed: {rb_err:#}"));
        }
        return Err(err);
    }
    Ok(())
}
