//! Win32 side of the enhanced tier: accounts, DPAPI, ACLs, WFP, run-as-account, self-test.
//! Ported from Codex `windows-sandbox-rs` (Apache-2.0) — see THIRD_PARTY_NOTICES.md.

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use base64::Engine as _;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation,
};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_INFO_1, LOCALGROUP_MEMBERS_INFO_3, NERR_Success, NetLocalGroupAdd, NetLocalGroupAddMembers,
    NetLocalGroupDel, NetUserAdd, NetUserDel, NetUserSetInfo, UF_DONT_EXPIRE_PASSWD, UF_SCRIPT, USER_INFO_1,
    USER_INFO_1003, USER_PRIV_USER,
};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::{
    FWP_ACTION_BLOCK, FWP_ACTION_PERMIT, FWP_ACTRL_MATCH_FILTER, FWP_BYTE_ARRAY16, FWP_BYTE_ARRAY16_TYPE,
    FWP_BYTE_BLOB, FWP_CONDITION_VALUE0, FWP_CONDITION_VALUE0_0, FWP_EMPTY, FWP_MATCH_EQUAL, FWP_MATCH_RANGE,
    FWP_RANGE_TYPE, FWP_RANGE0, FWP_SECURITY_DESCRIPTOR_TYPE, FWP_UINT8, FWP_UINT16, FWP_UINT32, FWP_VALUE0,
    FWP_VALUE0_0, FWPM_ACTION0, FWPM_ACTION0_0, FWPM_CONDITION_ALE_USER_ID, FWPM_CONDITION_IP_REMOTE_ADDRESS,
    FWPM_CONDITION_IP_REMOTE_PORT, FWPM_DISPLAY_DATA0, FWPM_FILTER_CONDITION0, FWPM_FILTER_FLAG_PERSISTENT,
    FWPM_FILTER0, FWPM_FILTER0_0, FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_CONNECT_V6,
    FWPM_PROVIDER_FLAG_PERSISTENT, FWPM_PROVIDER0, FWPM_SESSION0, FWPM_SUBLAYER_FLAG_PERSISTENT, FWPM_SUBLAYER0,
    FwpmEngineClose0, FwpmEngineOpen0, FwpmFilterAdd0, FwpmFilterDeleteByKey0, FwpmProviderAdd0,
    FwpmProviderDeleteByKey0, FwpmSubLayerAdd0, FwpmSubLayerDeleteByKey0, FwpmTransactionAbort0, FwpmTransactionBegin0,
    FwpmTransactionCommit0,
};
use windows_sys::Win32::Security::Authorization::{
    BuildExplicitAccessWithNameW, BuildSecurityDescriptorW, ConvertSidToStringSidW, ConvertStringSidToSidW,
    DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS,
    SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, GetTokenInformation, LookupAccountNameW,
    NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED, SID_NAME_USE,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Rpc::RPC_C_AUTHN_DEFAULT;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessWithLogonW, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::core::GUID;

use super::{
    Account, GROUP, PROXY_PORT_RANGE, SELFTEST_ARG, SETUP_VERSION, SelfTest, SelfTester, SetupState, USER_OFFLINE,
    USER_ONLINE, sandbox_dir, sha256_file,
};
use crate::winsandbox::{RunnerArgs, argv_to_command_line, quote_windows_arg};

const FILE_GENERIC_READ: u32 = 0x0012_0089;
const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;
const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
const DELETE: u32 = 0x0001_0000;
const READ_MASK: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const MODIFY_MASK: u32 = READ_MASK | FILE_GENERIC_WRITE | DELETE;
const LOGON_WITH_PROFILE: u32 = 0x0000_0001;
const ERROR_ALIAS_EXISTS: u32 = 1379;
const NERR_GROUP_EXISTS: u32 = 2223;
const FWP_E_ALREADY_EXISTS: u32 = 0x8032_0009;
const FWP_E_NOT_FOUND: u32 = 0x8032_0008;
const FWP_E_FILTER_NOT_FOUND: u32 = 0x8032_0003;
const FWP_E_PROVIDER_NOT_FOUND: u32 = 0x8032_0005;
const FWP_E_SUBLAYER_NOT_FOUND: u32 = 0x8032_0007;
const FWP_E_IN_USE: u32 = 0x8032_000A;

// mare-owned persistent WFP identities (never regenerate: old objects would be orphaned)
const PROVIDER_KEY: GUID = GUID::from_u128(0x6d1b_7c4e_2a3f_4e8b_9c51_0a7e_3d2f_6b11);
const SUBLAYER_KEY: GUID = GUID::from_u128(0x4f2e_8a90_5b17_4c6d_8e3a_1f9b_7c05_d222);
const FILTERS: [(GUID, &str); 4] = [
    (GUID::from_u128(0x0b7e_44d1_6f2a_4b3c_9a8e_5d1c_2e7f_a301), "mare-sbx block connect v4"),
    (GUID::from_u128(0x1c8f_55e2_7a3b_4c4d_8b9f_6e2d_3f80_b402), "mare-sbx block connect v6"),
    (GUID::from_u128(0x2d90_66f3_8b4c_4d5e_9ca0_7f3e_4091_c503), "mare-sbx permit loopback proxy v4"),
    (GUID::from_u128(0x3ea1_7704_9c5d_4e6f_8db1_8040_51a2_d604), "mare-sbx permit loopback proxy v6"),
];

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn last(what: &str) -> String {
    format!("{what} failed: {}", std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
}

// ---- DPAPI (machine scope: the elevated setup and the unelevated runner both decrypt) --------

fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
    let flags = CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE;
    let ok = unsafe {
        if protect {
            CryptProtectData(&input, null(), null(), null_mut(), null_mut(), flags, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), null(), null_mut(), null_mut(), flags, &mut out)
        }
    };
    if ok == 0 {
        return Err(last(if protect { "CryptProtectData" } else { "CryptUnprotectData" }));
    }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe { LocalFree(out.pbData as HLOCAL) };
    Ok(v)
}

fn seal_password(pw: &str) -> Result<String, String> {
    Ok(base64::engine::general_purpose::STANDARD.encode(dpapi(pw.as_bytes(), true)?))
}

fn open_password(blob: &str) -> Result<String, String> {
    let raw = base64::engine::general_purpose::STANDARD.decode(blob).map_err(|e| format!("password blob: {e}"))?;
    String::from_utf8(dpapi(&raw, false)?).map_err(|_| "password is not UTF-8".into())
}

fn random_password() -> String {
    // 32 chars over a set that satisfies complexity rules (upper, lower, digit, symbol)
    const SETS: [&[u8]; 4] = [b"ABCDEFGHJKLMNPQRSTUVWXYZ", b"abcdefghijkmnopqrstuvwxyz", b"23456789", b"!#%+-=?@^_"];
    let mut buf = [0u8; 32];
    rand::fill(&mut buf[..]);
    buf.iter()
        .enumerate()
        .map(|(i, b)| {
            let set = SETS[i % 4];
            set[*b as usize % set.len()] as char
        })
        .collect()
}

// ---- accounts ----------------------------------------------------------------------------------

pub fn is_elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut e: TOKEN_ELEVATION = std::mem::zeroed();
        let mut n = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut e as *mut _ as *mut c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        );
        CloseHandle(tok);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// Re-run this executable elevated (UAC prompt) with `args` and wait for it.
pub fn relaunch_elevated(args: &[String]) -> Result<i32, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let verb = wide("runas");
    let file = wide(&exe);
    let params = wide(args.iter().map(|a| quote_windows_arg(a)).collect::<Vec<_>>().join(" "));
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = file.as_ptr();
        sei.lpParameters = params.as_ptr();
        sei.nShow = 1;
        if ShellExecuteExW(&mut sei) == 0 {
            return Err(last("ShellExecuteExW(runas)"));
        }
        WaitForSingleObject(sei.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(sei.hProcess, &mut code);
        CloseHandle(sei.hProcess);
        Ok(code as i32)
    }
}

fn ensure_group() -> Result<(), String> {
    let name = wide(GROUP);
    let comment = wide("mare sandbox accounts (managed by `mare sandbox setup`)");
    let info =
        LOCALGROUP_INFO_1 { lgrpi1_name: name.as_ptr() as *mut u16, lgrpi1_comment: comment.as_ptr() as *mut u16 };
    let mut parm = 0u32;
    let rc = unsafe { NetLocalGroupAdd(null(), 1, &info as *const _ as *const u8, &mut parm) };
    if rc != NERR_Success && rc != ERROR_ALIAS_EXISTS && rc != NERR_GROUP_EXISTS {
        return Err(format!("NetLocalGroupAdd({GROUP}) failed: {rc}"));
    }
    Ok(())
}

fn add_member(group: &str, member: &str) {
    let g = wide(group);
    let m = wide(member);
    let info = LOCALGROUP_MEMBERS_INFO_3 { lgrmi3_domainandname: m.as_ptr() as *mut u16 };
    // already a member → an error code we don't care about
    unsafe { NetLocalGroupAddMembers(null(), g.as_ptr(), 3, &info as *const _ as *const u8, 1) };
}

fn ensure_user(name: &str, password: &str) -> Result<(), String> {
    let n = wide(name);
    let p = wide(password);
    let info = USER_INFO_1 {
        usri1_name: n.as_ptr() as *mut u16,
        usri1_password: p.as_ptr() as *mut u16,
        usri1_password_age: 0,
        usri1_priv: USER_PRIV_USER,
        usri1_home_dir: null_mut(),
        usri1_comment: null_mut(),
        usri1_flags: UF_SCRIPT | UF_DONT_EXPIRE_PASSWD,
        usri1_script_path: null_mut(),
    };
    let rc = unsafe { NetUserAdd(null(), 1, &info as *const _ as *const u8, null_mut()) };
    if rc != NERR_Success {
        // exists: reset the password to the new one
        let upd = USER_INFO_1003 { usri1003_password: p.as_ptr() as *mut u16 };
        let rc2 = unsafe { NetUserSetInfo(null(), n.as_ptr(), 1003, &upd as *const _ as *const u8, null_mut()) };
        if rc2 != NERR_Success {
            return Err(format!("creating account {name} failed: {rc}/{rc2}"));
        }
    }
    add_member("Users", name);
    add_member(GROUP, name);
    Ok(())
}

/// Account name → string SID.
fn account_sid(name: &str) -> Result<String, String> {
    let n = wide(name);
    let mut sid = vec![0u8; 256];
    let mut sid_len = sid.len() as u32;
    let mut dom = vec![0u16; 256];
    let mut dom_len = dom.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    unsafe {
        if LookupAccountNameW(
            null(),
            n.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            dom.as_mut_ptr(),
            &mut dom_len,
            &mut use_,
        ) == 0
        {
            return Err(last(&format!("LookupAccountNameW({name})")));
        }
        let mut s: *mut u16 = null_mut();
        if ConvertSidToStringSidW(sid.as_mut_ptr().cast(), &mut s) == 0 {
            return Err(last("ConvertSidToStringSidW"));
        }
        let mut len = 0;
        while *s.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
        LocalFree(s as HLOCAL);
        Ok(out)
    }
}

// ---- ACLs --------------------------------------------------------------------------------------

/// Apply one ACE (`mode` = GRANT/DENY/REVOKE) for `sid` on `path` (inheritable for directories).
fn set_ace(path: &Path, sid: &str, mode: i32, mask: u32) -> Result<(), String> {
    let wpath = wide(path);
    let wsid = wide(sid);
    unsafe {
        let mut psid: *mut c_void = null_mut();
        if ConvertStringSidToSidW(wsid.as_ptr(), &mut psid) == 0 {
            return Err(last(&format!("ConvertStringSidToSidW({sid})")));
        }
        let (mut dacl, mut sd): (*mut ACL, *mut c_void) = (null_mut(), null_mut());
        let rc = GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        );
        if rc != 0 {
            LocalFree(psid as HLOCAL);
            return Err(format!("GetNamedSecurityInfoW({}) failed: {rc}", path.display()));
        }
        let inherit = if path.is_dir() { SUB_CONTAINERS_AND_OBJECTS_INHERIT } else { NO_INHERITANCE };
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: mode,
            grfInheritance: inherit,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: psid.cast(),
            },
        };
        let mut new_dacl: *mut ACL = null_mut();
        let rc = SetEntriesInAclW(1, &ea, dacl, &mut new_dacl);
        LocalFree(sd as HLOCAL);
        if rc != 0 {
            LocalFree(psid as HLOCAL);
            return Err(format!("SetEntriesInAclW({}) failed: {rc}", path.display()));
        }
        let rc = SetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null(),
        );
        LocalFree(new_dacl as HLOCAL);
        LocalFree(psid as HLOCAL);
        if rc != 0 {
            return Err(format!("SetNamedSecurityInfoW({}) failed: {rc}", path.display()));
        }
    }
    Ok(())
}

/// Runtime grants for the sandbox accounts (run by the real user, who owns these paths): read on
/// `readable`, read + modify on `writable` (the capability-SID grants of the default tier still
/// gate the write-restricted token). Cached per path for the process.
pub fn grant_group(group_sid: &str, writable: &[PathBuf], readable: &[PathBuf]) -> Result<(), String> {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static DONE: Mutex<Option<HashSet<(PathBuf, bool)>>> = Mutex::new(None);
    let mut todo = vec![];
    for (p, w) in writable.iter().map(|p| (p, true)).chain(readable.iter().map(|p| (p, false))) {
        if !DONE.lock().unwrap().get_or_insert_with(HashSet::new).contains(&(p.clone(), w)) {
            todo.push((p.clone(), w));
        }
    }
    for (p, w) in todo {
        set_ace(&p, group_sid, GRANT_ACCESS, if w { MODIFY_MASK } else { READ_MASK })?;
        DONE.lock().unwrap().get_or_insert_with(HashSet::new).insert((p, w));
    }
    Ok(())
}

/// Replace the DACL of `path` with a protected one (no inherited ACEs): SYSTEM and
/// Administrators full control, Users and the sandbox group read + execute (Codex `setup_main`
/// `lock_sandbox_dir`, with a protected DACL because %ProgramData% lets Users create files in its
/// subdirectories). Children inherit it.
fn lock(path: &Path, group_sid: &str) -> Result<(), String> {
    const FULL: u32 = 0x001F_01FF;
    let inherit = if path.is_dir() { SUB_CONTAINERS_AND_OBJECTS_INHERIT } else { NO_INHERITANCE };
    let entries = [("S-1-5-18", FULL), ("S-1-5-32-544", FULL), ("S-1-5-32-545", READ_MASK), (group_sid, READ_MASK)];
    let wpath = wide(path);
    unsafe {
        let mut sids: Vec<*mut c_void> = vec![];
        let free = |sids: &[*mut c_void]| {
            for s in sids {
                LocalFree(*s as HLOCAL);
            }
        };
        let mut eas = vec![];
        for (sid, mask) in entries {
            let mut psid: *mut c_void = null_mut();
            if ConvertStringSidToSidW(wide(sid).as_ptr(), &mut psid) == 0 {
                free(&sids);
                return Err(last(&format!("ConvertStringSidToSidW({sid})")));
            }
            sids.push(psid);
            eas.push(EXPLICIT_ACCESS_W {
                grfAccessPermissions: mask,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: inherit,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: psid.cast(),
                },
            });
        }
        let mut dacl: *mut ACL = null_mut();
        let rc = SetEntriesInAclW(eas.len() as u32, eas.as_ptr(), null(), &mut dacl);
        free(&sids);
        if rc != 0 {
            return Err(format!("SetEntriesInAclW(lock {}) failed: {rc}", path.display()));
        }
        let rc = SetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        );
        LocalFree(dacl as HLOCAL);
        if rc != 0 {
            return Err(format!("locking {}: SetNamedSecurityInfoW failed: {rc}", path.display()));
        }
    }
    Ok(())
}

/// The DACL of `path` as (protected, [(ACE type, mask, SID)]) for [`super::lock_violations`].
fn dacl_entries(path: &Path) -> Result<(bool, Vec<super::Ace>), String> {
    let wpath = wide(path);
    unsafe {
        let (mut dacl, mut sd): (*mut ACL, *mut c_void) = (null_mut(), null_mut());
        let rc = GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(format!("reading the DACL of {}: GetNamedSecurityInfoW failed: {rc}", path.display()));
        }
        let (mut control, mut rev) = (0u16, 0u32);
        let protected =
            GetSecurityDescriptorControl(sd, &mut control, &mut rev) != 0 && control & SE_DACL_PROTECTED != 0;
        let mut aces = vec![];
        if dacl.is_null() {
            // a NULL DACL grants everyone everything
            aces.push((0, 0x1000_0000, "S-1-1-0 (NULL DACL)".to_string()));
        } else {
            let base = dacl as *const u8;
            let size = std::ptr::read_unaligned(base.add(2) as *const u16) as usize;
            let count = std::ptr::read_unaligned(base.add(4) as *const u16) as usize;
            let mut off = 8;
            for _ in 0..count {
                if off + 8 > size {
                    break;
                }
                let t = *base.add(off);
                let ace_size = std::ptr::read_unaligned(base.add(off + 2) as *const u16) as usize;
                if ace_size < 8 || off + ace_size > size {
                    break;
                }
                let mask = std::ptr::read_unaligned(base.add(off + 4) as *const u32);
                let sid = match t {
                    // ACCESS_ALLOWED / ACCESS_DENIED: the SID follows the mask
                    0 | 1 => {
                        let mut s: *mut u16 = null_mut();
                        if ConvertSidToStringSidW(base.add(off + 8) as *mut c_void, &mut s) == 0 {
                            "unreadable SID".to_string()
                        } else {
                            let mut len = 0;
                            while *s.add(len) != 0 {
                                len += 1;
                            }
                            let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
                            LocalFree(s as HLOCAL);
                            out
                        }
                    }
                    // object / callback allow ACEs: a layout we don't parse — treat as a writer
                    5 | 9 | 11 => format!("ACE type {t}"),
                    _ => {
                        off += ace_size;
                        continue;
                    }
                };
                let t = if matches!(t, 5 | 9 | 11) { 0 } else { t };
                aces.push((t, mask, sid));
                off += ace_size;
            }
        }
        LocalFree(sd as HLOCAL);
        Ok((protected, aces))
    }
}

/// `mare doctor` (SPEC §2.2): the sandbox directory, `bin` and the helper must not be writable by
/// anyone but SYSTEM and Administrators — the precondition for adding the sandbox account's SID to
/// the restricting SIDs. `Err` names every problem.
pub fn check_lock(state: &SetupState) -> Result<(), String> {
    let dir = sandbox_dir();
    let mut problems = vec![];
    for p in [dir.clone(), dir.join("bin"), state.helper.clone()] {
        match dacl_entries(&p) {
            Ok((protected, aces)) => {
                for v in super::lock_violations(protected, &aces) {
                    problems.push(format!("{}: {v}", p.display()));
                }
            }
            Err(e) => problems.push(e),
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
}

// ---- WFP ---------------------------------------------------------------------------------------

struct Engine(HANDLE);
impl Engine {
    fn open() -> Result<Self, String> {
        let name = wide("mare sandbox WFP");
        let mut session: FWPM_SESSION0 = unsafe { std::mem::zeroed() };
        session.displayData = FWPM_DISPLAY_DATA0 { name: name.as_ptr() as *mut u16, description: null_mut() };
        session.txnWaitTimeoutInMSec = INFINITE;
        let mut h: HANDLE = null_mut();
        check(
            unsafe { FwpmEngineOpen0(null(), RPC_C_AUTHN_DEFAULT as u32, null(), &session, &mut h) },
            "FwpmEngineOpen0",
            &[],
        )?;
        Ok(Self(h))
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { FwpmEngineClose0(self.0) };
    }
}

fn check(rc: u32, what: &str, ok: &[u32]) -> Result<(), String> {
    if rc == 0 || ok.contains(&rc) { Ok(()) } else { Err(format!("{what} failed: 0x{rc:08X}")) }
}

fn empty_blob() -> FWP_BYTE_BLOB {
    FWP_BYTE_BLOB { size: 0, data: null_mut() }
}

fn weight(w: u8) -> FWP_VALUE0 {
    FWP_VALUE0 { r#type: FWP_UINT8, Anonymous: FWP_VALUE0_0 { uint8: w } }
}

/// Install the offline account's filters: block every outbound connect (v4 + v6) for the account,
/// permit loopback to [`PROXY_PORT_RANGE`] with a higher weight. Returns the filter count.
fn install_wfp(account: &str) -> Result<u64, String> {
    let engine = Engine::open()?;
    check(unsafe { FwpmTransactionBegin0(engine.0, 0) }, "FwpmTransactionBegin0", &[])?;
    let r = (|| -> Result<u64, String> {
        let pname = wide("mare sandbox");
        let provider = FWPM_PROVIDER0 {
            providerKey: PROVIDER_KEY,
            displayData: FWPM_DISPLAY_DATA0 { name: pname.as_ptr() as *mut u16, description: null_mut() },
            flags: FWPM_PROVIDER_FLAG_PERSISTENT,
            providerData: empty_blob(),
            serviceName: null_mut(),
        };
        check(
            unsafe { FwpmProviderAdd0(engine.0, &provider, null_mut()) },
            "FwpmProviderAdd0",
            &[FWP_E_ALREADY_EXISTS],
        )?;
        let provider_key = PROVIDER_KEY;
        let sublayer = FWPM_SUBLAYER0 {
            subLayerKey: SUBLAYER_KEY,
            displayData: FWPM_DISPLAY_DATA0 { name: pname.as_ptr() as *mut u16, description: null_mut() },
            flags: FWPM_SUBLAYER_FLAG_PERSISTENT,
            providerKey: &provider_key as *const _ as *mut _,
            providerData: empty_blob(),
            weight: 0x8000,
        };
        check(
            unsafe { FwpmSubLayerAdd0(engine.0, &sublayer, null_mut()) },
            "FwpmSubLayerAdd0",
            &[FWP_E_ALREADY_EXISTS],
        )?;

        // ALE_USER_ID condition: a security descriptor granting the account FWP_ACTRL_MATCH_FILTER
        let acct = wide(account);
        let mut ea: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
        unsafe { BuildExplicitAccessWithNameW(&mut ea, acct.as_ptr(), FWP_ACTRL_MATCH_FILTER, GRANT_ACCESS, 0) };
        let mut sd: *mut c_void = null_mut();
        let mut sd_len = 0u32;
        check(
            unsafe { BuildSecurityDescriptorW(null(), null(), 1, &ea, 0, null(), null_mut(), &mut sd_len, &mut sd) },
            "BuildSecurityDescriptorW",
            &[],
        )?;
        let user_blob = FWP_BYTE_BLOB { size: sd_len, data: sd as *mut u8 };
        let user = FWPM_FILTER_CONDITION0 {
            fieldKey: FWPM_CONDITION_ALE_USER_ID,
            matchType: FWP_MATCH_EQUAL,
            conditionValue: FWP_CONDITION_VALUE0 {
                r#type: FWP_SECURITY_DESCRIPTOR_TYPE,
                Anonymous: FWP_CONDITION_VALUE0_0 { sd: &user_blob as *const _ as *mut _ },
            },
        };
        let mut range = FWP_RANGE0 {
            valueLow: FWP_VALUE0 { r#type: FWP_UINT16, Anonymous: FWP_VALUE0_0 { uint16: PROXY_PORT_RANGE.0 } },
            valueHigh: FWP_VALUE0 { r#type: FWP_UINT16, Anonymous: FWP_VALUE0_0 { uint16: PROXY_PORT_RANGE.1 } },
        };
        let ports = FWPM_FILTER_CONDITION0 {
            fieldKey: FWPM_CONDITION_IP_REMOTE_PORT,
            matchType: FWP_MATCH_RANGE,
            conditionValue: FWP_CONDITION_VALUE0 {
                r#type: FWP_RANGE_TYPE,
                Anonymous: FWP_CONDITION_VALUE0_0 { rangeValue: &mut range },
            },
        };
        let lo4 = FWPM_FILTER_CONDITION0 {
            fieldKey: FWPM_CONDITION_IP_REMOTE_ADDRESS,
            matchType: FWP_MATCH_EQUAL,
            conditionValue: FWP_CONDITION_VALUE0 {
                r#type: FWP_UINT32,
                Anonymous: FWP_CONDITION_VALUE0_0 { uint32: 0x7F00_0001 },
            },
        };
        let mut v6 = FWP_BYTE_ARRAY16 { byteArray16: [0; 16] };
        v6.byteArray16[15] = 1;
        let lo6 = FWPM_FILTER_CONDITION0 {
            fieldKey: FWPM_CONDITION_IP_REMOTE_ADDRESS,
            matchType: FWP_MATCH_EQUAL,
            conditionValue: FWP_CONDITION_VALUE0 {
                r#type: FWP_BYTE_ARRAY16_TYPE,
                Anonymous: FWP_CONDITION_VALUE0_0 { byteArray16: &mut v6 },
            },
        };
        let specs: [(usize, GUID, u32, u8, Vec<FWPM_FILTER_CONDITION0>); 4] = [
            (0, FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWP_ACTION_BLOCK, 1, vec![user]),
            (1, FWPM_LAYER_ALE_AUTH_CONNECT_V6, FWP_ACTION_BLOCK, 1, vec![user]),
            (2, FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWP_ACTION_PERMIT, 15, vec![user, lo4, ports]),
            (3, FWPM_LAYER_ALE_AUTH_CONNECT_V6, FWP_ACTION_PERMIT, 15, vec![user, lo6, ports]),
        ];
        let mut n = 0;
        for (i, layer, action, w, mut conds) in specs {
            let (key, name) = FILTERS[i];
            let wname = wide(name);
            check(
                unsafe { FwpmFilterDeleteByKey0(engine.0, &key) },
                "FwpmFilterDeleteByKey0",
                &[FWP_E_FILTER_NOT_FOUND, FWP_E_NOT_FOUND],
            )?;
            let filter = FWPM_FILTER0 {
                filterKey: key,
                displayData: FWPM_DISPLAY_DATA0 { name: wname.as_ptr() as *mut u16, description: null_mut() },
                flags: FWPM_FILTER_FLAG_PERSISTENT,
                providerKey: &provider_key as *const _ as *mut _,
                providerData: empty_blob(),
                layerKey: layer,
                subLayerKey: SUBLAYER_KEY,
                weight: weight(w),
                numFilterConditions: conds.len() as u32,
                filterCondition: conds.as_mut_ptr(),
                action: FWPM_ACTION0 { r#type: action, Anonymous: FWPM_ACTION0_0 { filterType: GUID::from_u128(0) } },
                Anonymous: FWPM_FILTER0_0 { rawContext: 0 },
                reserved: null_mut(),
                filterId: 0,
                effectiveWeight: FWP_VALUE0 { r#type: FWP_EMPTY, Anonymous: unsafe { std::mem::zeroed() } },
            };
            let mut id = 0u64;
            let rc = unsafe { FwpmFilterAdd0(engine.0, &filter, null_mut(), &mut id) };
            if let Err(e) = check(rc, &format!("FwpmFilterAdd0({name})"), &[]) {
                unsafe { LocalFree(sd as HLOCAL) };
                return Err(e);
            }
            n += 1;
        }
        unsafe { LocalFree(sd as HLOCAL) };
        Ok(n)
    })();
    match r {
        Ok(n) => {
            check(unsafe { FwpmTransactionCommit0(engine.0) }, "FwpmTransactionCommit0", &[])?;
            Ok(n)
        }
        Err(e) => {
            unsafe { FwpmTransactionAbort0(engine.0) };
            Err(e)
        }
    }
}

fn remove_wfp() -> Result<(), String> {
    let engine = Engine::open()?;
    for (key, _) in FILTERS {
        check(
            unsafe { FwpmFilterDeleteByKey0(engine.0, &key) },
            "FwpmFilterDeleteByKey0",
            &[FWP_E_FILTER_NOT_FOUND, FWP_E_NOT_FOUND],
        )?;
    }
    check(
        unsafe { FwpmSubLayerDeleteByKey0(engine.0, &SUBLAYER_KEY) },
        "FwpmSubLayerDeleteByKey0",
        &[FWP_E_SUBLAYER_NOT_FOUND, FWP_E_NOT_FOUND, FWP_E_IN_USE],
    )?;
    check(
        unsafe { FwpmProviderDeleteByKey0(engine.0, &PROVIDER_KEY) },
        "FwpmProviderDeleteByKey0",
        &[FWP_E_PROVIDER_NOT_FOUND, FWP_E_NOT_FOUND, FWP_E_IN_USE],
    )?;
    Ok(())
}

// ---- setup / remove ----------------------------------------------------------------------------

pub struct SetupOpts {
    pub deny_read: Vec<PathBuf>,
    /// the user-configured part of `deny_read` (the rest are built-in defaults)
    pub deny_read_user: Vec<PathBuf>,
}

/// `mare sandbox setup` (must run elevated). Idempotent: re-running refreshes passwords, the
/// helper copy, ACEs and filters.
pub fn setup(opts: &SetupOpts, log: &mut dyn FnMut(&str)) -> Result<SetupState, String> {
    if !is_elevated() {
        return Err("`mare sandbox setup` needs an elevated (administrator) process".into());
    }
    let dir = sandbox_dir();
    std::fs::create_dir_all(dir.join("bin")).map_err(|e| format!("{}: {e}", dir.display()))?;
    ensure_group()?;
    let group_sid = account_sid(GROUP)?;
    let mut make = |name: &str| -> Result<Account, String> {
        let pw = random_password();
        ensure_user(name, &pw)?;
        log(&format!("account {name} ready"));
        Ok(Account { name: name.into(), sid: account_sid(name)?, password: seal_password(&pw)? })
    };
    let offline = make(USER_OFFLINE)?;
    let online = make(USER_ONLINE)?;

    // the accounts can't read the user's profile: run a machine-wide copy of mare
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let helper = dir.join("bin").join(format!("mare-sandbox{}", std::env::consts::EXE_SUFFIX));
    // copy beside, then swap in (a running helper can't be overwritten in place)
    let tmp = helper.with_extension("new");
    std::fs::copy(&exe, &tmp).map_err(|e| format!("copying {}: {e}", exe.display()))?;
    mare_shared::paths::rename_retry(&tmp, &helper).map_err(|e| format!("installing {}: {e}", helper.display()))?;
    let helper_sha256 = sha256_file(&helper).ok_or("hashing the helper failed")?;
    // nothing here may be writable by the sandbox accounts (their SID is a restricting SID):
    // a fresh, protected DACL on the directory, `bin` and the helper (Codex lock_sandbox_dir;
    // protected because %ProgramData% lets Users create files in its subdirectories)
    for p in [dir.clone(), dir.join("bin"), helper.clone()] {
        lock(&p, &group_sid)?;
    }
    log("sandbox directory locked (SYSTEM and Administrators write, everyone else read)");

    // canary the self-test must fail to read; the setup file itself is off limits too
    let canary_dir = dir.join("canary");
    std::fs::create_dir_all(&canary_dir).map_err(|e| e.to_string())?;
    let canary = canary_dir.join("secret.txt");
    std::fs::write(&canary, b"mare sandbox canary").map_err(|e| e.to_string())?;
    set_ace(&canary_dir, &group_sid, DENY_ACCESS, READ_MASK)?;

    let mut denied = vec![];
    for p in &opts.deny_read {
        if !p.exists() {
            continue;
        }
        match set_ace(p, &group_sid, DENY_ACCESS, READ_MASK) {
            Ok(()) => denied.push(p.clone()),
            Err(e) => log(&format!("deny-read {}: {e}", p.display())),
        }
    }
    log(&format!("deny-read ACEs on {} path(s)", denied.len()));

    let wfp_filters = match install_wfp(USER_OFFLINE) {
        Ok(n) => n,
        Err(e) => {
            // reported, never hidden: the gate refuses "full" without filters
            log(&format!("WFP filters could not be installed: {e}"));
            0
        }
    };
    log(&format!("WFP filters installed: {wfp_filters}"));

    let state = SetupState {
        version: SETUP_VERSION,
        offline,
        online,
        group_sid: group_sid.clone(),
        helper,
        helper_sha256,
        deny_read_user: Some({
            let user: std::collections::HashSet<String> =
                opts.deny_read_user.iter().map(|p| super::path_key(p)).collect();
            denied.iter().filter(|p| user.contains(&super::path_key(p))).cloned().collect()
        }),
        deny_read: denied,
        canary,
        proxy_range: PROXY_PORT_RANGE,
        wfp_filters,
    };
    state.save(&dir)?;
    // the accounts must not read the setup file (password blobs)
    set_ace(&super::setup_file(&dir), &group_sid, DENY_ACCESS, READ_MASK)?;
    Ok(state)
}

/// `mare sandbox setup --remove`: filters, ACEs, accounts, group, files.
pub fn remove(log: &mut dyn FnMut(&str)) -> Result<(), String> {
    if !is_elevated() {
        return Err("`mare sandbox setup --remove` needs an elevated (administrator) process".into());
    }
    let dir = sandbox_dir();
    let state = SetupState::load(&dir).unwrap_or(None);
    if let Err(e) = remove_wfp() {
        log(&format!("WFP: {e}"));
    }
    if let Some(s) = &state {
        for p in s.deny_read.iter().chain([&s.canary]) {
            if p.exists()
                && let Err(e) = set_ace(p, &s.group_sid, REVOKE_ACCESS, 0)
            {
                log(&format!("revoking {}: {e}", p.display()));
            }
        }
    }
    for u in [USER_OFFLINE, USER_ONLINE] {
        let n = wide(u);
        let rc = unsafe { NetUserDel(null(), n.as_ptr()) };
        log(&format!(
            "account {u}: {}",
            if rc == NERR_Success { "removed".into() } else { format!("NetUserDel {rc}") }
        ));
    }
    let g = wide(GROUP);
    unsafe { NetLocalGroupDel(null(), g.as_ptr()) };
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(super::selftest_workspace(&dir));
    Ok(())
}

// ---- run as a sandbox account ------------------------------------------------------------------

/// A kill-on-close job: the account's process (created by the secondary logon service, outside
/// our job) dies with the runner.
fn kill_on_close_job() -> Result<HANDLE, String> {
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(last("CreateJobObjectW"));
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            CloseHandle(job);
            return Err(last("SetInformationJobObject"));
        }
        Ok(job)
    }
}

/// The current environment as a CREATE_UNICODE_ENVIRONMENT block.
fn env_block() -> Vec<u16> {
    let mut b = vec![];
    for (k, v) in std::env::vars_os() {
        b.extend(k.encode_wide());
        b.push('=' as u16);
        b.extend(v.encode_wide());
        b.push(0);
    }
    b.push(0);
    b
}

/// Start `helper args…` as `acct` with the given stdio, wait, return the exit code.
fn run_as(acct: &Account, helper: &Path, args: &[String], cwd: &Path, stdio: [HANDLE; 3]) -> Result<i32, String> {
    let password = open_password(&acct.password)?;
    let user = wide(&acct.name);
    let domain = wide(".");
    let pw = wide(&password);
    let app = wide(helper);
    let mut argv = vec![helper.to_string_lossy().into_owned()];
    argv.extend(args.iter().cloned());
    let mut cmdline = wide(argv_to_command_line(&argv));
    let wcwd = wide(cwd);
    let env = env_block();
    unsafe {
        let job = kill_on_close_job()?;
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        if stdio.iter().all(|h| !h.is_null() && *h != INVALID_HANDLE_VALUE) {
            si.dwFlags |= STARTF_USESTDHANDLES;
            si.hStdInput = stdio[0];
            si.hStdOutput = stdio[1];
            si.hStdError = stdio[2];
        }
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessWithLogonW(
            user.as_ptr(),
            domain.as_ptr(),
            pw.as_ptr(),
            LOGON_WITH_PROFILE,
            app.as_ptr(),
            cmdline.as_mut_ptr(),
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr() as *const c_void,
            wcwd.as_ptr(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            let e = last(&format!("starting the sandbox as {} (CreateProcessWithLogonW)", acct.name));
            CloseHandle(job);
            return Err(e);
        }
        if AssignProcessToJobObject(job, pi.hProcess) == 0 {
            let e = last("AssignProcessToJobObject");
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            CloseHandle(job);
            return Err(e);
        }
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
        WaitForSingleObject(pi.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(pi.hProcess, &mut code);
        CloseHandle(pi.hProcess);
        CloseHandle(job);
        Ok(code as i32)
    }
}

/// Outer runner (`__sandbox-exec --as offline|online …`, the real user): run the inner runner —
/// the same arguments without `--as` — as the sandbox account on this process's stdio.
pub fn run_outer(a: &RunnerArgs, which: &str) -> Result<i32, String> {
    let state = SetupState::load(&sandbox_dir())?.ok_or("the enhanced sandbox is not set up")?;
    let acct = state.account(which == "online");
    // the inner runner restricts to the account's own SID too (Git Bash, SPEC §2.2) after
    // checking it really runs as that account
    let inner = RunnerArgs { as_user: None, account: Some(acct.sid.clone()), ..a.clone() };
    let mut args = vec![crate::winsandbox::RUNNER_ARG.to_string()];
    args.extend(inner.to_args());
    let stdio = unsafe { [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|k| GetStdHandle(k)) };
    unsafe {
        for h in stdio {
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
    }
    run_as(acct, &state.helper, &args, &a.cwd, stdio)
}

// ---- self-test ---------------------------------------------------------------------------------

pub struct RealTester;

impl SelfTester for RealTester {
    fn setup(&self) -> Result<Option<SetupState>, String> {
        SetupState::load(&sandbox_dir())
    }

    fn current_exe_sha256(&self) -> Option<String> {
        sha256_file(&std::env::current_exe().ok()?)
    }

    fn run(&self, s: &SetupState) -> Result<SelfTest, String> {
        use std::io::Read;
        use std::net::TcpListener;
        // a scratch workspace the test may write to (granted like a real root), outside the
        // locked sandbox directory
        let ws = super::selftest_workspace(&sandbox_dir());
        std::fs::create_dir_all(&ws).map_err(|e| e.to_string())?;
        let temp = crate::winsandbox::session_temp_dir()?;
        let sids = crate::winsandbox::prepare_grants(std::slice::from_ref(&ws), &temp)?;
        grant_group(&s.group_sid, &[ws.clone(), temp.clone()], &[])?;
        // a place only the real user may write
        let outside_dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("mare")
            .join("selftest-outside");
        std::fs::create_dir_all(&outside_dir).map_err(|e| e.to_string())?;
        let outside = outside_dir.join("probe.txt");
        // listeners: one inside the proxy range (must be reachable), one outside (must not)
        let inside = (PROXY_PORT_RANGE.0..=PROXY_PORT_RANGE.1)
            .find_map(|p| TcpListener::bind(("127.0.0.1", p)).ok())
            .ok_or("no free port in the proxy range")?;
        let out_l = std::iter::repeat_with(|| TcpListener::bind("127.0.0.1:0"))
            .take(20)
            .filter_map(Result::ok)
            .find(|l| l.local_addr().is_ok_and(|a| !super::in_proxy_range(a.port())))
            .ok_or("no free port outside the proxy range")?;
        let (inside_port, outside_port) = (inside.local_addr().unwrap().port(), out_l.local_addr().unwrap().port());

        let test_argv = vec![
            s.helper.to_string_lossy().into_owned(),
            SELFTEST_ARG.to_string(),
            s.canary.to_string_lossy().into_owned(),
            outside.to_string_lossy().into_owned(),
            outside_port.to_string(),
            inside_port.to_string(),
            sandbox_dir().to_string_lossy().into_owned(),
            s.helper.to_string_lossy().into_owned(),
        ];
        // exactly the chain commands get: the account's SID among the restricting SIDs
        let inner = RunnerArgs {
            mode: "workspace-write".into(),
            sids,
            cwd: ws.clone(),
            argv: test_argv,
            as_user: None,
            account: Some(s.offline.sid.clone()),
            pty: None,
        };
        let mut args = vec![crate::winsandbox::RUNNER_ARG.to_string()];
        args.extend(inner.to_args());

        // stdout through an inheritable pipe
        let (mut rd, mut wr): (HANDLE, HANDLE) = (null_mut(), null_mut());
        unsafe {
            let sa = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: null_mut(),
                bInheritHandle: 1,
            };
            if CreatePipe(&mut rd, &mut wr, &sa, 0) == 0 {
                return Err(last("CreatePipe"));
            }
            SetHandleInformation(rd, HANDLE_FLAG_INHERIT, 0);
        }
        let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let code = run_as(&s.offline, &s.helper, &args, &ws, [stdin, wr, wr]);
        unsafe { CloseHandle(wr) };
        let mut out = String::new();
        {
            use std::os::windows::io::FromRawHandle;
            let mut f = unsafe { std::fs::File::from_raw_handle(rd as _) };
            let _ = f.read_to_string(&mut out);
        }
        drop((inside, out_l));
        let code = code?;
        let line = out.lines().rev().find(|l| l.trim_start().starts_with('{')).ok_or_else(|| {
            format!("self-test produced no result (exit {code}): {}", out.trim().chars().take(300).collect::<String>())
        })?;
        let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("self-test output: {e}"))?;
        SelfTest::from_json(&v)
    }
}
