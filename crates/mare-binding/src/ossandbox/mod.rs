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
//! - capability matching (SPEC §3.6 part 2.4, §5.9 part one): a policy *requires* dimensions
//!   (`fs_write`, `fs_read`, `net_block`, `net_proxy`, `unix_socket`, `spawn`); a backend *provides* some
//!   ([`Backend::caps`]). A missing required dimension refuses the call with
//!   `SANDBOX_INSUFFICIENT` naming it — unless the user explicitly accepted that weaker policy
//!   (`accept_partial`), and only then does a call run and report `enforcement = "partial"`.
//!   Proxy environment variables never count as `net_proxy`;
//! - "the sandbox failed to start" and "the sandbox denied the command" are distinct results.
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

pub mod deny_read;
pub mod read_mask;

/// Error code prefix when no backend can enforce a confined level.
pub const SANDBOX_UNAVAILABLE: &str = "SANDBOX_UNAVAILABLE";
/// Error code prefix for a refused extra writable directory.
pub const SANDBOX_INVALID_ROOT: &str = "SANDBOX_INVALID_ROOT";
/// Error code prefix when the backend lacks a capability the call requires (SPEC §5.9).
pub const SANDBOX_INSUFFICIENT: &str = "SANDBOX_INSUFFICIENT";
/// Error code when an MSYS2/Cygwin program (Git Bash) died starting under the Windows sandbox.
pub const SANDBOX_MSYS_UNSUPPORTED: &str = "SANDBOX_MSYS_UNSUPPORTED";
/// `STATUS_DLL_INIT_FAILED` (0xC0000142) as the signed exit code a Windows process reports.
pub const STATUS_DLL_INIT_FAILED: i64 = 0xC000_0142_u32 as i32 as i64;

/// Whether `program` is an MSYS2/Cygwin binary, cheaply: its directory holds the runtime DLL
/// (`msys-2.0.dll`, `cygwin1.dll`), or it is a Git for Windows launcher (`<Git>\bin\bash.exe`)
/// whose `..\usr\bin` holds it. `exists` is the file-system probe (injected for tests).
pub fn is_msys_program(program: &Path, exists: impl Fn(&Path) -> bool) -> bool {
    let Some(dir) = program.parent() else { return false };
    let usr_bin = dir.join("..").join("usr").join("bin");
    ["msys-2.0.dll", "cygwin1.dll"].iter().any(|dll| exists(&dir.join(dll)) || exists(&usr_bin.join(dll)))
}

/// A sandboxed command whose MSYS2/Cygwin runtime couldn't initialise under the Windows
/// sandbox's write-restricted token (it is denied opening the signal pipe it creates:
/// `couldn't create signal pipe, Win32 error 5`, exit 0xC0000142; openai/codex#15016): the coded
/// error to report instead of the raw crash. `mechanism` is the run's sandbox report mechanism;
/// the program is MSYS when [`is_msys_program`] says so or the output carries the Cygwin
/// runtime's own `*** fatal error -` line. `None` for everything else. The default tier can't
/// run MSYS (SPEC §2.2): the message names the three ways out; the enhanced tier normally can,
/// so a crash there points at a stale setup.
pub fn msys_failure(mechanism: &str, code: Option<i64>, msys_program: bool, output: &str) -> Option<String> {
    let windows = matches!(mechanism, "windows-acl" | "windows-user");
    let dll_init = matches!(code, Some(c) if c == STATUS_DLL_INIT_FAILED || c == 0xC000_0142);
    let msys = msys_program || output.contains("*** fatal error -");
    (windows && dll_init && msys).then(|| {
        if mechanism == "windows-user" {
            format!(
                "{SANDBOX_MSYS_UNSUPPORTED}: Git Bash/MSYS couldn't start inside the enhanced Windows sandbox; run \
                 `mare sandbox setup` again (the installed setup may predate Git Bash support), use the powershell \
                 tool, or approve running this command outside the sandbox"
            )
        } else {
            format!(
                "{SANDBOX_MSYS_UNSUPPORTED}: Git Bash/MSYS programs can't start inside the default Windows sandbox \
                 tier; use the powershell tool, run `mare sandbox setup` once (as administrator) to enable the \
                 enhanced tier where Git Bash works, or approve running this command outside the sandbox"
            )
        }
    })
}

/// Environment variable naming the sudo askpass socket (set by the TUI; always reachable from a
/// sandbox so sudo prompts keep working — it is listed explicitly, never a blanket allow).
pub const ASKPASS_SOCK_ENV: &str = "MARE_ASKPASS_SOCK";

/// One capability dimension of a sandbox (SPEC §5.9 part one).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cap {
    /// reads restricted to allowed roots
    FsRead,
    /// writes restricted to allowed roots
    FsWrite,
    /// network fully blocked by the kernel
    NetBlock,
    /// outbound connections only to mare's local proxy, enforced by the kernel
    NetProxy,
    /// Unix sockets restricted (only explicitly listed ones reachable)
    UnixSocket,
}

impl Cap {
    pub const ALL: [Self; 5] = [Self::FsRead, Self::FsWrite, Self::NetBlock, Self::NetProxy, Self::UnixSocket];

    pub fn name(self) -> &'static str {
        match self {
            Self::FsRead => "fs_read",
            Self::FsWrite => "fs_write",
            Self::NetBlock => "net_block",
            Self::NetProxy => "net_proxy",
            Self::UnixSocket => "unix_socket",
        }
    }

    fn why(self) -> &'static str {
        match self {
            Self::FsRead => "reads restricted to the allowed roots",
            Self::FsWrite => "writes restricted to the writable roots",
            Self::NetBlock => "the network blocked by the kernel",
            Self::NetProxy => "connections forced through the filtering proxy (proxy variables alone don't count)",
            Self::UnixSocket => "Unix sockets (local daemons) blocked except the listed ones",
        }
    }

    /// `accept_partial` entries: capability names, plus the coarse groups "network" (net_block,
    /// net_proxy, unix_socket), "read" and "write".
    pub fn parse_accept(name: &str) -> Result<Vec<Self>, String> {
        Ok(match name {
            "network" => vec![Self::NetBlock, Self::NetProxy, Self::UnixSocket],
            "read" | "fs_read" => vec![Self::FsRead],
            "write" | "fs_write" => vec![Self::FsWrite],
            "net_block" => vec![Self::NetBlock],
            "net_proxy" => vec![Self::NetProxy],
            "unix_socket" | "unix" => vec![Self::UnixSocket],
            o => {
                return Err(format!(
                    "accept_partial: unknown capability `{o}` (fs_read, fs_write, net_block, net_proxy, unix_socket, \
                     network)"
                ));
            }
        })
    }
}

/// `MARE_SANDBOX_CAPS=fs_write,net_block` narrows the probed backend's capabilities (tests: a
/// backend that declares only some dimensions; debugging). It is intersected with the probed set
/// ([`narrow`]), so naming a dimension the backend lacks never grants it (SPEC §5.9 part one) —
/// it can only make matching refuse more.
fn caps_override() -> Option<Vec<Cap>> {
    let v = std::env::var("MARE_SANDBOX_CAPS").ok()?;
    Some(
        v.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .flat_map(|n| Cap::parse_accept(n).unwrap_or_default())
            .collect(),
    )
}

/// The probed capabilities, narrowed to `over` when given (never widened).
fn narrow(probed: Vec<Cap>, over: Option<&[Cap]>) -> Vec<Cap> {
    match over {
        Some(o) => probed.into_iter().filter(|c| o.contains(c)).collect(),
        None => probed,
    }
}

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
    /// the read set is `readable` alone: writable roots granted on top don't add reads (an
    /// escalation kept sandboxed for the session's denied reads, [`crate::deny_read`])
    pub reads_pinned: bool,
    pub network: Network,
    /// raw seatbelt profile override (macOS only)
    pub profile: Option<String>,
    /// Unix sockets reachable while the network is restricted (canonical paths; the askpass
    /// socket is added implicitly). Policy layer and kernel configuration use the same list.
    pub unix_sockets: Vec<PathBuf>,
    /// dimensions the user explicitly accepted as unenforced (`accept_partial`)
    pub accept_partial: Vec<Cap>,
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
    /// What this backend actually enforces on this host (SPEC §5.9 table, "implemented" cells):
    /// each dimension is declared only when its mechanism is implemented here *and* a runtime
    /// probe showed it works ([`probe_caps`], once per process) — never from the backend name
    /// alone.
    pub fn caps(self) -> Vec<Cap> {
        static CAPS: OnceLock<Vec<Cap>> = OnceLock::new();
        let probed = if self != backend() { probe_caps(self) } else { CAPS.get_or_init(|| probe_caps(self)).clone() };
        narrow(probed, caps_override().as_deref())
    }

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

/// Start probing the backend and its capabilities on a background thread, so the first caller
/// (the permissions plugin, at load) usually finds the result ready instead of paying for the
/// probe processes on the startup path. Same probes, same once-per-process cache.
pub fn warm() {
    let _ = std::thread::Builder::new().name("sandbox-probe".into()).spawn(|| {
        let _ = backend().caps();
    });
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

/// Probe each capability dimension of `b` on this host (SPEC §5.9 part one: capabilities come
/// from probing). A dimension whose probe fails is simply not declared, so a policy requiring it
/// is refused with `SANDBOX_INSUFFICIENT` instead of running weaker.
pub fn probe_caps(b: Backend) -> Vec<Cap> {
    use Cap::*;
    #[allow(unused_mut)]
    let mut caps = vec![];
    match b {
        Backend::None => {}
        #[cfg(unix)]
        Backend::Seatbelt => {
            let ok = |profile: &str| {
                std::process::Command::new(SEATBELT_EXEC)
                    .args(["-p", profile, "/usr/bin/true"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            // the write allowlist profile is what backend() probed already
            caps.push(FsWrite);
            // the three probes are independent processes: run them side by side (startup cost)
            let (read, net, unix) = std::thread::scope(|sc| {
                let r = sc.spawn(|| ok("(version 1)(allow default)(deny file-read* (subpath \"/private/var/empty\"))"));
                let n = sc.spawn(|| {
                    ok("(version 1)(allow default)(deny network*)(allow network-outbound (remote ip \"localhost:9\"))")
                });
                let u = sc.spawn(|| {
                    ok("(version 1)(allow default)(deny network*)(allow network-outbound (remote unix-socket (path-literal \"/dev/null\")))")
                });
                (r.join().unwrap_or(false), n.join().unwrap_or(false), u.join().unwrap_or(false))
            });
            if read {
                caps.push(FsRead);
            }
            if net {
                caps.extend([NetBlock, NetProxy]);
            }
            if unix {
                caps.push(UnixSocket);
            }
        }
        #[cfg(target_os = "linux")]
        Backend::Bwrap => {
            caps.push(FsWrite);
            let mut args: Vec<&str> = BWRAP_BASE.to_vec();
            args.extend(["--unshare-net", "--", "true"]);
            if run_ok("bwrap", &args, SocketBlock::default()) {
                caps.push(NetBlock);
            }
            // reads: an empty root with only the allowed roots bound (crate::read_mask)
            let read = crate::read_mask::bwrap_probe_args(BWRAP_BASE);
            if run_ok("bwrap", &read.iter().map(String::as_str).collect::<Vec<_>>(), SocketBlock::default()) {
                caps.push(FsRead);
            }
            // seccomp on bwrap itself (inherited by the command) blocks AF_UNIX
            if run_ok("true", &[], SocketBlock { unix: true, inet: false }) {
                caps.push(UnixSocket);
            }
        }
        #[cfg(target_os = "linux")]
        Backend::Landlock { .. } => {
            caps.push(FsWrite);
            // Landlock doesn't cover sockets here: seccomp on the socket families does
            if run_ok("true", &[], SocketBlock { unix: true, inet: true }) {
                caps.extend([NetBlock, UnixSocket]);
            }
            // reads: rights beneath the allowed roots only (crate::read_mask)
            if crate::read_mask::landlock_probe() {
                caps.push(FsRead);
            }
        }
        // restricted token + ACLs: writes only; no Unix-socket daemons to guard on Windows
        Backend::WinAcl => caps.extend([FsWrite, UnixSocket]),
        // sandbox account + deny-read ACLs + WFP: only reported after the in-sandbox self-test
        // passed (crate::winsandbox_user::gate), which probes reads, writes and the network
        Backend::WinUser => caps.extend([FsRead, FsWrite, NetBlock, NetProxy, UnixSocket]),
        #[allow(unreachable_patterns)]
        _ => {}
    }
    caps
}

/// Linux probe helper: run `prog args` with the seccomp socket filter (if any) applied in the
/// child; true when it exits 0.
#[cfg(target_os = "linux")]
fn run_ok(prog: &str, args: &[&str], block: SocketBlock) -> bool {
    use std::os::unix::process::CommandExt;
    let mut c = std::process::Command::new(prog);
    c.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if block.any() {
        let Ok(f) = seccomp_filter(block) else { return false };
        // SAFETY: only prctl syscalls in the child (filter built here)
        unsafe {
            c.pre_exec(move || child_restrict(None, Some(&f)));
        }
    }
    c.status().is_ok_and(|s| s.success())
}

/// One line for `mare doctor` / `/permission`: the backend and the dimensions it enforces here.
pub fn capability_summary() -> (bool, String) {
    let b = backend();
    if b == Backend::None {
        return (false, format!("no sandbox backend usable — confined calls are refused ({SANDBOX_UNAVAILABLE})"));
    }
    let have = b.caps();
    let missing: Vec<&str> = Cap::ALL.iter().filter(|c| !have.contains(c)).map(|c| c.name()).collect();
    let mut s = format!("{}: {}", b.name(), have.iter().map(|c| c.name()).collect::<Vec<_>>().join(", "));
    if !missing.is_empty() {
        let _ = write!(
            s,
            "; not enforceable: {} (calls requiring them are refused unless accept_partial)",
            missing.join(", ")
        );
    }
    (true, s)
}

/// `mare doctor` (SPEC §2.2): whether Git Bash can run in the sandbox here, as `(ok, warn,
/// detail)`; `None` off Windows or without a sandbox backend. The enhanced tier runs it, which
/// requires the sandbox directory and helper to be locked (`lock`: the `check_lock` outcome when a
/// setup is installed); the default tier can't, so sandboxed commands default to PowerShell.
pub fn msys_verdict(backend: Backend, lock: Option<Result<(), String>>) -> Option<(bool, bool, String)> {
    match (backend, lock) {
        (Backend::WinUser, Some(Ok(()))) => Some((
            true,
            false,
            "Git Bash runs in the sandbox (enhanced tier: the sandbox account's own SID is a restricting SID; \
             the sandbox directory and helper are writable only by SYSTEM and Administrators)"
                .into(),
        )),
        // the account SID is in use: an unlocked directory is a real hole
        (Backend::WinUser, lock) => Some((
            false,
            false,
            format!(
                "the enhanced sandbox's directory is not locked ({}): sandboxed commands could tamper with later \
                 runs — run `mare sandbox setup` again",
                lock.and_then(Result::err).unwrap_or_else(|| "no setup found".into())
            ),
        )),
        (Backend::WinAcl, lock) => {
            let mut s = String::from(
                "default tier: Git Bash (MSYS) can't start inside the sandbox, so sandboxed commands default to \
                 PowerShell; `mare sandbox setup` (once, as administrator) enables the enhanced tier, where Git \
                 Bash works",
            );
            if let Some(Err(e)) = lock {
                let _ = write!(s, " (the installed setup is not locked: {e}; run it again)");
            }
            Some((false, true, s))
        }
        _ => None,
    }
}

/// [`msys_verdict`] for this host.
pub fn msys_report() -> Option<(bool, bool, String)> {
    #[cfg(windows)]
    {
        use crate::winsandbox_user as wsu;
        let b = backend();
        if !matches!(b, Backend::WinAcl | Backend::WinUser) {
            return None;
        }
        let lock = wsu::SetupState::load(&wsu::sandbox_dir()).ok().flatten().map(|s| wsu::win::check_lock(&s));
        msys_verdict(b, lock)
    }
    #[cfg(not(windows))]
    None
}

/// SPEC §3.6: on the Windows tiers, the note that the private temp directory is not separately
/// isolated because one of the writable `roots` contains %TEMP% (mare started in the home folder,
/// at `C:\` or in %TEMP%); `None` elsewhere.
pub fn temp_isolation_note(roots: &[PathBuf]) -> Option<&'static str> {
    if !matches!(backend(), Backend::WinAcl | Backend::WinUser) {
        return None;
    }
    matches!(crate::winsandbox::session_temp_grant(roots), Ok(crate::winsandbox::TempGrant::Shared(_)))
        .then_some(crate::winsandbox::TEMP_NOT_ISOLATED)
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
    let pb = mare_shared::paths::expand(p);
    if pb.is_absolute() { pb } else { cwd.join(pb) }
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

/// The physical path the kernel would open for `p`: symlinks are resolved component by
/// component and `..` applies to the *resolved* parent, as the kernel does (so `ws/link/..` is
/// the parent of link's target, never `ws/`). Components that don't exist yet (a file about to
/// be created) are appended lexically — a missing directory can't be a link. Callers check the
/// returned path and then write to that same path (dsh fs-sandbox `index.ts:148-175`: return the
/// canonical target and act on it). One implementation for every backend (Windows included,
/// `dunce` strips `\\?\`).
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut pending: std::collections::VecDeque<std::ffi::OsString> = std::collections::VecDeque::new();
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            other => pending.push_back(other.as_os_str().to_os_string()),
        }
    }
    let mut hops = 0;
    let mut missing = false; // once a component doesn't exist, the rest is lexical
    while let Some(name) = pending.pop_front() {
        if name == "." {
            continue;
        }
        if name == ".." {
            out.pop();
            continue;
        }
        let cand = out.join(&name);
        if missing {
            out = cand;
            continue;
        }
        match std::fs::symlink_metadata(&cand) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                let Ok(target) = std::fs::read_link(&cand) else {
                    out = cand;
                    continue;
                };
                if hops > 40 {
                    // a link loop: leave it to the kernel (it fails with ELOOP)
                    out = cand;
                    continue;
                }
                // splice the target's components in front of what's left
                let mut front: Vec<std::ffi::OsString> = vec![];
                if target.is_absolute() {
                    out = PathBuf::new();
                    for c in target.components() {
                        match c {
                            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
                            other => front.push(other.as_os_str().to_os_string()),
                        }
                    }
                } else {
                    front.extend(target.components().map(|c| c.as_os_str().to_os_string()));
                }
                for f in front.into_iter().rev() {
                    pending.push_front(f);
                }
            }
            Ok(_) => out = cand,
            Err(_) => {
                missing = true;
                out = cand;
            }
        }
    }
    // the same spelling canonicalize gives (macOS /private/var, Windows without \\?\)
    dunce::canonicalize(&out).unwrap_or(out)
}

/// Case-folding key for comparing paths on case-insensitive file systems (macOS, Windows):
/// resolved, separators unified, lowercased there; unchanged elsewhere (Codex
/// `windows-sandbox-rs/src/path_normalization.rs` canonical_path_key).
pub fn canonical_path_key(p: &Path) -> String {
    let s = resolve(p).to_string_lossy().into_owned();
    if cfg!(any(target_os = "macos", windows)) { s.replace('\\', "/").to_lowercase() } else { s }
}

/// `p` is `root` or inside it, compared case-insensitively where the file system is
/// (`.GIT/config` is `.git/config` on macOS and Windows). Both sides are already resolved.
pub fn path_within(p: &Path, root: &Path) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        let fold = |x: &Path| x.to_string_lossy().replace('\\', "/").to_lowercase();
        let (p, r) = (fold(p), fold(root));
        let r = r.trim_end_matches('/');
        p == r || p.starts_with(&format!("{r}/"))
    } else {
        p.starts_with(root)
    }
}

/// Whether `p` or one of its ancestors is a symlink whose target doesn't exist.
/// The gitdir a `.git` pointer file names (`gitdir: <path>`, relative to the file's directory);
/// `None` when it isn't a pointer or the target doesn't exist (Codex `resolve_gitdir_from_file`).
pub fn gitdir_from_file(dot_git: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dot_git).ok()?;
    let (prefix, raw) = text.trim().split_once(':')?;
    if prefix.trim() != "gitdir" || raw.trim().is_empty() {
        return None;
    }
    let p = dot_git.parent()?.join(raw.trim());
    p.exists().then(|| resolve(&p))
}

pub fn dangling_link(p: &Path) -> bool {
    let mut cur = Some(lexical(p));
    while let Some(c) = cur {
        if let Ok(m) = std::fs::symlink_metadata(&c)
            && m.file_type().is_symlink()
            && std::fs::metadata(&c).is_err()
        {
            return true;
        }
        cur = c.parent().map(Path::to_path_buf);
    }
    false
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
    // dunce: std's canonicalize gives `\\?\C:\…` on Windows, which never equals the plain form
    let physical = match dunce::canonicalize(raw) {
        Ok(p) => p,
        Err(e) => return bad(e.to_string()),
    };
    if let Some(why) = linked_component(raw, &physical) {
        return bad(format!("{why}use the physical directory path {physical:?}; symlinked grants are not supported"));
    }
    Ok(physical)
}

/// Why `raw` isn't its own physical path (a prefix for the refusal), or `None` when it is.
/// Unix: any spelling other than the canonical one (a symlinked ancestor such as macOS `/var`).
/// Windows: an ancestor that is a symlink or junction (both name-surrogate reparse points, which
/// std's `is_symlink` reports). Spelling alone isn't compared there: case, `\\?\` and 8.3 short
/// names (`C:\Users\RUNNER~1\…`, the CI runners' `%TEMP%`) differ without any link.
fn linked_component(raw: &Path, physical: &Path) -> Option<String> {
    let lex = lexical(raw);
    if cfg!(windows) {
        lex.ancestors()
            .find(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
            .map(|a| format!("{a:?} is a symlink or junction; "))
    } else {
        (physical != lex).then(String::new)
    }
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
    // macOS: this user's temp dir only, never all of /private/var/folders (other apps' caches;
    // Codex protocol/src/permissions.rs grants TMPDIR and /tmp)
    #[cfg(target_os = "macos")]
    if let Some(t) = darwin_user_temp_dir() {
        v.push(t);
    }
    let mut out: Vec<PathBuf> = v.into_iter().filter_map(|p| dunce::canonicalize(p).ok()).collect();
    out.sort();
    out.dedup();
    out
}

/// `confstr(_CS_DARWIN_USER_TEMP_DIR)`: the per-user temp dir under /var/folders.
#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    let mut buf = vec![0u8; 1024];
    // SAFETY: buf is valid for buf.len() bytes; confstr writes a NUL-terminated string
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    if n == 0 || n > buf.len() {
        return None;
    }
    buf.truncate(n - 1);
    String::from_utf8(buf).ok().map(PathBuf::from)
}

/// Roots every process needs to read when reads are restricted (binaries, libraries, config).
pub(crate) const SYSTEM_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/System",
    "/Library",
    "/Applications",
    "/opt",
    "/nix",
    "/run/current-system/sw",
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

pub(crate) fn dedup(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
    v.sort();
    v.dedup();
    v
}

/// Directory of the sudo askpass socket (SPEC §6.8): sandboxed commands must still reach it.
pub(crate) fn passthrough_dirs() -> Vec<PathBuf> {
    std::env::var_os("MARE_ASKPASS_SOCK")
        .and_then(|s| PathBuf::from(s).parent().map(Path::to_path_buf))
        .and_then(|d| dunce::canonicalize(d).ok())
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
    pub fn from_lua(lua: &Lua, v: &Value, cwd: &Path) -> mlua::Result<Option<Self>> {
        let t = match v {
            Value::UserData(ud) if ud.is::<PolicyUd>() => return Ok(Some(ud.borrow::<PolicyUd>()?.0.clone())),
            Value::Nil | Value::Boolean(false) => return Ok(None),
            // every dimension at its strictest default: files read-only, network restricted
            Value::Boolean(true) => return Self::build(Level::ReadOnly, cwd, None, &Value::Nil).map(Some),
            Value::String(s) => {
                let s = s.to_str()?;
                if &*s == "current" {
                    return Ok(current(lua));
                }
                return match Level::parse(&s)? {
                    Level::FullAccess => Ok(None),
                    level => Self::build(level, cwd, None, &Value::Nil).map(Some),
                };
            }
            Value::Table(t) => t,
            _ => return Err(rt_err("sandbox: expected false, a level string, \"current\" or a table")),
        };
        // a missing dimension is its strictest value (SPEC §5.9 part one): files read-only
        let level = match t.get::<Option<String>>("level")? {
            Some(l) => Level::parse(&l)?,
            None => Level::ReadOnly,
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
        let mut extra_raw: Vec<PathBuf> = list("writable")?.iter().map(|p| mare_shared::paths::expand(p)).collect();
        extra_raw.extend(legacy.iter().flatten().map(|p| expand(p, cwd)));
        let extra = dedup(extra_raw.iter().map(|p| validate_root(p)).collect::<Result<Vec<_>, _>>().map_err(rt_err)?);
        // a missing field is the strictest value (SPEC §5.9 part one): no `network` = blocked,
        // at every level — "not written" never means "open"
        let network = match net {
            Value::Nil => Network::Proxy(NetPolicy::deny_all()),
            Value::Boolean(true) => Network::Open,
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
            reads_pinned: false,
            network,
            profile: match t {
                Some(t) => t.get("profile")?,
                None => None,
            },
            unix_sockets: dedup(list("unix_sockets")?.iter().map(|p| resolve(&expand(p, cwd))).collect()),
            accept_partial: {
                let mut v = vec![];
                for n in list("accept_partial")? {
                    v.extend(Cap::parse_accept(&n).map_err(rt_err)?);
                }
                v.sort();
                v.dedup();
                v
            },
        };
        p.writable = p.compute_writable();
        Ok(p)
    }

    /// Dimensions this policy needs enforced (SPEC §5.9 part one).
    pub fn required(&self) -> Vec<Cap> {
        let mut v = vec![Cap::FsWrite];
        if self.restrict_read {
            v.push(Cap::FsRead);
        }
        if let Network::Proxy(np) = &self.network {
            v.push(if np.is_deny_all() { Cap::NetBlock } else { Cap::NetProxy });
            // a restricted network must not leak through local daemons' sockets
            v.push(Cap::UnixSocket);
        }
        v
    }

    /// Required dimensions `backend` can't enforce.
    pub fn missing(&self, backend: Backend) -> Vec<Cap> {
        let have = backend.caps();
        self.required().into_iter().filter(|c| !have.contains(c)).collect()
    }

    /// Unix sockets reachable under this policy's restricted network: the listed ones plus the
    /// askpass socket (sudo prompts).
    pub fn allowed_unix_sockets(&self) -> Vec<PathBuf> {
        let mut v = self.unix_sockets.clone();
        if let Some(a) = std::env::var_os(ASKPASS_SOCK_ENV).filter(|a| !a.is_empty()) {
            v.push(resolve(Path::new(&a)));
        }
        dedup(v)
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
        // only the file-write dimension changes: network, reads and sockets stay as they were
        let mut p = self.clone();
        p.level = level;
        p.writable = p.compute_writable();
        Some(p)
    }

    /// Intersection with another policy (SPEC §5.9 part one; Codex `policy_transforms.rs`): the
    /// dimensions are independent and each takes what both sides allow — file writes only under
    /// roots both grant, the network only where both open it, sockets both list. Used where a
    /// policy may only narrow another (a tool's own policy inside a tool call, an approval
    /// answer against the request). Never fails: what can't be matched is dropped.
    pub fn intersect(&self, o: &Self) -> Self {
        let within = crate::deny_read::within;
        // a raw profile is opaque: keep this side's (the context's) when both set one
        let profile = self.profile.clone().or(o.profile.clone());
        let network = match (&self.network, &o.network) {
            (Network::Open, n) | (n, Network::Open) => n.clone(),
            (Network::Proxy(a), Network::Proxy(b)) => {
                if a.is_deny_all() || b.is_deny_all() {
                    Network::Proxy(NetPolicy::deny_all())
                } else {
                    Network::Proxy(a.intersect(b))
                }
            }
        };
        let level = self.level.min(o.level);
        let mut p = self.clone();
        p.level = level;
        p.network = network;
        p.profile = profile;
        p.restrict_read = self.restrict_read || o.restrict_read;
        p.readable = match (self.restrict_read, o.restrict_read) {
            (true, true) => within(&self.readable, &o.readable),
            (true, false) => self.readable.clone(),
            (false, true) => o.readable.clone(),
            (false, false) => dedup(self.readable.iter().chain(o.readable.iter()).cloned().collect()),
        };
        crate::deny_read::intersect_pinned(self, o, &mut p);
        p.unix_sockets = self.unix_sockets.iter().filter(|s| o.unix_sockets.contains(s)).cloned().collect();
        p.accept_partial = self.accept_partial.iter().filter(|c| o.accept_partial.contains(c)).copied().collect();
        if level == Level::WorkspaceWrite {
            let roots = within(&self.workspace_roots(), &o.workspace_roots());
            p.root_writable = roots.contains(&p.root);
            p.extra = roots.into_iter().filter(|r| *r != p.root).collect();
        } else {
            p.extra = vec![];
        }
        p.writable = p.compute_writable();
        p
    }

    /// Re-check the extra roots right before a spawn (one swapped for a symlink is refused).
    pub fn revalidate(&self) -> Result<(), String> {
        for r in &self.extra {
            validate_root(r)?;
        }
        Ok(())
    }

    pub fn can_write(&self, path: &Path) -> bool {
        // a symlink whose target doesn't exist counts as outside the sandbox (oh-my-pi): writing
        // through it would create the target wherever it points
        if dangling_link(path) {
            return false;
        }
        let p = resolve(path);
        if is_write_device(&p) {
            return true;
        }
        if !self.writable.iter().any(|r| p.starts_with(r)) {
            return false;
        }
        // `.git` / `.mare` stay read-only inside writable roots unless explicitly granted
        // (SPEC §5.9 part one; Codex protocol/src/permissions.rs read-only subpaths); compared
        // case-insensitively on macOS/Windows, where `.GIT/config` is the same file
        !self.protected_subpaths().iter().any(|s| path_within(&p, s))
            || self.granted_in_protected().iter().any(|g| path_within(&p, g))
    }

    /// Read-only subpaths inside the workspace roots (SPEC §5.9 part one, after Codex
    /// `default_read_only_subpaths_for_writable_root`): `<root>/.git` (a directory, or a
    /// worktree/submodule `.git` file plus the gitdir it points to) and `<root>/.mare` (protected
    /// even before it exists, so creating project plugins/config goes through approval).
    pub fn protected_subpaths(&self) -> Vec<PathBuf> {
        let mut out = vec![];
        for root in self.workspace_roots() {
            let git = root.join(".git");
            if git.is_file() {
                if let Some(gitdir) = gitdir_from_file(&git) {
                    out.push(gitdir);
                }
                out.push(git);
            } else {
                // a directory, or protected before it exists (Codex protected create targets:
                // a sandboxed `git init` would otherwise plant hooks)
                out.push(git);
            }
            out.push(root.join(".mare"));
        }
        dedup(out)
    }

    /// Extra roots granted inside a protected subpath (an approved `write:.git`): writable again,
    /// only their own subtree.
    pub fn granted_in_protected(&self) -> Vec<PathBuf> {
        let protected = self.protected_subpaths();
        self.extra.iter().filter(|e| protected.iter().any(|s| e.starts_with(s))).cloned().collect()
    }

    pub fn can_read(&self, path: &Path) -> bool {
        if !self.restrict_read {
            return true;
        }
        let p = resolve(path);
        self.read_roots().unwrap_or_default().iter().any(|r| p.starts_with(r))
            || SYSTEM_READ_ROOTS.iter().any(|r| p.starts_with(r))
    }

    /// The marker dsh uses in tool results for a refused file access.
    pub fn denied_marker(&self) -> String {
        self.level.marker()
    }

    /// The marker for one denial: file accesses are [`Level::marker`] plus the access and the
    /// denied path when the evidence names it (`[sandbox: file access denied under
    /// workspace-write mode: write /etc/x]`), so the user and the model see what was refused.
    pub fn denial_marker(&self, d: &Denial) -> String {
        match d.kind {
            "network" => format!(
                "[sandbox: network access{} denied under {} mode]",
                d.host.as_ref().map(|h| format!(" to {h}")).unwrap_or_default(),
                self.level.as_str()
            ),
            "unavailable" => format!("[sandbox: unavailable — {SANDBOX_UNAVAILABLE}]"),
            "insufficient" => format!(
                "[sandbox: {SANDBOX_INSUFFICIENT} — {} not enforceable here]",
                d.path.as_deref().unwrap_or("a required capability")
            ),
            kind @ ("write" | "read") if d.path.is_some() => format!(
                "[sandbox: file access denied under {} mode: {kind} {}]",
                self.level.as_str(),
                d.path.as_deref().unwrap_or_default()
            ),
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
                    // Unix sockets reach local daemons: under a restricted network only the
                    // explicitly listed ones — the same list the kernel profile allows
                    if let Some(sock) = target.strip_prefix("unix:") {
                        let p = resolve(&expand(sock, cwd));
                        return if self.allowed_unix_sockets().contains(&p) {
                            Ok(())
                        } else {
                            Err(Denial { kind: "network", path: None, host: Some(format!("unix:{}", p.display())) })
                        };
                    }
                    let host = host_of(target);
                    if np.check_host(&host).is_ok() {
                        Ok(())
                    } else {
                        Err(Denial { kind: "network", path: None, host: Some(host) })
                    }
                }
            },
            // the same matching a spawn does (SPEC §3.6 part 2.4)
            "exec" => {
                let b = backend();
                if b == Backend::None {
                    return Err(Denial { kind: "unavailable", path: None, host: None });
                }
                let refused: Vec<&str> =
                    self.missing(b).into_iter().filter(|c| !self.accept_partial.contains(c)).map(Cap::name).collect();
                if refused.is_empty() {
                    Ok(())
                } else {
                    Err(Denial { kind: "insufficient", path: Some(refused.join(",")), host: None })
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
        // read-only subpaths (.git, .mare); later rules win, so grants inside them come after
        let protected = self.protected_subpaths();
        if !protected.is_empty() {
            s.push_str("(deny file-write*\n");
            for p in &protected {
                let _ = writeln!(s, "  (subpath \"{}\")", q(p));
            }
            s.push_str(")\n");
            let granted = self.granted_in_protected();
            if !granted.is_empty() {
                s.push_str("(allow file-write*\n");
                for g in &granted {
                    let _ = writeln!(s, "  (subpath \"{}\")", q(g));
                }
                s.push_str(")\n");
            }
        }
        if self.restrict_read {
            s.push_str("(deny file-read*)\n(allow file-read* (literal \"/\")\n");
            for r in SYSTEM_READ_ROOTS {
                let _ = writeln!(s, "  (subpath \"{r}\")");
            }
            for r in self.read_roots().unwrap_or_default().iter().chain(passthrough_dirs().iter()) {
                let _ = writeln!(s, "  (subpath \"{}\")", q(r));
            }
            // stat/readdir of the ancestors of allowed roots (path traversal)
            s.push_str(")\n(allow file-read-metadata)\n");
        }
        if let Network::Proxy(_) = self.network {
            // Unix sockets: only the listed ones (askpass included) — the policy layer allows
            // exactly the same set (SPEC §5.9 "策略层和内核配置一致")
            s.push_str("(deny network*)\n");
            for sock in self.allowed_unix_sockets() {
                let _ = writeln!(s, "(allow network-outbound (remote unix-socket (path-literal \"{}\")))", q(&sock));
            }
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
        // restricted reads: an empty root with only the readable roots on it (crate::read_mask)
        let masked = crate::read_mask::visible(self).is_some_and(|v| crate::read_mask::bwrap_mask(&mut a, &v));
        let bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        };
        if self.level == Level::WorkspaceWrite {
            a.extend(["--tmpfs".into(), "/tmp".into()]);
            for r in self.workspace_roots() {
                bind(&mut a, &r);
            }
            // read-only subpaths over the writable binds (later mounts win); a missing `.mare`
            // can't be mounted over — the policy layer still refuses creating it
            let granted = self.granted_in_protected();
            for p in self.protected_subpaths() {
                if p.exists() {
                    let s = p.to_string_lossy().into_owned();
                    a.extend(["--ro-bind".into(), s.clone(), s]);
                }
            }
            for g in granted {
                bind(&mut a, &g);
            }
        }
        for d in passthrough_dirs() {
            bind(&mut a, &d);
        }
        if masked {
            a.extend(crate::read_mask::BWRAP_SEAL.iter().map(|s| (*s).to_string()));
        }
        if matches!(&self.network, Network::Proxy(n) if n.is_deny_all()) {
            a.push("--unshare-net".into());
        }
        a.extend(["--chdir".into(), cwd.to_string_lossy().into_owned()]);
        a
    }

    /// Landlock grants: read everywhere (or only the allowed roots under restricted reads,
    /// [`crate::read_mask::landlock_grants`]), write `/dev/null` (+ `/tmp` and the roots under
    /// workspace-write).
    pub fn landlock_grants(&self) -> crate::read_mask::LandlockGrants {
        let mut rw: Vec<PathBuf> = vec!["/dev/null".into()];
        if self.level == Level::WorkspaceWrite {
            // the same temp roots every other backend grants (/tmp, temp_dir, $TMPDIR)
            rw.extend(temp_roots());
            rw.extend(self.workspace_roots());
        }
        rw.extend(passthrough_dirs());
        crate::read_mask::landlock_grants(self, rw)
    }

    /// What this policy enforces on this platform (SPEC §5.9 "如实报告"): every required
    /// dimension is either `enforced` or `unavailable`; `partial` only when something required is
    /// unavailable, which [`ensure_supported`] allows only for dimensions in `accept_partial`.
    pub fn report(&self, lua: &Lua, proxy: Option<&ProxyHandle>) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("level", self.level.as_str())?;
        let enforced = lua.create_table()?;
        let unavailable = lua.create_table()?;
        let b = backend();
        let missing = self.missing(b);
        for c in self.required() {
            if missing.contains(&c) { unavailable.push(c.name())? } else { enforced.push(c.name())? }
        }
        match &self.network {
            Network::Open => t.set("network", "open")?,
            Network::Proxy(p) => t.set("network", if p.is_deny_all() { "blocked" } else { "filtered" })?,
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
        if self.restrict_read
            && let Some(note) = crate::read_mask::reads_note(b)
        {
            t.set("reads", note)?;
        }
        if b == (Backend::Landlock { partial: true }) {
            // older ABI (< 3): truncate(2) isn't covered — still write-restricted otherwise
            t.set("note", "landlock ABI < 3: file truncation is not restricted")?;
        }
        // read-only `.git` / `.mare`: Seatbelt and bubblewrap carve them out of the writable
        // roots; Landlock can't (it only adds grants) and the Windows ACL tier doesn't deny-ACL
        // them, so there only mare's own file tools enforce it
        if self.level == Level::WorkspaceWrite
            && matches!(b, Backend::Landlock { .. } | Backend::WinAcl | Backend::WinUser)
        {
            t.set("protected_paths", "policy layer only (processes can still write .git/.mare)")?;
        }
        if self.level == Level::WorkspaceWrite
            && let Some(note) = temp_isolation_note(&self.workspace_roots())
        {
            t.set("temp", note)?;
        }
        if !missing.is_empty() {
            let acc = lua.create_table()?;
            for c in &missing {
                acc.push(c.name())?;
            }
            t.set("accepted_partial", acc)?;
        }
        if self.reads_pinned {
            t.set("reads_kept", "escalated, kept sandboxed: the session's denied reads still apply")?;
        }
        t.set("mechanism", b.name())?;
        t.set("enforcement", if missing.is_empty() { "full" } else { "partial" })?;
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
        if !self.unix_sockets.is_empty() {
            t.set("unix_sockets", s(&self.unix_sockets))?;
        }
        if !self.accept_partial.is_empty() {
            t.set("accept_partial", self.accept_partial.iter().map(|c| c.name()).collect::<Vec<_>>())?;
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

/// Each Lua VM owns its policy and generation. Child VMs run on separate threads but must never
/// change their parent's or a sibling's state.
#[derive(Default)]
struct PolicyState(RwLock<PolicySnapshot>);

#[derive(Default)]
struct PolicySnapshot {
    current: Option<Policy>,
    generation: u64,
    ceiling: Option<Policy>,
    /// calls the parent's approval path approved above the ceiling (newest last, bounded)
    lifts: Vec<Lift>,
}

/// A child call the parent's approval path approved (SPEC §5.9 part six): it runs with the policy
/// it was approved under, not clipped to the inherited ceiling — the same escalation the main
/// agent gets. `call_id = None` covers every identical call (an "allow for this session" or
/// "remember" answer); `policy = None` = approved to run unconfined.
#[derive(Clone)]
struct Lift {
    call_id: Option<String>,
    key: String,
    policy: Option<Policy>,
}

const MAX_LIFTS: usize = 64;

pub fn current(lua: &Lua) -> Option<Policy> {
    lua.app_data_ref::<PolicyState>()
        .and_then(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).current.clone())
}

/// The current policy generation (changes whenever `set_current` runs).
pub fn generation(lua: &Lua) -> u64 {
    lua.app_data_ref::<PolicyState>()
        .map(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).generation)
        .unwrap_or_default()
}

/// Replace the current policy; takes effect from the next call.
pub fn ceiling(lua: &Lua) -> Option<Policy> {
    lua.app_data_ref::<PolicyState>()
        .and_then(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).ceiling.clone())
}

/// Install an immutable inherited ceiling before any child plugins are loaded.
pub fn set_inherited_ceiling(lua: &Lua, policy: Option<Policy>) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        g.current = policy.clone();
        g.ceiling = policy;
        g.generation = g.generation.wrapping_add(1);
    }
}

/// Record an approval answered by the parent for a child call (only meaningful under an
/// inherited ceiling; host-side, so nothing in the child VM can grant itself one). `key` is the
/// call's approval key (tool, arguments, cwd); `call_id = None` approves every identical call.
pub fn lift_ceiling(lua: &Lua, call_id: Option<&str>, key: &str, policy: Option<Policy>) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        if g.ceiling.is_none() {
            return;
        }
        let call_id = call_id.map(str::to_string);
        g.lifts.retain(|l| !(l.key == key && l.call_id == call_id));
        g.lifts.push(Lift { call_id, key: key.to_string(), policy });
        if g.lifts.len() > MAX_LIFTS {
            g.lifts.remove(0);
        }
    }
}

/// The approved limit for a call running under a lifted ceiling: `Some(limit)` (where `None`
/// inside means unconfined) or `None` when the ceiling applies as usual.
pub fn lifted(lua: &Lua, call_id: Option<&str>, key: &str) -> Option<Option<Policy>> {
    let state = lua.app_data_ref::<PolicyState>()?;
    let g = state.0.read().unwrap_or_else(|e| e.into_inner());
    g.lifts
        .iter()
        .rev()
        .find(|l| l.key == key && (l.call_id.is_none() || l.call_id.as_deref() == call_id))
        .map(|l| l.policy.clone())
}

pub fn enforce_ceiling(lua: &Lua, policy: Option<Policy>) -> Option<Policy> {
    match (policy, ceiling(lua)) {
        // `intersect` keeps the left-hand opaque Seatbelt profile when both sides have one:
        // the inherited profile must therefore be the left side.
        (Some(p), Some(limit)) => Some(limit.intersect(&p)),
        (None, Some(limit)) => Some(limit),
        (p, None) => p,
    }
}

pub fn set_current(lua: &Lua, p: Option<Policy>) -> Option<Policy> {
    let p = enforce_ceiling(lua, p);
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        g.current = p.clone();
        g.generation = g.generation.wrapping_add(1);
    }
    p
}

/// Check against the current policy (always allowed when unconfined).
pub fn check_current(lua: &Lua, op: &str, target: &str, cwd: &Path) -> Result<(), Denial> {
    match current(lua) {
        Some(p) => p.check(op, target, cwd),
        None => Ok(()),
    }
}

// ---- spawning ------------------------------------------------------------------------------------

/// Socket families a Linux child may not create (seccomp, applied right before exec; the bwrap
/// process passes it on to everything it starts). Backs the `unix_socket` and — for Landlock —
/// `net_block` dimensions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketBlock {
    /// AF_UNIX (local daemons)
    pub unix: bool,
    /// AF_INET / AF_INET6
    pub inet: bool,
}

impl SocketBlock {
    pub fn any(self) -> bool {
        self.unix || self.inet
    }
}

/// How a command is wrapped for its backend.
pub struct Wrapped {
    pub prog: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Landlock: the grants, applied in the child right before exec
    pub landlock: Option<crate::read_mask::LandlockGrants>,
    /// Linux: socket families blocked in the child (seccomp)
    pub socket_block: SocketBlock,
}

/// A parsed policy plus the proxy serving it, owned by the spawned process.
pub struct Prepared {
    pub policy: Policy,
    pub proxy: Option<ProxyHandle>,
    pub cwd: PathBuf,
    pub backend: Backend,
    /// Windows: capability SIDs granted on the writable roots (the runner restricts to them)
    pub win_sids: Vec<String>,
    /// Protected paths (`.git`, `.mare`) that didn't exist when the command started, on backends
    /// that can't mount over a missing path (bwrap, Landlock, Windows): if the command creates
    /// one it is removed when the command ends (Codex linux-sandbox protected create targets +
    /// `cleanup_protected_create_targets`)
    pub protected_missing: Vec<PathBuf>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        for p in &self.protected_missing {
            let Ok(m) = std::fs::symlink_metadata(p) else { continue };
            let r = if m.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
            tracing::warn!(
                "sandbox: a command created the protected path {} — removed ({})",
                p.display(),
                if r.is_ok() { "ok" } else { "failed" }
            );
            let _ = r;
        }
    }
}

impl Prepared {
    /// Parse the `sandbox` option; `None` = run unconfined. Errors with `SANDBOX_UNAVAILABLE`
    /// when no backend can enforce the level, `SANDBOX_INVALID_ROOT` for a bad extra root.
    pub fn new(lua: &Lua, v: &Value, cwd: &Path) -> mlua::Result<Option<Self>> {
        let Some(policy) = Policy::from_lua(lua, v, cwd)? else { return Ok(None) };
        Self::from_policy(policy, cwd).map(Some)
    }

    pub fn from_policy(policy: Policy, cwd: &Path) -> mlua::Result<Self> {
        let backend = ensure_supported(&policy)?;
        policy.revalidate().map_err(rt_err)?;
        if backend == Backend::Bwrap {
            crate::read_mask::bwrap_check(&policy).map_err(rt_err)?;
        }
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
            // a root containing %TEMP% already covers the private temp directory (SPEC §3.6)
            if policy.level == Level::WorkspaceWrite
                && let Ok(t) = crate::winsandbox::session_temp_dir()
                && crate::winsandbox::session_temp_grant(&writable) == Ok(crate::winsandbox::TempGrant::Isolated)
            {
                writable.push(t);
            }
            let mut readable = policy.readable.clone();
            readable.push(cwd.to_path_buf());
            crate::winsandbox_user::win::grant_group(&s.group_sid, &writable, &readable).map_err(|e| {
                rt_err(format!("{}granting the sandbox accounts: {e}", crate::winsandbox::RUNNER_SIGNATURE))
            })?;
        }
        // Seatbelt denies the protected paths by name, existing or not; the other backends can't
        // mount over / deny a missing path, so creating one is undone when the command ends
        let protected_missing = if policy.level == Level::WorkspaceWrite && backend != Backend::Seatbelt {
            let granted = policy.granted_in_protected();
            policy
                .protected_subpaths()
                .into_iter()
                .filter(|p| std::fs::symlink_metadata(p).is_err() && !granted.iter().any(|g| p.starts_with(g)))
                .collect()
        } else {
            vec![]
        };
        Ok(Self { policy, proxy, cwd: cwd.to_path_buf(), backend, win_sids, protected_missing })
    }

    /// The command to run in place of `cmd args…`, plus extra environment.
    pub fn wrap(&self, cmd: &str, args: &[String]) -> Wrapped {
        self.wrap_with(cmd, args, None)
    }

    /// Like [`Prepared::wrap`]; `pty = Some((cols, rows))` asks the Windows runner to attach the
    /// command to a ConPTY and bridge it (Unix wrappers run inside the caller's PTY as they are).
    pub fn wrap_with(&self, cmd: &str, args: &[String], pty: Option<(u16, u16)>) -> Wrapped {
        let env = self.proxy.as_ref().map(ProxyHandle::env).unwrap_or_default();
        let restricted_net = matches!(self.policy.network, Network::Proxy(_));
        let blocked_net = matches!(&self.policy.network, Network::Proxy(n) if n.is_deny_all());
        match self.backend {
            Backend::Bwrap => {
                let mut a = self.policy.bwrap_args(&self.cwd);
                a.push("--".into());
                a.push(cmd.into());
                a.extend(args.iter().cloned());
                Wrapped {
                    prog: "bwrap".into(),
                    args: a,
                    env,
                    landlock: None,
                    // the network namespace handles inet; Unix sockets on the (read-only) host
                    // filesystem are still reachable without seccomp
                    socket_block: SocketBlock { unix: restricted_net, inet: false },
                }
            }
            Backend::Landlock { .. } => Wrapped {
                prog: cmd.into(),
                args: args.to_vec(),
                env,
                landlock: Some(self.policy.landlock_grants()),
                socket_block: SocketBlock { unix: restricted_net, inet: blocked_net },
            },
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
                    // the outer runner hands the account SID to the inner one (winsandbox_user)
                    account: None,
                    pty,
                };
                let mut a = vec![crate::winsandbox::RUNNER_ARG.to_string()];
                a.extend(ra.to_args());
                Wrapped {
                    prog: crate::winsandbox::helper_exe().to_string_lossy().into_owned(),
                    args: a,
                    env,
                    landlock: None,
                    socket_block: SocketBlock::default(),
                }
            }
            // ensure_supported refused Backend::None; seatbelt is the remaining case
            Backend::Seatbelt | Backend::None => {
                let profile = self.policy.seatbelt(self.proxy.as_ref().map(ProxyHandle::port));
                let mut a = vec!["-p".to_string(), profile, cmd.to_string()];
                a.extend(args.iter().cloned());
                Wrapped {
                    prog: SEATBELT_EXEC.into(),
                    args: a,
                    env,
                    landlock: None,
                    socket_block: SocketBlock::default(),
                }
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

/// Apply Landlock to the current (child) process: read where `g` grants it (everywhere unless
/// reads are restricted), write only under its writable paths. Called from `pre_exec`, right
/// before exec.
#[cfg(target_os = "linux")]
pub fn landlock_restrict(g: &crate::read_mask::LandlockGrants) -> std::io::Result<()> {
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
        .add_rules(path_beneath_rules(g.read.as_deref().unwrap_or(&[PathBuf::from("/")]), AccessFs::from_read(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(&g.rw, AccessFs::from_all(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(&g.write_only, AccessFs::from_write(abi)))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(std::io::Error::other("landlock: not enforced by this kernel"));
    }
    Ok(())
}

/// Classic-BPF seccomp program refusing (EPERM) `socket(2)` for the blocked families, plus
/// `io_uring_setup` (io_uring can create sockets without the syscall), the base set every
/// confined child gets — `ptrace`, `process_vm_readv`, `process_vm_writev` (Codex
/// linux-sandbox landlock.rs:179-184) — and syscalls of a foreign architecture / the x32 ABI
/// (which would bypass the number check). Built in the parent;
/// [`child_restrict`] only installs it.
#[cfg(target_os = "linux")]
pub fn seccomp_filter(b: SocketBlock) -> std::io::Result<Vec<libc::sock_filter>> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xC000_003E; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xC000_00B7; // AUDIT_ARCH_AARCH64
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return Err(std::io::Error::other("seccomp socket filter: unsupported architecture"));
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
        const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
        const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
        const RET_K: u16 = 0x06; // BPF_RET | BPF_K
        const ALLOW: u32 = 0x7fff_0000; // SECCOMP_RET_ALLOW
        const DENY: u32 = 0x0005_0000 | libc::EPERM as u32; // SECCOMP_RET_ERRNO | EPERM
        let mut fams: Vec<u32> = vec![];
        if b.unix {
            fams.push(libc::AF_UNIX as u32);
        }
        if b.inet {
            fams.extend([libc::AF_INET as u32, libc::AF_INET6 as u32]);
        }
        // labels: instruction indices of the two returns, known once the body length is
        let body = 10 + fams.len();
        let (allow_at, deny_at) = (body, body + 1);
        let f = |code: u16, k: u32, jt: usize, jf: usize| libc::sock_filter { code, jt: jt as u8, jf: jf as u8, k };
        let to = |target: usize, at: usize| target - (at + 1);
        let mut p = vec![
            f(LD_W_ABS, 4, 0, 0),                                            // 0: arch
            f(JEQ_K, ARCH, 0, to(deny_at, 1)),                               // 1: foreign arch → deny
            f(LD_W_ABS, 0, 0, 0),                                            // 2: syscall nr
            f(JGE_K, 0x4000_0000, to(deny_at, 3), 0),                        // 3: x32 ABI → deny
            f(JEQ_K, libc::SYS_io_uring_setup as u32, to(deny_at, 4), 0),    // 4
            f(JEQ_K, libc::SYS_ptrace as u32, to(deny_at, 5), 0),            // 5
            f(JEQ_K, libc::SYS_process_vm_readv as u32, to(deny_at, 6), 0),  // 6
            f(JEQ_K, libc::SYS_process_vm_writev as u32, to(deny_at, 7), 0), // 7
            f(JEQ_K, libc::SYS_socket as u32, 0, to(allow_at, 8)),           // 8: not socket → allow
            f(LD_W_ABS, 16, 0, 0),                                           // 9: args[0] (family)
        ];
        for (i, fam) in fams.iter().enumerate() {
            let at = 10 + i;
            p.push(f(JEQ_K, *fam, to(deny_at, at), 0));
        }
        p.push(f(RET_K, ALLOW, 0, 0));
        p.push(f(RET_K, DENY, 0, 0));
        Ok(p)
    }
}

/// In the child, right before exec: Landlock (when `rw` is given), then the seccomp socket
/// filter (when given). Only syscalls — the filter is built in the parent.
#[cfg(target_os = "linux")]
pub fn child_restrict(
    landlock: Option<&crate::read_mask::LandlockGrants>,
    filter: Option<&[libc::sock_filter]>,
) -> std::io::Result<()> {
    if let Some(g) = landlock {
        landlock_restrict(g)?;
    }
    if let Some(f) = filter {
        let prog = libc::sock_fprog { len: f.len() as u16, filter: f.as_ptr() as *mut libc::sock_filter };
        // SAFETY: plain prctl calls on the current (child) process; `prog` outlives them
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog as *const libc::sock_fprog) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Match `policy` against the usable backend (SPEC §3.6 part 2.4): no backend →
/// `SANDBOX_UNAVAILABLE`; a required dimension the backend can't enforce and the user didn't
/// accept → `SANDBOX_INSUFFICIENT` naming it. Never silently runs with weaker constraints.
pub fn ensure_supported(policy: &Policy) -> mlua::Result<Backend> {
    let b = backend();
    if b == Backend::None {
        return Err(rt_err(format!(
            "{SANDBOX_UNAVAILABLE}: a confined sandbox level is requested but no sandbox backend is usable on this \
             host; refusing to run the command unconfined. Install bubblewrap or use a Landlock-enabled kernel \
             (Linux), make sure sandbox-exec works (macOS), or switch to danger-full-access{}",
            if cfg!(windows) { " (Windows: the restricted-token backend could not be used on this host)" } else { "" }
        )));
    }
    let refused: Vec<Cap> = policy.missing(b).into_iter().filter(|c| !policy.accept_partial.contains(c)).collect();
    if policy.reads_pinned && refused.contains(&Cap::FsRead) {
        return Err(rt_err(crate::deny_read::refusal(b)));
    }
    if !refused.is_empty() {
        let dims = refused.iter().map(|c| format!("{} ({})", c.name(), c.why())).collect::<Vec<_>>().join(", ");
        return Err(rt_err(format!(
            "{SANDBOX_INSUFFICIENT}: the {} sandbox can't enforce what this call requires: {dims}; refusing to run \
             with weaker constraints. To run anyway with these left unenforced, accept them explicitly: \
             mare.plugin(\"permissions\", {{ accept_partial = {{ {} }} }})",
            b.name(),
            refused.iter().map(|c| format!("\"{}\"", c.name())).collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(b)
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
        // bwrap under restricted reads: a masked path is missing (crate::read_mask)
        if let Some(d) = crate::read_mask::hidden_read(policy, cwd, line, backend) {
            return Some(d);
        }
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
pub(crate) fn path_candidates(line: &str) -> Vec<String> {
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
    if lua.app_data_ref::<PolicyState>().is_none() {
        lua.set_app_data(PolicyState::default());
    }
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
                Value::Nil => current(lua),
                s => Policy::from_lua(lua, &s, &cwd)?,
            };
            let Some(p) = policy else { return Ok((true, None, None)) };
            match p.check(&op, &target, &cwd) {
                Ok(()) => Ok((true, None, None)),
                Err(d) => {
                    let what = d.path.clone().or(d.host.clone()).unwrap_or_default();
                    let why = match d.kind {
                        "write" => {
                            let target = Path::new(&what);
                            match p.protected_subpaths().into_iter().find(|s| target.starts_with(s)) {
                                Some(s) => format!(
                                    "{what} is read-only: {} is protected inside the workspace (request `write:{}`)",
                                    s.display(),
                                    s.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                                ),
                                None => format!("{what} is outside the writable roots ({})", p.level.as_str()),
                            }
                        }
                        "read" => format!("{what} is not readable"),
                        "network" => format!("network access to {what} is not allowed"),
                        "insufficient" => format!("{SANDBOX_INSUFFICIENT}: this backend can't enforce {what}"),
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
            Policy::from_lua(lua, &spec, &c2(cwd))?.map(|p| p.to_lua(lua)).transpose()
        })?,
    )?;
    // generation() -> integer, changes whenever the current policy changes
    t.set("generation", lua.create_function(|lua, ()| Ok(generation(lua)))?)?;
    // current() -> the session policy enforced inside tool calls | nil (unconfined)
    t.set("current", lua.create_function(|lua, ()| current(lua).map(|p| p.to_lua(lua)).transpose())?)?;
    // set_current(spec|nil, cwd?) -> normalized policy | nil; validates (errors on a bad root);
    // takes effect from the next call
    let c3 = cwd_of.clone();
    t.set(
        "set_current",
        lua.create_function(move |lua, (spec, cwd): (Value, Option<String>)| {
            let p = Policy::from_lua(lua, &spec, &c3(cwd))?;
            let p = set_current(lua, p);
            let out = p.as_ref().map(|p| p.to_lua(lua)).transpose()?;
            Ok(out)
        })?,
    )?;
    // escalate(current_level?, sandbox_permissions?, justification?) -> {level, needs_approval} | nil, err
    t.set(
        "escalate",
        lua.create_function(|lua, (cur, req, why): (Option<String>, Option<String>, Option<String>)| {
            let cur = match cur {
                Some(c) => Level::parse(&c)?,
                None => current(lua).map_or(Level::FullAccess, |p| p.level),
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
    // intersect(a, b, cwd?) -> policy table | nil: per-dimension intersection (nil = the current
    // policy; unconfined on both sides → nil). An approval answer narrows a request with this.
    let c4 = cwd_of.clone();
    t.set(
        "intersect",
        lua.create_function(move |lua, (a, b, cwd): (Value, Value, Option<String>)| {
            let cwd = c4(cwd);
            let side = |v: &Value| -> mlua::Result<Option<Policy>> {
                match v {
                    Value::Nil | Value::Boolean(false) => Ok(current(lua)),
                    v => Policy::from_lua(lua, v, &cwd),
                }
            };
            let p = match (side(&a)?, side(&b)?) {
                (Some(x), Some(y)) => Some(x.intersect(&y)),
                (x, y) => x.or(y),
            };
            p.map(|p| p.to_lua(lua)).transpose()
        })?,
    )?;
    // within(path, roots) -> bool: `path` (resolved; a dangling symlink is outside) lies under
    // one of `roots` — subset checks for approved write scopes
    let c5 = cwd_of.clone();
    t.set(
        "within",
        lua.create_function(move |_, (path, roots): (String, Vec<String>)| {
            let cwd = c5(None);
            let p = expand(&path, &cwd);
            if dangling_link(&p) {
                return Ok(false);
            }
            let p = resolve(&p);
            Ok(roots.iter().any(|r| p.starts_with(resolve(&expand(r, &cwd)))))
        })?,
    )?;
    t.set("marker", lua.create_function(|_, level: String| Ok(Level::parse(&level)?.marker()))?)?;
    // msys_failure{mechanism, code, program?, output?} -> "SANDBOX_MSYS_UNSUPPORTED: …" | nil
    t.set(
        "msys_failure",
        lua.create_function(|_, o: Table| {
            let mechanism: String = o.get::<Option<String>>("mechanism")?.unwrap_or_default();
            let code: Option<i64> = o.get("code")?;
            let output: String = o.get::<Option<String>>("output")?.unwrap_or_default();
            if !matches!(code, Some(c) if c == STATUS_DLL_INIT_FAILED || c == 0xC000_0142) {
                return Ok(None);
            }
            let program = o.get::<Option<String>>("program")?.map(|p| {
                let p = PathBuf::from(p);
                if p.components().count() > 1 { p } else { which::which(&p).unwrap_or(p) }
            });
            let msys = program.is_some_and(|p| is_msys_program(&p, |f| f.is_file()));
            Ok(msys_failure(&mechanism, code, msys, &output))
        })?,
    )?;
    t.set("levels", vec!["read-only", "workspace-write", "danger-full-access"])?;
    // capabilities(cwd?) -> {platform, mechanism, enforcement, levels, network_filter,
    //                        network_block, restrict_read, temp?}
    t.set(
        "capabilities",
        lua.create_function(|lua, cwd: Option<String>| {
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
            // probed per dimension (SPEC §5.9 part one); the booleans below derive from them
            let caps = b.caps();
            c.set("caps", caps.iter().map(|x| x.name()).collect::<Vec<_>>())?;
            c.set("missing", Cap::ALL.iter().filter(|x| !caps.contains(x)).map(|x| x.name()).collect::<Vec<_>>())?;
            c.set("summary", capability_summary().1)?;
            c.set("network_scope", crate::netauth::GUARANTEE)?;
            // MARE_SANDBOX_CAPS narrowed the probed set (tests simulating another platform's tier)
            c.set("simulated", caps_override().is_some())?;
            c.set("network_filter", caps.contains(&Cap::NetProxy))?;
            c.set("network_block", caps.contains(&Cap::NetBlock))?;
            c.set("restrict_read", caps.contains(&Cap::FsRead))?;
            // an approved escalation under restricted reads: kept sandboxed, or refused here
            c.set("escalation_reads", crate::deny_read::capability_line(b, &caps).1)?;
            // SPEC §3.6: a workspace at `cwd` that contains %TEMP% shares its write access with
            // the private temp directory (Windows)
            if let Some(note) = cwd.and_then(|d| temp_isolation_note(&[resolve(Path::new(&d))])) {
                c.set("temp", note)?;
            }
            Ok(c)
        })?,
    )?;
    proc_t.set("sandbox", t)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn independent_lua_vms_keep_their_own_policies_when_threads_interleave() {
        use std::sync::{Arc, Barrier};
        let root = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = (0..3)
            .map(|i| {
                let p = root.path().join(i.to_string());
                std::fs::create_dir(&p).unwrap();
                p
            })
            .collect();
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = dirs
            .into_iter()
            .enumerate()
            .map(|(i, dir)| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let lua = Lua::new();
                    let proc = lua.create_table().unwrap();
                    install(&lua, &proc, dir.to_string_lossy().into_owned()).unwrap();
                    lua.globals().set("sandbox", proc.get::<Table>("sandbox").unwrap()).unwrap();
                    lua.globals().set("target", dir.join("result.txt").to_string_lossy().into_owned()).unwrap();
                    if i == 0 {
                        lua.load(r#"sandbox.set_current({level="read-only"})"#).exec().unwrap();
                    }
                    barrier.wait();
                    if i == 1 {
                        lua.load(r#"sandbox.set_current({level="workspace-write", network=true})"#).exec().unwrap();
                    }
                    barrier.wait();
                    let after_first: String =
                        lua.load("local p = sandbox.current() return p and p.level or 'none'").eval().unwrap();
                    let gen_before: u64 = lua.load("return sandbox.generation()").eval().unwrap();
                    barrier.wait();
                    if i == 2 {
                        lua.load("sandbox.set_current(false)").exec().unwrap();
                    }
                    barrier.wait();
                    let after_second: String =
                        lua.load("local p = sandbox.current() return p and p.level or 'none'").eval().unwrap();
                    let gen_after: u64 = lua.load("return sandbox.generation()").eval().unwrap();
                    let can_write: bool = lua.load("return sandbox.check('write', target)").eval().unwrap();
                    (after_first, after_second, gen_before, gen_after, can_write)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!((&*results[0].0, &*results[0].1), ("read-only", "read-only"), "parent policy changed");
        assert_eq!(
            (&*results[1].0, &*results[1].1),
            ("workspace-write", "workspace-write"),
            "first child policy changed"
        );
        assert_eq!(results[2].1, "none", "second child policy changed");
        assert_eq!(results[0].2, results[0].3, "a sibling must not invalidate parent approvals");
        assert_eq!(results[1].2, results[1].3, "a sibling must not invalidate child approvals");
        assert!(!results[0].4 && results[1].4 && results[2].4, "each VM checks its own policy");
    }

    fn ws(cwd: &Path, extra: &[&Path]) -> Policy {
        // network open: these tests are about file roots (a missing network would be blocked)
        let mut p = Policy::build(Level::WorkspaceWrite, cwd, None, &Value::Boolean(true)).unwrap();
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

    /// SPEC §5.9 part one: the MARE_SANDBOX_CAPS override is intersected with the probed set —
    /// declaring a dimension the backend lacks never grants it.
    #[test]
    fn declared_capabilities_only_narrow_the_probed_set() {
        use Cap::*;
        // bubblewrap's probed set; the override names fs_read and net_proxy it can't enforce
        let bwrap = vec![FsWrite, NetBlock, UnixSocket];
        assert_eq!(narrow(bwrap.clone(), Some(&[FsRead, FsWrite, NetProxy])), vec![FsWrite]);
        assert_eq!(narrow(bwrap.clone(), Some(&[])), vec![]);
        assert_eq!(narrow(bwrap.clone(), None), bwrap);
        // process spawning is not a sandbox dimension (SPEC §5.9): not a capability name
        assert!(Cap::parse_accept("spawn").is_err());
    }

    #[test]
    fn extra_roots_must_be_physical_dirs() {
        let d = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(d.path()).unwrap();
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

    /// the base seccomp set holds even with no socket family blocked (peer batch five item 5)
    #[test]
    #[cfg(target_os = "linux")]
    fn base_seccomp_refuses_ptrace_without_a_socket_block() {
        use std::os::unix::process::CommandExt;
        let f = seccomp_filter(SocketBlock::default()).unwrap();
        let mut c = std::process::Command::new("true");
        // SAFETY: only syscalls in the forked child before exec
        unsafe {
            c.pre_exec(move || {
                child_restrict(None, Some(&f))?;
                if libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) == 0 {
                    return Err(std::io::Error::other("ptrace allowed"));
                }
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EPERM) => Ok(()),
                    _ => Err(std::io::Error::other("ptrace failed for another reason")),
                }
            });
        }
        assert!(c.status().unwrap().success());
    }

    #[test]
    #[cfg(unix)]
    fn link_dotdot_resolves_like_the_kernel_and_is_refused() {
        // ws/link -> outside/sub: `ws/link/../x` is outside/x for the kernel, so it must not be
        // checked as ws/x (peer review batch five #1; dsh fs-sandbox index.ts:148-175)
        let d = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(d.path()).unwrap();
        let ws_dir = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::os::unix::fs::symlink(outside.join("sub"), ws_dir.join("link")).unwrap();
        assert_eq!(resolve(&ws_dir.join("link/../x")), outside.join("x"));
        assert_eq!(resolve(&ws_dir.join("link/f")), outside.join("sub/f"));
        let p = ws(&ws_dir, &[]);
        // (the temp dir itself is writable in tests, so compare with the physical target: the
        // check must be the one for outside/x, not for ws/x)
        assert_eq!(p.can_write(&ws_dir.join("link/../x")), p.can_write(&outside.join("x")));
        assert!(!p.can_write(&ws_dir.join("link/../../../../../../../etc/mare-x")));
        assert!(p.can_write(&ws_dir.join("plain/../x")), "a missing dir resolves lexically");
        // .GIT is .git where the file system is case-insensitive
        std::fs::create_dir_all(ws_dir.join(".git")).unwrap();
        if cfg!(target_os = "macos") {
            assert!(!p.can_write(&ws_dir.join(".GIT/config")));
        }
        assert!(!p.can_write(&ws_dir.join(".git/config")));
        // .mare is protected before it exists
        assert!(!p.can_write(&ws_dir.join(".mare/init.lua")));
    }

    #[test]
    fn write_check_and_classify() {
        let d = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(d.path()).unwrap();
        let p = ws(&cwd, &[]);
        assert!(p.can_write(&cwd.join("new/dir/file.txt")));
        assert!(!p.can_write(Path::new("/etc/hosts")));
        assert_eq!(resolve(&cwd.join("a/../b")), cwd.join("b"));
        assert!(!p.can_write(Path::new("/usr/local/../escape")));
        assert!(p.can_write(Path::new("/dev/null")));
        let d = p.check("write", "/etc/mare-x", &cwd).unwrap_err();
        // the resolved path (`/private/etc/…` on macOS) is named
        let named = d.path.clone().unwrap();
        assert!(named.ends_with("etc/mare-x"), "{named}");
        assert_eq!(
            p.denial_marker(&d),
            format!("[sandbox: file access denied under workspace-write mode: write {named}]")
        );
        let unnamed = Denial { path: None, ..d.clone() };
        assert_eq!(p.denial_marker(&unnamed), "[sandbox: file access denied under workspace-write mode]");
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
        let cwd = dunce::canonicalize(d.path()).unwrap();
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

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    /// std's canonicalize gives `\\?\C:\…`: every grant was refused (CI run 42565812901). A dir
    /// under %TEMP% (CI's is the 8.3 `RUNNER~1` spelling) and its long form are both accepted.
    #[test]
    fn extra_roots_accept_plain_and_temp_dirs() {
        let d = tempfile::tempdir().unwrap();
        assert!(d.path().starts_with(std::env::temp_dir()));
        let got = validate_root(d.path()).unwrap();
        assert!(!got.to_string_lossy().starts_with(r"\\?\"), "{got:?}");
        let long = dunce::canonicalize(d.path()).unwrap();
        assert_eq!(validate_root(&long).unwrap(), long);
        let upper = PathBuf::from(long.to_string_lossy().to_uppercase());
        assert!(validate_root(&upper).is_ok(), "case alone isn't a link");
        std::fs::create_dir(long.join("sub")).unwrap();
        assert!(validate_root(&long.join("sub")).is_ok());
    }

    /// A junction (no privilege needed to make one) is still refused, itself or as an ancestor.
    #[test]
    fn extra_roots_refuse_junctions() {
        let d = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(d.path()).unwrap();
        std::fs::create_dir_all(real.join("target").join("inner")).unwrap();
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(real.join("link"))
            .arg(real.join("target"))
            .status()
            .unwrap();
        assert!(ok.success());
        for bad in [real.join("link"), real.join("link").join("inner")] {
            let e = validate_root(&bad).unwrap_err();
            assert!(e.starts_with(SANDBOX_INVALID_ROOT), "{bad:?}: {e}");
        }
        assert!(validate_root(&real.join("target").join("inner")).is_ok());
    }
}

/// Platform-independent pieces (run on every OS).
#[cfg(test)]
mod portable_tests {
    use super::*;

    /// Git Bash under the Windows sandbox dies in its runtime's init (openai/codex#15016): the
    /// tool result is a coded SANDBOX_MSYS_UNSUPPORTED instead of a raw crash; nothing else is.
    #[test]
    fn msys_crash_under_the_windows_sandbox_maps_to_a_coded_error() {
        let git = Path::new("/Program Files/Git");
        let dlls = [git.join("usr/bin/msys-2.0.dll"), PathBuf::from("/cygwin64/bin/cygwin1.dll")];
        let exists = |p: &Path| dlls.iter().any(|d| lexical(p) == lexical(d));
        // usr\bin\bash.exe (next to the DLL), the Git\bin launcher, plain Cygwin
        assert!(is_msys_program(&git.join("usr/bin/bash.exe"), exists));
        assert!(is_msys_program(&git.join("bin/bash.exe"), exists));
        assert!(is_msys_program(Path::new("/cygwin64/bin/sh.exe"), exists));
        assert!(!is_msys_program(Path::new("/Windows/System32/cmd.exe"), exists));
        assert!(!is_msys_program(Path::new("bash"), exists));

        let crash = "0 [main] bash (7124) C:\\Program Files\\Git\\usr\\bin\\bash.exe: *** fatal error - \
                     couldn't create signal pipe, Win32 error 5";
        let code = Some(STATUS_DLL_INIT_FAILED);
        assert_eq!(STATUS_DLL_INIT_FAILED, -1073741502);
        let e = msys_failure("windows-acl", code, true, "").unwrap();
        assert!(e.starts_with("SANDBOX_MSYS_UNSUPPORTED: ") && e.contains("powershell"), "{e}");
        // SPEC §2.2: the three ways out — PowerShell, the enhanced tier, approval outside the sandbox
        assert!(e.contains("mare sandbox setup") && e.contains("outside the sandbox"), "{e}");
        // the runtime's own fatal line identifies MSYS even when the program wasn't recognised;
        // the enhanced tier runs Git Bash, so a crash there points at the setup
        let e = msys_failure("windows-user", code, false, crash).unwrap();
        assert!(e.contains("`mare sandbox setup` again"), "{e}");
        assert!(msys_failure("windows-acl", Some(0xC000_0142), true, "").is_some(), "unsigned spelling");
        // not this failure: another exit code, a native program, another sandbox
        assert_eq!(msys_failure("windows-acl", Some(1), true, crash), None);
        assert_eq!(msys_failure("windows-acl", None, true, crash), None);
        assert_eq!(msys_failure("windows-acl", code, false, "ordinary output"), None);
        assert_eq!(msys_failure("seatbelt", code, true, crash), None);
    }

    /// `mare doctor`'s Git Bash line (SPEC §2.2): fine in a locked enhanced tier, a failure when
    /// the enhanced tier runs with an unlocked directory, a warning naming the way out otherwise.
    #[test]
    fn doctor_reports_git_bash_per_tier() {
        let (ok, warn, d) = msys_verdict(Backend::WinUser, Some(Ok(()))).unwrap();
        assert!(ok && !warn && d.contains("Git Bash runs"), "{d}");
        let (ok, warn, d) = msys_verdict(Backend::WinUser, Some(Err("Users may write".into()))).unwrap();
        assert!(!ok && !warn && d.contains("Users may write"), "{d}");
        let (ok, warn, d) = msys_verdict(Backend::WinAcl, None).unwrap();
        assert!(!ok && warn && d.contains("PowerShell") && d.contains("mare sandbox setup"), "{d}");
        let (_, warn, d) = msys_verdict(Backend::WinAcl, Some(Err("inherits".into()))).unwrap();
        assert!(warn && d.contains("not locked: inherits"), "{d}");
        assert_eq!(msys_verdict(Backend::Seatbelt, None), None);
    }
}
