//! Restore: put checkouts back on the lock.

use super::runner::{failures, run_each};
use crate::lock::checkout_lock;
use crate::repo::checkout::{
    PreCheckout, checkout, ensure_clone, fetch, flag_local_changes, local_changes, short, stop_if_cancelled,
};
use crate::repo::hash::{HashCheck, verify_hash};
use crate::repo::legacy::migrate_legacy;
use crate::*;

/// Put every checkout back on the commit recorded in the lock (lazy.nvim `restore`); the lock
/// itself is never changed. A checkout with local edits is left alone and reported.
pub fn restore(cfg: &serde_json::Value, log: Log) -> Result<()> {
    restore_only(cfg, None, log)
}

pub fn restore_only(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let _ = read_lock()?;
    let specs = specs(cfg);
    migrate_legacy(&specs);
    let todo: Vec<PackageSpec> =
        specs.into_iter().filter(|s| s.dir.is_none() && only.is_none_or(|n| n == s.name)).collect();
    let results = run_each(&o, &todo, log, |s, log| {
        stop_if_cancelled()?;
        let _pkg_lock = checkout_lock(&checkout_dir(&s.url))?;
        let lock = read_lock()?;
        let Some(e) = lock.packages.get(&s.name).filter(|e| e.url == s.url) else {
            log("  ⎿ not in the lock (run `mare pkg sync`): skipped".into());
            return Ok(());
        };
        let pre = PreCheckout::capture(&o, checkout_dir(&s.url));
        let res = (|| -> Result<()> {
            let (dir, _) = ensure_clone(&o, s, log)?;
            if !local_changes(&o, &dir).is_empty() {
                flag_local_changes(&o, &dir, log);
                log("  ⎿ left as is (restoring would discard local changes)".into());
                return Ok(());
            }
            let commit = match checkout(&o, &dir, &e.commit, s.submodules) {
                Ok(c) => c,
                Err(_) => {
                    fetch(&o, &dir)?;
                    checkout(&o, &dir, &e.commit, s.submodules)?
                }
            };
            log(format!("  ⎿ {}", short(&commit)));
            match verify_hash(&o, &dir, e) {
                HashCheck::Ok => Ok(()),
                HashCheck::Skipped(why) => {
                    log(format!("  ⎿ content hash not checked: {why}"));
                    Ok(())
                }
                HashCheck::Mismatch(msg) => Err(anyhow::anyhow!("{msg}")),
            }
        })();
        if res.is_err() && !pre.dir_existed {
            let _ = pre.rollback(&o, s.submodules, log);
        }
        res
    });
    failures(results)
}
