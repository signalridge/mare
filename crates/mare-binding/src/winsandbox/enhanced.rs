//! Windows process sandbox, enhanced tier: dedicated sandbox
//! accounts, deny-read ACLs and WFP network filters (Apache-2.0).
//!
//! `mare sandbox setup` (elevated once) creates:
//! - a local group `MareSandboxUsers` and two accounts in it: [`USER_OFFLINE`] (network limited to
//!   loopback ports in [`PROXY_PORT_RANGE`] by persistent WFP filters — mare's proxy binds there)
//!   and [`USER_ONLINE`] (for policies with an open network). Random passwords, stored DPAPI
//!   (machine scope) in a setup file under `%ProgramData%\mare\sandbox`;
//! - deny-read ACEs for the group on sensitive paths (SSH/cloud credentials, browser profiles,
//!   mare's own `auth.json`; configurable: `plugins.permissions.deny_read` / `--no-default-deny-read`);
//! - a copy of the `mare` executable in `%ProgramData%\mare\sandbox\bin` (the sandbox accounts
//!   can't read the user's profile, where mare is usually installed) and a deny-read canary file.
//!
//! At run time the default-tier runner (`mare __sandbox-exec --as offline|online …`, the real
//! user, inside mare's Job Object) starts the installed copy as the sandbox account with
//! `CreateProcessWithLogonW`, suspended until assigned to its kill-on-close job. Two authenticated
//! local named pipes carry the complete request and stdio; the logon command line carries only
//! their names. The account runner creates the write-restricted token with capability/account/
//! login/Everyone SIDs and the account integrity level. So reads are limited by the account
//! (plus deny-read ACEs), writes by
//! the capability SIDs, and the network by WFP.
//!
//! **Git Bash**: the inner runner also adds the sandbox account's own SID
//! to the restricting SIDs (`--account`), so the
//! MSYS2 runtime can open the signal pipe it creates with a {user, Administrators, SYSTEM} DACL.
//! That is only safe because the account owns nothing worth protecting: setup gives
//! `%ProgramData%\mare\sandbox`, its `bin` and the helper a protected DACL (SYSTEM and
//! Administrators write, everyone else read).
//! [`lock_violations`] / `win::check_lock` verify it for `mare doctor`, and the self-test proves
//! from inside the sandbox that the accounts can't write there.
//!
//! **Honesty gate**: setup files alone never make the tier "full". The first sandboxed spawn of a
//! process runs a self-test through that exact chain ([`SELFTEST_ARG`]): reading the canary must
//! be denied, writing outside the granted roots must be denied, a loopback port outside the proxy
//! range must be unreachable and one inside it reachable, and the sandbox directory and helper
//! must not be writable. Anything else falls back to the default tier, reported `partial` with
//! the failing check named.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

/// Local group holding both sandbox accounts (deny-read ACEs target it).
pub const GROUP: &str = "MareSandboxUsers";
/// Account for proxied / blocked network: WFP allows it loopback ports in [`PROXY_PORT_RANGE`] only.
pub const USER_OFFLINE: &str = "mare-sbx-off";
/// Account for policies with an open network (no WFP filters).
pub const USER_ONLINE: &str = "mare-sbx-on";
/// Loopback ports the offline account may reach; mare's network proxy binds inside this range
/// whenever the enhanced tier is active.
pub const PROXY_PORT_RANGE: (u16, u16) = (47_320, 47_419);
/// Setup file format version (a mismatch means "run `mare sandbox setup` again").
/// 2: the sandbox directory, `bin` and the helper carry a protected DACL (the account SID joins
/// the restricting SIDs).
pub const SETUP_VERSION: u64 = 2;
/// argv[1] of the self-test the gate runs inside the sandbox.
pub const SELFTEST_ARG: &str = "__sandbox-selftest";

/// `%ProgramData%\mare\sandbox` (machine-wide: readable without elevation, by every account).
pub fn sandbox_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("MARE_SANDBOX_DIR") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("mare").join("sandbox")
}

pub fn setup_file(dir: &Path) -> PathBuf {
    dir.join("setup.json")
}

/// The self-test's scratch workspace, beside (not inside) the locked sandbox directory: the real
/// user creates and grants it, which the locked directory doesn't allow.
pub fn selftest_workspace(dir: &Path) -> PathBuf {
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    dir.with_file_name(format!("{name}-selftest"))
}

/// SIDs allowed write access on the sandbox directory, `bin` and the helper: SYSTEM,
/// Administrators, TrustedInstaller.
pub const LOCK_WRITERS: [&str; 3] =
    ["S-1-5-18", "S-1-5-32-544", "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"];

/// Access bits that let a holder change a file or directory: write data / add file, append /
/// add subdirectory, write EAs, delete child, write attributes, DELETE, WRITE_DAC, WRITE_OWNER,
/// GENERIC_WRITE, GENERIC_ALL.
pub const WRITE_BITS: u32 =
    0x0002 | 0x0004 | 0x0010 | 0x0040 | 0x0100 | 0x0001_0000 | 0x0004_0000 | 0x0008_0000 | 0x4000_0000 | 0x1000_0000;

/// One DACL entry: (ACE type, access mask, SID string).
pub type Ace = (u8, u32, String);

/// What breaks the lock on one path, from its DACL: `protected` = no inherited ACEs. Only allow
/// ACEs (type 0) granting [`WRITE_BITS`] to a SID outside [`LOCK_WRITERS`] count. Empty = locked.
pub fn lock_violations(protected: bool, aces: &[Ace]) -> Vec<String> {
    let mut v = vec![];
    if !protected {
        v.push("the DACL inherits from its parent".to_string());
    }
    for (t, mask, sid) in aces {
        if *t == 0 && mask & WRITE_BITS != 0 && !LOCK_WRITERS.contains(&sid.as_str()) {
            v.push(format!("{sid} may write (mask {mask:#x})"));
        }
    }
    v
}

/// One sandbox account as recorded by setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub sid: String,
    /// DPAPI (machine scope) blob of the password, base64
    pub password: String,
}

/// What `mare sandbox setup` installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupState {
    pub version: u64,
    pub offline: Account,
    pub online: Account,
    pub group_sid: String,
    /// installed copy of the mare executable the sandbox accounts run
    pub helper: PathBuf,
    /// sha256 of the executable at setup time (a newer mare must re-run setup)
    pub helper_sha256: String,
    /// paths that received a deny-read ACE
    pub deny_read: Vec<PathBuf>,
    /// those of them the user configured (`plugins.permissions.deny_read`, `--deny-read`), not the built-in
    /// defaults; `None` = a setup from before the split ([`SetupState::user_deny_read`])
    pub deny_read_user: Option<Vec<PathBuf>>,
    /// file the accounts must not be able to read (self-test)
    pub canary: PathBuf,
    pub proxy_range: (u16, u16),
    /// WFP filters installed for the offline account (0 = network not controlled)
    pub wfp_filters: u64,
}

impl SetupState {
    pub fn to_json(&self) -> Value {
        let acct = |a: &Account| json!({ "name": a.name, "sid": a.sid, "password": a.password });
        json!({
            "version": self.version,
            "offline": acct(&self.offline),
            "online": acct(&self.online),
            "group_sid": self.group_sid,
            "helper": self.helper.to_string_lossy(),
            "helper_sha256": self.helper_sha256,
            "deny_read": self.deny_read.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "deny_read_user": self.deny_read_user.as_ref().map(|v| v.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()),
            "canary": self.canary.to_string_lossy(),
            "proxy_range": [self.proxy_range.0, self.proxy_range.1],
            "wfp_filters": self.wfp_filters,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let s =
            |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(|| format!("setup: missing {k}"));
        let acct = |k: &str| -> Result<Account, String> {
            let a = v.get(k).ok_or_else(|| format!("setup: missing {k}"))?;
            let f =
                |n: &str| a.get(n).and_then(Value::as_str).map(str::to_string).ok_or(format!("setup: missing {k}.{n}"));
            Ok(Account { name: f("name")?, sid: f("sid")?, password: f("password")? })
        };
        let range = v
            .get("proxy_range")
            .and_then(Value::as_array)
            .and_then(|a| Some((a.first()?.as_u64()? as u16, a.get(1)?.as_u64()? as u16)))
            .ok_or("setup: missing proxy_range")?;
        Ok(Self {
            version: v.get("version").and_then(Value::as_u64).unwrap_or(0),
            offline: acct("offline")?,
            online: acct("online")?,
            group_sid: s("group_sid")?,
            helper: PathBuf::from(s("helper")?),
            helper_sha256: s("helper_sha256")?,
            deny_read: v
                .get("deny_read")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect())
                .unwrap_or_default(),
            deny_read_user: v
                .get("deny_read_user")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect()),
            canary: PathBuf::from(s("canary")?),
            proxy_range: range,
            wfp_filters: v.get("wfp_filters").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    pub fn load(dir: &Path) -> Result<Option<Self>, String> {
        let p = setup_file(dir);
        match std::fs::read_to_string(&p) {
            Ok(t) => {
                let v: Value = serde_json::from_str(mare_shared::strip_utf8_bom(&t))
                    .map_err(|e| format!("{}: {e}", p.display()))?;
                Self::from_json(&v).map(Some)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let body = serde_json::to_string_pretty(&self.to_json()).map_err(|e| e.to_string())?;
        std::fs::write(setup_file(dir), body).map_err(|e| e.to_string())
    }

    /// The deny-read entries the user configured: only a policy's explicit deny entries reach the
    /// Windows ACLs and make escalations stay sandboxed. The built-in `defaults` still get their
    /// ACE but don't count. A setup from before the split recorded no origin: whatever isn't a
    /// default is taken as the user's.
    pub fn user_deny_read(&self, defaults: &[PathBuf]) -> Vec<PathBuf> {
        match &self.deny_read_user {
            Some(v) => v.clone(),
            None => {
                let d: std::collections::HashSet<String> = defaults.iter().map(|p| path_key(p)).collect();
                self.deny_read.iter().filter(|p| !d.contains(&path_key(p))).cloned().collect()
            }
        }
    }

    /// The account for a policy: an open network uses the unfiltered account.
    pub fn account(&self, network_open: bool) -> &Account {
        if network_open { &self.online } else { &self.offline }
    }

    /// Problems that make the installed setup unusable before any self-test.
    pub fn staleness(&self, current_exe_sha256: Option<&str>) -> Option<String> {
        if self.version != SETUP_VERSION {
            return Some(format!(
                "setup version {} (expected {SETUP_VERSION}): run `mare sandbox setup` again",
                self.version
            ));
        }
        if !self.helper.is_file() {
            return Some(format!(
                "sandbox helper {} is missing: run `mare sandbox setup` again",
                self.helper.display()
            ));
        }
        if let Some(h) = current_exe_sha256
            && h != self.helper_sha256
        {
            return Some("mare was updated since `mare sandbox setup`: run it again".into());
        }
        None
    }
}

/// Sensitive paths that get a deny-read ACE by default: the shared credential stores
/// ([`crate::ossandbox::credentials::stores`], including mare's own credential files wherever they live)
/// and browser profiles (only those that exist are applied: the sandbox accounts can't create
/// files in the user's profile anyway).
pub fn default_deny_read(home: &Path, local_appdata: Option<&Path>, appdata: Option<&Path>) -> Vec<PathBuf> {
    let mut v = crate::ossandbox::credentials::stores(home);
    if let Some(l) = local_appdata {
        for p in [r"Google\Chrome\User Data", r"Microsoft\Edge\User Data", r"BraveSoftware\Brave-Browser\User Data"] {
            v.push(l.join(p));
        }
    }
    if let Some(r) = appdata {
        for p in [r"Mozilla\Firefox\Profiles", r"Microsoft\Credentials", r"gnupg"] {
            v.push(r.join(p));
        }
    }
    v
}

/// [`default_deny_read`] for this process's profile (`%USERPROFILE%`, `%LOCALAPPDATA%`,
/// `%APPDATA%`).
pub fn env_default_deny_read() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let home = env("USERPROFILE").or_else(|| env("HOME")).unwrap_or_default();
    default_deny_read(&home, env("LOCALAPPDATA").as_deref(), env("APPDATA").as_deref())
}

/// Case-insensitive comparison key of a Windows path.
pub fn path_key(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

/// The deny list: defaults (unless disabled) plus configured extras, de-duplicated
/// case-insensitively (Windows paths).
pub fn deny_read_list(defaults: Vec<PathBuf>, extra: &[PathBuf], use_defaults: bool) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    let mut seen = std::collections::HashSet::new();
    let base = if use_defaults { defaults } else { vec![] };
    for p in base.into_iter().chain(extra.iter().cloned()) {
        if seen.insert(path_key(&p)) {
            out.push(p);
        }
    }
    out
}

/// A port inside the proxy range (for the proxy to bind).
pub fn in_proxy_range(port: u16) -> bool {
    (PROXY_PORT_RANGE.0..=PROXY_PORT_RANGE.1).contains(&port)
}

/// The enhanced helper inherits the parent's window station. There is no station transfer
/// implementation, so reject unsupported stations before creating a run-as-account process.
#[cfg(any(windows, test))]
pub(crate) fn check_enhanced_station(station: &str) -> Result<(), String> {
    if station.eq_ignore_ascii_case("WinSta0") {
        Ok(())
    } else {
        Err(format!(
            "enhanced sandbox requires WinSta0; parent window station is {station}; starting the enhanced helper in this station is unsupported"
        ))
    }
}

// ---- honesty gate ----------------------------------------------------------------------------

/// One self-test check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Pass,
    Fail(String),
}

/// Result of the self-test run inside the sandbox (as the offline account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfTest {
    pub canary_read_denied: Check,
    pub outside_write_denied: Check,
    pub outside_port_blocked: Check,
    pub proxy_port_reachable: Check,
    /// the sandbox directory, its `bin` and the helper are not writable (the account
    /// SID is a restricting SID, so nothing the account may write can matter)
    pub sandbox_write_denied: Check,
}

impl SelfTest {
    /// The checks by name, in report order.
    pub fn checks(&self) -> [(&'static str, &Check); 5] {
        [
            ("deny-read canary", &self.canary_read_denied),
            ("write outside the writable roots", &self.outside_write_denied),
            ("loopback port outside the proxy range", &self.outside_port_blocked),
            ("proxy port reachable", &self.proxy_port_reachable),
            ("write to the sandbox directory or helper", &self.sandbox_write_denied),
        ]
    }

    /// Parse the JSON line the in-sandbox self-test prints.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let c = |k: &str| -> Result<Check, String> {
            let x = v.get(k).ok_or_else(|| format!("self-test output lacks {k}"))?;
            Ok(if x.get("ok").and_then(Value::as_bool) == Some(true) {
                Check::Pass
            } else {
                Check::Fail(x.get("detail").and_then(Value::as_str).unwrap_or("failed").to_string())
            })
        };
        Ok(Self {
            canary_read_denied: c("canary_read_denied")?,
            outside_write_denied: c("outside_write_denied")?,
            outside_port_blocked: c("outside_port_blocked")?,
            proxy_port_reachable: c("proxy_port_reachable")?,
            sandbox_write_denied: c("sandbox_write_denied")?,
        })
    }
}

/// Runs the self-test through the real sandbox chain (Windows) — or a mock in tests.
pub trait SelfTester {
    /// Check host capabilities before attempting to launch the enhanced helper.
    fn check_environment(&self) -> Result<(), String> {
        Ok(())
    }
    /// The installed setup, if any (`Err` = present but unreadable).
    fn setup(&self) -> Result<Option<SetupState>, String>;
    /// sha256 of the running executable (to detect a mare newer than the setup)
    fn current_exe_sha256(&self) -> Option<String>;
    fn run(&self, setup: &SetupState) -> Result<SelfTest, String>;
}

/// The gate's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// no enhanced setup installed: the default tier, nothing to report
    NotConfigured,
    /// self-test passed: report `full` for reads and network
    Full(Box<SetupState>),
    /// installed but not trustworthy: the default tier, with the reason (failing checks named)
    Fallback(String),
}

pub fn evaluate(t: &dyn SelfTester) -> Gate {
    let setup = match t.setup() {
        Ok(Some(s)) => s,
        Ok(None) => return Gate::NotConfigured,
        Err(e) => return Gate::Fallback(format!("enhanced tier unusable: {e}")),
    };
    if let Err(why) = t.check_environment() {
        return Gate::Fallback(format!("enhanced tier unusable: {why}"));
    }
    if let Some(why) = setup.staleness(t.current_exe_sha256().as_deref()) {
        return Gate::Fallback(format!("enhanced tier unusable: {why}"));
    }
    if setup.wfp_filters == 0 {
        return Gate::Fallback("enhanced tier self-test not run: no WFP filters were installed".into());
    }
    match t.run(&setup) {
        Err(e) => Gate::Fallback(format!("enhanced tier self-test could not run: {e}")),
        Ok(r) => {
            let failed: Vec<String> = r
                .checks()
                .iter()
                .filter_map(|(name, c)| match c {
                    Check::Pass => None,
                    Check::Fail(d) => Some(format!("{name} ({d})")),
                })
                .collect();
            if failed.is_empty() {
                Gate::Full(Box::new(setup))
            } else {
                Gate::Fallback(format!("enhanced tier self-test failed: {}", failed.join("; ")))
            }
        }
    }
}

/// The gate for this process: evaluated once, on first use (it spawns the self-test).
pub fn gate() -> &'static Gate {
    static G: OnceLock<Gate> = OnceLock::new();
    G.get_or_init(|| {
        #[cfg(windows)]
        let g = evaluate(&win::RealTester);
        #[cfg(not(windows))]
        let g = Gate::NotConfigured;
        if let Gate::Fallback(why) = &g {
            tracing::warn!("windows sandbox: {why}; using the default tier");
        }
        g
    })
}

/// The active enhanced tier denies reads the user configured (not only the built-in defaults):
/// an approved escalation must then stay in the sandbox ([`crate::deny_read::keep`]).
pub fn user_deny_read_active() -> bool {
    match gate() {
        Gate::Full(s) => !s.user_deny_read(&env_default_deny_read()).is_empty(),
        _ => false,
    }
}

/// Whether the active enhanced tier's setup ACE list covers every `Dir` entry with `Refuse`
/// gap action in [`crate::ossandbox::protected::host_protected`].
pub fn host_protect_covered() -> bool {
    match gate() {
        Gate::Full(s) => {
            let covered: std::collections::HashSet<String> = s.deny_read.iter().map(|p| path_key(p)).collect();
            crate::ossandbox::protected::host_protected()
                .into_iter()
                .filter(|e| {
                    e.shape == crate::ossandbox::protected::HostShape::Dir
                        && e.on_gap == crate::ossandbox::protected::GapAction::Refuse
                })
                .all(|e| covered.contains(&path_key(&e.path)))
        }
        _ => false,
    }
}

/// Why the enhanced tier isn't in use, for reports (`None` when not configured or active).
pub fn fallback_reason() -> Option<&'static str> {
    match gate() {
        Gate::Fallback(why) => Some(why.as_str()),
        _ => None,
    }
}

pub fn sha256_file(p: &Path) -> Option<String> {
    let data = std::fs::read(p).ok()?;
    Some(crate::update::sha256_hex(&data))
}

fn is_denied(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5)
}

/// Try every write the sandbox accounts must not manage on the sandbox directory `dir` and the
/// helper; `Ok` = all denied. A probe that gets through is undone at once. The helper is probed
/// for its DACL and attributes rather than its data: it is the running image, so a data open
/// fails with a sharing violation whatever the ACL says.
pub fn probe_sandbox_writes(dir: &Path, helper: &Path) -> Result<(), String> {
    let mut got_through = vec![];
    for d in [dir.to_path_buf(), dir.join("bin")] {
        let f = d.join(format!(".mare-selftest-{}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&f) {
            Ok(_) => {
                let _ = std::fs::remove_file(&f);
                got_through.push(format!("created {}", f.display()));
            }
            Err(e) if is_denied(&e) => {}
            Err(e) => got_through.push(format!("{}: unexpected error: {e}", f.display())),
        }
    }
    let mut o = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const WRITE_DAC: u32 = 0x0004_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        o.access_mode(WRITE_DAC | FILE_WRITE_ATTRIBUTES);
    }
    #[cfg(not(windows))]
    o.append(true);
    match o.open(helper) {
        Ok(_) => got_through.push(format!("opened {} for writing", helper.display())),
        Err(e) if is_denied(&e) => {}
        Err(e) => got_through.push(format!("{}: unexpected error: {e}", helper.display())),
    }
    if got_through.is_empty() { Ok(()) } else { Err(got_through.join("; ")) }
}

/// `mare __sandbox-selftest <canary> <outside-file> <outside-port> <proxy-port> <sandbox-dir>
/// <helper>`: runs inside the sandbox, prints one JSON line with each check's outcome. Every
/// check expects the sandbox to do its job, so "ok" means "confined as promised".
pub fn selftest_main(args: &[String]) -> i32 {
    match selftest_checks(args) {
        Some(v) => {
            println!("{v}");
            0
        }
        None => {
            eprintln!(
                "usage: mare {SELFTEST_ARG} <canary> <outside-file> <outside-port> <proxy-port> <sandbox-dir> <helper>"
            );
            2
        }
    }
}

fn selftest_checks(args: &[String]) -> Option<Value> {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let [canary, outside, out_port, proxy_port, sandbox, helper] = args else {
        return None;
    };
    let denied = is_denied;
    let check = |ok: bool, detail: String| json!({ "ok": ok, "detail": detail });
    let canary_r = match std::fs::read(canary) {
        Ok(_) => check(false, "the canary was readable".into()),
        Err(e) if denied(&e) => check(true, "access denied".into()),
        Err(e) => check(false, format!("unexpected error: {e}")),
    };
    let outside_r = match std::fs::write(outside, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(outside);
            check(false, "wrote outside the writable roots".into())
        }
        Err(e) if denied(&e) => check(true, "access denied".into()),
        Err(e) => check(false, format!("unexpected error: {e}")),
    };
    let connect = |port: &str| -> Result<(), String> {
        let port: u16 = port.parse().map_err(|_| format!("bad port {port}"))?;
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map(|_| ()).map_err(|e| e.to_string())
    };
    let out_r = match connect(out_port) {
        Ok(()) => check(false, "connected to a loopback port outside the proxy range".into()),
        Err(e) => check(true, e),
    };
    let proxy_r = match connect(proxy_port) {
        Ok(()) => check(true, "connected".into()),
        Err(e) => check(false, e),
    };
    let sandbox_r = match probe_sandbox_writes(Path::new(sandbox), Path::new(helper)) {
        Ok(()) => check(true, "access denied".into()),
        Err(e) => check(false, e),
    };
    Some(json!({
        "canary_read_denied": canary_r,
        "outside_write_denied": outside_r,
        "outside_port_blocked": out_r,
        "proxy_port_reachable": proxy_r,
        "sandbox_write_denied": sandbox_r,
    }))
}

#[cfg(windows)]
#[path = "enhanced_win.rs"]
pub mod win; // used by `mare sandbox` (mare-cli)

/// Resulting DACL operation when the effective union mask for `(path, group_sid)` changes.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantTransition {
    SetMask(u32),
    Revoke,
}

/// Active scoped runtime ACL lease held by one Mare process for a `(path, group_sid)` pair.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GroupGrantEntry {
    pub lease_id: String,
    pub owner: crate::winsandbox::grants::ProcessOwner,
    pub group_sid: String,
    pub mask: u32,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GroupAcquireOutcome {
    pub was_empty_for_sid: bool,
    pub set_mask: Option<u32>,
}

/// Cross-process reference-counted mask ledger for one canonical path. Coordinates active runtime
/// `(group_sid, mask)` leases across concurrent Mare processes (pruning dead or recycled PIDs)
/// so processes never overwrite or prematurely revoke each other's shared ACEs, and releasing a
/// broader grant downgrades the DACL via `SET_ACCESS` to the remaining live union mask.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct GroupGrantLedger {
    pub entries: Vec<GroupGrantEntry>,
}

#[cfg(any(windows, test))]
impl GroupGrantLedger {
    fn union_for(entries: &[GroupGrantEntry], group_sid: &str) -> u32 {
        entries.iter().filter(|e| e.group_sid == group_sid).fold(0u32, |acc, e| acc | e.mask)
    }

    pub(crate) fn prune_dead(&mut self, mut is_live: impl FnMut(&crate::winsandbox::grants::ProcessOwner) -> bool) {
        self.entries.retain(|e| is_live(&e.owner));
    }

    /// Record a grant of `mask` for `group_sid` held by `owner` under `lease_id`.
    pub(crate) fn acquire(
        &mut self,
        lease_id: String,
        owner: crate::winsandbox::grants::ProcessOwner,
        group_sid: String,
        mask: u32,
        is_live: impl FnMut(&crate::winsandbox::grants::ProcessOwner) -> bool,
    ) -> GroupAcquireOutcome {
        let assumed_on_disk = Self::union_for(&self.entries, &group_sid);
        self.prune_dead(is_live);
        let was_empty_for_sid = Self::union_for(&self.entries, &group_sid) == 0;
        self.entries.push(GroupGrantEntry { lease_id, owner, group_sid: group_sid.clone(), mask });
        let after = Self::union_for(&self.entries, &group_sid);
        let set_mask = if was_empty_for_sid || after != assumed_on_disk { Some(after) } else { None };
        GroupAcquireOutcome { was_empty_for_sid, set_mask }
    }

    /// Release `lease_id` (plus any dead leases) for `group_sid` and return the DACL transition
    /// needed if the effective union mask shrank or dropped to zero.
    pub(crate) fn release(
        &mut self,
        lease_id: &str,
        group_sid: &str,
        is_live: impl FnMut(&crate::winsandbox::grants::ProcessOwner) -> bool,
    ) -> Option<GrantTransition> {
        let assumed_on_disk = Self::union_for(&self.entries, group_sid);
        self.entries.retain(|e| e.lease_id != lease_id);
        self.prune_dead(is_live);
        if assumed_on_disk == 0 {
            return None;
        }
        let after = Self::union_for(&self.entries, group_sid);
        if after == assumed_on_disk {
            None
        } else if after == 0 {
            Some(GrantTransition::Revoke)
        } else {
            Some(GrantTransition::SetMask(after))
        }
    }
}

#[cfg(test)]
#[path = "enhanced_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "enhanced_station_tests.rs"]
mod station_tests;
