//! Single registry of host runtime secret paths protected from confined processes (R0-1).

use std::path::PathBuf;

use super::SANDBOX_INSUFFICIENT;
use super::backend::backend;
use super::caps::Cap;

/// Filesystem shape of a registered host secret path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostShape {
    Dir,
    File,
}

/// What to do when the active sandbox backend cannot enforce protection for a registered path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapAction {
    Refuse,
    Report,
}

/// One registered host secret path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPath {
    pub path: PathBuf,
    pub shape: HostShape,
    pub on_gap: GapAction,
}

/// The host runtime token directory (`<state>/host`).
pub fn host_token_dir() -> PathBuf {
    let token_file = mare_shared::paths::host_token_file();
    token_file.parent().unwrap_or(&token_file).to_path_buf()
}

/// All host paths that confined processes must not read (single source of truth).
pub fn host_protected() -> Vec<HostPath> {
    vec![HostPath { path: host_token_dir(), shape: HostShape::Dir, on_gap: GapAction::Refuse }]
}

/// Ensure all registered `Dir` entries exist with private `0700` permissions.
pub fn ensure_host_protected_dirs() -> Result<(), String> {
    for entry in host_protected() {
        if entry.shape == HostShape::Dir {
            mare_shared::private::create_dir_all(&entry.path)
                .map_err(|e| format!("cannot create protected host dir {}: {e}", entry.path.display()))?;
        }
    }
    Ok(())
}

/// Whether a secret actually exists for `entry` (one `stat` per entry; if absent, nothing can leak).
pub fn secret_exists(entry: &HostPath) -> bool {
    if entry.shape == HostShape::Dir && entry.path == host_token_dir() {
        return mare_shared::paths::host_token_file().exists();
    }
    entry.path.exists()
}

/// Whether the active sandbox backend can enforce `fs_host_protect`.
pub fn host_protect_available() -> bool {
    backend().caps().contains(&Cap::FsHostProtect)
}

/// Producer-side gate (R0-4): refuse creating or enabling the host runtime token when the active
/// backend cannot hide it from sandboxed commands, unless `accepted_partial` is true.
pub fn producer_gate(accepted_partial: bool) -> Result<(), String> {
    if host_protect_available() || accepted_partial {
        return Ok(());
    }
    let b = backend();
    Err(format!(
        "{SANDBOX_INSUFFICIENT}: {} cannot hide the remote token from sandboxed commands; install bubblewrap (Linux), \
         complete enhanced sandbox setup (Windows), or explicitly accept fs_host_protect",
        b.name()
    ))
}
