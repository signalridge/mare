//! macOS Seatbelt: a policy's SBPL profile.

use std::fmt::Write as _;
use std::path::Path;

use super::roots::{SYSTEM_READ_ROOTS, WRITE_DEVICES, passthrough_dirs};
use super::{Network, Policy};

pub(super) const SEATBELT_EXEC: &str = "/usr/bin/sandbox-exec";

impl Policy {
    /// Seatbelt profile (SBPL). `proxy_port` = loopback port the process may connect to.
    pub fn seatbelt(&self, proxy_port: Option<u16>) -> String {
        if let Some(p) = &self.profile {
            return p.clone();
        }
        let q = |p: &Path| p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let mut s = String::from("(version 1)\n(allow default)\n");
        s.push_str("(deny file-write*)\n(allow file-write*\n");
        for d in WRITE_DEVICES {
            let _ = writeln!(s, "  (literal \"{d}\")");
        }
        s.push_str("  (regex #\"^/dev/fd/\") (regex #\"^/dev/tty\")\n");
        for w in &self.writable {
            let _ = writeln!(s, "  (subpath \"{}\")", q(w));
        }
        s.push_str(")\n");
        // read-only subpaths (.git, .mare); later rules win, so grants inside them come after
        let protected = self.protected_subpaths();
        if !protected.is_empty() {
            s.push_str("(deny file-write*\n");
            for p in &protected {
                let _ = writeln!(s, "  (subpath \"{}\")", q(p));
            }
            s.push_str(")\n");
            let granted = self.granted_in_protected();
            if !granted.is_empty() {
                s.push_str("(allow file-write*\n");
                for g in &granted {
                    let _ = writeln!(s, "  (subpath \"{}\")", q(g));
                }
                s.push_str(")\n");
            }
        }
        if self.restrict_read {
            s.push_str("(deny file-read*)\n(allow file-read* (literal \"/\")\n");
            for r in SYSTEM_READ_ROOTS {
                let _ = writeln!(s, "  (subpath \"{r}\")");
            }
            for r in self.read_roots().unwrap_or_default().iter().chain(passthrough_dirs().iter()) {
                let _ = writeln!(s, "  (subpath \"{}\")", q(r));
            }
            // stat/readdir of the ancestors of allowed roots (path traversal)
            s.push_str(")\n(allow file-read-metadata)\n");
        }
        if let Network::Proxy(_) = self.network {
            // Unix sockets: only the listed ones (askpass included) — the policy layer allows
            // exactly the same set (SPEC §5.9 "策略层和内核配置一致")
            s.push_str("(deny network*)\n");
            for sock in self.allowed_unix_sockets() {
                let _ = writeln!(s, "(allow network-outbound (remote unix-socket (path-literal \"{}\")))", q(&sock));
            }
            if let Some(port) = proxy_port {
                let _ = writeln!(s, "(allow network-outbound (remote ip \"localhost:{port}\"))");
            }
        }
        // Keep this after all read grants. Raw profiles are opaque and return above; neither
        // form is declared a complete capability until path aliases and runtime behavior are verified.
        if self.deny_read.iter().any(|d| d.is_dir.is_some()) {
            s.push_str("(deny file-read*\n");
            for d in self.deny_read.iter().filter(|d| d.is_dir.is_some()) {
                let _ = writeln!(s, "  (subpath \"{}\")", q(&d.target));
            }
            s.push_str(")\n");
        }
        for entry in super::protected::host_protected() {
            let Ok(resolved) = crate::realpath::resolve(&entry.path) else {
                s.push_str("(deny file-read* file-write*)\n");
                continue;
            };
            let _ = writeln!(s, "(deny file-read* file-write* (subpath \"{}\"))", q(&resolved));
        }
        s
    }
}

/// Whether a generated Seatbelt `profile` contains the deny rule for every `Refuse` entry in
/// [`super::protected::host_protected`] (W4(a)).
pub(super) fn profile_masks_host_protected(profile: &str) -> bool {
    let q = |p: &Path| p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    super::protected::host_protected().into_iter().filter(|e| e.on_gap == super::protected::GapAction::Refuse).all(
        |entry| {
            let Ok(resolved) = crate::realpath::resolve(&entry.path) else { return false };
            let rule = format!("(deny file-read* file-write* (subpath \"{}\"))", q(&resolved));
            profile.contains(&rule)
        },
    )
}
