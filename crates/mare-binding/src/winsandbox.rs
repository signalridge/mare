//! Windows process sandbox, default tier (SPEC §2.2 "Windows 的取舍", §5.9): a write-restricted
//! token plus ACL grants, after dsh's `packages/sandbox/sandbox-windows-acl` (MIT) with the token
//! details of Codex's `windows-sandbox-rs/src/token.rs` (Apache-2.0) — see THIRD_PARTY_NOTICES.md.
//!
//! How it works:
//! - **identities**: every writable root gets a capability SID. Workspace roots derive theirs
//!   deterministically from the canonical path (`S-1-4-x-y`), so the root's ACE is written once
//!   per workspace and later sandboxes skip the (tree-propagating) DACL rewrite. The private temp
//!   directory derives its SID from its random path (`S-1-4-x-y-1`): a new process — a resumed or
//!   forked session included — gets a new temp directory and a new identity, and never inherits
//!   the previous one's grant;
//! - **grants** (parent, unsandboxed): an inheritable allow ACE for the root's SID, an inheritable
//!   `FILE_DELETE_CHILD` deny for Everyone (no ambient deletes through a granted parent), and a Low
//!   mandatory label (NO_WRITE_UP) so a Low-integrity process may write there;
//! - **runner** (`mare __sandbox-exec …`, spawned in place of the command like `sandbox-exec` /
//!   `bwrap`): creates a `WRITE_RESTRICTED` token whose restricting SIDs are the logon SID,
//!   Everyone and the granted capability SIDs, lowers it to Low integrity, gives it a default
//!   DACL that lets it create its own pipes (PowerShell pipelines fail with ACCESS_DENIED
//!   otherwise — Codex `set_default_dacl`), and starts the command with `CreateProcessAsUserW` on
//!   the runner's own stdio. The runner already sits in mare's Job Object, so the confined child
//!   does too and dies with the tree. Reads are not restricted, so the tier reports `partial`;
//!   the network is not controlled without the enhanced tier's WFP filters (reported as such).
//!
//! The pure parts (SID derivation, runner arguments, helper lookup) build on every platform and
//! are unit-tested everywhere; the Win32 calls live in [`win`].

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

/// argv[1] that turns the `mare` binary into the sandbox runner.
pub const RUNNER_ARG: &str = "__sandbox-exec";
/// Prefix of the runner's own diagnostics on stderr: "the sandbox failed to start".
pub const RUNNER_SIGNATURE: &str = "mare-sandbox: ";
/// Exit code of a runner that could not start the command.
pub const RUNNER_FAILURE_EXIT: i32 = 127;

fn sid_parts(domain: &[u8], path: &Path) -> (u32, u32) {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(path.to_string_lossy().as_bytes());
    let d = h.finalize();
    let word = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    // 30-bit subauthorities, never 0 (dsh's shape)
    ((word(0) % ((1 << 30) - 1)) + 1, (word(4) % ((1 << 30) - 1)) + 1)
}

/// The write identity of a workspace (or extra writable) root: deterministic per canonical path.
pub fn workspace_write_sid(root: &Path) -> String {
    let (a, b) = sid_parts(b"", root);
    format!("S-1-4-{a}-{b}")
}

/// The write identity of one private temp directory (its random path is the identity; the third
/// subauthority keeps it apart from every workspace SID).
pub fn temp_write_sid(dir: &Path) -> String {
    let (a, b) = sid_parts(b"temp\0", dir);
    format!("S-1-4-{a}-{b}-1")
}

/// What the runner needs: the level, the capability SIDs to restrict to, the working directory
/// and the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerArgs {
    /// "read-only" | "workspace-write"
    pub mode: String,
    pub sids: Vec<String>,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    /// enhanced tier: run the inner runner as this sandbox account ("offline" | "online")
    pub as_user: Option<String>,
}

impl RunnerArgs {
    /// Arguments after [`RUNNER_ARG`].
    pub fn to_args(&self) -> Vec<String> {
        let mut a = vec!["--mode".into(), self.mode.clone(), "--cwd".into(), self.cwd.to_string_lossy().into_owned()];
        if let Some(u) = &self.as_user {
            a.push("--as".into());
            a.push(u.clone());
        }
        for s in &self.sids {
            a.push("--sid".into());
            a.push(s.clone());
        }
        a.push("--".into());
        a.extend(self.argv.iter().cloned());
        a
    }

    pub fn parse(raw: &[String]) -> Result<Self, String> {
        let (mut mode, mut cwd, mut sids, mut as_user) = (None, None, vec![], None);
        let mut it = raw.iter();
        loop {
            let Some(k) = it.next() else { return Err("missing `--` before the command".into()) };
            if k == "--" {
                break;
            }
            let v = it.next().ok_or_else(|| format!("missing value after {k}"))?;
            match k.as_str() {
                "--mode" => mode = Some(v.clone()),
                "--cwd" => cwd = Some(PathBuf::from(v)),
                "--sid" => sids.push(v.clone()),
                "--as" if v == "offline" || v == "online" => as_user = Some(v.clone()),
                _ => return Err(format!("unknown argument {k}")),
            }
        }
        let argv: Vec<String> = it.cloned().collect();
        let mode = mode.ok_or("missing --mode")?;
        match mode.as_str() {
            "read-only" if sids.is_empty() => {}
            "read-only" => return Err("read-only takes no --sid".into()),
            "workspace-write" if !sids.is_empty() => {}
            "workspace-write" => return Err("workspace-write needs at least one --sid".into()),
            m => return Err(format!("unknown mode {m}")),
        }
        if argv.is_empty() {
            return Err("missing command after --".into());
        }
        Ok(Self { mode, sids, cwd: cwd.ok_or("missing --cwd")?, argv, as_user })
    }
}

/// The executable that serves as the runner: `MARE_SANDBOX_HELPER`, else this process when it is
/// `mare`, else a `mare` next to (or one level above) this executable — under `cargo test` the
/// current executable is the test harness in `target/<profile>/deps`.
pub fn helper_exe() -> PathBuf {
    if let Some(p) = std::env::var_os("MARE_SANDBOX_HELPER") {
        return PathBuf::from(p);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mare"));
    if exe.file_stem().is_some_and(|s| s == "mare") {
        return exe;
    }
    let name = format!("mare{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = exe.parent() {
        for cand in [dir.join(&name), dir.parent().map(|p| p.join(&name)).unwrap_or_default()] {
            if cand.is_file() {
                return cand;
            }
        }
    }
    exe
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        win::pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// This process's private temp directory (`<temp>/mare-sbx/<pid>-<random>`), created on first
/// use. Directories left by processes that are gone are removed then (with them goes the grant
/// their ACL carried).
pub fn session_temp_dir() -> Result<PathBuf, String> {
    static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = std::env::temp_dir().join("mare-sbx");
        std::fs::create_dir_all(&base).map_err(|e| format!("create {}: {e}", base.display()))?;
        if let Ok(rd) = std::fs::read_dir(&base) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let pid = name.split('-').next().and_then(|p| p.parse::<u32>().ok());
                if pid.is_some_and(|p| p != std::process::id() && !pid_alive(p)) {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let dir = base.join(format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let dir = dunce_canonical(&dir);
        <crate::platform::Process as crate::platform::ProcessBackend>::at_exit(remove_session_temp);
        Ok(dir)
    })
    .clone()
}

extern "C" fn remove_session_temp() {
    if let Ok(d) = session_temp_dir() {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn dunce_canonical(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    // `\\?\C:\x` → `C:\x` (user-visible, and what the policy compares against)
    match c.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => c,
    }
}

/// Grant the roots of a workspace-write policy (parent side) and return the capability SIDs the
/// runner restricts to: one per workspace root (standing grant) plus the private temp directory.
pub fn prepare_grants(roots: &[PathBuf], temp: &Path) -> Result<Vec<String>, String> {
    let mut sids = vec![];
    for r in roots {
        let sid = workspace_write_sid(r);
        grant_once(r, &sid)?;
        sids.push(sid);
    }
    let sid = temp_write_sid(temp);
    grant_once(temp, &sid)?;
    sids.push(sid);
    Ok(sids)
}

/// Grants already verified in this process (the DACL check is cheap, the rewrite is not).
fn grant_once(path: &Path, sid: &str) -> Result<(), String> {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static DONE: Mutex<Option<HashSet<(PathBuf, String)>>> = Mutex::new(None);
    let key = (path.to_path_buf(), sid.to_string());
    if DONE.lock().unwrap().get_or_insert_with(HashSet::new).contains(&key) {
        return Ok(());
    }
    #[cfg(windows)]
    win::grant_write(path, sid)?;
    #[cfg(not(windows))]
    let _ = (path, sid);
    DONE.lock().unwrap().get_or_insert_with(HashSet::new).insert(key);
    Ok(())
}

/// Entry point of `mare __sandbox-exec …`: start the command confined and mirror its exit code.
pub fn runner_main(raw: &[String]) -> i32 {
    let a = match RunnerArgs::parse(raw) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{RUNNER_SIGNATURE}{e}");
            return RUNNER_FAILURE_EXIT;
        }
    };
    #[cfg(windows)]
    {
        let r = match a.as_user.clone() {
            Some(which) => crate::winsandbox_user::win::run_outer(&a, &which),
            None => win::run(&a),
        };
        match r {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{RUNNER_SIGNATURE}{e}");
                RUNNER_FAILURE_EXIT
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = a;
        eprintln!("{RUNNER_SIGNATURE}the Windows sandbox runner only runs on Windows");
        RUNNER_FAILURE_EXIT
    }
}

/// Quote one argument the way `CommandLineToArgvW` / the CRT parse it (Codex `winutil.rs`).
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"')) {
        return arg.to_string();
    }
    let mut q = String::with_capacity(arg.len() + 2);
    q.push('"');
    let mut slashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => {
                q.push_str(&"\\".repeat(slashes * 2 + 1));
                q.push('"');
                slashes = 0;
            }
            _ => {
                q.push_str(&"\\".repeat(slashes));
                slashes = 0;
                q.push(ch);
            }
        }
    }
    q.push_str(&"\\".repeat(slashes * 2));
    q.push('"');
    q
}

pub fn argv_to_command_line(argv: &[String]) -> String {
    argv.iter().map(|a| quote_windows_arg(a)).collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
pub(crate) mod win {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
        SetHandleInformation,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSidToSidW, DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
        NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddMandatoryAce, CONTAINER_INHERIT_ACE, CopySid, CreateRestrictedToken, CreateWellKnownSid,
        DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, GetLengthSid, GetTokenInformation, InitializeAcl,
        LABEL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenDefaultDacl, TokenGroups, TokenIntegrityLevel, WELL_KNOWN_SID_TYPE,
        WRITE_RESTRICTED, WinLowLabelSid, WinWorldSid,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess,
        OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
        WaitForSingleObject,
    };

    use super::{RunnerArgs, argv_to_command_line};

    // not in the windows-sys features this crate enables (winnt.h values)
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
    const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;
    const SYSTEM_MANDATORY_LABEL_NO_WRITE_UP: u32 = 0x1;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const DELETE: u32 = 0x0001_0000;
    const FILE_DELETE_CHILD: u32 = 0x0000_0040;
    const STANDARD_RIGHTS_WRITE: u32 = 0x0002_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    /// dsh's grant: write + delete, without READ_CONTROL (reads come from the user SID)
    const GRANT_MASK: u32 = (FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD) & !STANDARD_RIGHTS_WRITE;

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn last(what: &str) -> String {
        format!("{what} failed: {}", std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
    }

    pub fn pid_alive(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == 259 // STILL_ACTIVE
        }
    }

    /// A SID owned by this process (`ConvertStringSidToSidW` → `LocalFree`).
    struct LocalSid(*mut c_void);
    impl LocalSid {
        fn parse(s: &str) -> Result<Self, String> {
            let mut p: *mut c_void = std::ptr::null_mut();
            if unsafe { ConvertStringSidToSidW(wide(s).as_ptr(), &mut p) } == 0 {
                return Err(last(&format!("ConvertStringSidToSidW({s})")));
            }
            Ok(Self(p))
        }
    }
    impl Drop for LocalSid {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0 as HLOCAL) };
        }
    }

    /// A SID in a byte buffer (well-known SIDs, a copied logon SID).
    struct BufSid(Vec<u8>);
    impl BufSid {
        fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Result<Self, String> {
            let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
            let mut size = SECURITY_MAX_SID_SIZE;
            if unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) } == 0 {
                return Err(last("CreateWellKnownSid"));
            }
            buf.truncate(size as usize);
            Ok(Self(buf))
        }
        fn ptr(&self) -> *mut c_void {
            self.0.as_ptr() as *mut c_void
        }
    }

    fn explicit(sid: *mut c_void, mode: i32, mask: u32, inherit: u32) -> EXPLICIT_ACCESS_W {
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: mode,
            grfInheritance: inherit,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.cast(),
            },
        }
    }

    /// Does `acl` already hold this exact ACE (type, flags, mask, SID)? (dsh `hasExactEntry`)
    unsafe fn has_exact(acl: *const ACL, ace_type: u8, flags: u8, mask: u32, sid: *mut c_void) -> bool {
        if acl.is_null() {
            return false;
        }
        unsafe {
            let base = acl as *const u8;
            let size = std::ptr::read_unaligned(base.add(2) as *const u16) as usize;
            let count = std::ptr::read_unaligned(base.add(4) as *const u16) as usize;
            if !(8..=1 << 20).contains(&size) {
                return false;
            }
            let sid_len = GetLengthSid(sid) as usize;
            let want = std::slice::from_raw_parts(sid as *const u8, sid_len);
            let mut off = 8;
            for _ in 0..count {
                if off + 8 > size {
                    return false;
                }
                let ace_size = std::ptr::read_unaligned(base.add(off + 2) as *const u16) as usize;
                if ace_size < 8 || off + ace_size > size {
                    return false;
                }
                let exact = *base.add(off) == ace_type
                    && *base.add(off + 1) == flags
                    && std::ptr::read_unaligned(base.add(off + 4) as *const u32) == mask
                    && ace_size >= 8 + sid_len
                    && std::slice::from_raw_parts(base.add(off + 8), sid_len) == want;
                if exact {
                    return true;
                }
                off += ace_size;
            }
            false
        }
    }

    /// Grant `sid` write access under `path` (inheritable), deny ambient child deletes for
    /// Everyone and label the tree Low (dsh `grantWrite`). Idempotent: an exact standing grant is
    /// left alone (no tree-wide re-propagation).
    pub fn grant_write(path: &Path, sid: &str) -> Result<(), String> {
        let cap = LocalSid::parse(sid)?;
        let low = BufSid::well_known(WinLowLabelSid)?;
        let world = BufSid::well_known(WinWorldSid)?;
        let wpath = wide(path);
        unsafe {
            let (mut dacl, mut sacl, mut sd): (*mut ACL, *mut ACL, *mut c_void) =
                (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            let rc = GetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                &mut sacl,
                &mut sd,
            );
            if rc != 0 {
                return Err(format!("GetNamedSecurityInfoW({}) failed: {rc}", path.display()));
            }
            let standing =
                has_exact(dacl, ACCESS_ALLOWED_ACE_TYPE, SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8, GRANT_MASK, cap.0)
                    && has_exact(
                        dacl,
                        ACCESS_DENIED_ACE_TYPE,
                        CONTAINER_INHERIT_ACE as u8,
                        FILE_DELETE_CHILD,
                        world.ptr(),
                    )
                    && has_exact(
                        sacl,
                        SYSTEM_MANDATORY_LABEL_ACE_TYPE,
                        SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
                        SYSTEM_MANDATORY_LABEL_NO_WRITE_UP,
                        low.ptr(),
                    );
            if standing {
                LocalFree(sd as HLOCAL);
                return Ok(());
            }
            // Low mandatory label ACL: header + one mandatory ACE (8 bytes + SID), 4-aligned
            let low_len = GetLengthSid(low.ptr());
            let acl_len = (8 + 8 + low_len).next_multiple_of(4);
            let mut label_buf = vec![0u32; acl_len as usize / 4];
            let label = label_buf.as_mut_ptr() as *mut ACL;
            if InitializeAcl(label, acl_len, ACL_REVISION) == 0
                || AddMandatoryAce(
                    label,
                    ACL_REVISION,
                    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
                    SYSTEM_MANDATORY_LABEL_NO_WRITE_UP,
                    low.ptr(),
                ) == 0
            {
                let e = last("building the Low label ACL");
                LocalFree(sd as HLOCAL);
                return Err(e);
            }
            let entries = [
                explicit(world.ptr(), DENY_ACCESS, FILE_DELETE_CHILD, CONTAINER_INHERIT_ACE),
                explicit(cap.0, GRANT_ACCESS, GRANT_MASK, SUB_CONTAINERS_AND_OBJECTS_INHERIT),
            ];
            let mut new_dacl: *mut ACL = std::ptr::null_mut();
            let rc = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), dacl, &mut new_dacl);
            LocalFree(sd as HLOCAL);
            if rc != 0 {
                return Err(format!("SetEntriesInAclW({}) failed: {rc}", path.display()));
            }
            let rc = SetNamedSecurityInfoW(
                wpath.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_dacl,
                label,
            );
            LocalFree(new_dacl as HLOCAL);
            if rc != 0 {
                return Err(format!("SetNamedSecurityInfoW({}) failed: {rc}", path.display()));
            }
        }
        Ok(())
    }

    /// Can this process mint the confined token? (its token carries a logon SID)
    pub fn probe() -> bool {
        unsafe {
            let mut base: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut base) == 0 {
                return false;
            }
            let ok = logon_sid(base).is_ok();
            CloseHandle(base);
            ok
        }
    }

    /// The logon SID of `token` (copied out of TOKEN_GROUPS).
    unsafe fn logon_sid(token: HANDLE) -> Result<BufSid, String> {
        unsafe {
            let mut needed = 0u32;
            GetTokenInformation(token, TokenGroups, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(last("GetTokenInformation(TokenGroups) size"));
            }
            // u64 buffer: TOKEN_GROUPS holds pointers
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            if GetTokenInformation(token, TokenGroups, buf.as_mut_ptr().cast(), needed, &mut needed) == 0 {
                return Err(last("GetTokenInformation(TokenGroups)"));
            }
            let groups = buf.as_ptr() as *const windows_sys::Win32::Security::TOKEN_GROUPS;
            let count = (*groups).GroupCount as usize;
            let first = std::ptr::addr_of!((*groups).Groups) as *const SID_AND_ATTRIBUTES;
            for i in 0..count {
                let g = *first.add(i);
                if g.Attributes & SE_GROUP_LOGON_ID == SE_GROUP_LOGON_ID {
                    let len = GetLengthSid(g.Sid);
                    let mut out = vec![0u8; len as usize];
                    if CopySid(len, out.as_mut_ptr().cast(), g.Sid) == 0 {
                        return Err(last("CopySid(logon)"));
                    }
                    return Ok(BufSid(out));
                }
            }
            Err("no logon SID on the current token".into())
        }
    }

    /// A default DACL granting the given SIDs full access to objects the confined process creates
    /// (pipes, events): without it PowerShell pipelines fail with ACCESS_DENIED (Codex token.rs).
    unsafe fn set_default_dacl(token: HANDLE, sids: &[*mut c_void]) -> Result<(), String> {
        unsafe {
            let entries: Vec<EXPLICIT_ACCESS_W> =
                sids.iter().map(|s| explicit(*s, GRANT_ACCESS, GENERIC_ALL, 0)).collect();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let rc = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), std::ptr::null(), &mut dacl);
            if rc != 0 {
                return Err(format!("SetEntriesInAclW(default DACL) failed: {rc}"));
            }
            let info = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
            let ok = SetTokenInformation(
                token,
                TokenDefaultDacl,
                &info as *const _ as *const c_void,
                std::mem::size_of::<TOKEN_DEFAULT_DACL>() as u32,
            );
            LocalFree(dacl as HLOCAL);
            if ok == 0 {
                return Err(last("SetTokenInformation(TokenDefaultDacl)"));
            }
            Ok(())
        }
    }

    /// Build the confined token: write-restricted to logon + Everyone + `caps`, Low integrity.
    unsafe fn restricted_token(caps: &[LocalSid]) -> Result<HANDLE, String> {
        unsafe {
            let mut base: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
                &mut base,
            ) == 0
            {
                return Err(last("OpenProcessToken"));
            }
            let logon = logon_sid(base);
            let logon = match logon {
                Ok(l) => l,
                Err(e) => {
                    CloseHandle(base);
                    return Err(e);
                }
            };
            let world = BufSid::well_known(WinWorldSid)?;
            let low = BufSid::well_known(WinLowLabelSid)?;
            let mut restrict: Vec<SID_AND_ATTRIBUTES> = vec![
                SID_AND_ATTRIBUTES { Sid: logon.ptr(), Attributes: 0 },
                SID_AND_ATTRIBUTES { Sid: world.ptr(), Attributes: 0 },
            ];
            restrict.extend(caps.iter().map(|c| SID_AND_ATTRIBUTES { Sid: c.0, Attributes: 0 }));
            let mut token: HANDLE = std::ptr::null_mut();
            let ok = CreateRestrictedToken(
                base,
                DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                restrict.len() as u32,
                restrict.as_ptr(),
                &mut token,
            );
            CloseHandle(base);
            if ok == 0 {
                return Err(last("CreateRestrictedToken"));
            }
            let mut dacl_sids = vec![logon.ptr(), world.ptr()];
            dacl_sids.extend(caps.iter().map(|c| c.0));
            let fail = |e: String| {
                CloseHandle(token);
                Err(e)
            };
            if let Err(e) = set_default_dacl(token, &dacl_sids) {
                return fail(e);
            }
            let label =
                TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: low.ptr(), Attributes: SE_GROUP_INTEGRITY } };
            if SetTokenInformation(
                token,
                TokenIntegrityLevel,
                &label as *const _ as *const c_void,
                (std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32) + GetLengthSid(low.ptr()),
            ) == 0
            {
                return fail(last("SetTokenInformation(TokenIntegrityLevel)"));
            }
            Ok(token)
        }
    }

    /// The runner: start `a.argv` under the confined token on this process's stdio, wait, return
    /// its exit code.
    pub fn run(a: &RunnerArgs) -> Result<i32, String> {
        let caps: Vec<LocalSid> = a.sids.iter().map(|s| LocalSid::parse(s)).collect::<Result<_, _>>()?;
        unsafe {
            // Ctrl+C belongs to the confined child; the runner stays to mirror its exit code
            SetConsoleCtrlHandler(None, 1);
            let token = restricted_token(&caps)?;
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            // PowerShell fails with STATUS_DLL_INIT_FAILED under a restricted token unless the
            // desktop is named explicitly (Codex process.rs)
            let mut desktop = wide("winsta0\\default");
            si.lpDesktop = desktop.as_mut_ptr();
            let std = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|k| GetStdHandle(k));
            if std.iter().all(|h| !h.is_null() && *h != INVALID_HANDLE_VALUE) {
                for h in std {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                }
                si.dwFlags |= STARTF_USESTDHANDLES;
                si.hStdInput = std[0];
                si.hStdOutput = std[1];
                si.hStdError = std[2];
            }
            let mut cmdline = wide(argv_to_command_line(&a.argv));
            let cwd = wide(&a.cwd);
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            // environment: inherited from the runner (proxy variables, TEMP/TMP → private temp)
            let ok = CreateProcessAsUserW(
                token,
                std::ptr::null(),
                cmdline.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                cwd.as_ptr(),
                &si,
                &mut pi,
            );
            CloseHandle(token);
            if ok == 0 {
                return Err(last(&format!("starting {:?} confined (CreateProcessAsUserW)", a.argv[0])));
            }
            CloseHandle(pi.hThread);
            WaitForSingleObject(pi.hProcess, INFINITE);
            let mut code = 1u32;
            GetExitCodeProcess(pi.hProcess, &mut code);
            CloseHandle(pi.hProcess);
            Ok(code as i32)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sids_are_stable_and_distinct() {
        let a = workspace_write_sid(Path::new("C:\\work\\repo"));
        assert_eq!(a, workspace_write_sid(Path::new("C:\\work\\repo")));
        assert_ne!(a, workspace_write_sid(Path::new("C:\\work\\other")));
        assert!(a.starts_with("S-1-4-") && a.matches('-').count() == 4, "{a}");
        let t = temp_write_sid(Path::new("C:\\work\\repo"));
        assert!(t.ends_with("-1") && t.matches('-').count() == 5, "{t}");
        assert_ne!(t.trim_end_matches("-1"), a, "temp identities never collide with workspace ones");
    }

    #[test]
    fn runner_args_roundtrip_and_validation() {
        let a = RunnerArgs {
            mode: "workspace-write".into(),
            sids: vec!["S-1-4-1-2".into(), "S-1-4-3-4-1".into()],
            cwd: PathBuf::from("C:\\w"),
            argv: vec!["bash.exe".into(), "-c".into(), "echo --mode x".into()],
            as_user: None,
        };
        assert_eq!(RunnerArgs::parse(&a.to_args()).unwrap(), a);
        let b = RunnerArgs { as_user: Some("offline".into()), ..a.clone() };
        assert_eq!(RunnerArgs::parse(&b.to_args()).unwrap(), b);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(RunnerArgs::parse(&s(&["--mode", "read-only", "--cwd", "x", "--sid", "S-1", "--", "a"])).is_err());
        assert!(RunnerArgs::parse(&s(&["--mode", "workspace-write", "--cwd", "x", "--", "a"])).is_err());
        assert!(RunnerArgs::parse(&s(&["--mode", "read-only", "--cwd", "x", "--"])).is_err());
        assert!(RunnerArgs::parse(&s(&["--mode", "read-only", "--cwd", "x", "--", "a"])).is_ok());
    }

    #[test]
    fn windows_quoting() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("a b"), "\"a b\"");
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_windows_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(argv_to_command_line(&["a".into(), "b c".into()]), "a \"b c\"");
    }

    /// Win32 ACL calls on a real directory (real Windows: CI or MARE_WIN_SANDBOX_TEST=1). The
    /// enforcement itself is covered by mare-cli's `win_sandbox` integration test.
    #[cfg(windows)]
    #[test]
    fn grant_write_is_idempotent() {
        // Wine refuses to write mandatory-label SACLs (ERROR_ACCESS_DENIED); real Windows only
        if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let sid = workspace_write_sid(d.path());
        win::grant_write(d.path(), &sid).unwrap();
        win::grant_write(d.path(), &sid).unwrap();
        let _ = win::probe();
    }

    #[test]
    fn runner_refuses_bad_args() {
        assert_eq!(runner_main(&["--mode".into()]), RUNNER_FAILURE_EXIT);
    }
}
