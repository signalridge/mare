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
    /// the `rev` from init.lua this entry was locked for (a changed `rev` re-resolves on sync)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// content hash of the deployed files: the git tree id of the checked-out commit, verified
    /// against a clean working tree before deploying (after Yazi `hash.rs`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// `rev = "=<commit>"`: an exact pin — `upgrade` never moves it (Yazi's `=` prefix).
fn exact_pin(rev: &Option<String>) -> Option<&str> {
    rev.as_deref().and_then(|r| r.strip_prefix('='))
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

/// The lock file. Missing → empty. Unparseable → an error: every `mare pkg` command stops
/// without touching anything (Yazi `package.rs`; never silently empty like lazy.nvim).
pub fn read_lock() -> Result<LockFile> {
    let p = mare_shared::paths::lock_file();
    match std::fs::read_to_string(&p) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| {
            anyhow::anyhow!(
                "lock file {} is corrupt ({e}); nothing was changed — fix it, or delete it and run `mare pkg upgrade` to rebuild",
                p.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LockFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Atomic replace: temp file → fsync → rename → fsync the directory.
fn write_lock(l: &LockFile) -> Result<()> {
    use std::io::Write;
    let p = mare_shared::paths::lock_file();
    let dir = p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".mare-lock.json.{}.tmp", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all((serde_json::to_string_pretty(l)? + "\n").as_bytes())?;
        f.sync_all()?;
    }
    mare_shared::paths::replace_durable(&tmp, &p).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Verify what is about to be deployed: HEAD is `commit`, the working tree has no local edits or
/// stray files, and (when the lock recorded one) the tree id matches. Returns the tree id.
fn verify(dir: &Path, name: &str, commit: &str, expected_tree: Option<&str>) -> Result<String> {
    let head = git(Some(dir), &["rev-parse", "HEAD"])?;
    if head != commit {
        bail!("{name}: checked out {head}, expected {commit}; refusing to deploy");
    }
    let dirty = git(Some(dir), &["status", "--porcelain", "--untracked-files=normal"])?;
    if !dirty.is_empty() {
        bail!("{name}: the checkout has local changes; refusing to deploy:\n{dirty}");
    }
    let tree = git(Some(dir), &["rev-parse", "HEAD^{tree}"])?;
    if let Some(t) = expected_tree
        && t != tree
    {
        bail!("{name}: content hash {tree} does not match the lock ({t}); refusing to deploy");
    }
    Ok(tree)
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
    let mut lock = read_lock()?;
    let specs = specs(cfg);
    for s in &specs {
        println!("● {}", s.name);
        let (dir, changed) = ensure_clone(s)?;
        let locked = lock.packages.get(&s.name).filter(|e| e.url == s.url && !changed);
        // init.lua's `rev` changed since this entry was locked: init.lua wins (SPEC §3.3)
        let rev_changed = locked.is_some_and(|e| e.rev != s.rev);
        if rev_changed {
            println!("  rev changed in init.lua ({:?} → {:?}): checking out the new rev", locked.unwrap().rev, s.rev);
        }
        // a lock entry (or the local HEAD) from another source must never be reused
        let target = match (locked.filter(|_| !rev_changed), &s.rev) {
            (Some(e), _) => e.commit.clone(),
            (_, Some(rev)) => {
                let _ = git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"]);
                exact_pin(&s.rev).unwrap_or(rev).to_string()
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
        // the content hash is only checked against an entry that was reused as-is
        let expected = locked.filter(|e| !rev_changed && e.commit == commit).and_then(|e| e.hash.clone());
        let hash = verify(&dir, &s.name, &commit, expected.as_deref())?;
        println!("  ⎿ {}", &commit[..commit.len().min(12)]);
        lock.packages
            .insert(s.name.clone(), LockEntry { url: s.url.clone(), commit, rev: s.rev.clone(), hash: Some(hash) });
    }
    lock.packages.retain(|k, _| specs.iter().any(|s| &s.name == k));
    write_lock(&lock)
}

/// Fetch and move every (or the named) package to its newest revision.
pub fn upgrade(cfg: &serde_json::Value, only: Option<&str>) -> Result<()> {
    let mut lock = read_lock()?;
    for s in specs(cfg) {
        if only.is_some_and(|o| o != s.name) {
            continue;
        }
        println!("● {}", s.name);
        if exact_pin(&s.rev).is_some() && lock.packages.get(&s.name).is_some_and(|e| e.url == s.url) {
            println!("  ⎿ pinned to an exact commit (rev = \"=…\"): skipped");
            continue;
        }
        let (dir, _changed) = ensure_clone(&s)?;
        git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"])?;
        let target = match &s.rev {
            Some(r) => exact_pin(&s.rev).unwrap_or(r).to_string(),
            None => origin_head(&dir)?,
        };
        let old = lock.packages.get(&s.name).map(|e| e.commit.clone());
        let commit = checkout(&dir, &target)?;
        let hash = verify(&dir, &s.name, &commit, None)?;
        match old {
            Some(o) if o == commit => println!("  ⎿ up to date"),
            Some(o) => println!("  ⎿ {} → {}", &o[..12.min(o.len())], &commit[..12]),
            None => println!("  ⎿ {}", &commit[..12]),
        }
        lock.packages
            .insert(s.name.clone(), LockEntry { url: s.url.clone(), commit, rev: s.rev.clone(), hash: Some(hash) });
    }
    write_lock(&lock)
}

pub fn list(cfg: &serde_json::Value) -> Result<()> {
    let lock = read_lock()?;
    for s in specs(cfg) {
        let dir = checkout_dir(&s.name);
        let state = if dir.exists() { "installed" } else { "missing (run `mare pkg sync`)" };
        let commit = lock.packages.get(&s.name).map(|e| e.commit[..12.min(e.commit.len())].to_string());
        println!("{:<36} {:<14} {}", s.name, commit.unwrap_or_else(|| "-".into()), state);
    }
    Ok(())
}

pub fn remove_unused(cfg: &serde_json::Value) -> Result<()> {
    read_lock()?; // a corrupt lock stops every pkg command, this one included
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
