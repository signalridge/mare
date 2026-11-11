//! Installed, loadable packages and startup problems: manifests that block, missing checkouts,
//! content-hash mismatches.

use crate::extras::enabled::implicit_extra_specs;
use crate::repo::hash::{HashCheck, verify_hash};
use crate::repo::legacy::migrate_legacy;
use crate::*;

/// Why a package can't load (unsatisfied `requires`, a broken manifest); `None` when it can.
pub(crate) fn blocked(dir: &Path) -> Option<String> {
    let m = match manifest(dir) {
        Ok(m) => m?,
        Err(e) => return Some(format!("{e:#}")),
    };
    let req = m.requires?;
    let mine = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    match semver::VersionReq::parse(&req) {
        Ok(r) if r.matches(&mine) => None,
        Ok(_) => Some(format!("needs mare {req} (this is {mine}) — upgrade mare")),
        Err(e) => Some(format!("mare-pkg.toml `requires = \"{req}\"` is not a version range: {e}")),
    }
}

/// Installed, loadable packages in load order — used by the plugin loader.
pub fn installed(cfg: &serde_json::Value) -> Vec<InstalledPackage> {
    let specs = specs(cfg);
    migrate_legacy(&specs);
    specs
        .into_iter()
        .filter_map(|s| {
            let dir = s.root();
            (dir.exists() && blocked(&dir).is_none()).then_some(InstalledPackage { name: s.name, dir, only: s.only })
        })
        .collect()
}

/// Startup problems with declared packages (shown as notices): missing after install, kept
/// from loading by their manifest, an unreadable extras.json, conflicting extras.
pub fn problems(cfg: &serde_json::Value) -> Vec<String> {
    let mut out = vec![];
    if let Err(e) = read_extras() {
        out.push(format!("extras not loaded: {e:#} — fix it or turn extras on again in /pkg"));
    }
    out.extend(implicit_extra_specs(cfg).1);
    let specs = specs(cfg);
    migrate_legacy(&specs);
    for s in specs {
        let dir = s.root();
        if !dir.exists() {
            if s.dir.is_some() {
                out.push(format!("package {}: local directory {} not found", s.name, dir.display()));
            }
            continue;
        }
        if let Some(why) = blocked(&dir) {
            out.push(format!("package {} not loaded: {why}", s.name));
        }
    }
    out.extend(hash_problems(cfg));
    out
}

/// Startup check of the lock's content hashes (SPEC §3.3 lock): a checkout at its locked commit,
/// with nothing changed per git, whose files still differ from the hash is reported. Checkouts
/// with local edits, untracked files or another commit checked out are what `/pkg` flags
/// already; an entry without a hash (an older lock) is accepted.
fn hash_problems(cfg: &serde_json::Value) -> Vec<String> {
    let Ok(lock) = read_lock() else { return vec![] };
    let o = PkgOptions::from_config(cfg);
    let mut seen = BTreeSet::new();
    let mut out = vec![];
    for s in specs(cfg).into_iter().filter(|s| s.dir.is_none()) {
        let Some(e) = lock.packages.get(&s.name).filter(|e| e.url == s.url && e.hash.is_some()) else { continue };
        let dir = checkout_dir(&s.url);
        if !dir.join(".git").exists() || !seen.insert(dir.clone()) {
            continue;
        }
        if let HashCheck::Mismatch(msg) = verify_hash(&o, &dir, e) {
            out.push(format!("package {}: {msg}", s.name));
        }
    }
    out
}

/// Whether startup would need to install any enabled remote package. This performs only local
/// filesystem checks; callers can use it to show the first frame before starting network work.
pub fn needs_install(cfg: &serde_json::Value) -> bool {
    let all = specs(cfg);
    migrate_legacy(&all);
    all.into_iter().any(|s| s.dir.is_none() && !checkout_dir(&s.url).join(".git").exists())
}

/// Enabled packages which cannot currently be loaded, including missing or incompatible ones.
pub fn unavailable(cfg: &serde_json::Value) -> Vec<String> {
    let present: std::collections::HashSet<_> = installed(cfg).into_iter().map(|p| p.name).collect();
    specs(cfg).into_iter().filter(|s| !present.contains(&s.name)).map(|s| s.name).collect()
}
