//! Linux bubblewrap: a policy's arguments.

use std::path::{Path, PathBuf};

use super::level::Level;
use super::roots::passthrough_dirs;
use super::{Network, Policy};

pub(super) const BWRAP_BASE: &[&str] =
    &["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "--proc", "/proc", "--die-with-parent"];

impl Policy {
    /// bubblewrap arguments (dsh's profile): host root read-only, fresh /dev, private PID
    /// namespace with its own /proc; workspace-write adds an ephemeral /tmp and binds the roots.
    pub fn bwrap_args(&self, cwd: &Path) -> Vec<String> {
        self.bwrap_args_with(cwd, None)
    }

    /// [`Self::bwrap_args`]; `bridge` = the paths the network-namespace bridge needs visible
    /// (read-only) when a filtered network runs through it (`super::netns`): the namespace is
    /// then unshared too, so the bridge is the only way out.
    pub fn bwrap_args_with(&self, cwd: &Path, bridge: Option<&[&Path]>) -> Vec<String> {
        self.bwrap_args_with_masks(cwd, bridge, &[])
    }

    pub(super) fn bwrap_args_with_masks(&self, cwd: &Path, bridge: Option<&[&Path]>, masks: &[PathBuf]) -> Vec<String> {
        let mut a: Vec<String> = BWRAP_BASE.iter().map(|s| (*s).to_string()).collect();
        // restricted reads: an empty root with only the readable roots on it (crate::read_mask)
        let masked = crate::read_mask::visible(self).is_some_and(|v| crate::read_mask::bwrap_mask(&mut a, &v));
        let bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        };
        if self.level == Level::WorkspaceWrite {
            a.extend(["--tmpfs".into(), "/tmp".into()]);
            for r in self.workspace_roots() {
                bind(&mut a, &r);
            }
            // Existing paths are read-only; absent `.mare` paths use a read-only tmpfs mask.
            let granted = self.granted_in_protected();
            for p in self.protected_subpaths() {
                if masks.contains(&p) {
                    let s = p.to_string_lossy().into_owned();
                    a.extend(["--perms".into(), "555".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
                } else if p.exists() {
                    let s = p.to_string_lossy().into_owned();
                    a.extend(["--ro-bind".into(), s.clone(), s]);
                }
            }
            for g in granted {
                bind(&mut a, &g);
            }
        }
        for d in passthrough_dirs() {
            bind(&mut a, &d);
        }
        // after the /tmp tmpfs and the empty root's binds, before the seal: visible either way
        for p in bridge.unwrap_or_default() {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--ro-bind".into(), s.clone(), s]);
        }
        if masked {
            a.extend(crate::read_mask::BWRAP_SEAL.iter().map(|s| (*s).to_string()));
        }
        if bridge.is_some() || matches!(&self.network, Network::Proxy(n) if n.is_deny_all()) {
            a.push("--unshare-net".into());
        }
        a.extend(["--chdir".into(), cwd.to_string_lossy().into_owned()]);
        a
    }
}
