//! Standard credential stores that confined commands cannot read by default.
//!
//! A compact list in the spirit of dim's sensitive-read denylist
//! (dim `docs/decisions/permission-sandbox-and-access.md:36`,
//! `crates/dim-agent-capabilities/src/host_platform/isolation.rs:222-262`). bubblewrap and
//! Seatbelt mask the existing ones on every confined spawn; the Windows enhanced tier applies the
//! same list as deny-read ACEs at `mare sandbox setup`. Like those ACEs, this only confines
//! spawned commands: mare's own in-process reads (e.g. of `auth.json`) are unaffected.

use std::path::{Path, PathBuf};

use super::{DenyReadPath, Policy};

/// Credential stores relative to the user's home directory.
const HOME_STORES: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".config/gcloud",
    ".config/gh",
];

/// The default credential stores: those under `home` and mare's own credential files wherever
/// `MARE_HOME` / XDG put them: `auth.json`, its `auth.json.bak` recovery copy and the MCP OAuth
/// tokens in `<state>/mcp-oauth` (the same set the in-process sensitive-path reminder covers).
pub fn stores(home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = HOME_STORES.iter().map(|p| home.join(p)).collect();
    let auth = mare_shared::paths::auth_file();
    let mut bak = auth.clone().into_os_string();
    bak.push(".bak");
    v.extend([auth, PathBuf::from(bak), mare_shared::paths::state_dir().join("mcp-oauth")]);
    v
}

impl Policy {
    /// The existing default credential stores this policy hides from a confined command. A
    /// store stays visible when a `readable` or writable root is the store or lies inside it
    /// (the user named it, like Claude Code's `sandbox.filesystem.allowRead`).
    pub(super) fn credential_masks(&self) -> Vec<DenyReadPath> {
        let Some(home) = dirs::home_dir() else { return vec![] };
        stores(&home)
            .into_iter()
            .filter_map(|p| super::deny_path::build(&p.to_string_lossy(), &home).ok())
            .filter(|d| d.is_dir.is_some())
            .filter(|d| !self.readable.iter().chain(&self.writable).any(|r| super::path_within(r, &d.target)))
            .collect()
    }
}
