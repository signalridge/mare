//! OS process sandbox (SPEC §5.9 core primitive): the `sandbox` option of `mare.proc.spawn/run`
//! and `mare.proc.sandbox.*`.
//!
//! Modelled on dsh's `packages/sandbox` (MIT — logic adapted, see THIRD_PARTY_NOTICES.md):
//! - three levels on one ladder: `read-only` → `workspace-write` → `danger-full-access`
//!   (`full-access` is accepted as an alias). Escalation only goes up, one call at a time
//!   ([`escalate`]); the session's level ([`current`]) changes only through [`set_current`];
//! - writable roots = workspace + explicit extra directories + platform temp areas, all
//!   canonical. Extra directories must be existing absolute physical paths and are re-validated
//!   at every spawn (a directory swapped for a symlink between calls is refused);
//! - backends: macOS Seatbelt ("allow default + deny file-write* + write allowlist"); Linux
//!   bubblewrap, then Landlock — each probed once and cached; Windows a write-restricted,
//!   Low-integrity token with ACL grants ([`crate::winsandbox`], reported `partial`: reads and the
//!   network are not controlled). No usable backend → `SANDBOX_UNAVAILABLE`, never an unconfined
//!   run;
//! - every call reports `enforcement = "full" | "partial"`; "the sandbox failed to start" and
//!   "the sandbox denied the command" are distinct results.
//!
//! Network-by-domain (not dsh's) is the local proxy in [`crate::netproxy`] (after Codex's
//! network-proxy): `network` is `true` (open), `false` (blocked) or `{ allow, deny, default,
//! allow_local }`.
//!
//! The session's current policy is enforced by core for every primitive called inside a tool
//! execution context ([`crate::exec_ctx`], SPEC §3.6).

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use mlua::{Lua, Table, Value};

use crate::netproxy::{NetPolicy, ProxyHandle};
use mare_shared::lua::rt_err;

/// Error code prefix when no backend can enforce a confined level.
pub const SANDBOX_UNAVAILABLE: &str = "SANDBOX_UNAVAILABLE";
/// Error code prefix for a refused extra writable directory.
pub const SANDBOX_INVALID_ROOT: &str = "SANDBOX_INVALID_ROOT";

/// Ordered: a wider level compares greater.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    ReadOnly,
    WorkspaceWrite,
    /// `danger-full-access`: no sandbox
    FullAccess,
}

impl Level {
    pub fn parse(s: &str) -> mlua::Result<Self> {
        Ok(match s {
            "read-only" => Self::ReadOnly,
            "workspace-write" => Self::WorkspaceWrite,
            "danger-full-access" | "full-access" => Self::FullAccess,
            _ => {
                return Err(rt_err(format!(
                    "sandbox: unknown level `{s}` (read-only|workspace-write|danger-full-access)"
                )));
            }
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "danger-full-access",
        }
    }
    /// The model-facing denial marker (dsh's vocabulary), identical for bash and file tools.
    pub fn marker(self) -> String {
        format!("[sandbox: file access denied under {} mode]", self.as_str())
    }
}

/// Outcome of an escalation request (`sandbox_permissions` + `justification`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Escalation {
    pub level: Level,
    /// false when the request repeats the current level (passes without asking)
    pub needs_approval: bool,
}

/// Judge a one-call escalation (dsh's `approveEscalation` rules, minus the asking — that's the
/// permissions plugin's job): the arguments travel together, the justification is a non-empty
/// sentence, repeating the current level passes, only strictly wider levels may be requested
/// (they need the user's approval and apply to that one call only).
pub fn escalate(current: Level, requested: Option<&str>, justification: Option<&str>) -> Result<Escalation, String> {
    let (req, why) = match (requested, justification) {
        (None, None) => return Ok(Escalation { level: current, needs_approval: false }),
        (Some(_), None) => return Err("invalid escalation: sandbox_permissions requires a justification".into()),
        (None, Some(_)) => {
            return Err("invalid escalation: justification is only valid together with sandbox_permissions".into());
        }
        (Some(r), Some(j)) => (r, j),
    };
    if why.trim().is_empty() {
        return Err("invalid justification: expected a non-empty sentence".into());
    }
    let level = Level::parse(req).map_err(|e| e.to_string())?;
    if level == current {
        return Ok(Escalation { level, needs_approval: false });
    }
    if level < current {
        return Err(format!(
            "invalid escalation: \"{}\" is not strictly wider than this call's current \"{}\" mode",
            level.as_str(),
            current.as_str()
        ));
    }
    Ok(Escalation { level, needs_approval: true })
}

#[derive(Clone, Debug)]
pub enum Network {
    Open,
    /// filtered through the local proxy (a blocked network is a proxy that denies everything)
    Proxy(NetPolicy),
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub level: Level,
    /// canonical workspace root (writable under workspace-write unless explicit roots replace it)
    pub root: PathBuf,
    /// extra writable directories as validated (canonical, absolute, physical)
    pub extra: Vec<PathBuf>,
    /// whether the workspace root is part of the writable set (legacy `write = {...}` replaces it)
    pub root_writable: bool,
    /// every canonical writable root (root + extra + temp areas); empty under read-only
    pub writable: Vec<PathBuf>,
    pub readable: Vec<PathBuf>,
    pub restrict_read: bool,
    pub network: Network,
    /// raw seatbelt profile override (macOS only)
    pub profile: Option<String>,
}

// ---- backends ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Seatbelt,
    Bwrap,
    /// `partial` = an older Landlock ABI that can't cover every file effect
    Landlock {
        partial: bool,
    },
    /// Windows default tier: restricted token + ACL grants (writes only; partial)
    WinAcl,
    /// Windows enhanced tier: sandbox account + deny-read ACLs + WFP, self-test passed (full)
    WinUser,
    None,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Seatbelt => "seatbelt",
            Self::Bwrap => "bwrap",
            Self::Landlock { .. } => "landlock",
            Self::WinAcl => "windows-acl",
            Self::WinUser => "windows-user",
            Self::None => "none",
        }
    }
}

/// The usable backend, probed once per process. `MARE_SANDBOX_BACKEND=none` forces "none"
/// (to check the refusal path).
pub fn backend() -> Backend {
    if std::env::var("MARE_SANDBOX_BACKEND").as_deref() == Ok("none") {
        return Backend::None;
    }
    static B: OnceLock<Backend> = OnceLock::new();
    *B.get_or_init(<crate::platform::Sandbox as crate::platform::SandboxBackend>::probe)
}

/// Unix probe: Seatbelt on macOS; bubblewrap, then Landlock on Linux.
#[cfg(unix)]
pub(crate) fn probe_unix() -> Backend {
    use std::process::{Command, Stdio};
    let ok = |prog: &str, args: &[&str]| {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if cfg!(target_os = "macos") {
        if ok(SEATBELT_EXEC, &["-p", "(version 1)(allow default)(deny file-write*)", "/usr/bin/true"]) {
            return Backend::Seatbelt;
        }
        return Backend::None;
    }
    if cfg!(target_os = "linux") {
        let mut args: Vec<&str> = BWRAP_BASE.to_vec();
        args.extend(["--", "true"]);
        if ok("bwrap", &args) {
            return Backend::Bwrap;
        }
        if let Some(abi) = landlock_abi() {
            // ABI 3 adds truncate; older kernels leave a file effect uncovered
            return Backend::Landlock { partial: abi < 3 };
        }
    }
    Backend::None
}

const SEATBELT_EXEC: &str = "/usr/bin/sandbox-exec";
const BWRAP_BASE: &[&str] =
    &["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "--proc", "/proc", "--die-with-parent"];

#[cfg(target_os = "linux")]
fn landlock_abi() -> Option<i64> {
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION) → ABI version
    let v = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
    (v >= 1).then_some(v)
}
#[cfg(all(unix, not(target_os = "linux")))]
fn landlock_abi() -> Option<i64> {
    None
}

// ---- paths ---------------------------------------------------------------------------------------

pub fn expand(p: &str, cwd: &Path) -> PathBuf {
    let pb = expand_home(p);
    if pb.is_absolute() { pb } else { cwd.join(pb) }
}

fn expand_home(p: &str) -> PathBuf {
    if p == "~" {
        dirs::home_dir().unwrap_or_default()
    } else if let Some(rest) = p.strip_prefix("~/") {
        dirs::home_dir().unwrap_or_default().join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Resolve symlinks for the longest existing prefix (paths that don't exist yet — a file about to
/// be created — still resolve through their parent). `.`/`..` are dropped lexically first so a
/// missing intermediate directory can't hide an escape.
pub fn resolve(p: &Path) -> PathBuf {
    let lexical = lexical(p);
    let mut existing = lexical.clone();
    let mut rest: Vec<std::ffi::OsString> = vec![];
    loop {
        if let Ok(mut out) = std::fs::canonicalize(&existing) {
            out.extend(rest.iter().rev());
            return out;
        }
        match (existing.file_name().map(|s| s.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return lexical,
        }
    }
}

/// An explicit extra writable directory: must exist, be a directory, be absolute and be its own
/// physical path (no symlink anywhere in it). Checked again at every spawn.
pub fn validate_root(raw: &Path) -> Result<PathBuf, String> {
    let bad =
        |why: String| Err(format!("{SANDBOX_INVALID_ROOT}: invalid additional writable directory {raw:?}: {why}"));
    if !raw.is_absolute() {
        return bad("expected an absolute path".into());
    }
    let meta = match std::fs::symlink_metadata(raw) {
        Ok(m) => m,
        Err(e) => return bad(format!("cannot read the directory: {e}")),
    };
    if meta.file_type().is_symlink() {
        return bad("symlinked grants are not supported".into());
    }
    if !meta.is_dir() {
        return bad("expected an existing directory".into());
    }
    let physical = match std::fs::canonicalize(raw) {
        Ok(p) => p,
        Err(e) => return bad(e.to_string()),
    };
    if physical != lexical(raw) {
        return bad(format!("use the physical directory path {physical:?}; symlinked grants are not supported"));
    }
    Ok(physical)
}

fn temp_roots() -> Vec<PathBuf> {
    // Windows: not the shared %TEMP% (granting it would hand every session the others' files) but
    // this process's private temp directory, which the runner points TEMP/TMP at
    if cfg!(windows) {
        return crate::winsandbox::session_temp_dir().into_iter().collect();
    }
    let mut v: Vec<PathBuf> = vec!["/tmp".into(), std::env::temp_dir()];
    if let Ok(t) = std::env::var("TMPDIR") {
        v.push(t.into());
    }
    if cfg!(target_os = "macos") {
        v.push("/private/var/folders".into());
    }
    v.into_iter().filter_map(|p| std::fs::canonicalize(p).ok()).collect()
}

/// Roots every process needs to read when reads are restricted (binaries, libraries, config).
const SYSTEM_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/System",
    "/Library",
    "/Applications",
    "/opt",
    "/nix",
    "/etc",
    "/private/etc",
    "/private/var/db",
    "/var/db",
    "/dev",
    "/lib",
    "/lib64",
    "/proc",
    "/sys",
];

const WRITE_DEVICES: &[&str] =
    &["/dev/null", "/dev/zero", "/dev/stdout", "/dev/stderr", "/dev/dtracehelper", "/dev/tty"];

fn is_write_device(p: &Path) -> bool {
    let s = p.to_string_lossy();
    WRITE_DEVICES.contains(&s.as_ref()) || s.starts_with("/dev/fd/") || s.starts_with("/dev/tty")
}

fn dedup(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
    v.sort();
    v.dedup();
    v
}

/// Directory of the sudo askpass socket (SPEC §6.8): sandboxed commands must still reach it.
fn passthrough_dirs() -> Vec<PathBuf> {
    std::env::var_os("MARE_ASKPASS_SOCK")
        .and_then(|s| PathBuf::from(s).parent().map(Path::to_path_buf))
        .and_then(|d| std::fs::canonicalize(d).ok())
        .into_iter()
        .collect()
}

// ---- policy --------------------------------------------------------------------------------------

/// A resolved policy as a Lua value: accepted wherever a `sandbox` spec is (spawn options), so
/// core can force the context's policy onto a process without re-resolving paths.
#[derive(Clone)]
pub struct PolicyUd(pub Policy);
impl mlua::UserData for PolicyUd {}

impl Policy {
    /// Parse the Lua `sandbox` option. `None` = unconfined (absent, `false`,
    /// `danger-full-access`). `"current"` = the session's current policy.
    pub fn from_lua(v: &Value, cwd: &Path) -> mlua::Result<Option<Self>> {
        let t = match v {
            Value::UserData(ud) if ud.is::<PolicyUd>() => return Ok(Some(ud.borrow::<PolicyUd>()?.0.clone())),
            Value::Nil | Value::Boolean(false) => return Ok(None),
            Value::Boolean(true) => return Self::build(Level::WorkspaceWrite, cwd, None, &Value::Nil).map(Some),
            Value::String(s) => {
                let s = s.to_str()?;
                if &*s == "current" {
                    return Ok(current());
                }
                return match Level::parse(&s)? {
                    Level::FullAccess => Ok(None),
                    level => Self::build(level, cwd, None, &Value::Nil).map(Some),
                };
            }
            Value::Table(t) => t,
            _ => return Err(rt_err("sandbox: expected false, a level string, \"current\" or a table")),
        };
        let level = match t.get::<Option<String>>("level")? {
            Some(l) => Level::parse(&l)?,
            None => Level::WorkspaceWrite,
        };
        if level == Level::FullAccess {
            return Ok(None);
        }
        let root = t.get::<Option<String>>("cwd")?.map(PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
        Self::build(level, &root, Some(t), &t.get::<Value>("network")?).map(Some)
    }

    fn build(level: Level, cwd: &Path, t: Option<&Table>, net: &Value) -> mlua::Result<Self> {
        let list = |k: &str| -> mlua::Result<Vec<String>> {
            Ok(match t {
                Some(t) => t.get::<Option<Vec<String>>>(k)?.unwrap_or_default(),
                None => vec![],
            })
        };
        // legacy `write = {...}` replaces the workspace root as the root set; `writable` adds to it
        let legacy: Option<Vec<String>> = match t {
            Some(t) => t.get("write")?,
            None => None,
        };
        let mut extra_raw: Vec<PathBuf> = list("writable")?.iter().map(|p| expand_home(p)).collect();
        extra_raw.extend(legacy.iter().flatten().map(|p| expand(p, cwd)));
        let extra = dedup(extra_raw.iter().map(|p| validate_root(p)).collect::<Result<Vec<_>, _>>().map_err(rt_err)?);
        let network = match net {
            Value::Nil if level == Level::ReadOnly => Network::Proxy(NetPolicy::deny_all()),
            Value::Nil | Value::Boolean(true) => Network::Open,
            Value::Boolean(false) => Network::Proxy(NetPolicy::deny_all()),
            Value::Table(t) => {
                Network::Proxy(NetPolicy::from_lua(t).map_err(|e| rt_err(format!("sandbox.network: {e}")))?)
            }
            _ => return Err(rt_err("sandbox.network: expected boolean or table")),
        };
        let mut p = Self {
            level,
            root: resolve(cwd),
            extra,
            root_writable: legacy.is_none(),
            writable: vec![],
            readable: dedup(list("readable")?.iter().map(|p| resolve(&expand(p, cwd))).collect()),
            restrict_read: match t {
                Some(t) => t.get::<Option<bool>>("restrict_read")?.unwrap_or(false),
                None => false,
            },
            network,
            profile: match t {
                Some(t) => t.get("profile")?,
                None => None,
            },
        };
        p.writable = p.compute_writable();
        Ok(p)
    }

    fn compute_writable(&self) -> Vec<PathBuf> {
        if self.level != Level::WorkspaceWrite {
            return vec![];
        }
        let mut w = self.workspace_roots();
        w.extend(temp_roots());
        dedup(w)
    }

    /// Workspace root (unless replaced) + extra roots — the set bind-mounted / granted by every
    /// backend (temp areas are each backend's own business).
    pub fn workspace_roots(&self) -> Vec<PathBuf> {
        if self.level != Level::WorkspaceWrite {
            return vec![];
        }
        let mut w = vec![];
        if self.root_writable {
            w.push(self.root.clone());
        }
        w.extend(self.extra.iter().cloned());
        dedup(w)
    }

    /// The same policy at another level (an approved one-call escalation); `None` for
    /// danger-full-access.
    pub fn with_level(&self, level: Level) -> Option<Self> {
        if level == Level::FullAccess {
            return None;
        }
        let mut p = self.clone();
        if level > p.level && matches!(&p.network, Network::Proxy(n) if n.is_deny_all()) {
            // widening from read-only's default blocked network opens it, as a fresh policy would
            p.network = Network::Open;
        }
        p.level = level;
        p.writable = p.compute_writable();
        Some(p)
    }

    /// Re-check the extra roots right before a spawn (one swapped for a symlink is refused).
    pub fn revalidate(&self) -> Result<(), String> {
        for r in &self.extra {
            validate_root(r)?;
        }
        Ok(())
    }

    pub fn can_write(&self, path: &Path) -> bool {
        let p = resolve(path);
        is_write_device(&p) || self.writable.iter().any(|r| p.starts_with(r))
    }

    pub fn can_read(&self, path: &Path) -> bool {
        if !self.restrict_read {
            return true;
        }
        let p = resolve(path);
        self.writable.iter().chain(self.readable.iter()).any(|r| p.starts_with(r))
            || SYSTEM_READ_ROOTS.iter().any(|r| p.starts_with(r))
    }

    /// The marker dsh uses in tool results for a refused file access.
    pub fn denied_marker(&self) -> String {
        self.level.marker()
    }

    /// The marker for one denial (file accesses share [`Level::marker`]).
    pub fn denial_marker(&self, d: &Denial) -> String {
        match d.kind {
            "network" => format!(
                "[sandbox: network access{} denied under {} mode]",
                d.host.as_ref().map(|h| format!(" to {h}")).unwrap_or_default(),
                self.level.as_str()
            ),
            "unavailable" => format!("[sandbox: unavailable — {SANDBOX_UNAVAILABLE}]"),
            _ => self.level.marker(),
        }
    }

    /// Check one operation with the same rules the spawned sandbox enforces: `op` = "write" |
    /// "read" (target = path, relative to `cwd`), "network" (target = host, host:port or URL;
    /// "unix:<path>" for Unix sockets) or "exec" (refused only without a usable backend).
    pub fn check(&self, op: &str, target: &str, cwd: &Path) -> Result<(), Denial> {
        match op {
            "write" | "read" => {
                let p = expand(target, cwd);
                let ok = if op == "write" { self.can_write(&p) } else { self.can_read(&p) };
                if ok {
                    Ok(())
                } else {
                    Err(Denial {
                        kind: if op == "write" { "write" } else { "read" },
                        path: Some(resolve(&p).to_string_lossy().into_owned()),
                        host: None,
                    })
                }
            }
            "network" => match &self.network {
                Network::Open => Ok(()),
                Network::Proxy(np) => {
                    // Unix sockets reach local daemons: only allowed with an open network
                    let host = host_of(target);
                    if !target.starts_with("unix:") && np.check_host(&host).is_ok() {
                        Ok(())
                    } else {
                        Err(Denial { kind: "network", path: None, host: Some(host) })
                    }
                }
            },
            "exec" => {
                if backend() == Backend::None {
                    Err(Denial { kind: "unavailable", path: None, host: None })
                } else {
                    Ok(())
                }
            }
            _ => Err(Denial { kind: "write", path: Some(target.to_string()), host: None }),
        }
    }

    /// Seatbelt profile (SBPL). `proxy_port` = loopback port the process may connect to.
    pub fn seatbelt(&self, proxy_port: Option<u16>) -> String {
        if let Some(p) = &self.profile {
            return p.clone();
        }
        let q = |p: &Path| p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let mut s = String::from("(version 1)\n(allow default)\n");
        s.push_str("(deny file-write*)\n(allow file-write*\n");
        for d in WRITE_DEVICES {
            let _ = writeln!(s, "  (literal \"{d}\")");
        }
        s.push_str("  (regex #\"^/dev/fd/\") (regex #\"^/dev/tty\")\n");
        for w in &self.writable {
            let _ = writeln!(s, "  (subpath \"{}\")", q(w));
        }
        s.push_str(")\n");
        if self.restrict_read {
            s.push_str("(deny file-read*)\n(allow file-read* (literal \"/\")\n");
            for r in SYSTEM_READ_ROOTS {
                let _ = writeln!(s, "  (subpath \"{r}\")");
            }
            for r in self.writable.iter().chain(self.readable.iter()).chain(passthrough_dirs().iter()) {
                let _ = writeln!(s, "  (subpath \"{}\")", q(r));
            }
            // stat/readdir of the ancestors of allowed roots (path traversal)
            s.push_str(")\n(allow file-read-metadata)\n");
        }
        if let Network::Proxy(_) = self.network {
            // unix sockets stay reachable: the sudo askpass helper talks to mare over one
            s.push_str("(deny network*)\n(allow network* (remote unix-socket))\n");
            if let Some(port) = proxy_port {
                let _ = writeln!(s, "(allow network-outbound (remote ip \"localhost:{port}\"))");
            }
        }
        s
    }

    /// bubblewrap arguments (dsh's profile): host root read-only, fresh /dev, private PID
    /// namespace with its own /proc; workspace-write adds an ephemeral /tmp and binds the roots.
    pub fn bwrap_args(&self, cwd: &Path) -> Vec<String> {
        let mut a: Vec<String> = BWRAP_BASE.iter().map(|s| (*s).to_string()).collect();
        let bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        };
        if self.level == Level::WorkspaceWrite {
            a.extend(["--tmpfs".into(), "/tmp".into()]);
            for r in self.workspace_roots() {
                bind(&mut a, &r);
            }
        }
        for d in passthrough_dirs() {
            bind(&mut a, &d);
        }
        if matches!(&self.network, Network::Proxy(n) if n.is_deny_all()) {
            a.push("--unshare-net".into());
        }
        a.extend(["--chdir".into(), cwd.to_string_lossy().into_owned()]);
        a
    }

    /// Landlock grants: read everywhere, write `/dev/null` (+ `/tmp` and the roots under
    /// workspace-write).
    pub fn landlock_rw(&self) -> Vec<PathBuf> {
        let mut rw: Vec<PathBuf> = vec!["/dev/null".into()];
        if self.level == Level::WorkspaceWrite {
            rw.push("/tmp".into());
            rw.extend(self.workspace_roots());
        }
        rw.extend(passthrough_dirs());
        rw
    }

    /// What this policy enforces on this platform (SPEC §5.9 "如实报告").
    pub fn report(&self, lua: &Lua, proxy: Option<&ProxyHandle>) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("level", self.level.as_str())?;
        let enforced = lua.create_table()?;
        let unavailable = lua.create_table()?;
        let b = backend();
        let put = |name: &str, on: bool| -> mlua::Result<()> {
            if on { enforced.push(name) } else { unavailable.push(name) }
        };
        put("write", b != Backend::None)?;
        if self.restrict_read {
            put("read", matches!(b, Backend::Seatbelt | Backend::WinUser))?;
        }
        match &self.network {
            Network::Open => t.set("network", "open")?,
            Network::Proxy(p) => {
                t.set("network", if p.is_deny_all() { "blocked" } else { "filtered" })?;
                let on = match b {
                    Backend::Seatbelt => proxy.is_some(),
                    // a fresh network namespace blocks everything; filtering relies on the proxy
                    // env vars alone (a program may ignore them)
                    Backend::Bwrap => p.is_deny_all(),
                    // WFP: the offline account reaches only the proxy's loopback port range
                    Backend::WinUser => proxy.is_some(),
                    _ => false,
                };
                put("network", on)?;
            }
        }
        if let Some(p) = proxy {
            t.set("proxy", format!("127.0.0.1:{}", p.port()))?;
        }
        if b == Backend::WinAcl {
            // honest reporting (dsh): reads are never restricted by the default tier
            t.set("reads", "not controlled")?;
            if !matches!(self.network, Network::Open) {
                t.set("network_control", "not controlled (no WFP filters; proxy variables only)")?;
            }
            // installed but untrustworthy enhanced tier: say why it isn't used
            #[cfg(windows)]
            if let Some(why) = crate::winsandbox_user::fallback_reason() {
                t.set("enhanced", why)?;
            }
        }
        if b == Backend::WinUser {
            t.set("reads", "controlled (sandbox account + deny-read ACLs; self-test passed)")?;
            if !matches!(self.network, Network::Open) {
                t.set("network_control", "WFP: loopback proxy ports only (self-test passed)")?;
            }
        }
        let partial = unavailable.raw_len() > 0 || matches!(b, Backend::Landlock { partial: true } | Backend::WinAcl);
        t.set("mechanism", b.name())?;
        t.set("enforcement", if partial { "partial" } else { "full" })?;
        t.set("enforced", enforced)?;
        t.set("unavailable", unavailable)?;
        Ok(t)
    }

    /// Round-trippable table: feeding it back to `from_lua` / `set_current` gives the same
    /// policy. `roots` lists every effective writable root.
    pub fn to_lua(&self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        let s = |v: &[PathBuf]| v.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
        t.set("level", self.level.as_str())?;
        t.set("cwd", self.root.to_string_lossy().into_owned())?;
        t.set("writable", s(&self.extra))?;
        t.set("roots", s(&self.writable))?;
        t.set("readable", s(&self.readable))?;
        t.set("restrict_read", self.restrict_read)?;
        match &self.network {
            Network::Open => t.set("network", true)?,
            Network::Proxy(p) if p.is_deny_all() => t.set("network", false)?,
            Network::Proxy(p) => t.set("network", p.to_lua(lua)?)?,
        }
        t.set("marker", self.level.marker())?;
        Ok(t)
    }
}

/// `https://user@host:443/x` / `host:443` / `[::1]:80` / `unix:/p` → the host part.
fn host_of(target: &str) -> String {
    if target.starts_with("unix:") {
        return target.to_string();
    }
    let t = target.split("://").nth(1).unwrap_or(target);
    let t = t.split(['/', '?', '#']).next().unwrap_or(t);
    let t = t.rsplit_once('@').map_or(t, |(_, h)| h);
    if let Some(rest) = t.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_string();
    }
    match t.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
        _ => t.to_string(),
    }
}

// ---- the session's current policy (SPEC §3.6 / §5.9) ---------------------------------------------
// Set by the permissions plugin (`mare.proc.sandbox.set_current`, persisted per session through
// the session plugin); enforced by core for every primitive called inside a tool execution
// context ([`crate::exec_ctx`]). `None` = no sandbox (mare without a permissions plugin
// behaves like `yolo`). Calls in flight keep the policy they started with.

static CURRENT: RwLock<Option<Policy>> = RwLock::new(None);

pub fn current() -> Option<Policy> {
    CURRENT.read().map(|g| g.clone()).unwrap_or_default()
}

/// Replace the current policy; takes effect from the next call.
pub fn set_current(p: Option<Policy>) {
    if let Ok(mut g) = CURRENT.write() {
        *g = p;
    }
}

/// Check against the current policy (always allowed when unconfined).
pub fn check_current(op: &str, target: &str, cwd: &Path) -> Result<(), Denial> {
    match current() {
        Some(p) => p.check(op, target, cwd),
        None => Ok(()),
    }
}

// ---- spawning ------------------------------------------------------------------------------------

/// How a command is wrapped for its backend.
pub struct Wrapped {
    pub prog: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Landlock: writable paths, applied in the child right before exec
    pub landlock_rw: Option<Vec<PathBuf>>,
}

/// A parsed policy plus the proxy serving it, owned by the spawned process.
pub struct Prepared {
    pub policy: Policy,
    pub proxy: Option<ProxyHandle>,
    pub cwd: PathBuf,
    pub backend: Backend,
    /// Windows: capability SIDs granted on the writable roots (the runner restricts to them)
    pub win_sids: Vec<String>,
}

impl Prepared {
    /// Parse the `sandbox` option; `None` = run unconfined. Errors with `SANDBOX_UNAVAILABLE`
    /// when no backend can enforce the level, `SANDBOX_INVALID_ROOT` for a bad extra root.
    pub fn new(v: &Value, cwd: &Path) -> mlua::Result<Option<Self>> {
        let Some(policy) = Policy::from_lua(v, cwd)? else { return Ok(None) };
        Self::from_policy(policy, cwd).map(Some)
    }

    pub fn from_policy(policy: Policy, cwd: &Path) -> mlua::Result<Self> {
        let backend = ensure_supported(&policy)?;
        policy.revalidate().map_err(rt_err)?;
        let proxy = match &policy.network {
            Network::Proxy(np) => {
                let range = (backend == Backend::WinUser).then_some(crate::winsandbox_user::PROXY_PORT_RANGE);
                Some(ProxyHandle::start_in(np.clone(), range).map_err(|e| rt_err(format!("sandbox proxy: {e}")))?)
            }
            Network::Open => None,
        };
        let win = matches!(backend, Backend::WinAcl | Backend::WinUser);
        let win_sids = if win && policy.level == Level::WorkspaceWrite {
            let temp = crate::winsandbox::session_temp_dir()
                .map_err(|e| rt_err(format!("{}{e}", crate::winsandbox::RUNNER_SIGNATURE)))?;
            crate::winsandbox::prepare_grants(&policy.workspace_roots(), &temp).map_err(|e| {
                rt_err(format!("{}granting the writable roots: {e}", crate::winsandbox::RUNNER_SIGNATURE))
            })?
        } else {
            vec![]
        };
        // enhanced tier: the sandbox accounts must also pass the normal access check
        #[cfg(windows)]
        if backend == Backend::WinUser
            && let crate::winsandbox_user::Gate::Full(s) = crate::winsandbox_user::gate()
        {
            let mut writable = if policy.level == Level::WorkspaceWrite { policy.workspace_roots() } else { vec![] };
            if policy.level == Level::WorkspaceWrite
                && let Ok(t) = crate::winsandbox::session_temp_dir()
            {
                writable.push(t);
            }
            let mut readable = policy.readable.clone();
            readable.push(cwd.to_path_buf());
            crate::winsandbox_user::win::grant_group(&s.group_sid, &writable, &readable).map_err(|e| {
                rt_err(format!("{}granting the sandbox accounts: {e}", crate::winsandbox::RUNNER_SIGNATURE))
            })?;
        }
        Ok(Self { policy, proxy, cwd: cwd.to_path_buf(), backend, win_sids })
    }

    /// The command to run in place of `cmd args…`, plus extra environment.
    pub fn wrap(&self, cmd: &str, args: &[String]) -> Wrapped {
        self.wrap_with(cmd, args, None)
    }

    /// Like [`Prepared::wrap`]; `pty = Some((cols, rows))` asks the Windows runner to attach the
    /// command to a ConPTY and bridge it (Unix wrappers run inside the caller's PTY as they are).
    pub fn wrap_with(&self, cmd: &str, args: &[String], pty: Option<(u16, u16)>) -> Wrapped {
        let env = self.proxy.as_ref().map(ProxyHandle::env).unwrap_or_default();
        match self.backend {
            Backend::Bwrap => {
                let mut a = self.policy.bwrap_args(&self.cwd);
                a.push("--".into());
                a.push(cmd.into());
                a.extend(args.iter().cloned());
                Wrapped { prog: "bwrap".into(), args: a, env, landlock_rw: None }
            }
            Backend::Landlock { .. } => {
                Wrapped { prog: cmd.into(), args: args.to_vec(), env, landlock_rw: Some(self.policy.landlock_rw()) }
            }
            Backend::WinAcl | Backend::WinUser => {
                let mut env = env;
                if let Ok(t) = crate::winsandbox::session_temp_dir() {
                    let t = t.to_string_lossy().into_owned();
                    env.push(("TEMP".into(), t.clone()));
                    env.push(("TMP".into(), t));
                }
                let mut argv = vec![cmd.to_string()];
                argv.extend(args.iter().cloned());
                let ra = crate::winsandbox::RunnerArgs {
                    mode: if self.policy.level == Level::WorkspaceWrite { "workspace-write" } else { "read-only" }
                        .into(),
                    sids: self.win_sids.clone(),
                    cwd: self.cwd.clone(),
                    argv,
                    as_user: (self.backend == Backend::WinUser).then(|| {
                        if matches!(self.policy.network, Network::Open) { "online" } else { "offline" }.into()
                    }),
                    pty,
                };
                let mut a = vec![crate::winsandbox::RUNNER_ARG.to_string()];
                a.extend(ra.to_args());
                Wrapped {
                    prog: crate::winsandbox::helper_exe().to_string_lossy().into_owned(),
                    args: a,
                    env,
                    landlock_rw: None,
                }
            }
            // ensure_supported refused Backend::None; seatbelt is the remaining case
            Backend::Seatbelt | Backend::None => {
                let profile = self.policy.seatbelt(self.proxy.as_ref().map(ProxyHandle::port));
                let mut a = vec!["-p".to_string(), profile, cmd.to_string()];
                a.extend(args.iter().cloned());
                Wrapped { prog: SEATBELT_EXEC.into(), args: a, env, landlock_rw: None }
            }
        }
    }

    pub fn report(&self, lua: &Lua) -> mlua::Result<Table> {
        self.policy.report(lua, self.proxy.as_ref())
    }

    /// The sandbox itself failed to start (as opposed to denying the command): the runner's own
    /// diagnostic on stderr with a non-zero exit.
    pub fn start_failure(&self, code: Option<i32>, stderr: &str) -> Option<String> {
        if matches!(code, None | Some(0)) {
            return None;
        }
        let sig = match self.backend {
            Backend::Seatbelt => "sandbox-exec: ",
            Backend::Bwrap => "bwrap: ",
            Backend::WinAcl | Backend::WinUser if code == Some(crate::winsandbox::RUNNER_FAILURE_EXIT) => {
                crate::winsandbox::RUNNER_SIGNATURE
            }
            _ => return None,
        };
        stderr.lines().find(|l| l.to_ascii_lowercase().starts_with(sig)).map(str::to_string)
    }

    pub fn classify(&self, output: &str) -> Option<Denial> {
        let host = self.proxy.as_ref().and_then(|p| p.denied().into_iter().next()).map(|(h, _)| h);
        classify(&self.policy, &self.cwd, output, host, self.backend)
    }
}

/// Apply Landlock to the current (child) process: read everywhere, write only under `rw`.
/// Called from `pre_exec`, right before exec.
#[cfg(target_os = "linux")]
pub fn landlock_restrict(rw: &[PathBuf]) -> std::io::Result<()> {
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, path_beneath_rules,
    };
    let abi = ABI::V5;
    let err = |e: landlock::RulesetError| std::io::Error::other(format!("landlock: {e}"));
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .map_err(err)?
        .create()
        .map_err(err)?
        .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(rw, AccessFs::from_all(abi)))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(std::io::Error::other("landlock: not enforced by this kernel"));
    }
    Ok(())
}

/// Fail when the platform can't enforce `policy` (never silently run unconfined).
pub fn ensure_supported(_policy: &Policy) -> mlua::Result<Backend> {
    match backend() {
        Backend::None => Err(rt_err(format!(
            "{SANDBOX_UNAVAILABLE}: a confined sandbox level is requested but no sandbox backend is usable on this \
             host; refusing to run the command unconfined. Install bubblewrap or use a Landlock-enabled kernel \
             (Linux), make sure sandbox-exec works (macOS), or switch to danger-full-access{}",
            if cfg!(windows) { " (Windows: the restricted-token backend could not be used on this host)" } else { "" }
        ))),
        b => Ok(b),
    }
}

/// A structured sandbox denial (only produced when the sandbox — not the program — refused).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    /// "write" | "read" | "network" | "unavailable"
    pub kind: &'static str,
    pub path: Option<String>,
    pub host: Option<String>,
}

impl Denial {
    pub fn to_lua(&self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("sandbox_denied", self.kind)?;
        t.set("path", self.path.clone())?;
        t.set("host", self.host.clone())?;
        Ok(t)
    }
}

/// Classify a failed sandboxed command. Proxy denials are authoritative. Otherwise:
/// - EPERM ("Operation not permitted", Seatbelt) / EROFS ("Read-only file system", bwrap) /
///   EACCES (Landlock) naming a path the policy forbids → `write`/`read` (an error inside the
///   allowed roots is the program's own problem and is not reported);
/// - with a proxied network the proxy port is the only reachable endpoint, so a direct
///   connection failure can only be the sandbox → `network` (host parsed when present).
pub fn classify(
    policy: &Policy,
    cwd: &Path,
    output: &str,
    proxy_denied: Option<String>,
    backend: Backend,
) -> Option<Denial> {
    if let Some(host) = proxy_denied {
        return Some(Denial { kind: "network", path: None, host: Some(host) });
    }
    let proxied = matches!(policy.network, Network::Proxy(_));
    for line in output.lines() {
        let l = line.to_ascii_lowercase();
        let fs_denial = l.contains("operation not permitted")
            || l.contains("read-only file system")
            || (matches!(backend, Backend::Landlock { .. }) && l.contains("permission denied"))
            // Windows: Win32 "Access is denied." (cmd, native tools), .NET/PowerShell
            // "Access to the path '…' is denied", msys/Git Bash "Permission denied"
            || (matches!(backend, Backend::WinAcl | Backend::WinUser)
                && (l.contains("access is denied")
                    || (l.contains("access to the path") && l.contains("denied"))
                    || l.contains("unauthorizedaccess")
                    || l.contains("permission denied")));
        if fs_denial {
            for cand in path_candidates(line) {
                let p = expand(&cand, cwd);
                if !policy.can_write(&p) {
                    return Some(Denial { kind: "write", path: Some(p.to_string_lossy().into_owned()), host: None });
                }
                if !policy.can_read(&p) {
                    return Some(Denial { kind: "read", path: Some(p.to_string_lossy().into_owned()), host: None });
                }
            }
        }
        const NET: &[&str] = &[
            "failed to connect",
            "couldn't connect",
            "could not connect",
            "connection refused",
            "network is unreachable",
            "no route to host",
            "connect: operation not permitted",
        ];
        if proxied && NET.iter().any(|n| l.contains(n)) {
            return Some(Denial { kind: "network", path: None, host: connect_host(line) });
        }
    }
    None
}

/// `Failed to connect to example.com port 443` / `connect to 1.2.3.4:80` → host
fn connect_host(line: &str) -> Option<String> {
    let l = line.to_ascii_lowercase();
    let i = l.find("connect to ")? + "connect to ".len();
    let tok = line[i..].split_whitespace().next()?;
    let tok = tok.trim_matches(|c: char| c == '\'' || c == '"' || c == ',' || c == ':');
    let host = match tok.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => tok,
    };
    (!host.is_empty()).then(|| host.to_string())
}

/// Path-looking tokens in an error line: quoted strings and `word:`-prefixed segments such as
/// `touch: /etc/x: Operation not permitted` or `PermissionError: [Errno 1] ...: '/etc/x'`.
fn path_candidates(line: &str) -> Vec<String> {
    let mut out = vec![];
    for q in ['\'', '"', '`'] {
        let parts: Vec<&str> = line.split(q).collect();
        for (i, p) in parts.iter().enumerate() {
            if i % 2 == 1 && looks_like_path(p) {
                out.push((*p).to_string());
            }
        }
    }
    for seg in line.split(": ") {
        let seg = seg.trim().trim_start_matches("cannot create ").trim_start_matches("cannot touch ");
        let seg = seg.trim_matches(|c| c == '\'' || c == '"' || c == '`');
        if looks_like_path(seg) {
            out.push(seg.to_string());
        }
    }
    for tok in line.split_whitespace() {
        let tok = tok.trim_matches(|c: char| c == '\'' || c == '"' || c == ':' || c == ',' || c == '`');
        if tok.starts_with('/') || tok.starts_with("~/") || is_drive_path(tok) {
            out.push(tok.to_string());
        }
    }
    out
}

fn looks_like_path(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(' ')
        && (s.starts_with('/') || s.starts_with("~/") || s.starts_with("./") || s.contains('/') || is_drive_path(s))
}

/// `C:\x` / `C:/x`
fn is_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

// ---- Lua -----------------------------------------------------------------------------------------

/// `mare.proc.sandbox`: `check`, `policy`, `current`, `set_current`, `escalate`, `marker`,
/// `capabilities`. The same rules as the spawned sandbox.
pub fn install(lua: &Lua, proc_t: &Table, default_cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    let cwd_of = move |c: Option<String>| PathBuf::from(c.unwrap_or_else(|| default_cwd.clone()));
    // check(op, target, policy?, cwd?) -> true | false, reason, denial
    // op: "write"|"read"|"network"|"exec"; policy omitted/nil → the current policy
    let c1 = cwd_of.clone();
    t.set(
        "check",
        lua.create_function(move |lua, (op, target, spec, cwd): (String, String, Value, Option<String>)| {
            let cwd = c1(cwd);
            if !matches!(op.as_str(), "write" | "read" | "network" | "exec") {
                return Err(rt_err(format!("sandbox.check: unknown op `{op}` (write|read|network|exec)")));
            }
            let policy = match spec {
                Value::Nil => current(),
                s => Policy::from_lua(&s, &cwd)?,
            };
            let Some(p) = policy else { return Ok((true, None, None)) };
            match p.check(&op, &target, &cwd) {
                Ok(()) => Ok((true, None, None)),
                Err(d) => {
                    let what = d.path.clone().or(d.host.clone()).unwrap_or_default();
                    let why = match d.kind {
                        "write" => format!("{what} is outside the writable roots ({})", p.level.as_str()),
                        "read" => format!("{what} is not readable"),
                        "network" => format!("network access to {what} is not allowed"),
                        _ => format!("{SANDBOX_UNAVAILABLE}: no sandbox backend on this host"),
                    };
                    let dt = d.to_lua(lua)?;
                    dt.set("marker", p.denial_marker(&d))?;
                    Ok((false, Some(why), Some(dt)))
                }
            }
        })?,
    )?;
    // policy(spec, cwd?) -> normalized policy table | nil when unconfined
    let c2 = cwd_of.clone();
    t.set(
        "policy",
        lua.create_function(move |lua, (spec, cwd): (Value, Option<String>)| {
            Policy::from_lua(&spec, &c2(cwd))?.map(|p| p.to_lua(lua)).transpose()
        })?,
    )?;
    // current() -> the session policy enforced inside tool calls | nil (unconfined)
    t.set("current", lua.create_function(|lua, ()| current().map(|p| p.to_lua(lua)).transpose())?)?;
    // set_current(spec|nil, cwd?) -> normalized policy | nil; validates (errors on a bad root);
    // takes effect from the next call
    let c3 = cwd_of;
    t.set(
        "set_current",
        lua.create_function(move |lua, (spec, cwd): (Value, Option<String>)| {
            let p = Policy::from_lua(&spec, &c3(cwd))?;
            let out = p.as_ref().map(|p| p.to_lua(lua)).transpose()?;
            set_current(p);
            Ok(out)
        })?,
    )?;
    // escalate(current_level?, sandbox_permissions?, justification?) -> {level, needs_approval} | nil, err
    t.set(
        "escalate",
        lua.create_function(|lua, (cur, req, why): (Option<String>, Option<String>, Option<String>)| {
            let cur = match cur {
                Some(c) => Level::parse(&c)?,
                None => current().map_or(Level::FullAccess, |p| p.level),
            };
            match escalate(cur, req.as_deref(), why.as_deref()) {
                Ok(e) => {
                    let r = lua.create_table()?;
                    r.set("level", e.level.as_str())?;
                    r.set("needs_approval", e.needs_approval)?;
                    Ok((Some(r), None))
                }
                Err(e) => Ok((None, Some(e))),
            }
        })?,
    )?;
    t.set("marker", lua.create_function(|_, level: String| Ok(Level::parse(&level)?.marker()))?)?;
    t.set("levels", vec!["read-only", "workspace-write", "danger-full-access"])?;
    // capabilities() -> {platform, mechanism, enforcement, levels, network_filter, network_block,
    //                    restrict_read}
    t.set(
        "capabilities",
        lua.create_function(|lua, ()| {
            let b = backend();
            let c = lua.create_table()?;
            c.set("platform", std::env::consts::OS)?;
            c.set("mechanism", b.name())?;
            c.set(
                "enforcement",
                match b {
                    Backend::None => "none",
                    Backend::Landlock { partial: true } | Backend::WinAcl => "partial",
                    _ => "full",
                },
            )?;
            let levels = if b == Backend::None {
                vec!["danger-full-access"]
            } else {
                vec!["read-only", "workspace-write", "danger-full-access"]
            };
            c.set("levels", levels)?;
            c.set("network_filter", b == Backend::Seatbelt)?;
            c.set("network_block", matches!(b, Backend::Seatbelt | Backend::Bwrap))?;
            c.set("restrict_read", b == Backend::Seatbelt)?;
            Ok(c)
        })?,
    )?;
    proc_t.set("sandbox", t)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn ws(cwd: &Path, extra: &[&Path]) -> Policy {
        let mut p = Policy::build(Level::WorkspaceWrite, cwd, None, &Value::Nil).unwrap();
        p.extra = extra.iter().map(|e| validate_root(e).unwrap()).collect();
        p.writable = p.compute_writable();
        p
    }

    #[test]
    fn levels_and_escalation() {
        use Level::*;
        assert_eq!(Level::parse("full-access").unwrap(), FullAccess);
        let e = |c, r: &str| escalate(c, Some(r), Some("needs to write the build cache"));
        assert!(!e(WorkspaceWrite, "workspace-write").unwrap().needs_approval);
        assert!(e(ReadOnly, "danger-full-access").unwrap().needs_approval);
        assert!(e(WorkspaceWrite, "read-only").unwrap_err().contains("not strictly wider"));
        assert!(escalate(ReadOnly, Some("workspace-write"), None).unwrap_err().contains("requires a justification"));
        assert!(escalate(ReadOnly, None, Some("x")).is_err());
        assert!(escalate(ReadOnly, Some("workspace-write"), Some("  ")).is_err());
        assert_eq!(WorkspaceWrite.marker(), "[sandbox: file access denied under workspace-write mode]");
    }

    #[test]
    fn extra_roots_must_be_physical_dirs() {
        let d = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir(real.join("dir")).unwrap();
        std::fs::write(real.join("file"), "").unwrap();
        std::os::unix::fs::symlink(real.join("dir"), real.join("link")).unwrap();
        assert!(validate_root(&real.join("dir")).is_ok());
        for bad in ["file", "link", "missing"] {
            let e = validate_root(&real.join(bad)).unwrap_err();
            assert!(e.starts_with(SANDBOX_INVALID_ROOT), "{bad}: {e}");
        }
        assert!(validate_root(Path::new("relative/dir")).is_err());
        // swapped for a symlink between calls → refused at the next spawn
        let p = ws(&real, &[&real.join("dir")]);
        assert!(p.revalidate().is_ok());
        std::fs::rename(real.join("dir"), real.join("dir2")).unwrap();
        std::os::unix::fs::symlink(real.join("dir2"), real.join("dir")).unwrap();
        assert!(p.revalidate().is_err());
    }

    #[test]
    fn write_check_and_classify() {
        let d = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(d.path()).unwrap();
        let p = ws(&cwd, &[]);
        assert!(p.can_write(&cwd.join("new/dir/file.txt")));
        assert!(!p.can_write(Path::new("/etc/hosts")));
        assert_eq!(resolve(&cwd.join("a/../b")), cwd.join("b"));
        assert!(!p.can_write(Path::new("/usr/local/../escape")));
        assert!(p.can_write(Path::new("/dev/null")));
        let d = p.check("write", "/etc/mare-x", &cwd).unwrap_err();
        assert_eq!(p.denial_marker(&d), "[sandbox: file access denied under workspace-write mode]");
        let ro = p.with_level(Level::ReadOnly).unwrap();
        assert!(ro.check("write", "x.txt", &cwd).is_err());
        assert!(p.with_level(Level::FullAccess).is_none());
        let b = Backend::Seatbelt;
        let d = classify(&p, &cwd, "touch: /etc/mare-x: Operation not permitted", None, b).unwrap();
        assert_eq!((d.kind, d.path.as_deref()), ("write", Some("/etc/mare-x")));
        // bwrap reports EROFS
        let d = classify(&p, &cwd, "touch: cannot touch '/usr/x': Read-only file system", None, Backend::Bwrap);
        assert_eq!(d.unwrap().path.as_deref(), Some("/usr/x"));
        // an EPERM inside the workspace is the program's problem, not the sandbox's
        assert!(classify(&p, &cwd, &format!("chmod: {}/f: Operation not permitted", cwd.display()), None, b).is_none());
        assert!(classify(&p, &cwd, "error: no such file", None, b).is_none());
        // open network: a refused connection is an ordinary failure
        assert!(classify(&p, &cwd, "curl: (7) Failed to connect to localhost port 1", None, b).is_none());
        assert_eq!(host_of("https://user@crates.io:443/api"), "crates.io");
        assert_eq!(host_of("[::1]:80"), "::1");
    }

    #[test]
    fn bwrap_profile() {
        let d = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(d.path()).unwrap();
        let a = ws(&cwd, &[]).bwrap_args(&cwd).join(" ");
        assert!(
            a.starts_with("--ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent --tmpfs /tmp"),
            "{a}"
        );
        // the workspace bind comes after the /tmp tmpfs so a workspace under /tmp stays visible
        assert!(a.find("--tmpfs").unwrap() < a.find(&format!("--bind {}", cwd.display())).unwrap());
        let ro = ws(&cwd, &[]).with_level(Level::ReadOnly).unwrap().bwrap_args(&cwd).join(" ");
        assert!(!ro.contains("--tmpfs") && !ro.contains("--bind "), "{ro}");
    }
}
