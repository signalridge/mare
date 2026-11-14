//! Based on Codex codex-rs/windows-sandbox-rs/src/{token,process,acl}.rs@5548c95d66e29aeb994a982db8a378d9453694b0; modified for mare.
//! Also adapts bin/command_runner/win.rs capability NUL grants at the same commit; modified for mare UTF-16 IPC and console inheritance.
//! OpenAI Codex — Copyright 2025 OpenAI. Apache-2.0; see licenses/Codex-Apache-2.0.txt.
//! Default tier, Win32 side: restricted token, ACL grants, the runner and its ConPTY.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSidToSidW, DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
    SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, ACL_REVISION, AddMandatoryAce, AdjustTokenPrivileges, CONTAINER_INHERIT_ACE, CopySid, CreateRestrictedToken,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, EqualSid, GetLengthSid, GetTokenInformation,
    InitializeAcl, LABEL_SECURITY_INFORMATION, LUA_TOKEN, LookupPrivilegeValueW, SECURITY_MAX_SID_SIZE,
    SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE,
    TOKEN_LINKED_TOKEN, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenDefaultDacl,
    TokenGroups, TokenIntegrityLevel, TokenLinkedToken, TokenUser, WELL_KNOWN_SID_TYPE, WRITE_RESTRICTED,
    WinLowLabelSid, WinWorldSid,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentProcess, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcess, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::desktop::LaunchDesktop;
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

pub(super) fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

pub(super) fn last(what: &str) -> String {
    format!("{what} failed: {}", std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
}

pub fn pid_alive(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // a process we may not open (another user's, protected) exists all the same
            return GetLastError() == 5; // ERROR_ACCESS_DENIED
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
pub(super) struct BufSid(Vec<u8>);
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
    pub(super) fn ptr(&self) -> *mut c_void {
        self.0.as_ptr() as *mut c_void
    }
}

/// The string form of a SID (`S-1-…`, for SDDL).
pub(super) fn sid_string(sid: *mut c_void) -> Result<String, String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    unsafe {
        let mut s: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut s) == 0 {
            return Err(last("ConvertSidToStringSidW"));
        }
        let n = (0..).take_while(|&i| *s.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s as HLOCAL);
        Ok(out)
    }
}

/// The user SID and the logon SID of this process's token (the confined token keeps both).
pub(super) fn current_sids() -> Result<(BufSid, BufSid), String> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(last("OpenProcessToken"));
        }
        let sids = user_sid(token).and_then(|u| Ok((u, logon_sid(token)?)));
        CloseHandle(token);
        sids
    }
}

/// The desktop owner lives until the confined process exits, in both pipe and PTY modes.
fn launch_desktop(account: Option<&str>) -> Result<(Option<LaunchDesktop>, Vec<u16>), String> {
    let (user, logon) = current_sids()?;
    let d = if account.is_some() {
        LaunchDesktop::enhanced(logon.ptr())?
    } else {
        LaunchDesktop::private(user.ptr(), logon.ptr())?
    };
    let name = d.startup_name();
    Ok((Some(d), name))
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
                && has_exact(dacl, ACCESS_DENIED_ACE_TYPE, CONTAINER_INHERIT_ACE as u8, FILE_DELETE_CHILD, world.ptr())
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
        if let Ok(sid) = scan_logon_sid(token) {
            return Ok(sid);
        }
        let mut linked: TOKEN_LINKED_TOKEN = std::mem::zeroed();
        let mut needed = 0;
        if GetTokenInformation(
            token,
            TokenLinkedToken,
            (&mut linked as *mut TOKEN_LINKED_TOKEN).cast(),
            std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut needed,
        ) != 0
            && !linked.LinkedToken.is_null()
        {
            let sid = scan_logon_sid(linked.LinkedToken);
            CloseHandle(linked.LinkedToken);
            return sid;
        }
        Err("no logon SID on the current or linked token".into())
    }
}

unsafe fn scan_logon_sid(token: HANDLE) -> Result<BufSid, String> {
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

/// The user SID of `token` (copied out of TOKEN_USER; Codex `get_user_sid_bytes`).
unsafe fn user_sid(token: HANDLE) -> Result<BufSid, String> {
    unsafe {
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return Err(last("GetTokenInformation(TokenUser) size"));
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), needed, &mut needed) == 0 {
            return Err(last("GetTokenInformation(TokenUser)"));
        }
        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let len = GetLengthSid(sid);
        let mut out = vec![0u8; len as usize];
        if CopySid(len, out.as_mut_ptr().cast(), sid) == 0 {
            return Err(last("CopySid(user)"));
        }
        Ok(BufSid(out))
    }
}

/// The token user when it is the sandbox account `expected` (enhanced tier): checked, so a
/// runner started as the real user by mistake fails closed instead of restricting to the real
/// user's SID.
unsafe fn account_sid(token: HANDLE, expected: &str) -> Result<BufSid, String> {
    unsafe {
        let want = LocalSid::parse(expected)?;
        let user = user_sid(token)?;
        if EqualSid(user.ptr(), want.0) == 0 {
            return Err(format!(
                "the inner runner is not running as the sandbox account {expected}; refusing to add its SID"
            ));
        }
        Ok(user)
    }
}

/// A default DACL granting the given SIDs full access to objects the confined process creates
/// (pipes, events): without it PowerShell pipelines fail with ACCESS_DENIED (Codex token.rs).
unsafe fn set_default_dacl(token: HANDLE, sids: &[*mut c_void]) -> Result<(), String> {
    unsafe {
        let entries: Vec<EXPLICIT_ACCESS_W> = sids.iter().map(|s| explicit(*s, GRANT_ACCESS, GENERIC_ALL, 0)).collect();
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

// Adapted from Codex token.rs:319-347; preserve its privilege adjustment order.
unsafe fn enable_single_privilege(h_token: HANDLE, name: &str) -> Result<(), String> {
    unsafe {
        let mut luid = std::mem::zeroed();
        let ok = LookupPrivilegeValueW(std::ptr::null(), wide(name).as_ptr(), &mut luid);
        if ok == 0 {
            return Err(format!("LookupPrivilegeValueW failed: {}", GetLastError()));
        }
        let mut tp: TOKEN_PRIVILEGES = std::mem::zeroed();
        tp.PrivilegeCount = 1;
        tp.Privileges[0].Luid = luid;
        tp.Privileges[0].Attributes = 0x00000002; // SE_PRIVILEGE_ENABLED
        let ok2 = AdjustTokenPrivileges(h_token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut());
        if ok2 == 0 {
            return Err(format!("AdjustTokenPrivileges failed: {}", GetLastError()));
        }
        let err = GetLastError();
        if err != 0 {
            return Err(format!("AdjustTokenPrivileges error {err}"));
        }
        Ok(())
    }
}

/// Build the confined token: write-restricted to logon + Everyone + `caps` (+ the sandbox
/// account's own SID in the enhanced tier, see [`RunnerArgs::account`]), Low integrity.
unsafe fn restricted_token(caps: &[LocalSid], account: Option<&str>) -> Result<HANDLE, String> {
    if account.is_some() && caps.is_empty() {
        return Err("enhanced sandbox requires capability SIDs".into());
    }
    unsafe {
        let mut base: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY
                | TOKEN_DUPLICATE
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_PRIVILEGES
                | TOKEN_ADJUST_SESSIONID,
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
        let user = match account.map(|a| account_sid(base, a)).transpose() {
            Ok(u) => u,
            Err(e) => {
                CloseHandle(base);
                return Err(e);
            }
        };
        let world = BufSid::well_known(WinWorldSid)?;
        let low = BufSid::well_known(WinLowLabelSid)?;
        let mut restrict: Vec<SID_AND_ATTRIBUTES> =
            caps.iter().map(|c| SID_AND_ATTRIBUTES { Sid: c.0, Attributes: 0 }).collect();
        // an identity, not a capability: kept out of the default DACL below (Codex)
        if let Some(u) = &user {
            restrict.push(SID_AND_ATTRIBUTES { Sid: u.ptr(), Attributes: 0 });
        }
        restrict.push(SID_AND_ATTRIBUTES { Sid: logon.ptr(), Attributes: 0 });
        restrict.push(SID_AND_ATTRIBUTES { Sid: world.ptr(), Attributes: 0 });
        let mut token: HANDLE = std::ptr::null_mut();
        let ok = CreateRestrictedToken(
            base,
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED | if account.is_some() { LUA_TOKEN } else { 0 },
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
        if account.is_some() {
            if let Err(error) = enable_single_privilege(token, "SeChangeNotifyPrivilege") {
                return fail(error);
            }
            return Ok(token);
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

/// Codex acl.rs::allow_null_device: best-effort access to the null device for
/// capability-restricted processes that open NUL for redirection. Preserve its
/// existing DACL and grant only the selected capability SIDs, without inheritance.
fn allow_null_device(caps: &[LocalSid]) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT, SET_ACCESS, SetSecurityInfo};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    if caps.is_empty() {
        return;
    }
    unsafe {
        // READ_CONTROL | WRITE_DAC; no broad file access or ambient SID grants.
        let handle = CreateFileW(
            wide(r"\\.\NUL").as_ptr(),
            0x0002_0000 | 0x0004_0000,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return;
        }
        let handle = OwnedHandle::from_raw_handle(handle);
        let mut sd = std::ptr::null_mut();
        let mut dacl = std::ptr::null_mut();
        let code = GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if code == 0 {
            let entries: Vec<_> = caps
                .iter()
                .map(|cap| {
                    explicit(cap.0, SET_ACCESS, FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE, 0)
                })
                .collect();
            let mut updated = std::ptr::null_mut();
            if SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), dacl, &mut updated) == 0 {
                let _ = SetSecurityInfo(
                    handle.as_raw_handle(),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    updated,
                    std::ptr::null_mut(),
                );
            }
            if !updated.is_null() {
                LocalFree(updated.cast());
            }
        }
        if !sd.is_null() {
            LocalFree(sd);
        }
    }
}

/// Serialize the runner environment as UTF-16, preserving non-ASCII values and
/// private TEMP/proxy settings. CreateProcessAsUserW requires the Unicode flag.
fn environment_block(entries: &[(Vec<u16>, Vec<u16>)]) -> Vec<u16> {
    let mut entries: Vec<_> = entries.iter().collect();
    entries.sort_by_cached_key(|(key, _)| String::from_utf16_lossy(key).to_uppercase());
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend_from_slice(key);
        block.push(b'=' as u16);
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Owns the attribute storage through process creation. Missing or unusable stdio is
/// fatal: TRUE inheritance must always be paired with an explicit handle allowlist.
struct PipeStdio {
    storage: Vec<usize>,
    _inherited: Vec<HANDLE>,
}

impl PipeStdio {
    fn prepare(si: &mut STARTUPINFOEXW, stdio: [HANDLE; 3]) -> Result<Self, String> {
        if stdio.iter().any(|h| h.is_null() || *h == INVALID_HANDLE_VALUE) {
            return Err("pipe launch requires valid stdin, stdout, and stderr handles".into());
        }
        unsafe {
            for h in stdio {
                if SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                    return Err(last("SetHandleInformation(stdio)"));
                }
            }
            si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = stdio[0];
            si.StartupInfo.hStdOutput = stdio[1];
            si.StartupInfo.hStdError = stdio[2];
            let mut attribute_bytes = 0usize;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attribute_bytes);
            let mut attribute_storage = vec![0usize; attribute_bytes.div_ceil(std::mem::size_of::<usize>())];
            let attributes = attribute_storage.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(attributes, 1, 0, &mut attribute_bytes) == 0 {
                return Err(last("InitializeProcThreadAttributeList(stdio)"));
            }
            let mut inherited = stdio.to_vec();
            inherited.sort_unstable();
            inherited.dedup();
            if UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherited.as_mut_ptr().cast(),
                inherited.len() * std::mem::size_of::<HANDLE>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ) == 0
            {
                let error = last("UpdateProcThreadAttribute(HANDLE_LIST)");
                DeleteProcThreadAttributeList(attributes);
                return Err(error);
            }
            si.lpAttributeList = attributes;
            Ok(Self { storage: attribute_storage, _inherited: inherited })
        }
    }
}

impl Drop for PipeStdio {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.storage.as_mut_ptr().cast()) };
    }
}

/// The runner: start `a.argv` under the confined token on this process's stdio, wait, return
/// its exit code. With `--pty` the command gets a ConPTY instead ([`run_pty`]).
pub fn run(a: &RunnerArgs) -> Result<i32, String> {
    let environment: Vec<_> =
        std::env::vars_os().map(|(key, value)| (key.encode_wide().collect(), value.encode_wide().collect())).collect();
    run_with_env(a, &environment)
}

/// Launch with the IPC request's exact UTF-16 environment, including hidden drive
/// entries and unpaired surrogates. No process-global environment changes are needed.
pub(super) fn run_with_env(a: &RunnerArgs, env: &[(Vec<u16>, Vec<u16>)]) -> Result<i32, String> {
    run_with_env_ready(a, env, &mut || Ok(()))
}

pub(super) fn run_with_env_ready(
    a: &RunnerArgs,
    env: &[(Vec<u16>, Vec<u16>)],
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<i32, String> {
    if env.iter().any(|(key, value)| key.is_empty() || key.contains(&0) || value.contains(&0)) {
        return Err("sandbox environment contains an empty key or embedded NUL".into());
    }
    let caps: Vec<LocalSid> = a.sids.iter().map(|s| LocalSid::parse(s)).collect::<Result<_, _>>()?;
    allow_null_device(&caps);
    let environment = environment_block(env);
    if let Some(size) = a.pty {
        return run_pty(a, &caps, size, &environment, ready);
    }
    unsafe {
        // Ctrl+C belongs to the confined child; the runner stays to mirror its exit code
        SetConsoleCtrlHandler(None, 1);
        let token = restricted_token(&caps, a.account.as_deref())?;
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // PowerShell fails with STATUS_DLL_INIT_FAILED under a restricted token unless the
        // desktop is named explicitly (Codex process.rs)
        // a desktop the confined token may use: without one, user32 fails to initialise and
        // the command dies with STATUS_DLL_INIT_FAILED (PowerShell; every such command over SSH,
        // where the runner's window station is not WinSta0)
        let (_desktop, mut desktop) = match launch_desktop(a.account.as_deref()) {
            Ok(desktop) => desktop,
            Err(error) => {
                CloseHandle(token);
                return Err(error);
            }
        };
        si.StartupInfo.lpDesktop = desktop.as_mut_ptr();
        let stdio = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|k| GetStdHandle(k));
        let pipe_stdio = match PipeStdio::prepare(&mut si, stdio) {
            Ok(stdio) => stdio,
            Err(error) => {
                CloseHandle(token);
                return Err(error);
            }
        };
        let mut cmdline = wide(argv_to_command_line(&a.argv));
        let cwd = wide(&a.cwd);
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        // Match Codex ConsoleMode::Inherit for ordinary pipe launches.
        let ok = CreateProcessAsUserW(
            token,
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        );
        let launch_error =
            (ok == 0).then(|| last(&format!("starting {:?} confined (CreateProcessAsUserW)", a.argv[0])));
        drop(pipe_stdio);
        CloseHandle(token);
        if let Some(error) = launch_error {
            return Err(error);
        }
        if let Err(error) = ready() {
            windows_sys::Win32::System::Threading::TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return Err(error);
        }
        CloseHandle(pi.hThread);
        WaitForSingleObject(pi.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(pi.hProcess, &mut code);
        CloseHandle(pi.hProcess);
        Ok(code as i32)
    }
}

/// PTY mode (SPEC §2.2, after Codex `conpty/mod.rs` + `stdio_bridge.rs`): the confined
/// command can't attach to a console mare owns, so the runner creates the ConPTY, starts the
/// command on it under the confined token, and bridges it over its own stdio — framed input
/// and resizes in ([`crate::ptybridge`]), the terminal's raw output out.
fn run_pty(
    a: &RunnerArgs,
    caps: &[LocalSid],
    (cols, rows): (u16, u16),
    environment: &[u16],
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<i32, String> {
    use std::io::{Read, Write};
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };
    // winbase.h ProcThreadAttributeValue(22, FALSE, TRUE, FALSE)
    const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
    let coord = |c: u16, r: u16| COORD { X: c.min(i16::MAX as u16) as i16, Y: r.min(i16::MAX as u16) as i16 };
    unsafe {
        SetConsoleCtrlHandler(None, 1);
        // pipes: (pty input: we write, ConPTY reads) and (pty output: ConPTY writes, we read)
        let (mut in_rd, mut in_wr, mut out_rd, mut out_wr): (HANDLE, HANDLE, HANDLE, HANDLE) =
            (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        if CreatePipe(&mut in_rd, &mut in_wr, std::ptr::null(), 0) == 0 {
            return Err(last("CreatePipe (pty input)"));
        }
        if CreatePipe(&mut out_rd, &mut out_wr, std::ptr::null(), 0) == 0 {
            CloseHandle(in_rd);
            CloseHandle(in_wr);
            return Err(last("CreatePipe (pty output)"));
        }
        let mut hpc: HPCON = std::mem::zeroed();
        let hr = CreatePseudoConsole(coord(cols, rows), in_rd, out_wr, 0, &mut hpc);
        // the ConPTY holds its own references now
        CloseHandle(in_rd);
        CloseHandle(out_wr);
        if hr < 0 {
            CloseHandle(in_wr);
            CloseHandle(out_rd);
            return Err(format!("CreatePseudoConsole failed: HRESULT {hr:#x}"));
        }
        let close_all = |hpc: HPCON| {
            ClosePseudoConsole(hpc);
        };
        // attribute list carrying the pseudoconsole
        let mut size = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut attr_buf = vec![0u8; size];
        let attrs = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) == 0 {
            close_all(hpc);
            CloseHandle(in_wr);
            CloseHandle(out_rd);
            return Err(last("InitializeProcThreadAttributeList"));
        }
        if UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            hpc as *const c_void,
            std::mem::size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) == 0
        {
            DeleteProcThreadAttributeList(attrs);
            close_all(hpc);
            CloseHandle(in_wr);
            CloseHandle(out_rd);
            return Err(last("UpdateProcThreadAttribute(PSEUDOCONSOLE)"));
        }
        let token = match restricted_token(caps, a.account.as_deref()) {
            Ok(t) => t,
            Err(e) => {
                DeleteProcThreadAttributeList(attrs);
                close_all(hpc);
                CloseHandle(in_wr);
                CloseHandle(out_rd);
                return Err(e);
            }
        };
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        let (_desktop, mut desktop) = match launch_desktop(a.account.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                CloseHandle(token);
                DeleteProcThreadAttributeList(attrs);
                close_all(hpc);
                CloseHandle(in_wr);
                CloseHandle(out_rd);
                return Err(e);
            }
        };
        si.StartupInfo.lpDesktop = desktop.as_mut_ptr();
        // no inherited stdio: the console is the pseudoconsole (Codex)
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si.lpAttributeList = attrs;
        let mut cmdline = wide(argv_to_command_line(&a.argv));
        let cwd = wide(&a.cwd);
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessAsUserW(
            token,
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        );
        let launch_error =
            (ok == 0).then(|| last(&format!("starting {:?} confined on a ConPTY (CreateProcessAsUserW)", a.argv[0])));
        CloseHandle(token);
        DeleteProcThreadAttributeList(attrs);
        if let Some(e) = launch_error {
            close_all(hpc);
            CloseHandle(in_wr);
            CloseHandle(out_rd);
            return Err(e);
        }
        if let Err(error) = ready() {
            windows_sys::Win32::System::Threading::TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            close_all(hpc);
            CloseHandle(in_wr);
            CloseHandle(out_rd);
            return Err(error);
        }
        CloseHandle(pi.hThread);

        // bridge: terminal output → our stdout
        let out_pipe = std::fs::File::from_raw_handle(out_rd as _);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut out_pipe = out_pipe;
            let mut stdout = std::io::stdout();
            let mut buf = [0u8; 8192];
            loop {
                match out_pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = done_tx.send(());
        });
        // bridge: framed stdin → terminal input / resizes (the HPCON crosses as an integer)
        let in_pipe = std::fs::File::from_raw_handle(in_wr as _);
        let hpc_bits: usize = std::mem::transmute_copy(&hpc);
        std::thread::spawn(move || {
            let mut in_pipe = in_pipe;
            let mut dec = crate::ptybridge::Decoder::default();
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 8192];
            loop {
                let n = match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let Ok(frames) = dec.push(&buf[..n]) else { break };
                for f in frames {
                    match f {
                        crate::ptybridge::Frame::Data(d) => {
                            if in_pipe.write_all(&d).is_err() {
                                return;
                            }
                        }
                        crate::ptybridge::Frame::Resize(c, r) => {
                            let h: HPCON = std::mem::transmute_copy(&hpc_bits);
                            ResizePseudoConsole(h, coord(c, r));
                        }
                    }
                }
            }
            // stdin closed: the terminal's input closes with it (dropping in_pipe)
        });

        WaitForSingleObject(pi.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(pi.hProcess, &mut code);
        CloseHandle(pi.hProcess);
        // closing the pseudoconsole ends its output stream; let the tail drain (bounded)
        close_all(hpc);
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(5));
        Ok(code as i32)
    }
}

#[cfg(test)]
mod enhanced_token_tests {
    use super::*;
    use windows_sys::Win32::Security::{TOKEN_GROUPS, TokenRestrictedSids};

    #[test]
    fn enhanced_token_restricts_to_capability_account_login_and_everyone() {
        if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
            return;
        }
        let (user, logon) = current_sids().unwrap();
        let caps = [LocalSid::parse("S-1-4-918271-123456").unwrap()];
        let account = sid_string(user.ptr()).unwrap();
        unsafe {
            let token = restricted_token(&caps, Some(&account)).unwrap();
            let mut needed = 0;
            GetTokenInformation(token, TokenRestrictedSids, std::ptr::null_mut(), 0, &mut needed);
            let mut storage = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
            assert_ne!(
                GetTokenInformation(token, TokenRestrictedSids, storage.as_mut_ptr().cast(), needed, &mut needed),
                0
            );
            let groups = &*storage.as_ptr().cast::<TOKEN_GROUPS>();
            assert_eq!(groups.GroupCount, 4);
            let groups = std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize);
            let world = BufSid::well_known(WinWorldSid).unwrap();
            for (actual, expected) in groups.iter().zip([caps[0].0, user.ptr(), logon.ptr(), world.ptr()]) {
                assert_ne!(EqualSid(actual.Sid, expected), 0);
            }
            CloseHandle(token);
        }
    }
}

#[cfg(test)]
mod pipe_handle_tests {
    use super::*;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::GetHandleInformation;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{CreateEventW, CreateProcessW};

    fn pipe() -> (OwnedHandle, OwnedHandle) {
        unsafe {
            let mut read = std::ptr::null_mut();
            let mut write = std::ptr::null_mut();
            assert_ne!(CreatePipe(&mut read, &mut write, std::ptr::null(), 0), 0);
            (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write))
        }
    }

    #[test]
    fn null_device_grants_only_noninheritable_capability_aces() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let caps = [LocalSid::parse("S-1-4-918271-123457").unwrap(), LocalSid::parse("S-1-4-918271-123458").unwrap()];
        allow_null_device(&caps);
        allow_null_device(&caps); // SET_ACCESS remains idempotent.
        unsafe {
            let handle = CreateFileW(
                wide(r"\\.\NUL").as_ptr(),
                0x0002_0000,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            );
            assert!(!handle.is_null() && handle != INVALID_HANDLE_VALUE, "{}", last("open NUL ACL"));
            let handle = OwnedHandle::from_raw_handle(handle);
            let mut dacl = std::ptr::null_mut();
            let mut sd = std::ptr::null_mut();
            assert_eq!(
                GetSecurityInfo(
                    handle.as_raw_handle(),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut dacl,
                    std::ptr::null_mut(),
                    &mut sd,
                ),
                0
            );
            let grants = caps.iter().all(|cap| {
                has_exact(
                    dacl,
                    ACCESS_ALLOWED_ACE_TYPE,
                    0,
                    FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE,
                    cap.0,
                )
            });
            LocalFree(sd);
            assert!(grants, "NUL must grant every capability read/write/execute without inheritance");
        }
    }

    #[test]
    fn unicode_environment_is_sorted_and_double_terminated() {
        let entries = [
            ("z_key".encode_utf16().collect(), "日本語 🦀".encode_utf16().collect()),
            ("A_key".encode_utf16().collect(), "c:\\私用\\作業".encode_utf16().collect()),
        ];
        let block = environment_block(&entries);
        assert_eq!(String::from_utf16(&block).unwrap(), "A_key=c:\\私用\\作業\0z_key=日本語 🦀\0\0");
        assert_eq!(environment_block(&[]), [0, 0]);
    }

    #[test]
    fn unicode_environment_preserves_hidden_drive_and_unpaired_surrogates() {
        let entries = [
            ("=C:".encode_utf16().collect(), "C:\\作業".encode_utf16().collect()),
            ("ODD".encode_utf16().collect(), vec![0xD800]),
        ];
        let mut expected: Vec<u16> = "=C:=C:\\作業\0ODD=".encode_utf16().collect();
        expected.extend([0xD800, 0, 0]);
        assert_eq!(environment_block(&entries), expected);
    }

    #[test]
    fn pipe_stdio_rejects_missing_and_unusable_handles() {
        use std::os::windows::io::AsRawHandle;
        let (read, write) = pipe();
        let valid = [read.as_raw_handle(), write.as_raw_handle(), write.as_raw_handle()];
        for index in 0..3 {
            for invalid in [std::ptr::null_mut(), INVALID_HANDLE_VALUE] {
                let mut stdio = valid;
                stdio[index] = invalid;
                let mut si = unsafe { std::mem::zeroed() };
                assert!(PipeStdio::prepare(&mut si, stdio).is_err());
            }
        }
        // A non-null value can still be unusable. The kernel must reject it too.
        let mut si = unsafe { std::mem::zeroed() };
        assert!(PipeStdio::prepare(&mut si, [std::ptr::dangling_mut::<c_void>(), valid[1], valid[2]]).is_err());
    }

    #[test]
    fn pipe_stdio_inherits_only_selected_handles() {
        use std::os::windows::io::AsRawHandle;
        let (stdin, _stdin_writer) = pipe();
        let (_stdout_reader, stdout) = pipe();
        let (_stderr_reader, stderr) = pipe();
        let event_name = format!("Local\\mare-pipe-inheritance-{}", std::process::id());
        let sentinel = unsafe {
            let handle = CreateEventW(std::ptr::null(), 1, 0, wide(&event_name).as_ptr());
            assert!(!handle.is_null());
            OwnedHandle::from_raw_handle(handle)
        };
        let sentinel = sentinel.as_raw_handle();
        unsafe {
            assert_ne!(SetHandleInformation(sentinel, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT), 0);
            let mut flags = 0;
            assert_ne!(GetHandleInformation(sentinel, &mut flags), 0);
            assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
        }
        // Exercise separate stderr and the common merged-output duplicate handle.
        for stderr in [stderr.as_raw_handle(), stdout.as_raw_handle()] {
            let stdio = [stdin.as_raw_handle(), stdout.as_raw_handle(), stderr];
            let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
            si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            let _attributes = PipeStdio::prepare(&mut si, stdio).unwrap();
            // Compare kernel object identity: PowerShell can reuse the absent sentinel's
            // numeric handle slot during startup. A different object is not inheritance.
            let script = format!(
                r#"if($env:MARE_PIPE_UNICODE -ne '日本語 🦀') {{ exit 44 }}; Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class Native {{ [DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int n); [DllImport("kernel32.dll", SetLastError=true)] public static extern bool GetHandleInformation(IntPtr h, out uint f); [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr OpenEventW(uint a, bool inherit, string name); [DllImport("kernel32.dll")] public static extern bool CompareObjectHandles(IntPtr a, IntPtr b); }}'; $expected=@({},{},{}); $kinds=@(-10,-11,-12); for($i=0;$i -lt 3;$i++) {{ $h=[Native]::GetStdHandle($kinds[$i]); $flags=0; if($h.ToInt64() -ne $expected[$i] -or ![Native]::GetHandleInformation($h,[ref]$flags)) {{ exit 41 }} }}; $event=[Native]::OpenEventW(0x100000,$false,'{}'); if($event -eq [IntPtr]::Zero) {{ exit 43 }}; if([Native]::CompareObjectHandles([IntPtr]{},$event)) {{ exit 42 }}; exit 0"#,
                stdio[0] as usize, stdio[1] as usize, stdio[2] as usize, event_name, sentinel as usize,
            );
            let argv =
                vec!["powershell.exe".into(), "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script];
            let mut command = wide(argv_to_command_line(&argv));
            let mut entries: Vec<_> = std::env::vars_os().filter(|(key, _)| key != "MARE_PIPE_UNICODE").collect();
            entries.push(("MARE_PIPE_UNICODE".into(), "日本語 🦀".into()));
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(key, value)| (key.encode_wide().collect(), value.encode_wide().collect()))
                .collect();
            let environment = environment_block(&entries);
            let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            unsafe {
                assert_ne!(
                    CreateProcessW(
                        std::ptr::null(),
                        command.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                        environment.as_ptr().cast(),
                        std::ptr::null(),
                        &si.StartupInfo,
                        &mut pi,
                    ),
                    0,
                    "{}",
                    last("CreateProcessW(pipe inheritance regression)")
                );
                let process = OwnedHandle::from_raw_handle(pi.hProcess);
                let _thread = OwnedHandle::from_raw_handle(pi.hThread);
                assert_eq!(WaitForSingleObject(process.as_raw_handle(), 30_000), 0);
                let mut code = 1;
                assert_ne!(GetExitCodeProcess(process.as_raw_handle(), &mut code), 0);
                assert_eq!(code, 0, "child stdio/sentinel handle check failed");
            }
        }
    }
}
