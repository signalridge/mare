//! Detects Windows Narrator in the current login session.
//!
//! Narrator does not set `SPI_GETSCREENREADER`. A Narrator process in another login session must
//! not affect this terminal.

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

pub(super) fn narrator_running() -> Option<bool> {
    let current_session = process_session(std::process::id())?;
    // SAFETY: requests a system-wide process snapshot; process ID is ignored for TH32CS_SNAPPROCESS.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }

    let result = (|| {
        // SAFETY: all-zero is valid for PROCESSENTRY32W; dwSize must be set before the API call.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut inaccessible_match = false;
        // SAFETY: snapshot is valid and entry is initialized and correctly sized.
        let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) };
        while has_entry != 0 {
            let name_end = entry.szExeFile.iter().position(|unit| *unit == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..name_end]).eq_ignore_ascii_case("Narrator.exe") {
                match process_session(entry.th32ProcessID) {
                    Some(session) if session == current_session => return Some(true),
                    Some(_) => {}
                    None => inaccessible_match = true,
                }
            }
            // SAFETY: snapshot and entry stay valid for the duration of the iteration.
            has_entry = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        // SAFETY: called immediately after the failed Process32* call on this thread.
        (unsafe { GetLastError() } == ERROR_NO_MORE_FILES && !inaccessible_match).then_some(false)
    })();
    // SAFETY: closes the valid snapshot handle exactly once after its last use.
    unsafe { CloseHandle(snapshot) };
    result
}

fn process_session(process_id: u32) -> Option<u32> {
    let mut session = 0;
    // SAFETY: writes one u32 session ID to this valid output pointer.
    (unsafe { ProcessIdToSessionId(process_id, &mut session) } != 0).then_some(session)
}
