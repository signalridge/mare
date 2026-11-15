//! Linux bubblewrap: a policy's arguments.

use std::path::{Path, PathBuf};

use super::level::Level;
use super::roots::passthrough_dirs;
use super::{Network, Policy};

pub(super) struct ProtectionPlan {
    pub binds: Vec<PathBuf>,
    pub masks: Vec<PathBuf>,
    pub grants: Vec<PathBuf>,
}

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
        self.bwrap_args_with_plan(cwd, bridge, None)
    }

    pub(super) fn bwrap_args_with_plan(
        &self,
        cwd: &Path,
        bridge: Option<&[&Path]>,
        plan: Option<&ProtectionPlan>,
    ) -> Vec<String> {
        let mut a: Vec<String> = BWRAP_BASE.iter().map(|s| (*s).to_string()).collect();
        // restricted reads: an empty root with only the readable roots on it (crate::read_mask)
        let masked = crate::read_mask::visible(self).is_some_and(|v| crate::read_mask::bwrap_mask(&mut a, &v));
        let bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        };
        if self.level == Level::WorkspaceWrite {
            if !self.exclude_slash_tmp {
                a.extend(["--tmpfs".into(), "/tmp".into()]);
            }
            for r in self.workspace_roots() {
                bind(&mut a, &r);
            }
            let dynamic;
            let plan = match plan {
                Some(plan) => plan,
                None => {
                    dynamic = ProtectionPlan {
                        binds: self.protected_subpaths().into_iter().filter(|p| p.exists()).collect(),
                        masks: vec![],
                        grants: self.granted_in_protected(),
                    };
                    &dynamic
                }
            };
            for p in &plan.masks {
                let s = p.to_string_lossy().into_owned();
                a.extend(["--perms".into(), "555".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
            }
            for p in &plan.binds {
                let s = p.to_string_lossy().into_owned();
                a.extend(["--ro-bind".into(), s.clone(), s]);
            }
            for g in &plan.grants {
                bind(&mut a, g);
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
        // Apply denies after every host bind and bridge mount. Also mask registered host secret
        // paths from `protected::host_protected()` unconditionally so confined commands cannot
        // read tokens even if generated after the sandbox starts.
        let mut covered: Vec<PathBuf> = Vec::new();
        let mut entries: Vec<_> = self.deny_read.iter().collect();
        entries.sort_by_key(|d| d.target.components().count());
        for d in entries {
            let p = d.target.as_path();
            if p.starts_with("/proc") || p.starts_with("/dev") || covered.iter().any(|parent| p.starts_with(parent)) {
                continue;
            }
            let s = p.to_string_lossy().into_owned();
            if d.is_dir == Some(true) {
                a.extend(["--perms".into(), "000".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
                covered.push(p.to_path_buf());
            } else if d.is_dir == Some(false) {
                a.extend(["--ro-bind".into(), "/dev/null".into(), s]);
            }
        }
        for entry in super::protected::host_protected() {
            if entry.shape == super::protected::HostShape::Dir {
                if let Err(e) = mare_shared::private::create_dir_all(&entry.path) {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %e,
                        "bwrap: cannot create protected host dir; skipping tmpfs mask"
                    );
                    continue;
                }
                match std::fs::symlink_metadata(&entry.path) {
                    Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => {}
                    Ok(_) => {
                        tracing::warn!(
                            path = %entry.path.display(),
                            "bwrap: protected host path is not a real directory; skipping tmpfs mask"
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            path = %entry.path.display(),
                            error = %e,
                            "bwrap: cannot stat protected host dir; skipping tmpfs mask"
                        );
                        continue;
                    }
                }
            }
            let resolved = crate::realpath::resolve(&entry.path);
            if resolved.starts_with("/proc")
                || resolved.starts_with("/dev")
                || covered.iter().any(|parent| resolved.starts_with(parent))
            {
                continue;
            }
            let s = resolved.to_string_lossy().into_owned();
            match entry.shape {
                super::protected::HostShape::Dir => {
                    a.extend(["--perms".into(), "000".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
                    covered.push(resolved);
                }
                super::protected::HostShape::File if resolved.exists() => {
                    a.extend(["--ro-bind".into(), "/dev/null".into(), s]);
                }
                super::protected::HostShape::File => {}
            }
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

/// Whether `args` contains the unconditional `--perms 000 --tmpfs <dir> --remount-ro <dir>` mask
/// for every `Refuse` `Dir` entry in [`super::protected::host_protected`] (W4(a)).
pub(super) fn args_mask_host_protected(args: &[String]) -> bool {
    super::protected::host_protected()
        .into_iter()
        .filter(|e| e.on_gap == super::protected::GapAction::Refuse && e.shape == super::protected::HostShape::Dir)
        .all(|entry| {
            let resolved = crate::realpath::resolve(&entry.path);
            if resolved.starts_with("/proc") || resolved.starts_with("/dev") {
                return false;
            }
            let s = resolved.to_string_lossy();
            let needle = ["--perms", "000", "--tmpfs", s.as_ref(), "--remount-ro", s.as_ref()];
            args.windows(needle.len()).any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
        })
}
