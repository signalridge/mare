//! What this machine's sandbox can enforce, as data: `mare.proc.sandbox.capabilities()` and the
//! exec server's handshake report the same fields.

use std::path::Path;

use serde::Serialize;

use super::Backend;
use super::backend::backend;
use super::caps::{Cap, caps_override};
use super::report::{capability_summary, temp_isolation_note};
use crate::realpath::resolve;

#[derive(Debug, Serialize)]
pub struct Capabilities {
    platform: &'static str,
    mechanism: &'static str,
    enforcement: &'static str,
    levels: &'static [&'static str],
    /// Probed per dimension; the booleans below derive from them.
    caps: Vec<&'static str>,
    missing: Vec<&'static str>,
    summary: String,
    network_scope: &'static str,
    /// `MARE_SANDBOX_CAPS` narrowed the probed set (tests simulating another platform's tier).
    simulated: bool,
    network_filter: bool,
    network_block: bool,
    restrict_read: bool,
    /// An approved escalation under restricted reads: kept sandboxed, or refused here.
    escalation_reads: String,
    explicit_deny_read: String,
    /// A workspace that contains %TEMP% shares its write access with the private temp directory
    /// (Windows).
    #[serde(skip_serializing_if = "Option::is_none")]
    temp: Option<&'static str>,
}

impl Capabilities {
    /// `cwd` is the workspace the `temp` note is about.
    pub fn probe(cwd: Option<&Path>) -> Self {
        let b = backend();
        let caps = b.caps();
        Self {
            platform: std::env::consts::OS,
            mechanism: b.name(),
            enforcement: match b {
                Backend::None => "none",
                Backend::Landlock { partial: true } | Backend::WinAcl => "partial",
                _ => "full",
            },
            levels: if b == Backend::None {
                &["danger-full-access"]
            } else {
                &["read-only", "workspace-write", "danger-full-access"]
            },
            missing: Cap::ALL.iter().filter(|x| !caps.contains(x)).map(|x| x.name()).collect(),
            summary: capability_summary().1,
            network_scope: crate::netauth::GUARANTEE,
            simulated: caps_override().is_some(),
            network_filter: caps.contains(&Cap::NetProxy),
            network_block: caps.contains(&Cap::NetBlock),
            restrict_read: caps.contains(&Cap::FsRead),
            escalation_reads: crate::deny_read::capability_line(b, &caps).1,
            explicit_deny_read: crate::deny_read::explicit_capability_line(b, &caps).1,
            temp: cwd.and_then(|d| resolve(d).ok()).and_then(|d| temp_isolation_note(&[d])),
            caps: caps.iter().map(|x| x.name()).collect(),
        }
    }
}
