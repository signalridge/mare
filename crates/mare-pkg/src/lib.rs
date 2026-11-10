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
//!   changed), `upgrade` moves to the newest revision allowed (and lists the new commits),
//!   `restore` puts checkouts back on the lock, `clean` removes checkouts no longer declared and
//!   stale lock entries (lazy.nvim `manage/`, Yazi `ya pkg`);
//! - every package succeeds or fails on its own and the lock is written as soon as one is done
//!   (Yazi `package.rs`); fetches run in parallel up to `mare.o.pkg.concurrency` (lazy.nvim
//!   `concurrency`, default 8); a disabled package keeps its lock entry (lazy `lock.lua`);
//! - missing packages are installed at startup before plugins load ([`install_missing`]);
//! - a lock entry records a content hash of the checkout ([`content_hash`], Yazi `hash.rs`),
//!   checked by `restore` and at startup; an older lock without one is accepted;
//! - besides `plugins/`, a package's `skills/`, `prompts/`, `themes/` and `types/` are found
//!   through [`content_dirs`] (`types/` mirrored for LuaLS by [`refresh_types`]);
//! - a package's `mare-pkg.toml` may say `requires = ">=0.4"`; an unsatisfied requirement keeps
//!   it from loading ([`problems`] says why); its `dependencies` order the load;
//! - extras (SPEC §3.3 part 3.5, after LazyVim): the plugins of `signalridge/mare-plugins` (and
//!   of `mare.o.pkg.extras_sources`) are the extras catalog, enabled in
//!   `~/.config/mare/extras.json`.
//!
//! Sources (SPEC §3.3 part one): short names expand through `mare.o.pkg.url_format`, full
//! addresses follow git's rules, only https / ssh / file transports are used ([`source`]); git
//! never prompts and every call has a timeout and can be cancelled ([`git`], [`with_cancel`]);
//! checkouts live in `<data>/packages/<host>/<path>` and are cloned into a temporary directory
//! first, then renamed into place (lazy.nvim `task/git.lua` clone flags).
//!
//! A checkout with local edits is flagged, never refused — and never deleted by `clean`.

mod git;
pub mod source;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub use git::{DEFAULT_TIMEOUT, cancelled, with_cancel};
pub use source::{DEFAULT_URL_FORMAT, checkout_dir};

/// The extras catalog: its plugins are the official optional plugins.
pub const EXTRAS_REPO: &str = "signalridge/mare-plugins";

/// lazy.nvim `core/config.lua` `concurrency` default for git operations.
pub const DEFAULT_CONCURRENCY: usize = 8;

/// `extras.json` format version this mare writes (older files are migrated when written back).
pub const EXTRAS_VERSION: u32 = 1;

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
    /// `name = "…"` next to the source: only what's shown (lazy.nvim)
    pub display: Option<String>,
    pub url: String,
    pub target: Target,
    pub only: Option<Vec<String>>,
    pub subdir: Option<String>,
    /// a local package (lazy.nvim `dir`): loaded from there, never installed or locked
    pub dir: Option<PathBuf>,
    pub dependencies: Vec<String>,
    /// `pin = true`: `upgrade` leaves it alone
    pub pin: bool,
    /// `submodules = false` skips git submodules (lazy.nvim `submodules`)
    pub submodules: bool,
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
        let mut d = checkout_dir(&self.url);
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LockEntry {
    pub url: String,
    pub commit: String,
    /// the constraint from init.lua this entry was locked for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// the branch the package follows (the declared one, else the default branch; lazy.nvim
    /// `lock.lua` records it too)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `sha256:<hex>` of the checkout's files when it was locked (Yazi `hash.rs`), verified by
    /// `restore` and at startup ([`problems`]); an older lock without one is accepted as is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// A log line sink (the CLI prints; `/pkg` collects).
pub type Log<'a> = &'a mut dyn FnMut(String);

/// `mare.o.pkg = { url_format, allow_insecure, timeout, concurrency, extras_sources }`.
#[derive(Debug, Clone)]
pub struct PkgOptions {
    /// short names expand through this (`%s` = the name); lazy.nvim `git.url_format`
    pub url_format: String,
    /// allow plain `http://` and `git://`
    pub allow_insecure: bool,
    /// per git operation (`timeout` in seconds); lazy.nvim `git.timeout`
    pub timeout: Duration,
    /// packages fetched at the same time (lazy.nvim `concurrency`)
    pub concurrency: usize,
    /// more extras catalogs besides `signalridge/mare-plugins`
    pub extras_sources: Vec<String>,
}

impl Default for PkgOptions {
    fn default() -> Self {
        Self {
            url_format: DEFAULT_URL_FORMAT.into(),
            allow_insecure: false,
            timeout: DEFAULT_TIMEOUT,
            concurrency: DEFAULT_CONCURRENCY,
            extras_sources: vec![],
        }
    }
}

impl PkgOptions {
    pub fn from_config(cfg: &serde_json::Value) -> Self {
        let mut o = Self::default();
        let Some(p) = cfg.get("pkg") else { return o };
        if let Some(f) = p.get("url_format").and_then(|v| v.as_str()).filter(|f| f.contains("%s")) {
            o.url_format = f.to_string();
        }
        if let Some(b) = p.get("allow_insecure").and_then(|v| v.as_bool()) {
            o.allow_insecure = b;
        }
        if let Some(t) = p.get("timeout").and_then(|v| v.as_f64()).filter(|t| t.is_finite() && *t > 0.0) {
            o.timeout = Duration::from_secs_f64(t);
        }
        if let Some(n) = p.get("concurrency").and_then(|v| v.as_u64()).filter(|n| *n > 0) {
            o.concurrency = n.min(64) as usize;
        }
        o.extras_sources = str_list(p.get("extras_sources"));
        o
    }

    fn git(&self, dir: Option<&Path>, args: &[&str]) -> Result<String> {
        git::run(dir, args, self.timeout, self.allow_insecure)
    }
}

fn expand_home(p: &str) -> PathBuf {
    if p == "~" {
        return dirs_home();
    }
    match p.strip_prefix("~/").or_else(|| if cfg!(windows) { p.strip_prefix("~\\") } else { None }) {
        Some(rest) => dirs_home().join(rest),
        None => PathBuf::from(p),
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| if cfg!(windows) { std::env::var_os("USERPROFILE") } else { None })
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn str_list(v: Option<&serde_json::Value>) -> Vec<String> {
    match v {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

fn is_disabled(t: &serde_json::Value) -> bool {
    t.get("enabled").and_then(|v| v.as_bool()) == Some(false)
}

/// A declaration, enabled or not (`None` when it can't name a package or its subdir escapes).
fn parse_any(t: &serde_json::Value, o: &PkgOptions) -> Option<PackageSpec> {
    let get = |k: &str| t.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let dir = get("dir").map(|d| expand_home(&d));
    let name =
        get("name").or_else(|| dir.as_ref().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())))?;
    let subdir = get("subdir");
    // a subdir is joined onto the checkout to load from: it stays inside it
    if subdir.as_deref().is_some_and(|d| {
        Path::new(d).components().any(|c| !matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
    }) {
        return None;
    }
    let url = get("url").unwrap_or_else(|| source::expand(&name, &o.url_format));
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
        display: get("display"),
        url,
        target,
        only,
        subdir,
        dir,
        dependencies: str_list(t.get("dependencies")),
        pin: t.get("pin").and_then(|v| v.as_bool()).unwrap_or(false),
        submodules: t.get("submodules").and_then(|v| v.as_bool()).unwrap_or(true),
        name,
    })
}

fn parse_spec(t: &serde_json::Value, o: &PkgOptions) -> Option<PackageSpec> {
    if is_disabled(t) {
        return None;
    }
    parse_any(t, o)
}

fn declarations(cfg: &serde_json::Value) -> Vec<serde_json::Value> {
    cfg.get("packages").and_then(|v| v.as_array()).cloned().unwrap_or_default()
}

/// Enabled packages in load order: dependencies (declared, or from a package's
/// `mare-pkg.toml`) before the packages that need them, otherwise declaration order (lazy.nvim;
/// no priority table). Includes the packages enabled extras need.
pub fn specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let o = PkgOptions::from_config(cfg);
    let decl = declarations(cfg);
    // an explicit `enabled = false` in init.lua wins over anything extras would add
    let disabled: BTreeSet<String> = decl
        .iter()
        .filter(|t| is_disabled(t))
        .filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    let mut list: Vec<PackageSpec> = decl.iter().filter_map(|t| parse_spec(t, &o)).collect();
    for extra in implicit_extra_specs(cfg).0 {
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
    // a package's own manifest may name dependencies too: they order the load
    for s in &mut list {
        let root = s.root();
        if let Ok(Some(m)) = manifest(&root) {
            for d in m.dependencies {
                if !s.dependencies.contains(&d) {
                    s.dependencies.push(d);
                }
            }
        }
    }
    order(list)
}

/// Declared packages that are disabled (`enabled = false`, or only needed by a disabled one):
/// not installed or loaded, but listed and kept in the lock.
pub fn disabled_specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let o = PkgOptions::from_config(cfg);
    declarations(cfg).iter().filter(|t| is_disabled(t)).filter_map(|t| parse_any(t, &o)).collect()
}

/// Every declared package name, enabled or not (lock entries of these are kept).
fn declared_names(cfg: &serde_json::Value) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = specs(cfg).into_iter().filter(|s| s.dir.is_none()).map(|s| s.name).collect();
    out.extend(disabled_specs(cfg).into_iter().filter(|s| s.dir.is_none()).map(|s| s.name));
    out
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

/// Move checkouts from the old name-only layout (`<data>/packages/<name>`) to
/// `<data>/packages/<host>/<path>`, once: afterwards the old directory is gone.
fn migrate_legacy(specs: &[PackageSpec]) {
    for s in specs.iter().filter(|s| s.dir.is_none()) {
        migrate_legacy_one(&s.name, &s.url);
    }
}

fn migrate_legacy_one(name: &str, url: &str) {
    let Some(old) = source::legacy_checkout_dir(name) else { return };
    let new = checkout_dir(url);
    if old == new || !old.join(".git").exists() || new.join(".git").exists() || new.starts_with(&old) {
        return;
    }
    // a move that fails leaves the old checkout: a fresh clone follows and `clean` removes it
    let moved = new.parent().is_some_and(|p| std::fs::create_dir_all(p).is_ok()) && std::fs::rename(&old, &new).is_ok();
    if moved {
        prune_empty_parents(&old);
    }
}

/// Remove now-empty directories from `p`'s parent up to the packages root.
fn prune_empty_parents(p: &Path) {
    let root = mare_shared::paths::packages_dir();
    let mut cur = p.parent();
    while let Some(d) = cur {
        if d == root || !d.starts_with(&root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        cur = d.parent();
    }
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
    /// other extras this one needs (enabled with it; the panel shows "needed by")
    #[serde(default)]
    pub extras: Vec<String>,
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

// ---- package contents (SPEC §3.3 part two) ------------------------------------------------------

/// What a package may ship besides `plugins/`: `skills/`, `prompts/`, `themes/` and `types/`
/// (LuaLS definitions).
pub const CONTENT_KINDS: &[&str] = &["skills", "prompts", "themes", "types"];

/// `(package, <root>/<kind>)` of the installed, loadable packages that have that directory, in
/// load order. `only` narrows a package's plugins, not its other contents.
pub fn content_dirs(cfg: &serde_json::Value, kind: &str) -> Vec<(String, PathBuf)> {
    if !CONTENT_KINDS.contains(&kind) {
        return vec![];
    }
    installed(cfg)
        .into_iter()
        .filter_map(|p| {
            let d = p.dir.join(kind);
            d.is_dir().then_some((p.name, d))
        })
        .collect()
}

/// Where the packages' `types/` are mirrored for LuaLS (`.luarc.json` `workspace.library` lists
/// it next to the runtime types): one directory per package.
pub fn types_dir() -> PathBuf {
    mare_shared::paths::data_dir().join("package-types")
}

/// Mirror every installed package's `types/*.lua` into [`types_dir`]; files already identical
/// are left alone and those of packages no longer installed are removed.
pub fn refresh_types(cfg: &serde_json::Value) -> Result<()> {
    let root = types_dir();
    let mut want: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for (name, dir) in content_dirs(cfg, "types") {
        let seg: String =
            name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
        for (rel, f) in walk_files(&dir) {
            if rel.ends_with(".lua") && f.is_file() {
                want.insert(root.join(&seg).join(&rel), std::fs::read(&f)?);
            }
        }
    }
    if want.is_empty() && !root.exists() {
        return Ok(());
    }
    for (_, f) in walk_files(&root) {
        if !want.contains_key(&f) {
            let _ = std::fs::remove_file(&f);
            let mut p = f.parent().map(Path::to_path_buf);
            while let Some(d) = p.filter(|d| *d != root && std::fs::remove_dir(d).is_ok()) {
                p = d.parent().map(Path::to_path_buf);
            }
        }
    }
    for (p, bytes) in want {
        if std::fs::read(&p).ok().as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, bytes).with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(())
}

/// Every file under `dir` (symlinks not followed, `.git` skipped) as (`/`-separated relative
/// path, full path), sorted by the relative path.
fn walk_files(dir: &Path) -> Vec<(String, PathBuf)> {
    fn go(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                go(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap_or(&p);
                let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                out.push((rel.join("/"), p));
            }
        }
    }
    let mut out = vec![];
    go(dir, dir, &mut out);
    out.sort();
    out
}

// ---- content hash (Yazi `hash.rs`) --------------------------------------------------------------

/// `sha256:<hex>` over a checkout's files (paths and contents; a symlink by its target; `.git`
/// left out): what the lock records next to the commit.
pub fn content_hash(dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for (rel, p) in walk_files(dir) {
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&p)?;
            h.update(b"L\0");
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update(target.to_string_lossy().replace('\\', "/").as_bytes());
        } else {
            let bytes = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
            h.update(b"F\0");
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
        h.update(b"\0");
    }
    Ok(format!("sha256:{}", h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// Nothing in the checkout differs from its HEAD per git: no edits, no untracked or ignored
/// files (a hash taken then is the commit's content).
fn pristine(o: &PkgOptions, dir: &Path) -> bool {
    o.git(Some(dir), &["status", "--porcelain", "--ignored", "--untracked-files=all"])
        .is_ok_and(|s| s.trim().is_empty())
}

/// The hash to lock for a checkout at `commit`: taken when the checkout is pristine (and then it
/// must match the previous entry's hash for the same commit — never silently re-locked);
/// otherwise the previous entry's hash for the same commit is kept (none for a new commit).
fn lock_hash(o: &PkgOptions, dir: &Path, commit: &str, prev: Option<&LockEntry>) -> Result<Option<String>> {
    let prev = prev.filter(|e| e.commit == commit).and_then(|e| e.hash.clone());
    if !pristine(o, dir) {
        return Ok(prev);
    }
    let have = content_hash(dir)?;
    if let Some(want) = prev
        && want != have
    {
        bail!(
            "content hash mismatch at the locked commit {} (lock {want}, checkout {have}): its files differ from what was locked — delete {} and run `mare pkg sync` to reinstall",
            short(commit),
            dir.display()
        );
    }
    Ok(Some(have))
}

enum HashCheck {
    /// matches, or there's no hash to compare (an older lock)
    Ok,
    /// not comparable: local edits / untracked files / another commit checked out
    Skipped(String),
    Mismatch(String),
}

fn verify_hash(o: &PkgOptions, dir: &Path, e: &LockEntry) -> HashCheck {
    let Some(want) = &e.hash else { return HashCheck::Ok };
    let have = match content_hash(dir) {
        Ok(h) => h,
        Err(err) => return HashCheck::Mismatch(format!("content hash not computed: {err:#}")),
    };
    if &have == want {
        return HashCheck::Ok;
    }
    if head(o, dir).as_deref() != Some(e.commit.as_str()) {
        return HashCheck::Skipped("not at the locked commit".into());
    }
    if !pristine(o, dir) {
        return HashCheck::Skipped("local changes or untracked files".into());
    }
    HashCheck::Mismatch(format!(
        "content hash mismatch at the locked commit {} (lock {want}, checkout {have}): its files differ from what was locked — delete {} and run `mare pkg sync` to reinstall",
        short(&e.commit),
        dir.display()
    ))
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

/// The lock shared by parallel workers: each finished package is written at once.
struct SharedLock(Mutex<LockFile>);

impl SharedLock {
    fn get(&self, name: &str) -> Option<LockEntry> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).packages.get(name).cloned()
    }
    fn commit(&self, name: &str, e: LockEntry) -> Result<()> {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if l.packages.get(name) == Some(&e) {
            return Ok(());
        }
        l.packages.insert(name.to_string(), e);
        write_lock(&l).context("writing the lock file")
    }
    fn into_inner(self) -> LockFile {
        self.0.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

// ---- git ----------------------------------------------------------------------------------------

/// Local edits in a checkout: modified or deleted tracked files (lazy.nvim `task/git.lua`
/// `status`: `git ls-files -d -m`); untracked files never block a checkout.
fn local_changes(o: &PkgOptions, dir: &Path) -> String {
    let out = o.git(Some(dir), &["ls-files", "-d", "-m"]).unwrap_or_default();
    let mut seen = BTreeSet::new();
    out.lines().filter(|l| !l.is_empty() && seen.insert(*l)).collect::<Vec<_>>().join("\n")
}

/// Flag (never refuse) a checkout the user edited: it still loads, with their changes.
fn flag_local_changes(o: &PkgOptions, dir: &Path, log: Log) {
    let dirty = local_changes(o, dir);
    if !dirty.is_empty() {
        log("  ⚠ local changes (kept; the package loads with them):".into());
        for l in dirty.lines().take(10) {
            log(format!("    {l}"));
        }
    }
}

/// A clone / fetch failure with what to check: credentials are never prompted for, so a private
/// repository the system git can't authenticate to fails right away (SPEC §3.3).
fn remote_error(e: anyhow::Error, url: &str) -> anyhow::Error {
    let msg = format!("{e:#}");
    if msg.contains("cancelled") || msg.contains("timed out") {
        return e;
    }
    if git::is_auth_failure(&msg) {
        anyhow::anyhow!(
            "authentication failed (mare never prompts for credentials; the system git's credential helper / ssh agent must have them) — check with `git ls-remote {url}`: {msg}"
        )
    } else {
        anyhow::anyhow!("{msg} — check with `git ls-remote {url}`")
    }
}

fn stop_if_cancelled() -> Result<()> {
    if cancelled() {
        bail!("cancelled");
    }
    Ok(())
}

/// Clone into a temporary directory next to the checkout, then rename it into place (lazy.nvim
/// clones with a `.cloning` marker; Yazi `git.rs` the same idea): an interrupted clone never
/// looks installed. `core.autocrlf=false`, `--filter=blob:none`, submodules unless
/// `submodules = false` (lazy.nvim `task/git.lua` clone).
fn safe_clone(o: &PkgOptions, s: &PackageSpec, dir: &Path) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let parent = dir.parent().context("checkout directory has no parent")?;
    std::fs::create_dir_all(parent)?;
    let leaf = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "pkg".into());
    let tmp = parent.join(format!(".{leaf}.cloning-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&tmp);
    let tmp_s = tmp.to_string_lossy().into_owned();
    let mut args = vec!["clone", "--quiet", "--filter=blob:none", "--origin=origin", "-c", "core.autocrlf=false"];
    if s.submodules {
        args.push("--recurse-submodules");
    }
    args.extend(["--", &s.url, &tmp_s]);
    if let Err(e) = o.git(None, &args) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(remote_error(e, &s.url));
    }
    if dir.exists() {
        // a leftover without .git (an interrupted older clone): replaced
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::rename(&tmp, dir).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp);
    })?;
    Ok(())
}

/// Clone if missing; if the checkout's `origin` is not the configured URL (the source changed in
/// init.lua, e.g. https ↔ ssh of the same repository), repoint it and fetch.
/// Returns (dir, source_changed).
fn ensure_clone(o: &PkgOptions, s: &PackageSpec, log: Log) -> Result<(PathBuf, bool)> {
    source::check(&s.url, o.allow_insecure)?;
    if source::climbs_out(&s.url) {
        bail!("{}: a `..` path segment would put the checkout outside the packages directory", s.url);
    }
    migrate_legacy_one(&s.name, &s.url);
    let dir = checkout_dir(&s.url);
    if !source::under_packages(&dir) {
        bail!("{}: checkout directory {} is outside the packages directory", s.url, dir.display());
    }
    if !dir.join(".git").exists() {
        log(format!("  cloning {} …", s.url));
        safe_clone(o, s, &dir)?;
        return Ok((dir, false));
    }
    let origin = o.git(Some(&dir), &["remote", "get-url", "origin"]).unwrap_or_default();
    if origin != s.url {
        log(format!("  source changed: {origin} → {}", s.url));
        if o.git(Some(&dir), &["remote", "set-url", "origin", &s.url]).is_err() {
            o.git(Some(&dir), &["remote", "add", "origin", &s.url])?;
        }
        o.git(Some(&dir), &["fetch", "--quiet", "--tags", "--force", "origin"]).map_err(|e| remote_error(e, &s.url))?;
        let _ = o.git(Some(&dir), &["remote", "set-head", "origin", "--auto"]);
        return Ok((dir, true));
    }
    Ok((dir, false))
}

/// The default branch tip of `origin` (after `remote set-head --auto`).
fn origin_head(o: &PkgOptions, dir: &Path) -> Result<String> {
    let _ = o.git(Some(dir), &["remote", "set-head", "origin", "--auto"]);
    o.git(Some(dir), &["rev-parse", "refs/remotes/origin/HEAD"])
}

/// The branch recorded in the lock: the declared one, else origin's default branch.
fn branch_of(o: &PkgOptions, dir: &Path, t: &Target) -> Option<String> {
    if let Target::Branch(b) = t {
        return Some(b.clone());
    }
    let r = o.git(Some(dir), &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).ok()?;
    let b = r.strip_prefix("origin/").unwrap_or(&r).to_string();
    (!b.is_empty()).then_some(b)
}

/// Semver tags (`v1.2.3` or `1.2.3`), newest last.
fn semver_tags(o: &PkgOptions, dir: &Path) -> Vec<(semver::Version, String)> {
    let mut tags: Vec<(semver::Version, String)> = o
        .git(Some(dir), &["tag", "--list"])
        .unwrap_or_default()
        .lines()
        .filter_map(|t| semver::Version::parse(t.trim_start_matches('v')).ok().map(|v| (v, t.to_string())))
        .collect();
    tags.sort();
    tags
}

/// The revision a target names in this checkout (fetched).
fn resolve(o: &PkgOptions, dir: &Path, t: &Target) -> Result<String> {
    Ok(match t {
        Target::Commit(c) => c.clone(),
        Target::Tag(tag) => format!("refs/tags/{tag}"),
        Target::Branch(b) => format!("refs/remotes/origin/{b}"),
        Target::Rev(r) => r.strip_prefix('=').unwrap_or(r).to_string(),
        Target::Version(v) => {
            let req =
                semver::VersionReq::parse(v).with_context(|| format!("version = \"{v}\" is not a semver range"))?;
            let tags = semver_tags(o, dir);
            match tags.iter().rev().find(|(ver, _)| req.matches(ver)) {
                Some((_, tag)) => format!("refs/tags/{tag}"),
                None => bail!("no tag matches version = \"{v}\""),
            }
        }
        Target::Latest => match semver_tags(o, dir).last() {
            Some((_, tag)) => format!("refs/tags/{tag}"),
            None => origin_head(o, dir)?,
        },
    })
}

fn checkout(o: &PkgOptions, dir: &Path, rev: &str, submodules: bool) -> Result<String> {
    o.git(Some(dir), &["checkout", "--quiet", "--detach", rev])?;
    if submodules && dir.join(".gitmodules").exists() {
        o.git(Some(dir), &["submodule", "update", "--init", "--recursive", "--quiet"])?;
    }
    o.git(Some(dir), &["rev-parse", "HEAD"])
}

fn head(o: &PkgOptions, dir: &Path) -> Option<String> {
    o.git(Some(dir), &["rev-parse", "HEAD"]).ok()
}

/// Best-effort fetch (offline is fine: the checkout may already have the revision); a
/// cancellation still stops the operation.
fn fetch(o: &PkgOptions, dir: &Path) -> Result<()> {
    let _ = o.git(Some(dir), &["fetch", "--quiet", "--tags", "origin"]);
    stop_if_cancelled()
}

fn short(c: &str) -> &str {
    &c[..c.len().min(12)]
}

/// The commits between two revisions, newest first (lazy.nvim `task/git.lua` log after an
/// update): at most 20 lines.
fn new_commits(o: &PkgOptions, dir: &Path, from: &str, to: &str) -> Vec<String> {
    let range = format!("{from}..{to}");
    o.git(Some(dir), &["log", "--oneline", "--no-decorate", "--no-color", "-n", "21", &range])
        .map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
        .map(|mut v| {
            if v.len() > 20 {
                v.truncate(20);
                v.push("…".into());
            }
            v
        })
        .unwrap_or_default()
}

/// Install one package at its locked commit (or the resolved target) and lock it.
fn install_one(o: &PkgOptions, s: &PackageSpec, lock: &SharedLock, log: Log) -> Result<()> {
    stop_if_cancelled()?;
    let (dir, changed) = ensure_clone(o, s, log)?;
    let locked = lock.get(&s.name).filter(|e| e.url == s.url && !changed);
    // init.lua's constraint changed since this entry was locked: init.lua wins (SPEC §3.3)
    let desc = s.target.descriptor();
    let constraint_changed = locked.as_ref().is_some_and(|e| e.rev != desc);
    if constraint_changed {
        log(format!(
            "  constraint changed in init.lua ({} → {}): checking out the new one",
            locked.as_ref().and_then(|e| e.rev.clone()).unwrap_or_else(|| "latest".into()),
            desc.clone().unwrap_or_else(|| "latest".into())
        ));
    }
    let target = match locked.as_ref().filter(|_| !constraint_changed) {
        Some(e) => e.commit.clone(),
        None => {
            fetch(o, &dir)?;
            resolve(o, &dir, &s.target)?
        }
    };
    let commit = match checkout(o, &dir, &target, s.submodules) {
        Ok(c) => c,
        Err(_) => {
            fetch(o, &dir)?;
            checkout(o, &dir, &target, s.submodules)?
        }
    };
    flag_local_changes(o, &dir, log);
    log(format!("  ⎿ {}", short(&commit)));
    let branch = branch_of(o, &dir, &s.target);
    let hash = lock_hash(o, &dir, &commit, locked.as_ref())?;
    lock.commit(&s.name, LockEntry { url: s.url.clone(), commit, rev: desc, branch, hash })
}

/// Run `f` for each package on up to `concurrency` threads (lazy.nvim runs tasks in parallel;
/// Yazi installs each package on its own). Packages sharing a checkout run one after the other.
/// The log gets each package's block (`● name` + its lines) as it finishes; the result has one
/// entry per package, in `items` order.
fn run_each<F>(o: &PkgOptions, items: &[PackageSpec], log: Log, f: F) -> Vec<(String, Result<()>)>
where
    F: Fn(&PackageSpec, Log) -> Result<()> + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    // group by checkout: two declarations of one repository never clone it at the same time
    let mut groups: Vec<Vec<usize>> = vec![];
    let mut seen: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for (i, s) in items.iter().enumerate() {
        let key = s.dir.clone().unwrap_or_else(|| checkout_dir(&s.url));
        match seen.get(&key) {
            Some(&g) => groups[g].push(i),
            None => {
                seen.insert(key, groups.len());
                groups.push(vec![i]);
            }
        }
    }
    let token = git::current_token();
    let next = AtomicUsize::new(0);
    let workers = o.concurrency.max(1).min(groups.len().max(1));
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<String>, Result<()>)>();
    let mut results: Vec<Option<Result<()>>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let (groups, next, f, token) = (&groups, &next, &f, token.clone());
            scope.spawn(move || {
                let work = || {
                    loop {
                        let g = next.fetch_add(1, Ordering::Relaxed);
                        let Some(group) = groups.get(g) else { break };
                        for &i in group {
                            let mut lines = vec![];
                            let r = if cancelled() {
                                Err(anyhow::anyhow!("cancelled"))
                            } else {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    f(&items[i], &mut |l| lines.push(l))
                                }))
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (panic)")))
                            };
                            if tx.send((i, lines, r)).is_err() {
                                return;
                            }
                        }
                    }
                };
                match &token {
                    Some(t) => with_cancel(t, work),
                    None => work(),
                }
            });
        }
        drop(tx);
        for (i, lines, r) in rx {
            log(format!("● {}", items[i].display.as_deref().unwrap_or(&items[i].name)));
            for l in lines {
                log(l);
            }
            if let Err(e) = &r {
                log(format!("  ✗ {e:#}"));
            }
            results[i] = Some(r);
        }
    });
    items
        .iter()
        .zip(results)
        .map(|(s, r)| (s.name.clone(), r.unwrap_or_else(|| Err(anyhow::anyhow!("not run")))))
        .collect()
}

/// One error naming every package that failed (the others succeeded and are locked).
fn failures(results: Vec<(String, Result<()>)>) -> Result<()> {
    let failed: Vec<(String, anyhow::Error)> =
        results.into_iter().filter_map(|(n, r)| r.err().map(|e| (n, e))).collect();
    if failed.is_empty() {
        return Ok(());
    }
    let mut msg = format!("{} package(s) failed (the others are done and locked):", failed.len());
    for (n, e) in &failed {
        use std::fmt::Write;
        let _ = write!(msg, "\n  {n}: {e:#}");
    }
    Err(anyhow::anyhow!(msg))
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

fn lock_file_exists() -> bool {
    mare_shared::paths::lock_file().exists()
}

/// Fetch and move every (or the named) package to its newest allowed revision; the new commits
/// are listed (update log).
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
    let results = run_each(&o, &todo, log, |s, log| {
        stop_if_cancelled()?;
        let locked = lock.get(&s.name);
        if s.exact_pin() && locked.as_ref().is_some_and(|e| e.url == s.url) {
            log("  ⎿ pinned (commit / rev = \"=…\" / pin = true): skipped".into());
            return Ok(());
        }
        let (dir, _changed) = ensure_clone(&o, s, log)?;
        o.git(Some(&dir), &["fetch", "--quiet", "--tags", "origin"]).map_err(|e| remote_error(e, &s.url))?;
        let target = resolve(&o, &dir, &s.target)?;
        let old = locked.as_ref().filter(|e| e.url == s.url).map(|e| e.commit.clone());
        if !local_changes(&o, &dir).is_empty() {
            flag_local_changes(&o, &dir, log);
        }
        let commit = match checkout(&o, &dir, &target, s.submodules) {
            Ok(c) => c,
            Err(e) => {
                stop_if_cancelled()?;
                bail!("{e:#} (resolve the local changes, then upgrade again)");
            }
        };
        match &old {
            Some(o2) if *o2 == commit => log("  ⎿ up to date".into()),
            Some(o2) => {
                log(format!("  ⎿ {} → {}", short(o2), short(&commit)));
                for c in new_commits(&o, &dir, o2, &commit) {
                    log(format!("    {c}"));
                }
            }
            None => log(format!("  ⎿ {}", short(&commit))),
        }
        let branch = branch_of(&o, &dir, &s.target);
        let hash = lock_hash(&o, &dir, &commit, locked.as_ref().filter(|e| e.url == s.url))?;
        lock.commit(&s.name, LockEntry { url: s.url.clone(), commit, rev: s.target.descriptor(), branch, hash })
    });
    let l = lock.into_inner();
    if !lock_file_exists() {
        write_lock(&l)?;
    }
    failures(results)
}

/// Put every checkout back on the commit recorded in the lock (lazy.nvim `restore`); the lock
/// itself is never changed. A checkout with local edits is left alone and reported.
pub fn restore(cfg: &serde_json::Value, log: Log) -> Result<()> {
    restore_only(cfg, None, log)
}

pub fn restore_only(cfg: &serde_json::Value, only: Option<&str>, log: Log) -> Result<()> {
    let o = PkgOptions::from_config(cfg);
    let lock = read_lock()?;
    let specs = specs(cfg);
    migrate_legacy(&specs);
    let todo: Vec<PackageSpec> =
        specs.into_iter().filter(|s| s.dir.is_none() && only.is_none_or(|n| n == s.name)).collect();
    let results = run_each(&o, &todo, log, |s, log| {
        stop_if_cancelled()?;
        let Some(e) = lock.packages.get(&s.name).filter(|e| e.url == s.url) else {
            log("  ⎿ not in the lock (run `mare pkg sync`): skipped".into());
            return Ok(());
        };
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
    });
    failures(results)
}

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
    migrate_legacy(&specs);
    let row = |s: PackageSpec, disabled: bool| {
        let dir = s.root();
        let installed = dir.exists();
        let checkout = checkout_dir(&s.url);
        let git_checkout = installed && s.dir.is_none() && checkout.join(".git").exists();
        let entry = lock.packages.get(&s.name);
        Status {
            local: s.dir.is_some(),
            installed,
            disabled,
            commit: if git_checkout { head(&o, &checkout) } else { None },
            locked: entry.map(|e| e.commit.clone()),
            branch: entry.and_then(|e| e.branch.clone()),
            dirty: git_checkout && !local_changes(&o, &checkout).is_empty(),
            problem: if installed && !disabled { blocked(&dir) } else { None },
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
    if !dir.join(".git").exists() {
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
    if !dir.join(".git").exists() {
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

fn find_spec(cfg: &serde_json::Value, name: &str) -> Result<PackageSpec> {
    specs(cfg)
        .into_iter()
        .chain(disabled_specs(cfg))
        .find(|s| s.name == name && s.dir.is_none())
        .with_context(|| format!("no declared package named {name}"))
}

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
    let mut lock = read_lock()?; // a corrupt lock stops every pkg command, this one included
    let specs = specs(cfg);
    migrate_legacy(&specs);
    let mut keep: Vec<PathBuf> = specs.iter().filter(|s| s.dir.is_none()).map(|s| checkout_dir(&s.url)).collect();
    keep.extend(catalog_dirs(&o));
    let target = match only {
        Some(n) => {
            let s = find_spec(cfg, n)?;
            let d = checkout_dir(&s.url);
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
            if p.join(".git").exists() {
                if keep.iter().any(|k| k.starts_with(&p)) || target.is_some_and(|t| t != p) {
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
            } else if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                walk(o, &p, keep, target, log)?;
            }
        }
        Ok(())
    }
    walk(&o, &mare_shared::paths::packages_dir(), &keep, target.as_deref(), log)?;
    if only.is_none() {
        let declared = declared_names(cfg);
        let stale: Vec<String> = lock.packages.keys().filter(|k| !declared.contains(*k)).cloned().collect();
        if !stale.is_empty() {
            for k in &stale {
                log(format!("lock: dropped {k} (no longer declared)"));
                lock.packages.remove(k);
            }
            write_lock(&lock)?;
        }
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
        Self { version: EXTRAS_VERSION, extras: vec![] }
    }
}

pub fn extras_path() -> PathBuf {
    mare_shared::paths::config_dir().join("extras.json")
}

/// extras.json; a newer format than this mare knows is refused (never rewritten), older ones
/// are migrated in memory and written back by the next change (LazyVim `lazyvim.json` version).
pub fn read_extras() -> Result<ExtrasFile> {
    let p = extras_path();
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            let f: ExtrasFile = serde_json::from_str(&s).with_context(|| format!("{} is not valid", p.display()))?;
            if f.version > EXTRAS_VERSION {
                bail!(
                    "{} has version {} (this mare knows {EXTRAS_VERSION}): written by a newer mare — upgrade mare",
                    p.display(),
                    f.version
                );
            }
            Ok(migrate_extras_file(f))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ExtrasFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Bring an older extras.json to [`EXTRAS_VERSION`] (version 0 = no version field yet: same
/// shape).
fn migrate_extras_file(mut f: ExtrasFile) -> ExtrasFile {
    f.version = EXTRAS_VERSION;
    f
}

/// Saved sorted and without duplicates (LazyVim sorts `lazyvim.json`).
fn write_extras(f: &ExtrasFile) -> Result<()> {
    let mut f = f.clone();
    f.version = EXTRAS_VERSION;
    f.extras.sort();
    f.extras.dedup();
    write_json_atomic(&extras_path(), &f)
}

/// One extra: a plugin of a catalog with its manifest.
#[derive(Debug, Clone, Serialize)]
pub struct Extra {
    /// `category.name`
    pub name: String,
    pub plugin: String,
    /// the catalog repository it comes from
    pub source: String,
    pub category: String,
    pub description: String,
    pub required: Vec<String>,
    pub optional: Vec<String>,
    pub conflicts: Vec<String>,
    /// extras this one needs
    pub extras: Vec<String>,
    /// enabled extras that need this one
    pub needed_by: Vec<String>,
    pub enabled: bool,
    /// false when init.lua declares it by hand (the panel doesn't toggle it)
    pub managed: bool,
    pub recommended: bool,
    /// a Lua file returning `function(ctx) -> bool` (evaluated by the pkg plugin)
    pub recommend_lua: Option<String>,
    pub version: Option<String>,
    pub news: Option<String>,
}

/// The catalog and the packages it names are written by the catalog, not the user: they expand
/// with the default (GitHub) `url_format`, whatever `mare.o.pkg.url_format` says.
fn catalog_spec(name: &str) -> Option<PackageSpec> {
    parse_spec(&serde_json::json!({ "name": name }), &PkgOptions::default())
}

/// The catalog repositories: signalridge/mare-plugins, then `mare.o.pkg.extras_sources`.
fn catalog_sources(o: &PkgOptions) -> Vec<String> {
    let mut v = vec![EXTRAS_REPO.to_string()];
    for s in &o.extras_sources {
        if !v.contains(s) {
            v.push(s.clone());
        }
    }
    v
}

fn catalog_dir_of(repo: &str) -> PathBuf {
    let url = source::expand(repo, DEFAULT_URL_FORMAT);
    migrate_legacy_one(repo, &url);
    checkout_dir(&url)
}

fn catalog_dirs(o: &PkgOptions) -> Vec<PathBuf> {
    catalog_sources(o).iter().map(|r| catalog_dir_of(r)).collect()
}

/// One extra of a catalog.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub name: String,
    pub repo: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl CatalogEntry {
    fn plugin(&self) -> String {
        self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Every catalog's extras (empty until a catalog is installed); a name seen twice keeps the
/// first catalog's.
pub fn catalog_for(cfg: &serde_json::Value) -> Vec<CatalogEntry> {
    let o = PkgOptions::from_config(cfg);
    let mut out: Vec<CatalogEntry> = vec![];
    for repo in catalog_sources(&o) {
        let root = catalog_dir_of(&repo).join("plugins");
        let mut dirs: Vec<PathBuf> =
            std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            let Ok(Some(m)) = manifest(&d) else { continue };
            let Some(cat) = m.category.clone() else { continue };
            let plugin = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let name = format!("{cat}.{plugin}");
            if out.iter().any(|e| e.name == name) {
                continue;
            }
            out.push(CatalogEntry { name, repo: repo.clone(), dir: d, manifest: m });
        }
    }
    out
}

/// The default catalog as `(name, dir, manifest)`.
pub fn catalog() -> Vec<(String, PathBuf, Manifest)> {
    catalog_for(&serde_json::json!({})).into_iter().map(|e| (e.name, e.dir, e.manifest)).collect()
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

/// Extras enabled by hand in init.lua: a catalog repository declared with `only` naming the
/// extra's plugin (or without `only`: all of them). Not managed by the panel.
fn hand_enabled(cfg: &serde_json::Value, cat: &[CatalogEntry]) -> BTreeSet<String> {
    let o = PkgOptions::from_config(cfg);
    let mut out = BTreeSet::new();
    for t in declarations(cfg) {
        if is_disabled(&t) {
            continue;
        }
        let Some(s) = parse_any(&t, &o) else { continue };
        for e in cat {
            let repo_url = source::expand(&e.repo, DEFAULT_URL_FORMAT);
            if (s.name == e.repo || s.url == repo_url) && s.only.as_ref().is_none_or(|only| only.contains(&e.plugin()))
            {
                out.insert(e.name.clone());
            }
        }
    }
    out
}

/// Enabled extras with the reasons: the extras.json list plus init.lua's hand declarations,
/// closed over the extras each needs; conflicting ones are skipped (the later one, with a
/// notice). Returns (enabled, needed_by, notices).
#[allow(clippy::type_complexity)]
fn effective_extras(
    cfg: &serde_json::Value,
    cat: &[CatalogEntry],
    listed: &[String],
) -> (Vec<String>, BTreeMap<String, Vec<String>>, Vec<String>) {
    let mut wanted: Vec<String> = listed.to_vec();
    wanted.extend(hand_enabled(cfg, cat));
    let mut needed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut i = 0;
    while i < wanted.len() {
        let e = wanted[i].clone();
        if let Some(c) = cat.iter().find(|c| c.name == e) {
            for dep in &c.manifest.extras {
                needed_by.entry(dep.clone()).or_default().push(e.clone());
                if !wanted.contains(dep) {
                    wanted.push(dep.clone());
                }
            }
        }
        i += 1;
    }
    let conflicts_of =
        |n: &str| cat.iter().find(|c| c.name == n).map(|c| c.manifest.conflicts.clone()).unwrap_or_default();
    let mut on: Vec<String> = vec![];
    let mut notices = vec![];
    for e in wanted {
        if on.contains(&e) {
            continue;
        }
        let clash = on.iter().find(|o| conflicts_of(&e).contains(o) || conflicts_of(o).contains(&e)).cloned();
        match clash {
            Some(o) => notices.push(format!("extra {e} skipped: it conflicts with the enabled extra {o}")),
            None => on.push(e),
        }
    }
    (on, needed_by, notices)
}

/// The catalog with enabled / recommended flags for this project. Recommended: its `root`
/// markers are found from `cwd` up, or a `cmd` is on PATH; never one that conflicts with an
/// enabled extra (LazyVim `util/extras.lua:118`). Only a mark — nothing is installed.
pub fn extras(cwd: &Path) -> Result<Vec<Extra>> {
    extras_for(cwd, &serde_json::json!({}))
}

pub fn extras_for(cwd: &Path, cfg: &serde_json::Value) -> Result<Vec<Extra>> {
    let listed = read_extras()?.extras;
    let cat = catalog_for(cfg);
    let hand = hand_enabled(cfg, &cat);
    let (enabled, needed_by, _) = effective_extras(cfg, &cat, &listed);
    let conflicts_enabled = |name: &str, m: &Manifest| {
        m.conflicts.iter().any(|c| enabled.contains(c))
            || cat.iter().any(|o| enabled.contains(&o.name) && o.manifest.conflicts.iter().any(|c| c == name))
    };
    Ok(cat
        .iter()
        .map(|c| {
            let (name, dir, m) = (&c.name, &c.dir, &c.manifest);
            let on = enabled.contains(name);
            let rec = m.recommended.as_ref().is_some_and(|r| {
                (!r.root.is_empty() && has_root_marker(cwd, &r.root)) || r.cmd.iter().any(|c| on_path(c))
            }) && !on
                && !conflicts_enabled(name, m);
            let news = dir.join("NEWS.md");
            Extra {
                name: name.clone(),
                plugin: c.plugin(),
                source: c.repo.clone(),
                category: m.category.clone().unwrap_or_default(),
                description: m.description.clone().unwrap_or_default(),
                required: m.packages.required.clone(),
                optional: m.packages.optional.clone(),
                conflicts: m.conflicts.clone(),
                extras: m.extras.clone(),
                needed_by: needed_by.get(name).cloned().unwrap_or_default(),
                enabled: on,
                managed: !hand.contains(name),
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
    set_extra_for(name, on, &serde_json::json!({}))
}

/// [`set_extra`] seeing init.lua: hand-declared extras aren't toggled here, an extra another
/// enabled one needs can't be turned off, conflicts are checked both ways (and for the extras
/// the new one brings along).
pub fn set_extra_for(name: &str, on: bool, cfg: &serde_json::Value) -> Result<()> {
    let mut f = read_extras()?;
    let cat = catalog_for(cfg);
    if hand_enabled(cfg, &cat).contains(name) {
        bail!("{name} is enabled in init.lua (not managed by the panel) — change it there");
    }
    let (enabled, needed_by, _) = effective_extras(cfg, &cat, &f.extras);
    if on {
        let Some(entry) = cat.iter().find(|e| e.name == name) else {
            bail!("no extra named {name} (is {EXTRAS_REPO} installed?)");
        };
        let mut bring = vec![name.to_string()];
        bring.extend(entry.manifest.extras.iter().cloned());
        let conflicts_of =
            |n: &str| cat.iter().find(|c| c.name == n).map(|c| c.manifest.conflicts.clone()).unwrap_or_default();
        for b in &bring {
            for other in enabled.iter().filter(|o| *o != b) {
                if conflicts_of(b).contains(other) || conflicts_of(other).contains(b) {
                    bail!("{b} conflicts with the enabled extra {other} — turn that off first");
                }
            }
        }
        if !f.extras.iter().any(|e| e == name) {
            f.extras.push(name.to_string());
        }
    } else {
        let needers: Vec<&String> =
            needed_by.get(name).map(|v| v.iter().filter(|n| enabled.contains(n)).collect()).unwrap_or_default();
        if !needers.is_empty() {
            let list: Vec<&str> = needers.iter().map(|s| s.as_str()).collect();
            bail!("{name} is needed by {} — turn that off first", list.join(", "));
        }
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

/// At startup: apply the catalogs' renames to extras.json and drop deprecated extras, writing
/// it back when something changed. Returns notices.
pub fn migrate_extras() -> Vec<String> {
    migrate_extras_for(&serde_json::json!({}))
}

pub fn migrate_extras_for(cfg: &serde_json::Value) -> Vec<String> {
    let o = PkgOptions::from_config(cfg);
    let mut table = Renames::default();
    let mut notices = vec![];
    for repo in catalog_sources(&o) {
        let Ok(s) = std::fs::read_to_string(catalog_dir_of(&repo).join("extras.toml")) else { continue };
        match toml::from_str::<Renames>(&s) {
            Ok(t) => {
                table.renamed.extend(t.renamed);
                table.deprecated.extend(t.deprecated);
            }
            Err(_) => notices.push(format!("{repo}/extras.toml is not valid; extras.json left as is")),
        }
    }
    if table.renamed.is_empty() && table.deprecated.is_empty() {
        return notices;
    }
    // an unreadable extras.json is reported by `problems`
    let Ok(mut f) = read_extras() else { return notices };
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

/// Packages the enabled extras need: each catalog repo with just those plugins, plus each
/// extra's required packages (explicit init.lua declarations take precedence in [`specs`]).
/// Also returns notices (conflicting extras skipped). An unreadable extras.json enables
/// nothing (reported by [`problems`]).
fn implicit_extra_specs(cfg: &serde_json::Value) -> (Vec<PackageSpec>, Vec<String>) {
    let Ok(f) = read_extras() else { return (vec![], vec![]) };
    if f.extras.is_empty() {
        return (vec![], vec![]);
    }
    let cat = catalog_for(cfg);
    let (enabled, _, notices) = effective_extras(cfg, &cat, &f.extras);
    let hand = hand_enabled(cfg, &cat);
    let mut plugins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut required: Vec<String> = vec![];
    for e in enabled.iter().filter(|e| !hand.contains(*e)) {
        match cat.iter().find(|c| &c.name == e) {
            Some(c) => {
                plugins.entry(c.repo.clone()).or_default().push(c.plugin());
                for r in &c.manifest.packages.required {
                    if !required.contains(r) {
                        required.push(r.clone());
                    }
                }
            }
            // catalog not installed yet: enable by the plugin part of the name
            None => plugins
                .entry(EXTRAS_REPO.to_string())
                .or_default()
                .push(e.split_once('.').map(|(_, p)| p).unwrap_or(e).to_string()),
        }
    }
    let mut out: Vec<PackageSpec> = required.iter().filter_map(|r| catalog_spec(r)).collect();
    for (repo, list) in plugins {
        if let Some(mut s) = catalog_spec(&repo) {
            s.only = Some(list);
            s.dependencies = required.clone();
            out.push(s);
        }
    }
    (out, notices)
}

/// Fetch the catalogs (clone the extras repos without enabling anything) so `/pkg` can list
/// them.
pub fn fetch_catalog(log: Log) -> Result<()> {
    fetch_catalog_for(&serde_json::json!({}), log)
}

pub fn fetch_catalog_for(cfg: &serde_json::Value, log: Log) -> Result<()> {
    let o = PkgOptions::default();
    let mut first_err = None;
    for repo in catalog_sources(&PkgOptions::from_config(cfg)) {
        let s = catalog_spec(&repo).with_context(|| format!("{repo} is not a valid source"))?;
        let r = (|| {
            let (dir, _) = ensure_clone(&o, &s, log)?;
            fetch(&o, &dir)?;
            let target = resolve(&o, &dir, &s.target)?;
            checkout(&o, &dir, &target, s.submodules)?;
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(e) = r {
            log(format!("{repo}: {e:#}"));
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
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
        assert_eq!(disabled_specs(&cfg).iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["off/pkg"]);
        assert!(declared_names(&cfg).contains("off/pkg"), "a disabled package's lock entry is kept");
    }

    #[test]
    fn pkg_options_short_names_and_unsafe_subdirs() {
        let cfg = serde_json::json!({
            "pkg": { "url_format": "https://gitlab.corp.example/%s.git", "allow_insecure": true, "timeout": 5, "concurrency": 2 },
            "packages": [
                { "name": "group/sub/repo" },
                { "name": "corp@git.example.com:g/r.git" },
                { "name": "x/escape", "subdir": "../../etc" },
            ],
        });
        let o = PkgOptions::from_config(&cfg);
        assert!(o.allow_insecure && o.timeout == Duration::from_secs(5) && o.concurrency == 2);
        let s = specs(&cfg);
        assert_eq!(s.len(), 2, "a subdir leaving the checkout is refused");
        assert_eq!(s[0].url, "https://gitlab.corp.example/group/sub/repo.git");
        assert_eq!(s[1].url, "corp@git.example.com:g/r.git");
        assert_eq!(PkgOptions::from_config(&serde_json::json!({})).timeout, DEFAULT_TIMEOUT);
        assert_eq!(expand_home("~"), dirs_home());
        assert_eq!(expand_home("~/x"), dirs_home().join("x"));
        assert!(source::climbs_out("https://example.com/a/../../b.git"));
        assert!(!source::climbs_out("https://example.com/a/b.git"));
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
