//! Resolve and revalidate explicit denied-read paths without silent lexical fallback.

use std::path::{Path, PathBuf};

use super::{Backend, DenyReadPath, SANDBOX_INVALID_ROOT};

pub(super) fn gap_reason(backend: Backend, raw_profile: bool) -> &'static str {
    match backend {
        Backend::Landlock { .. } => "Landlock cannot exclude a child of an allowed read root",
        Backend::Bwrap => {
            "bubblewrap masks supported paths, but path changes, aliases and special mounts are not fully protected"
        }
        Backend::Seatbelt if raw_profile => "an opaque Seatbelt profile cannot be combined with verified denied reads",
        Backend::Seatbelt => "Seatbelt applies denied-read rules, but path changes and aliases have not been verified",
        _ => "per-policy denied-read paths are not enforced by this backend",
    }
}

fn identity(m: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

pub(super) fn build(raw: &str, cwd: &Path) -> Result<DenyReadPath, String> {
    if raw.is_empty() {
        return Err(format!("{SANDBOX_INVALID_ROOT}: deny_read path is empty"));
    }
    let cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| format!("{SANDBOX_INVALID_ROOT}: current directory: {e}"))?.join(cwd)
    };
    let input = crate::realpath::expand(raw, &cwd);
    let target = match dunce::canonicalize(&input) {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Preserve unresolved entries for explicit partial acceptance. Never treat them as
            // safely maskable, even if the path is created later during this policy's lifetime.
            return Ok(DenyReadPath { target: input.clone(), input, identity: None, is_dir: None });
        }
        Err(e) => return Err(format!("{SANDBOX_INVALID_ROOT}: deny_read {} cannot be resolved: {e}", input.display())),
    };
    if target.parent().is_none() {
        return Err(format!("{SANDBOX_INVALID_ROOT}: deny_read cannot cover a filesystem root"));
    }
    let metadata = std::fs::metadata(&target)
        .map_err(|e| format!("{SANDBOX_INVALID_ROOT}: deny_read {} cannot be inspected: {e}", target.display()))?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(format!(
            "{SANDBOX_INVALID_ROOT}: deny_read {} is not a regular file or directory",
            target.display()
        ));
    }
    Ok(DenyReadPath { input, target, identity: identity(&metadata), is_dir: Some(metadata.is_dir()) })
}

pub(super) fn validate(entry: &DenyReadPath) -> Result<(), String> {
    if entry.is_dir.is_none() {
        return Ok(());
    }
    let target = dunce::canonicalize(&entry.input).map_err(|e| {
        format!("{SANDBOX_INVALID_ROOT}: deny_read {} changed or cannot be resolved: {e}", entry.input.display())
    })?;
    let m = std::fs::metadata(&target)
        .map_err(|e| format!("{SANDBOX_INVALID_ROOT}: deny_read {} cannot be inspected: {e}", target.display()))?;
    if target != entry.target
        || identity(&m) != entry.identity
        || Some(m.is_dir()) != entry.is_dir
        || (!m.is_file() && !m.is_dir())
    {
        return Err(format!("{SANDBOX_INVALID_ROOT}: deny_read {} changed identity", entry.input.display()));
    }
    Ok(())
}

/// Resolve an access target, allowing only a missing final component with a resolved parent.
/// This is a policy-layer check, not a race-free open.
pub(super) fn access_path(path: &Path) -> Option<PathBuf> {
    match dunce::canonicalize(path) {
        Ok(p) => Some(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling link is not a missing leaf: it can point into a denied tree.
            if std::fs::symlink_metadata(path).is_ok() {
                return None;
            }
            let parent = dunce::canonicalize(path.parent()?).ok()?;
            Some(parent.join(path.file_name()?))
        }
        Err(_) => None,
    }
}
