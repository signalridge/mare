use super::*;
use std::path::Path;

use crate::realpath::lexical;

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

/// The enhanced Windows account shares proxy ports across calls (R1), so neither network
/// capability is safe to advertise until proxy access is bound to an individual call.
#[test]
fn windows_enhanced_does_not_claim_per_call_network_isolation() {
    let caps = super::backend::probe_caps(Backend::WinUser);
    assert!(caps.contains(&Cap::FsRead) && caps.contains(&Cap::FsWrite));
    assert!(!caps.contains(&Cap::NetBlock), "a call can reach another call's proxy: {caps:?}");
    assert!(!caps.contains(&Cap::NetProxy), "proxy policy is not bound to a call: {caps:?}");
}

/// Protected workspace metadata must participate in capability matching (S7).
#[test]
fn workspace_write_requires_process_level_protected_path_enforcement() {
    let dir = tempfile::tempdir().unwrap();
    let policy = Policy::build(Level::WorkspaceWrite, dir.path(), None, &mlua::Value::Boolean(true)).unwrap();
    let required: Vec<_> = policy.required().into_iter().map(|cap| cap.name()).collect();
    assert!(required.contains(&"fs_protect"), "protected subpaths missing from requirements: {required:?}");
    for backend in [Backend::Landlock { partial: false }, Backend::WinAcl, Backend::WinUser] {
        let missing: Vec<_> = policy.missing(backend).into_iter().map(|cap| cap.name()).collect();
        assert!(missing.contains(&"fs_protect"), "{backend:?} falsely claims protection: {missing:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bubblewrap_cannot_claim_protected_paths_when_a_mount_target_is_missing_or_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let p = Policy::build(Level::WorkspaceWrite, dir.path(), None, &mlua::Value::Boolean(true)).unwrap();
    assert!(p.missing(Backend::Bwrap).contains(&Cap::FsProtect));
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir(dir.path().join(".mare")).unwrap();
    assert!(!p.missing(Backend::Bwrap).contains(&Cap::FsProtect));
    std::fs::remove_dir(dir.path().join(".mare")).unwrap();
    std::os::unix::fs::symlink(dir.path().join(".git"), dir.path().join(".mare")).unwrap();
    assert!(p.missing(Backend::Bwrap).contains(&Cap::FsProtect));
    let readonly = Policy::build(Level::ReadOnly, dir.path(), None, &mlua::Value::Boolean(true)).unwrap();
    assert!(!readonly.required().contains(&Cap::FsProtect));
}
