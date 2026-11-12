//! The desktop a confined process starts on (default tier, SPEC §5.9).
//!
//! A process with a GUI subsystem DLL (user32: PowerShell, most of Windows) connects to a window
//! station and a desktop while its DLLs initialise; without access it dies with
//! `STATUS_DLL_INIT_FAILED` (0xC0000142) before running a line. The confined token is
//! write-restricted (logon SID, Everyone, capability SIDs) and Low integrity, so it needs a
//! desktop whose DACL grants the logon SID and whose label lets Low integrity in.
//!
//! The runner creates a private desktop in its *own* window station (Chromium
//! `sandbox/win/src/window.cc` `CreateAltDesktop` + `GetFullDesktopName`; Codex
//! `windows-sandbox-rs/src/desktop.rs` `PrivateDesktop`): the DACL grants the runner's user full
//! control and the confined token's logon SID participant access (Codex's mask), with a Low
//! no-write-up label. The window station is named as it really is: WinSta0 in an interactive
//! session, `Service-0x0-<luid>$` in a non-interactive one (OpenSSH, services). Measured over
//! SSH (Windows 11, PowerShell 5.1): the old hard-coded `winsta0\default` names another
//! session's window station and PowerShell dies with 0xC0000142; the real `Service-…$\Default`
//! grants only the user SID, so the write-restricted token fails there too; a private desktop
//! without the Low label fails the same way; with it, PowerShell and ConPTY run both over SSH
//! and in an interactive session. Codex prefixes `Winsta0\` unconditionally (`desktop.rs:218`,
//! `:254`): over SSH that names a desktop it did not create there (inferred from the code, not run).
//! A private desktop also keeps confined windows (hooks, messages, journaling) off the user's own
//! desktop. Failing to create one is a sandbox start failure (the runner's `mare-sandbox:`
//! diagnostic), never a command that crashes while its DLLs initialise.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_CREATEMENU, DESKTOP_CREATEWINDOW, DESKTOP_DELETE, DESKTOP_ENUMERATE,
    DESKTOP_HOOKCONTROL, DESKTOP_JOURNALPLAYBACK, DESKTOP_JOURNALRECORD, DESKTOP_READ_CONTROL, DESKTOP_READOBJECTS,
    DESKTOP_SWITCHDESKTOP, DESKTOP_WRITE_DAC, DESKTOP_WRITE_OWNER, DESKTOP_WRITEOBJECTS, GetProcessWindowStation,
    GetUserObjectInformationW, HDESK, UOI_NAME,
};

use super::win::{last, sid_string, wide};

const DESKTOP_ALL_ACCESS: u32 = DESKTOP_READOBJECTS
    | DESKTOP_CREATEWINDOW
    | DESKTOP_CREATEMENU
    | DESKTOP_HOOKCONTROL
    | DESKTOP_JOURNALRECORD
    | DESKTOP_JOURNALPLAYBACK
    | DESKTOP_ENUMERATE
    | DESKTOP_WRITEOBJECTS
    | DESKTOP_SWITCHDESKTOP
    | DESKTOP_DELETE
    | DESKTOP_READ_CONTROL
    | DESKTOP_WRITE_DAC
    | DESKTOP_WRITE_OWNER;
/// What the confined process may do on its desktop: everything but changing or deleting it
/// (Codex `DESKTOP_PARTICIPANT_ACCESS`).
const DESKTOP_PARTICIPANT_ACCESS: u32 =
    DESKTOP_ALL_ACCESS & !(DESKTOP_WRITE_DAC | DESKTOP_WRITE_OWNER | DESKTOP_DELETE);

/// The name of a window station or desktop handle (`UOI_NAME`).
fn object_name(h: *mut c_void) -> Result<String, String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    let ok =
        unsafe { GetUserObjectInformationW(h, UOI_NAME, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut needed) };
    if ok == 0 {
        return Err(last("GetUserObjectInformationW(UOI_NAME)"));
    }
    let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Ok(String::from_utf16_lossy(&buf[..n]))
}

/// A desktop created for one confined process tree; closed (and so destroyed once the tree's own
/// handles are gone) when the runner is done with it.
pub struct LaunchDesktop {
    handle: HDESK,
    /// `<station>\<desktop>`, NUL-terminated, for `STARTUPINFO.lpDesktop`
    startup: Vec<u16>,
}

impl LaunchDesktop {
    /// A private desktop in the runner's window station, owned by `user` (the runner's user)
    /// and open to a confined token whose logon SID is `logon`.
    pub fn private(user: *mut c_void, logon: *mut c_void) -> Result<Self, String> {
        let station = unsafe { GetProcessWindowStation() };
        if station.is_null() {
            return Err(last("GetProcessWindowStation"));
        }
        let station = object_name(station)?;
        let sddl = format!(
            "D:P(A;;0x{DESKTOP_ALL_ACCESS:x};;;{})(A;;0x{DESKTOP_PARTICIPANT_ACCESS:x};;;{})S:(ML;;NW;;;LW)",
            sid_string(user)?,
            sid_string(logon)?,
        );
        let mut sd: *mut c_void = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(&sddl).as_ptr(), 1, &mut sd, std::ptr::null_mut())
        } == 0
        {
            return Err(last("ConvertStringSecurityDescriptorToSecurityDescriptorW(desktop)"));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let name = format!("mare-sandbox-{}-{:016x}", std::process::id(), rand::random::<u64>());
        let handle = unsafe {
            CreateDesktopW(wide(&name).as_ptr(), std::ptr::null(), std::ptr::null(), 0, DESKTOP_ALL_ACCESS, &sa)
        };
        let err = handle.is_null().then(|| {
            last(&format!(
                "creating the sandboxed command's desktop {name} in window station {station} (CreateDesktopW)"
            ))
        });
        unsafe { LocalFree(sd as HLOCAL) };
        if let Some(e) = err {
            return Err(e);
        }
        Ok(Self { handle, startup: wide(format!("{station}\\{name}")) })
    }

    /// The `startup` name, for the caller's `STARTUPINFO`.
    pub fn startup_name(&self) -> Vec<u16> {
        self.startup.clone()
    }
}

impl Drop for LaunchDesktop {
    fn drop(&mut self) {
        unsafe { CloseDesktop(self.handle) };
    }
}
