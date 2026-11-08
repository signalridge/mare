//! Package manager: packages are git repos (or a subdir of one) declared in init.lua:
//!
//! ```lua
//! mare.packages {
//!   { "signalridge/mare-plugins", only = { "mcp", "todo" } },
//!   { "someone/mare-foo", rev = "v1.2.0" },
//!   { "me/monorepo", subdir = "mare", url = "https://git.example.com/me/monorepo" },
//! }
//! ```
//!
//! `mare pkg sync` installs missing packages at the locked revision, `mare pkg upgrade` fetches
//! the latest (or the pinned `rev`) and rewrites `~/.config/mare/mare-lock.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct PackageSpec {
    pub name: String,
    pub url: String,
    pub rev: Option<String>,
    pub only: Option<Vec<String>>,
    pub subdir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub name: String,
    pub dir: PathBuf,
    pub only: Option<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LockFile {
    #[serde(default)]
    pub packages: BTreeMap<String, LockEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockEntry {
    pub url: String,
    pub commit: String,
}

pub fn specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let Some(list) = cfg.get("packages").and_then(|v| v.as_array()) else {
        return vec![];
    };
    list.iter()
        .filter_map(|t| {
            let get = |k: &str| t.get(k).and_then(|v| v.as_str()).map(str::to_string);
            let name = get("name")?;
            let url = get("url").unwrap_or_else(|| {
                if name.contains("://") || name.starts_with("git@") {
                    name.clone()
                } else {
                    format!("https://github.com/{name}.git")
                }
            });
            let only = t
                .get("only")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            Some(PackageSpec { url, rev: get("rev"), only, subdir: get("subdir"), name })
        })
        .collect()
}

fn checkout_dir(name: &str) -> PathBuf {
    let safe: String = name
        .trim_end_matches(".git")
        .rsplit("://")
        .next()
        .unwrap_or(name)
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/' { c } else { '_' })
        .collect();
    mare_shared::paths::packages_dir().join(safe)
}

/// Installed packages (in config order) — used by the plugin loader.
pub fn installed(cfg: &serde_json::Value) -> Vec<InstalledPackage> {
    specs(cfg)
        .into_iter()
        .filter_map(|s| {
            let mut dir = checkout_dir(&s.name);
            if let Some(sub) = &s.subdir {
                dir = dir.join(sub);
            }
            dir.exists().then_some(InstalledPackage { name: s.name, dir, only: s.only })
        })
        .collect()
}

pub fn read_lock() -> LockFile {
    std::fs::read_to_string(mare_shared::paths::lock_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_lock(l: &LockFile) -> Result<()> {
    let p = mare_shared::paths::lock_file();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(l)? + "\n")?;
    Ok(())
}

fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut c = Command::new("git");
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let out = c.args(args).output().context("running git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Clone if missing; if the checkout's `origin` is not the configured URL (the source changed in
/// init.lua), repoint it and fetch. Returns (dir, source_changed).
fn ensure_clone(s: &PackageSpec) -> Result<(PathBuf, bool)> {
    let dir = checkout_dir(&s.name);
    if !dir.join(".git").exists() {
        std::fs::create_dir_all(dir.parent().unwrap())?;
        println!("  cloning {} …", s.url);
        git(None, &["clone", "--quiet", &s.url, &dir.to_string_lossy()])?;
        return Ok((dir, false));
    }
    let origin = git(Some(&dir), &["remote", "get-url", "origin"]).unwrap_or_default();
    if origin != s.url {
        println!("  source changed: {origin} → {}", s.url);
        if git(Some(&dir), &["remote", "set-url", "origin", &s.url]).is_err() {
            git(Some(&dir), &["remote", "add", "origin", &s.url])?;
        }
        git(Some(&dir), &["fetch", "--quiet", "--tags", "--force", "origin"])?;
        let _ = git(Some(&dir), &["remote", "set-head", "origin", "--auto"]);
        return Ok((dir, true));
    }
    Ok((dir, false))
}

/// The default branch tip of `origin` (after `remote set-head --auto`).
fn origin_head(dir: &Path) -> Result<String> {
    let _ = git(Some(dir), &["remote", "set-head", "origin", "--auto"]);
    git(Some(dir), &["rev-parse", "refs/remotes/origin/HEAD"])
}

fn checkout(dir: &Path, rev: &str) -> Result<String> {
    git(Some(dir), &["checkout", "--quiet", "--detach", rev])?;
    git(Some(dir), &["rev-parse", "HEAD"])
}

/// Install missing packages; respect the lock file.
pub fn sync(cfg: &serde_json::Value) -> Result<()> {
    let mut lock = read_lock();
    let specs = specs(cfg);
    for s in &specs {
        println!("● {}", s.name);
        let (dir, changed) = ensure_clone(s)?;
        // a lock entry (or the local HEAD) from another source must never be reused
        let target = match (lock.packages.get(&s.name), &s.rev) {
            (Some(e), _) if e.url == s.url && !changed => e.commit.clone(),
            (_, Some(rev)) => {
                let _ = git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"]);
                rev.clone()
            }
            _ if changed || lock.packages.get(&s.name).is_some_and(|e| e.url != s.url) => origin_head(&dir)?,
            _ => git(Some(&dir), &["rev-parse", "HEAD"])?,
        };
        let commit = match checkout(&dir, &target) {
            Ok(c) => c,
            Err(_) => {
                git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"])?;
                checkout(&dir, &target)?
            }
        };
        println!("  ⎿ {}", &commit[..commit.len().min(12)]);
        lock.packages.insert(s.name.clone(), LockEntry { url: s.url.clone(), commit });
    }
    lock.packages.retain(|k, _| specs.iter().any(|s| &s.name == k));
    write_lock(&lock)
}

/// Fetch and move every (or the named) package to its newest revision.
pub fn upgrade(cfg: &serde_json::Value, only: Option<&str>) -> Result<()> {
    let mut lock = read_lock();
    for s in specs(cfg) {
        if only.is_some_and(|o| o != s.name) {
            continue;
        }
        println!("● {}", s.name);
        let (dir, _changed) = ensure_clone(&s)?;
        git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"])?;
        let target = match &s.rev {
            Some(r) => r.clone(),
            None => origin_head(&dir)?,
        };
        let old = lock.packages.get(&s.name).map(|e| e.commit.clone());
        let commit = checkout(&dir, &target)?;
        match old {
            Some(o) if o == commit => println!("  ⎿ up to date"),
            Some(o) => println!("  ⎿ {} → {}", &o[..12.min(o.len())], &commit[..12]),
            None => println!("  ⎿ {}", &commit[..12]),
        }
        lock.packages.insert(s.name.clone(), LockEntry { url: s.url.clone(), commit });
    }
    write_lock(&lock)
}

pub fn list(cfg: &serde_json::Value) {
    let lock = read_lock();
    for s in specs(cfg) {
        let dir = checkout_dir(&s.name);
        let state = if dir.exists() { "installed" } else { "missing (run `mare pkg sync`)" };
        let commit = lock.packages.get(&s.name).map(|e| e.commit[..12.min(e.commit.len())].to_string());
        println!("{:<36} {:<14} {}", s.name, commit.unwrap_or_else(|| "-".into()), state);
    }
}

pub fn remove_unused(cfg: &serde_json::Value) -> Result<()> {
    let keep: Vec<PathBuf> = specs(cfg).iter().map(|s| checkout_dir(&s.name)).collect();
    let root = mare_shared::paths::packages_dir();
    for owner in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for repo in std::fs::read_dir(owner.path()).into_iter().flatten().flatten() {
            let p = repo.path();
            if p.join(".git").exists() && !keep.contains(&p) {
                println!("removing {}", p.display());
                std::fs::remove_dir_all(&p)?;
            }
        }
    }
    Ok(())
}
