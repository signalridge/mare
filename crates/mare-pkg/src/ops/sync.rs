//! Sync: install missing packages at their locked commits.

use super::runner::{failures, install_one, run_each};
use crate::effective::specs::declared_names;
use crate::lock::{SharedLock, lock_file_exists, write_lock};
use crate::repo::legacy::migrate_legacy;
use crate::*;

/// Before plugins load: install declared packages that aren't there yet (lazy.nvim
/// `install.missing`). A package that can't be installed (offline, bad URL, no credentials) is
/// reported to the caller, which decides whether startup may continue. Returns failures in
/// declaration order; successful installs are passed to `on_installed`.
pub fn install_missing(cfg: &serde_json::Value, on_installed: &mut dyn FnMut(&str)) -> Vec<String> {
    install_missing_with_progress(cfg, on_installed, &mut |_| ())
}

/// [`install_missing`] reporting progress as it goes (SPEC §3.3: shown in the activity area):
/// `Installing packages (0/2): a, b` first, then `(k/n)` and the package that just finished.
pub fn install_missing_with_progress(
    cfg: &serde_json::Value,
    on_installed: &mut dyn FnMut(&str),
    on_progress: &mut dyn FnMut(String),
) -> Vec<String> {
    let o = PkgOptions::from_config(cfg);
    let all = specs(cfg);
    migrate_legacy(&all);
    let missing: Vec<PackageSpec> =
        all.into_iter().filter(|s| s.dir.is_none() && !checkout_dir(&s.url).join(".git").exists()).collect();
    if missing.is_empty() {
        return vec![];
    }
    let lock = match read_lock() {
        Ok(l) => SharedLock(Mutex::new(l)),
        Err(e) => return vec![format!("packages not installed: {e:#}")],
    };
    let total = missing.len();
    let shown = |s: &PackageSpec| s.display.clone().unwrap_or_else(|| s.name.clone());
    on_progress(format!(
        "Installing packages (0/{total}): {}",
        missing.iter().map(shown).collect::<Vec<_>>().join(", ")
    ));
    let mut done = 0;
    let results = run_each(
        &o,
        &missing,
        &mut |l| {
            // run_each opens each finished package's block with `● name`
            if let Some(name) = l.strip_prefix("● ") {
                done += 1;
                on_progress(format!("Installing packages ({done}/{total}): {name} done"));
            }
        },
        |s, log| install_one(&o, s, &lock, log),
    );
    let mut notices = vec![];
    for (name, r) in results {
        match r {
            Ok(()) => on_installed(&name),
            Err(e) => {
                let msg = format!("{e:#}");
                if msg == "cancelled" {
                    if !notices.iter().any(|n: &String| n == "package installation cancelled") {
                        notices.push("package installation cancelled".into());
                    }
                    continue;
                }
                let why = if msg.starts_with("authentication failed") { "" } else { " (offline?)" };
                notices.push(format!("package {name} not installed{why}: {msg}"));
            }
        }
    }
    notices
}

/// Install missing packages; respect the lock file (lazy.nvim `sync`).
pub fn sync(cfg: &serde_json::Value, log: Log) -> Result<()> {
    sync_only(cfg, None, log)
}

/// [`sync`] for one package (`/pkg` row action) or all. Each package succeeds or fails on its
/// own and is locked as soon as it's done; packages removed from init.lua leave the lock
/// (disabled ones keep their entries — lazy.nvim `lock.lua`).
pub fn sync_only(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let lock = SharedLock(Mutex::new(read_lock()?));
    let specs = specs(cfg);
    migrate_legacy(&specs);
    let todo: Vec<PackageSpec> = specs.iter().filter(|s| only.is_none_or(|n| n == s.name)).cloned().collect();
    if let Some(n) = only
        && todo.is_empty()
    {
        bail!("no enabled package named {n}");
    }
    let results = run_each(&o, &todo, log, |s, log| {
        if let Some(d) = &s.dir {
            log(format!("  ⎿ local directory {}", d.display()));
            return Ok(());
        }
        install_one(&o, s, &lock, log)
    });
    let mut l = lock.into_inner();
    if only.is_none() && !cancelled() {
        let keep = declared_names(cfg);
        let before = l.packages.len();
        l.packages.retain(|k, _| keep.contains(k));
        if l.packages.len() != before {
            write_lock(&l)?;
        }
    }
    if !lock_file_exists() {
        // nothing was installed (all local, or all failed): still leave a lock behind
        write_lock(&l)?;
    }
    failures(results)
}
