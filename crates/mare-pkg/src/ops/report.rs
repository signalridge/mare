//! Reports: the status rows of `mare pkg list` / `/pkg`, a package's log and diff, `mare doctor`.

use super::find_spec;
use crate::effective::health::blocked;
use crate::repo::checkout::{head, local_changes, short};
use crate::*;

/// One row of `mare pkg list` / the `/pkg` panel.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub name: String,
    /// the shown name (`name = …` next to the source), else the name
    pub display: String,
    pub url: String,
    pub dir: String,
    pub local: bool,
    pub installed: bool,
    /// `enabled = false` (or only needed by a disabled package): listed, not installed or loaded
    pub disabled: bool,
    /// what is checked out (HEAD)
    pub commit: Option<String>,
    /// what the lock records
    pub locked: Option<String>,
    pub dirty: bool,
    pub problem: Option<String>,
    pub constraint: Option<String>,
    pub branch: Option<String>,
}

pub fn status(cfg: &serde_json::Value) -> Result<Vec<Status>> {
    let o = PkgOptions::from_config(cfg);
    let lock = read_lock()?;
    let specs = specs(cfg);
    let issues = crate::effective::specs::dependency_issues(cfg);
    let dep_problem = |name: &str| -> Option<String> {
        let mut parts = vec![];
        if let Some(missing) = issues.missing.get(name) {
            parts.push(format!("missing dependency: {}", missing.join(", ")));
        }
        for cyc in &issues.cycles {
            if cyc.iter().any(|n| n == name) {
                parts.push(format!("dependency cycle: {}", cyc.join(" -> ")));
            }
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    };
    let row = |s: PackageSpec, disabled: bool| {
        let dir = s.root();
        let installed = dir.exists();
        let checkout = checkout_dir(&s.url);
        let git_checkout = installed && s.dir.is_none() && mare_shared::git::git_dir(&checkout).is_some();
        let entry = lock.packages.get(&s.name);
        let mut problem = if installed && !disabled { blocked(&dir) } else { None };
        if !disabled && let Some(dp) = dep_problem(&s.name) {
            problem = Some(match problem {
                Some(p) => format!("{p}; {dp}"),
                None => dp,
            });
        }
        Status {
            local: s.dir.is_some(),
            installed,
            disabled,
            commit: if git_checkout { head(&o, &checkout) } else { None },
            locked: entry.map(|e| e.commit.clone()),
            branch: entry.and_then(|e| e.branch.clone()),
            dirty: git_checkout && !local_changes(&o, &checkout).is_empty(),
            problem,
            constraint: s.target.descriptor(),
            dir: dir.to_string_lossy().into_owned(),
            url: s.url,
            display: s.display.unwrap_or_else(|| s.name.clone()),
            name: s.name,
        }
    };
    let mut rows: Vec<Status> = specs.into_iter().map(|s| row(s, false)).collect();
    for s in disabled_specs(cfg) {
        if !rows.iter().any(|r| r.name == s.name) {
            rows.push(row(s, true));
        }
    }
    Ok(rows)
}

pub fn list(cfg: &serde_json::Value, log: Log) -> Result<()> {
    for s in status(cfg)? {
        let state = if s.disabled {
            "disabled"
        } else if s.local {
            "local directory"
        } else if !s.installed {
            "missing (run `mare pkg sync`)"
        } else if s.problem.is_some() {
            "not loaded (see mare doctor)"
        } else if s.dirty {
            "installed, local changes"
        } else if s.commit.is_some() && s.locked.is_some() && s.commit != s.locked {
            "installed, not at the locked commit (`mare pkg restore`)"
        } else {
            "installed"
        };
        let commit = s.commit.as_deref().or(s.locked.as_deref()).map(short).unwrap_or("-");
        log(format!("{:<36} {:<14} {}", s.display, commit, state));
    }
    Ok(())
}

/// Recent commits of one package's checkout, the locked one marked (`/pkg` row action).
pub fn log_of(cfg: &serde_json::Value, name: &str, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let lock = read_lock()?;
    let s = find_spec(cfg, name)?;
    let dir = checkout_dir(&s.url);
    if mare_shared::git::git_dir(&dir).is_none() {
        bail!("{name} is not installed");
    }
    let locked = lock.packages.get(name).map(|e| e.commit.clone());
    let out = o.git(Some(&dir), &["log", "--no-color", "--format=%H %h %s (%cr)", "-n", "30", "HEAD"])?;
    for l in out.lines() {
        let (full, rest) = l.split_once(' ').unwrap_or((l, ""));
        let mark = if locked.as_deref() == Some(full) { " ← lock" } else { "" };
        log(format!("{rest}{mark}"));
    }
    Ok(())
}

/// What changed in one package's checkout: local edits, and the locked commit → HEAD
/// (`/pkg` row action).
pub fn diff_of(cfg: &serde_json::Value, name: &str, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let lock = read_lock()?;
    let s = find_spec(cfg, name)?;
    let dir = checkout_dir(&s.url);
    if mare_shared::git::git_dir(&dir).is_none() {
        bail!("{name} is not installed");
    }
    let local = o.git(Some(&dir), &["diff", "--stat", "--no-color", "HEAD"])?;
    if !local.is_empty() {
        log("local changes:".into());
        local.lines().for_each(|l| log(format!("  {l}")));
    }
    if let (Some(e), Some(h)) = (lock.packages.get(name), head(&o, &dir))
        && e.commit != h
    {
        log(format!("lock {} → HEAD {}:", short(&e.commit), short(&h)));
        let range = format!("{}..{h}", e.commit);
        let d = o.git(Some(&dir), &["diff", "--stat", "--no-color", &range]).unwrap_or_default();
        d.lines().for_each(|l| log(format!("  {l}")));
    }
    if local.is_empty() && lock.packages.get(name).and_then(|e| head(&o, &dir).map(|h| h == e.commit)) != Some(false) {
        log("no changes (at the locked commit, no local edits)".into());
    }
    Ok(())
}

/// `mare doctor` checks (SPEC §3.3): git present and its version, a plink `GIT_SSH` without
/// `-batch`, the lock parses.
/// `(name, ok, detail)`.
pub fn doctor() -> Vec<(String, bool, String)> {
    let mut out = vec![];
    match git::run(None, &["--version"], Duration::from_secs(10), false) {
        Ok(v) => {
            let ver = v.split_whitespace().nth(2).unwrap_or("").to_string();
            let parts: Vec<u64> = ver.split('.').take(2).filter_map(|p| p.parse().ok()).collect();
            // --filter=blob:none needs 2.19, `remote set-head --auto` and symbolic refs are older
            let ok = parts.len() == 2 && (parts[0], parts[1]) >= (2, 19);
            let detail = if ok { v.clone() } else { format!("{v} — packages need git 2.19 or newer") };
            out.push(("git".into(), ok, detail));
        }
        Err(e) => out.push(("git".into(), false, format!("not usable ({e:#}): packages can't be installed"))),
    }
    out.extend(git::ssh_doctor());
    let lock = mare_shared::paths::lock_file();
    match read_lock() {
        Ok(l) if lock.exists() => {
            out.push(("package lock".into(), true, format!("{} ({} packages)", lock.display(), l.packages.len())))
        }
        Ok(_) => out.push(("package lock".into(), true, "none yet (created by the first sync)".into())),
        Err(e) => out.push(("package lock".into(), false, format!("{e:#}"))),
    }
    match read_extras() {
        Ok(_) => {}
        Err(e) => out.push(("extras.json".into(), false, format!("{e:#}"))),
    }
    out
}

/// `mare doctor` checks including package dependency missing/cycle checks for `cfg`.
pub fn doctor_for(cfg: &serde_json::Value) -> Vec<(String, bool, String)> {
    let mut out = doctor();
    let issues = crate::effective::specs::dependency_issues(cfg);
    if !issues.missing.is_empty() {
        let detail = issues
            .missing
            .iter()
            .map(|(pkg, deps)| format!("{pkg} needs {}", deps.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        out.push(("package dependencies".into(), false, format!("missing: {detail}")));
    }
    if !issues.cycles.is_empty() {
        let detail = issues.cycles.iter().map(|c| c.join(" -> ")).collect::<Vec<_>>().join("; ");
        out.push(("package dependency cycles".into(), false, detail));
    }
    if issues.missing.is_empty() && issues.cycles.is_empty() && !specs(cfg).is_empty() {
        out.push(("package dependencies".into(), true, "all declared dependencies present, no cycles".into()));
    }
    out
}
