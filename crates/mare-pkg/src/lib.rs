//! Package manager (SPEC §3.3, lazy.nvim style): packages are git repos (or a subdirectory of
//! one) declared in init.lua:
//!
//! ```lua
//! mare.packages {
//!   "someone/mare-git-tools",                         -- newest tag, else the default branch
//!   { "signalridge/mare-plugins", only = { "todo" }, version = "^1.2", opts = { todo = {} } },
//!   "me/monorepo:mare",                               -- a subdirectory (Yazi's syntax)
//!   { dir = "~/code/mare-myplugin" },                 -- local, never installed
//!   { import = "packages" },                          -- ~/.config/mare/lua/packages/*.lua
//! }
//! ```
//!
//! The Lua side (`mare.packages` in mare-config) normalizes declarations — short forms, subdir
//! syntax, merging repeated declarations, `opts`, `enabled` functions, `import`; this crate
//! resolves versions, installs, and keeps `~/.config/mare/mare-lock.json`:
//! - `sync` installs missing packages at the locked commit (init.lua wins when its constraint
//!   changed), `upgrade` moves to the newest revision allowed, `restore` puts checkouts back on
//!   the lock, `clean` removes checkouts no longer declared (lazy.nvim `manage/`, Yazi `ya pkg`);
//! - missing packages are installed at startup before plugins load ([`install_missing`]);
//! - a package's `mare-pkg.toml` may say `requires = ">=0.4"`; an unsatisfied requirement keeps
//!   it from loading ([`problems`] says why);
//! - extras (SPEC §3.3 part 3.5, after LazyVim): the plugins of `signalridge/mare-plugins` are
//!   the extras catalog, enabled in `~/.config/mare/extras.json`.
//!
//! A checkout with local edits is flagged, never refused.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The extras catalog: its plugins are the official optional plugins.
pub const EXTRAS_REPO: &str = "signalridge/mare-plugins";

/// What a package checks out.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Commit(String),
    Tag(String),
    Branch(String),
    /// any git revision (the older `rev = …` form); `=<commit>` is an exact pin
    Rev(String),
    /// a semver range over the repo's tags (lazy.nvim `version`)
    Version(String),
    /// newest semver tag, else the default branch
    Latest,
}

impl Target {
    /// The constraint as recorded in the lock (a changed constraint re-resolves on sync).
    fn descriptor(&self) -> Option<String> {
        match self {
            Self::Commit(c) => Some(format!("commit:{c}")),
            Self::Tag(t) => Some(format!("tag:{t}")),
            Self::Branch(b) => Some(format!("branch:{b}")),
            Self::Rev(r) => Some(r.clone()),
            Self::Version(v) => Some(format!("version:{v}")),
            Self::Latest => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackageSpec {
    pub name: String,
    pub url: String,
    pub target: Target,
    pub only: Option<Vec<String>>,
    pub subdir: Option<String>,
    /// a local package (lazy.nvim `dir`): loaded from there, never installed or locked
    pub dir: Option<PathBuf>,
    pub dependencies: Vec<String>,
    /// `pin = true`: `upgrade` leaves it alone
    pub pin: bool,
}

impl PackageSpec {
    fn exact_pin(&self) -> bool {
        self.pin
            || matches!(&self.target, Target::Commit(_))
            || matches!(&self.target, Target::Rev(r) if r.starts_with('='))
    }
    /// Where the package's files are (checkout + subdir, or the local dir).
    pub fn root(&self) -> PathBuf {
        if let Some(d) = &self.dir {
            return d.clone();
        }
        let mut d = checkout_dir(&self.name);
        if let Some(sub) = &self.subdir {
            d = d.join(sub);
        }
        d
    }
}

#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub name: String,
    pub dir: PathBuf,
    pub only: Option<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LockFile {
    #[serde(default = "lock_version")]
    pub version: u32,
    #[serde(default)]
    pub packages: BTreeMap<String, LockEntry>,
}

fn lock_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockEntry {
    pub url: String,
    pub commit: String,
    /// the constraint from init.lua this entry was locked for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

/// A log line sink (the CLI prints; `/pkg` collects).
pub type Log<'a> = &'a mut dyn FnMut(String);

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => dirs_home().join(rest),
        None => PathBuf::from(p),
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn str_list(v: Option<&serde_json::Value>) -> Vec<String> {
    match v {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

fn parse_spec(t: &serde_json::Value) -> Option<PackageSpec> {
    let get = |k: &str| t.get(k).and_then(|v| v.as_str()).map(str::to_string);
    if t.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let dir = get("dir").map(|d| expand_home(&d));
    let name =
        get("name").or_else(|| dir.as_ref().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())))?;
    let url = get("url").unwrap_or_else(|| {
        if name.contains("://") || name.starts_with("git@") {
            name.clone()
        } else {
            format!("https://github.com/{name}.git")
        }
    });
    let target = if let Some(c) = get("commit") {
        Target::Commit(c)
    } else if let Some(tag) = get("tag") {
        Target::Tag(tag)
    } else if let Some(b) = get("branch") {
        Target::Branch(b)
    } else if let Some(v) = get("version") {
        Target::Version(v)
    } else if let Some(r) = get("rev") {
        Target::Rev(r)
    } else {
        Target::Latest
    };
    let only = t.get("only").map(|v| str_list(Some(v)));
    Some(PackageSpec {
        url,
        target,
        only,
        subdir: get("subdir"),
        dir,
        dependencies: str_list(t.get("dependencies")),
        pin: t.get("pin").and_then(|v| v.as_bool()).unwrap_or(false),
        name,
    })
}

/// Enabled packages in load order: dependencies before the packages that need them, otherwise
/// declaration order (lazy.nvim; no priority table). Includes the packages enabled extras need.
pub fn specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let decl = cfg.get("packages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    // an explicit `enabled = false` in init.lua wins over anything extras would add
    let disabled: BTreeSet<String> = decl
        .iter()
        .filter(|t| t.get("enabled").and_then(|v| v.as_bool()) == Some(false))
        .filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    let mut list: Vec<PackageSpec> = decl.iter().filter_map(parse_spec).collect();
    for extra in implicit_extra_specs() {
        if disabled.contains(&extra.name) {
            continue;
        }
        match list.iter_mut().find(|s| s.name == extra.name) {
            // declared in init.lua too: keep that declaration, enable the extras' plugins as well
            Some(s) => {
                if let (Some(only), Some(add)) = (s.only.as_mut(), extra.only) {
                    for p in add {
                        if !only.contains(&p) {
                            only.push(p);
                        }
                    }
                }
            }
            None => list.push(extra),
        }
    }
    order(list)
}

/// Topological order over `dependencies`, stable for everything else.
fn order(list: Vec<PackageSpec>) -> Vec<PackageSpec> {
    let mut out: Vec<PackageSpec> = vec![];
    let mut visiting = BTreeSet::new();
    fn visit(i: usize, list: &[PackageSpec], out: &mut Vec<PackageSpec>, visiting: &mut BTreeSet<usize>) {
        if out.iter().any(|s| s.name == list[i].name) || !visiting.insert(i) {
            return; // done, or a cycle (keeps declaration order)
        }
        for d in &list[i].dependencies {
            if let Some(j) = list.iter().position(|s| &s.name == d) {
                visit(j, list, out, visiting);
            }
        }
        if !out.iter().any(|s| s.name == list[i].name) {
            out.push(list[i].clone());
        }
    }
    for i in 0..list.len() {
        visit(i, &list, &mut out, &mut visiting);
    }
    out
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

// ---- package manifest (mare-pkg.toml) ---------------------------------------------------------

/// `mare-pkg.toml` at a package root, or in an extra's plugin directory.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Manifest {
    pub name: Option<String>,
    pub description: Option<String>,
    /// required mare version, a semver range (`">=0.4"`)
    pub requires: Option<String>,
    pub version: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    // extras (SPEC §3.3 part 3.5)
    pub category: Option<String>,
    #[serde(default)]
    pub packages: ExtraPackages,
    #[serde(default)]
    pub conflicts: Vec<String>,
    pub recommended: Option<Recommended>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ExtraPackages {
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
}

/// `recommended = { root = [...], cmd = [...] }` (LazyVim `wants({ft, root})`; `cmd` = a program
/// on PATH), or `lua = "recommend.lua"`: a file returning a function evaluated by the pkg plugin.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Recommended {
    #[serde(default)]
    pub root: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    pub lua: Option<String>,
}

pub fn manifest(dir: &Path) -> Result<Option<Manifest>> {
    let p = dir.join("mare-pkg.toml");
    match std::fs::read_to_string(&p) {
        Ok(s) => Ok(Some(toml::from_str(&s).with_context(|| format!("{} is not valid", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Why a package can't load (unsatisfied `requires`, a broken manifest); `None` when it can.
fn blocked(dir: &Path) -> Option<String> {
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
    specs(cfg)
        .into_iter()
        .filter_map(|s| {
            let dir = s.root();
            (dir.exists() && blocked(&dir).is_none()).then_some(InstalledPackage { name: s.name, dir, only: s.only })
        })
        .collect()
}

/// Startup problems with declared packages (shown as notices): missing after install, or kept
/// from loading by their manifest.
pub fn problems(cfg: &serde_json::Value) -> Vec<String> {
    let mut out = vec![];
    for s in specs(cfg) {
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
    out
}

// ---- lock ---------------------------------------------------------------------------------------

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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LockFile { version: 1, ..Default::default() }),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Atomic replace: temp file → fsync → rename → fsync the directory.
fn write_json_atomic<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    use std::io::Write;
    let dir = p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)?;
    let tmp =
        dir.join(format!(".{}.{}.tmp", p.file_name().and_then(|n| n.to_str()).unwrap_or("file"), std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all((serde_json::to_string_pretty(v)? + "\n").as_bytes())?;
        f.sync_all()?;
    }
    mare_shared::paths::replace_durable(&tmp, p).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn write_lock(l: &LockFile) -> Result<()> {
    write_json_atomic(&mare_shared::paths::lock_file(), l)
}

// ---- git ----------------------------------------------------------------------------------------

/// Local edits in a checkout (tracked or untracked files), as `git status --porcelain` lines.
fn local_changes(dir: &Path) -> String {
    git(Some(dir), &["status", "--porcelain", "--untracked-files=normal"]).unwrap_or_default()
}

/// Flag (never refuse) a checkout the user edited: it still loads, with their changes.
fn flag_local_changes(dir: &Path, log: Log) {
    let dirty = local_changes(dir);
    if !dirty.is_empty() {
        log("  ⚠ local changes (kept; the package loads with them):".into());
        for l in dirty.lines().take(10) {
            log(format!("    {l}"));
        }
    }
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
fn ensure_clone(s: &PackageSpec, log: Log) -> Result<(PathBuf, bool)> {
    let dir = checkout_dir(&s.name);
    if !dir.join(".git").exists() {
        std::fs::create_dir_all(dir.parent().unwrap())?;
        log(format!("  cloning {} …", s.url));
        git(None, &["clone", "--quiet", &s.url, &dir.to_string_lossy()])?;
        return Ok((dir, false));
    }
    let origin = git(Some(&dir), &["remote", "get-url", "origin"]).unwrap_or_default();
    if origin != s.url {
        log(format!("  source changed: {origin} → {}", s.url));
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

/// Semver tags (`v1.2.3` or `1.2.3`), newest last.
fn semver_tags(dir: &Path) -> Vec<(semver::Version, String)> {
    let mut tags: Vec<(semver::Version, String)> = git(Some(dir), &["tag", "--list"])
        .unwrap_or_default()
        .lines()
        .filter_map(|t| semver::Version::parse(t.trim_start_matches('v')).ok().map(|v| (v, t.to_string())))
        .collect();
    tags.sort();
    tags
}

/// The revision a target names in this checkout (fetched).
fn resolve(dir: &Path, t: &Target) -> Result<String> {
    Ok(match t {
        Target::Commit(c) => c.clone(),
        Target::Tag(tag) => format!("refs/tags/{tag}"),
        Target::Branch(b) => format!("refs/remotes/origin/{b}"),
        Target::Rev(r) => r.strip_prefix('=').unwrap_or(r).to_string(),
        Target::Version(v) => {
            let req =
                semver::VersionReq::parse(v).with_context(|| format!("version = \"{v}\" is not a semver range"))?;
            let tags = semver_tags(dir);
            match tags.iter().rev().find(|(ver, _)| req.matches(ver)) {
                Some((_, tag)) => format!("refs/tags/{tag}"),
                None => bail!("no tag matches version = \"{v}\""),
            }
        }
        Target::Latest => match semver_tags(dir).last() {
            Some((_, tag)) => format!("refs/tags/{tag}"),
            None => origin_head(dir)?,
        },
    })
}

fn checkout(dir: &Path, rev: &str) -> Result<String> {
    git(Some(dir), &["checkout", "--quiet", "--detach", rev])?;
    git(Some(dir), &["rev-parse", "HEAD"])
}

fn fetch(dir: &Path) {
    let _ = git(Some(dir), &["fetch", "--quiet", "--tags", "origin"]);
}

fn short(c: &str) -> &str {
    &c[..c.len().min(12)]
}

/// Install one package at its locked commit (or the resolved target) and lock it.
fn install_one(s: &PackageSpec, lock: &mut LockFile, log: Log) -> Result<()> {
    let (dir, changed) = ensure_clone(s, log)?;
    let locked = lock.packages.get(&s.name).filter(|e| e.url == s.url && !changed);
    // init.lua's constraint changed since this entry was locked: init.lua wins (SPEC §3.3)
    let desc = s.target.descriptor();
    let constraint_changed = locked.is_some_and(|e| e.rev != desc);
    if constraint_changed {
        log(format!(
            "  constraint changed in init.lua ({} → {}): checking out the new one",
            locked.and_then(|e| e.rev.clone()).unwrap_or_else(|| "latest".into()),
            desc.clone().unwrap_or_else(|| "latest".into())
        ));
    }
    let target = match locked.filter(|_| !constraint_changed) {
        Some(e) => e.commit.clone(),
        None => {
            fetch(&dir);
            resolve(&dir, &s.target)?
        }
    };
    let commit = match checkout(&dir, &target) {
        Ok(c) => c,
        Err(_) => {
            fetch(&dir);
            checkout(&dir, &target)?
        }
    };
    flag_local_changes(&dir, log);
    log(format!("  ⎿ {}", short(&commit)));
    lock.packages.insert(s.name.clone(), LockEntry { url: s.url.clone(), commit, rev: desc });
    Ok(())
}

/// Before plugins load: install declared packages that aren't there yet (lazy.nvim
/// `install.missing`). A package that can't be installed (offline, bad URL) is skipped; the rest
/// of startup goes on. Returns the problems (installs that failed); successful installs are
/// passed to `on_installed`.
pub fn install_missing(cfg: &serde_json::Value, on_installed: &mut dyn FnMut(&str)) -> Vec<String> {
    let missing: Vec<PackageSpec> =
        specs(cfg).into_iter().filter(|s| s.dir.is_none() && !checkout_dir(&s.name).join(".git").exists()).collect();
    if missing.is_empty() {
        return vec![];
    }
    let mut notices = vec![];
    let mut lock = match read_lock() {
        Ok(l) => l,
        Err(e) => return vec![format!("packages not installed: {e:#}")],
    };
    for s in &missing {
        let mut lines = vec![];
        match install_one(s, &mut lock, &mut |l| lines.push(l)) {
            Ok(()) => on_installed(&s.name),
            Err(e) => notices.push(format!("package {} not installed (offline?): {e:#} — skipped this time", s.name)),
        }
    }
    if let Err(e) = write_lock(&lock) {
        notices.push(format!("could not write the lock file: {e:#}"));
    }
    notices
}

/// Install missing packages; respect the lock file (lazy.nvim `sync`).
pub fn sync(cfg: &serde_json::Value, log: Log) -> Result<()> {
    let mut lock = read_lock()?;
    let specs = specs(cfg);
    for s in &specs {
        log(format!("● {}", s.name));
        if let Some(d) = &s.dir {
            log(format!("  ⎿ local directory {}", d.display()));
            continue;
        }
        install_one(s, &mut lock, log)?;
    }
    lock.packages.retain(|k, _| specs.iter().any(|s| &s.name == k && s.dir.is_none()));
    write_lock(&lock)
}

/// Fetch and move every (or the named) package to its newest allowed revision.
pub fn upgrade(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let mut lock = read_lock()?;
    for s in specs(cfg) {
        if only.is_some_and(|o| o != s.name) || s.dir.is_some() {
            continue;
        }
        log(format!("● {}", s.name));
        if s.exact_pin() && lock.packages.get(&s.name).is_some_and(|e| e.url == s.url) {
            log("  ⎿ pinned (commit / rev = \"=…\" / pin = true): skipped".into());
            continue;
        }
        let (dir, _changed) = ensure_clone(&s, log)?;
        git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"])?;
        let target = resolve(&dir, &s.target)?;
        let old = lock.packages.get(&s.name).map(|e| e.commit.clone());
        if !local_changes(&dir).is_empty() {
            flag_local_changes(&dir, log);
        }
        let commit = match checkout(&dir, &target) {
            Ok(c) => c,
            Err(e) => {
                log(format!("  ⎿ stopped: {e:#} (resolve the local changes, then upgrade again)"));
                continue;
            }
        };
        match old {
            Some(o) if o == commit => log("  ⎿ up to date".into()),
            Some(o) => log(format!("  ⎿ {} → {}", short(&o), short(&commit))),
            None => log(format!("  ⎿ {}", short(&commit))),
        }
        lock.packages.insert(s.name.clone(), LockEntry { url: s.url.clone(), commit, rev: s.target.descriptor() });
    }
    write_lock(&lock)
}

/// Put every checkout back on the commit recorded in the lock (lazy.nvim `restore`); the lock
/// itself is never changed. A checkout with local edits is left alone and reported.
pub fn restore(cfg: &serde_json::Value, log: Log) -> Result<()> {
    let lock = read_lock()?;
    for s in specs(cfg) {
        if s.dir.is_some() {
            continue;
        }
        log(format!("● {}", s.name));
        let Some(e) = lock.packages.get(&s.name).filter(|e| e.url == s.url) else {
            log("  ⎿ not in the lock (run `mare pkg sync`): skipped".into());
            continue;
        };
        let (dir, _) = ensure_clone(&s, log)?;
        if !local_changes(&dir).is_empty() {
            flag_local_changes(&dir, log);
            log("  ⎿ left as is (restoring would discard local changes)".into());
            continue;
        }
        let commit = match checkout(&dir, &e.commit) {
            Ok(c) => c,
            Err(_) => {
                fetch(&dir);
                checkout(&dir, &e.commit)?
            }
        };
        log(format!("  ⎿ {}", short(&commit)));
    }
    Ok(())
}

/// One row of `mare pkg list` / the `/pkg` panel.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub name: String,
    pub url: String,
    pub dir: String,
    pub local: bool,
    pub installed: bool,
    pub commit: Option<String>,
    pub dirty: bool,
    pub problem: Option<String>,
    pub constraint: Option<String>,
}

pub fn status(cfg: &serde_json::Value) -> Result<Vec<Status>> {
    let lock = read_lock()?;
    Ok(specs(cfg)
        .into_iter()
        .map(|s| {
            let dir = s.root();
            let installed = dir.exists();
            let checkout = checkout_dir(&s.name);
            Status {
                local: s.dir.is_some(),
                installed,
                commit: lock.packages.get(&s.name).map(|e| e.commit.clone()),
                dirty: installed && s.dir.is_none() && !local_changes(&checkout).is_empty(),
                problem: if installed { blocked(&dir) } else { None },
                constraint: s.target.descriptor(),
                dir: dir.to_string_lossy().into_owned(),
                url: s.url,
                name: s.name,
            }
        })
        .collect())
}

pub fn list(cfg: &serde_json::Value, log: Log) -> Result<()> {
    for s in status(cfg)? {
        let state = if s.local {
            "local directory"
        } else if !s.installed {
            "missing (run `mare pkg sync`)"
        } else if s.problem.is_some() {
            "not loaded (see mare doctor)"
        } else if s.dirty {
            "installed, local changes"
        } else {
            "installed"
        };
        let commit = s.commit.as_deref().map(short).unwrap_or("-");
        log(format!("{:<36} {:<14} {}", s.name, commit, state));
    }
    Ok(())
}

pub fn remove_unused(cfg: &serde_json::Value, log: Log) -> Result<()> {
    read_lock()?; // a corrupt lock stops every pkg command, this one included
    let keep: Vec<PathBuf> = specs(cfg).iter().filter(|s| s.dir.is_none()).map(|s| checkout_dir(&s.name)).collect();
    let root = mare_shared::paths::packages_dir();
    for owner in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for repo in std::fs::read_dir(owner.path()).into_iter().flatten().flatten() {
            let p = repo.path();
            if p.join(".git").exists() && !keep.contains(&p) {
                log(format!("removing {}", p.display()));
                std::fs::remove_dir_all(&p)?;
            }
        }
    }
    Ok(())
}

// ---- extras (SPEC §3.3 part 3.5, after LazyVim) -------------------------------------------------

/// `~/.config/mare/extras.json` (LazyVim `lazyvim.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtrasFile {
    #[serde(default = "lock_version")]
    pub version: u32,
    #[serde(default)]
    pub extras: Vec<String>,
}

impl Default for ExtrasFile {
    fn default() -> Self {
        Self { version: 1, extras: vec![] }
    }
}

fn extras_path() -> PathBuf {
    mare_shared::paths::config_dir().join("extras.json")
}

pub fn read_extras() -> Result<ExtrasFile> {
    let p = extras_path();
    match std::fs::read_to_string(&p) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("{} is not valid", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ExtrasFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn write_extras(f: &ExtrasFile) -> Result<()> {
    write_json_atomic(&extras_path(), f)
}

/// One extra: a plugin of the catalog with its manifest.
#[derive(Debug, Clone, Serialize)]
pub struct Extra {
    /// `category.name`
    pub name: String,
    pub plugin: String,
    pub category: String,
    pub description: String,
    pub required: Vec<String>,
    pub optional: Vec<String>,
    pub conflicts: Vec<String>,
    pub enabled: bool,
    pub recommended: bool,
    /// a Lua file returning `function(ctx) -> bool` (evaluated by the pkg plugin)
    pub recommend_lua: Option<String>,
    pub version: Option<String>,
    pub news: Option<String>,
}

fn catalog_dir() -> PathBuf {
    checkout_dir(EXTRAS_REPO)
}

/// The catalog (empty until `signalridge/mare-plugins` is installed).
pub fn catalog() -> Vec<(String, PathBuf, Manifest)> {
    let mut out = vec![];
    let root = catalog_dir().join("plugins");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).collect();
    dirs.sort();
    for d in dirs {
        let Ok(Some(m)) = manifest(&d) else { continue };
        let Some(cat) = m.category.clone() else { continue };
        let plugin = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        out.push((format!("{cat}.{plugin}"), d, m));
    }
    out
}

/// A marker file of the project, from `cwd` up to the filesystem root.
fn has_root_marker(cwd: &Path, markers: &[String]) -> bool {
    cwd.ancestors().any(|d| markers.iter().any(|m| d.join(m).exists()))
}

fn on_path(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            let f = d.join(cmd);
            f.is_file() || (cfg!(windows) && d.join(format!("{cmd}.exe")).is_file())
        })
    })
}

/// The catalog with enabled / recommended flags for this project. Recommended: its `root`
/// markers are found from `cwd` up, or a `cmd` is on PATH; never one that conflicts with an
/// enabled extra (LazyVim `util/extras.lua:118`). Only a mark — nothing is installed.
pub fn extras(cwd: &Path) -> Result<Vec<Extra>> {
    let enabled = read_extras()?.extras;
    let cat = catalog();
    let conflicts_enabled = |name: &str, m: &Manifest| {
        m.conflicts.iter().any(|c| enabled.contains(c))
            || cat.iter().any(|(n, _, other)| enabled.contains(n) && other.conflicts.iter().any(|c| c == name))
    };
    Ok(cat
        .iter()
        .map(|(name, dir, m)| {
            let on = enabled.contains(name);
            let rec = m.recommended.as_ref().is_some_and(|r| {
                (!r.root.is_empty() && has_root_marker(cwd, &r.root)) || r.cmd.iter().any(|c| on_path(c))
            }) && !on
                && !conflicts_enabled(name, m);
            let news = dir.join("NEWS.md");
            Extra {
                name: name.clone(),
                plugin: dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                category: m.category.clone().unwrap_or_default(),
                description: m.description.clone().unwrap_or_default(),
                required: m.packages.required.clone(),
                optional: m.packages.optional.clone(),
                conflicts: m.conflicts.clone(),
                enabled: on,
                recommended: rec,
                recommend_lua: m
                    .recommended
                    .as_ref()
                    .and_then(|r| r.lua.as_ref())
                    .map(|l| dir.join(l).to_string_lossy().into_owned()),
                version: m.version.clone(),
                news: news.exists().then(|| news.to_string_lossy().into_owned()),
            }
        })
        .collect())
}

/// Turn an extra on or off in extras.json. Enabling one that conflicts with an enabled extra is
/// refused with the conflict named.
pub fn set_extra(name: &str, on: bool) -> Result<()> {
    let mut f = read_extras()?;
    if on {
        let cat = catalog();
        let Some((_, _, m)) = cat.iter().find(|(n, _, _)| n == name) else {
            bail!("no extra named {name} (is {EXTRAS_REPO} installed?)");
        };
        for other in &f.extras {
            let theirs =
                cat.iter().find(|(n, _, _)| n == other).map(|(_, _, m)| m.conflicts.clone()).unwrap_or_default();
            if m.conflicts.contains(other) || theirs.iter().any(|c| c == name) {
                bail!("{name} conflicts with the enabled extra {other} — turn that off first");
            }
        }
        if !f.extras.iter().any(|e| e == name) {
            f.extras.push(name.to_string());
        }
    } else {
        f.extras.retain(|e| e != name);
    }
    write_extras(&f)
}

/// The catalog's rename table (`extras.toml` at the repo root, LazyVim `renamed_extras` /
/// `deprecated_extras`).
#[derive(Debug, Default, Deserialize)]
struct Renames {
    #[serde(default)]
    renamed: BTreeMap<String, String>,
    #[serde(default)]
    deprecated: BTreeMap<String, String>,
}

/// At startup: apply the catalog's renames to extras.json and drop deprecated extras, writing
/// it back when something changed. Returns notices.
pub fn migrate_extras() -> Vec<String> {
    let Ok(s) = std::fs::read_to_string(catalog_dir().join("extras.toml")) else { return vec![] };
    let Ok(table) = toml::from_str::<Renames>(&s) else {
        return vec![format!("{EXTRAS_REPO}/extras.toml is not valid; extras.json left as is")];
    };
    let Ok(mut f) = read_extras() else { return vec![] };
    let mut notices = vec![];
    let mut out: Vec<String> = vec![];
    for e in &f.extras {
        if let Some(new) = table.renamed.get(e) {
            notices.push(format!("extra {e} is now {new} (extras.json updated)"));
            if !out.contains(new) {
                out.push(new.clone());
            }
        } else if let Some(why) = table.deprecated.get(e) {
            notices.push(format!("extra {e} was removed: {why} (dropped from extras.json)"));
        } else if !out.contains(e) {
            out.push(e.clone());
        }
    }
    if out != f.extras {
        f.extras = out;
        if let Err(e) = write_extras(&f) {
            notices.push(format!("could not update extras.json: {e:#}"));
        }
    }
    notices
}

/// Packages the enabled extras need: the catalog repo with just those plugins, plus each
/// extra's required packages (explicit init.lua declarations take precedence in [`specs`]).
fn implicit_extra_specs() -> Vec<PackageSpec> {
    let Ok(f) = read_extras() else { return vec![] };
    if f.extras.is_empty() {
        return vec![];
    }
    let cat = catalog();
    let mut plugins = vec![];
    let mut required: Vec<String> = vec![];
    for e in &f.extras {
        match cat.iter().find(|(n, _, _)| n == e) {
            Some((_, dir, m)) => {
                plugins.push(dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                for r in &m.packages.required {
                    if !required.contains(r) {
                        required.push(r.clone());
                    }
                }
            }
            // catalog not installed yet: enable by the plugin part of the name
            None => plugins.push(e.split_once('.').map(|(_, p)| p).unwrap_or(e).to_string()),
        }
    }
    let mut out: Vec<PackageSpec> =
        required.iter().filter_map(|r| parse_spec(&serde_json::json!({ "name": r }))).collect();
    if let Some(mut repo) = parse_spec(&serde_json::json!({ "name": EXTRAS_REPO })) {
        repo.only = Some(plugins);
        repo.dependencies = required;
        out.push(repo);
    }
    out
}

/// Fetch the catalog (clone the extras repo without enabling anything) so `/pkg` can list it.
pub fn fetch_catalog(log: Log) -> Result<()> {
    let s = parse_spec(&serde_json::json!({ "name": EXTRAS_REPO })).expect("valid spec");
    let (dir, _) = ensure_clone(&s, log)?;
    fetch(&dir);
    let target = resolve(&dir, &s.target)?;
    checkout(&dir, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_parse_targets_subdirs_local_dirs_and_order_dependencies_first() {
        let cfg = serde_json::json!({ "packages": [
            { "name": "a/app", "dependencies": ["b/lib"], "version": "^1.2" },
            { "name": "me/mono", "subdir": "mare", "tag": "v2" },
            { "name": "b/lib", "commit": "abc123" },
            { "dir": "/tmp/local-plugin" },
            { "name": "off/pkg", "enabled": false },
        ]});
        let s = specs(&cfg);
        let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["b/lib", "a/app", "me/mono", "local-plugin"], "dependency first, disabled dropped");
        assert_eq!(s[1].target, Target::Version("^1.2".into()));
        assert!(s[0].exact_pin(), "a commit is an exact pin");
        assert_eq!(s[2].subdir.as_deref(), Some("mare"));
        assert!(s[2].root().ends_with("me/mono/mare"));
        assert_eq!(s[3].dir.as_deref(), Some(Path::new("/tmp/local-plugin")));
        assert_eq!(s[1].url, "https://github.com/a/app.git");
    }

    #[test]
    fn requires_blocks_packages_for_another_mare_version() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("mare-pkg.toml"), "requires = \">=99.0\"\n").unwrap();
        assert!(blocked(d.path()).unwrap().contains("needs mare >=99.0"));
        std::fs::write(d.path().join("mare-pkg.toml"), "requires = \">=0.0.1\"\n").unwrap();
        assert!(blocked(d.path()).is_none());
    }
}
