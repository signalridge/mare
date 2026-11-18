//! Clean: remove checkouts no longer declared and stale lock entries.

use super::find_spec;
use crate::effective::specs::declared_names;
use crate::extras::catalog::catalog_dirs;
use crate::lock::{checkout_lock, lockfile_guard, write_lock};
use crate::repo::checkout::prune_empty_parents;
use crate::*;

/// Remove checkouts no longer declared (at any depth: `<host>/<group>/<sub>/<repo>`), and the
/// directories that leaves empty; lock entries of packages no longer declared at all are
/// dropped (disabled ones keep theirs). A checkout with local changes or untracked files is
/// kept and reported. The extras catalogs are kept: the panel lists them.
pub fn remove_unused(cfg: &serde_json::Value, log: Log) -> Result<()> {
    clean_only(cfg, None, log)
}

/// [`remove_unused`] for one (disabled or undeclared) package's checkout, or all.
pub fn clean_only(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let _ = read_lock()?; // a corrupt lock stops every pkg command, this one included
    let specs = specs(cfg);
    let mut keep: Vec<PathBuf> = specs.iter().filter(|s| s.dir.is_none()).map(|s| checkout_dir(&s.url)).collect();
    keep.extend(catalog_dirs(&o));
    let target = match only {
        Some(n) => {
            let d = match find_spec(cfg, n) {
                Ok(s) => checkout_dir(&s.url),
                Err(_) => {
                    let expanded = checkout_dir(&source::expand(n, &o.url_format));
                    if mare_shared::git::git_dir(&expanded).is_some() {
                        expanded
                    } else {
                        bail!("no declared or removable package named {n}");
                    }
                }
            };
            if keep.contains(&d) {
                bail!("{n} is enabled: only disabled or undeclared packages are cleaned");
            }
            Some(d)
        }
        None => None,
    };
    fn walk(o: &PkgOptions, d: &Path, keep: &[PathBuf], target: Option<&Path>, log: Log) -> Result<()> {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if mare_shared::git::git_dir(&p).is_some() {
                if keep.iter().any(|k| k.starts_with(&p)) || target.is_some_and(|t| t != p) {
                    continue;
                }
                let _pkg_lock = checkout_lock(&p)?;
                if mare_shared::git::git_dir(&p).is_none() {
                    continue;
                }
                let dirty = o.git(Some(&p), &["status", "--porcelain"]).unwrap_or_else(|_| "?".into());
                if !dirty.trim().is_empty() {
                    log(format!("kept {} — it has local changes or untracked files (delete it yourself)", p.display()));
                    continue;
                }
                log(format!("removing {}", p.display()));
                std::fs::remove_dir_all(&p)?;
                prune_empty_parents(&p);
            } else if !matches!(std::fs::symlink_metadata(p.join(".git")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                log(format!("kept {} — its .git entry is invalid or inaccessible", p.display()));
            } else if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                walk(o, &p, keep, target, log)?;
            }
        }
        Ok(())
    }
    walk(&o, &mare_shared::paths::packages_dir(), &keep, target.as_deref(), log)?;
    let declared = declared_names(cfg);
    let _lock_guard = lockfile_guard()?;
    let mut lock = read_lock()?;
    let stale: Vec<String> = match only {
        Some(n) => lock.packages.keys().filter(|k| k.as_str() == n && !declared.contains(*k)).cloned().collect(),
        None => lock.packages.keys().filter(|k| !declared.contains(*k)).cloned().collect(),
    };
    if !stale.is_empty() {
        for k in &stale {
            log(format!("lock: dropped {k} (no longer declared)"));
            lock.packages.remove(k);
        }
        write_lock(&lock)?;
    }
    Ok(())
}
