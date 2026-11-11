//! The root sets a policy is built from: validated extra roots, temp areas, system read roots.

use std::path::{Path, PathBuf};

use super::SANDBOX_INVALID_ROOT;
use crate::realpath::lexical;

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

pub(super) fn temp_roots() -> Vec<PathBuf> {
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

pub(super) const WRITE_DEVICES: &[&str] =
    &["/dev/null", "/dev/zero", "/dev/stdout", "/dev/stderr", "/dev/dtracehelper", "/dev/tty"];

pub(super) fn is_write_device(p: &Path) -> bool {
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
