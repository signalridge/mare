//! The sandbox spec as data: the serde form of the `sandbox` option table and building a
//! [`Policy`] from it without a Lua state, so a caller outside any VM (a remote executor
//! receiving a spec over the wire) confines a process exactly like `mare.proc`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::caps::Cap;
use super::level::Level;
use super::policy::project_resource_protected;
use super::roots::{dedup, validate_root};
use super::{Network, Policy};
use crate::netauth::NetRules;
use crate::netproxy::NetPolicy;
use crate::realpath::{expand, resolve};

/// Refusal of a full-access spec that also names denied reads.
pub(super) const FULL_ACCESS_DENY_READ: &str = "sandbox: danger-full-access cannot enforce deny_read";

/// The `sandbox` option table (`{ level, cwd, write, writable, readable, deny_read, network,
/// ... }`) as data. A missing field is its strictest value: `level` read-only, `network` blocked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxSpec {
    /// `read-only` | `workspace-write` | `danger-full-access` (`full-access`)
    pub level: Option<String>,
    /// workspace root; the caller's cwd when absent
    pub cwd: Option<String>,
    /// replaces the workspace root as the writable root set
    pub write: Option<Vec<String>>,
    /// extra writable roots on top of the workspace root
    pub writable: Vec<String>,
    pub readable: Vec<String>,
    pub deny_read: Vec<String>,
    pub restrict_read: bool,
    pub reads_pinned: bool,
    /// raw seatbelt profile override (macOS only)
    pub profile: Option<String>,
    pub network: Option<NetworkSpec>,
    pub unix_sockets: Vec<String>,
    pub accept_partial: Vec<String>,
    pub exclude_tmpdir_env_var: bool,
    pub exclude_slash_tmp: bool,
}

/// `network`: `true` (open), `false` (blocked) or host rules through the sandbox proxy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NetworkSpec {
    Enabled(bool),
    Rules(NetRules),
}

impl Policy {
    /// The policy a spec describes; `None` = unconfined (danger-full-access).
    pub fn from_spec(spec: &SandboxSpec, cwd: &Path) -> Result<Option<Self>, String> {
        let level = match spec.level.as_deref() {
            Some(l) => Level::parse(l)?,
            None => Level::ReadOnly,
        };
        if level == Level::FullAccess {
            if !spec.deny_read.is_empty() {
                return Err(FULL_ACCESS_DENY_READ.into());
            }
            return Ok(None);
        }
        let root = spec.cwd.as_ref().map(PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
        let mut policy = Self::build(level, &root, spec)?;
        policy.reads_pinned = spec.reads_pinned;
        Ok(Some(policy))
    }

    /// Resolve a confined `level` over `cwd`; `spec` supplies every other dimension
    /// (`reads_pinned` excepted).
    pub(super) fn build(level: Level, cwd: &Path, spec: &SandboxSpec) -> Result<Self, String> {
        let resolve_all = |v: &[String]| -> Result<Vec<PathBuf>, String> {
            Ok(dedup(
                v.iter()
                    .map(|p| resolve(&expand(p, cwd)))
                    .collect::<std::io::Result<Vec<_>>>()
                    .map_err(|e| e.to_string())?,
            ))
        };
        // `write = {...}` replaces the workspace root as the root set; `writable` adds to it
        let mut extra_raw: Vec<PathBuf> = spec.writable.iter().map(|p| mare_shared::paths::expand(p)).collect();
        extra_raw.extend(spec.write.iter().flatten().map(|p| expand(p, cwd)));
        let extra = dedup(extra_raw.iter().map(|p| validate_root(p)).collect::<Result<Vec<_>, _>>()?);
        // a missing field is the strictest value: no `network` = blocked,
        // at every level — "not written" never means "open"
        let network = match &spec.network {
            None | Some(NetworkSpec::Enabled(false)) => Network::Proxy(NetPolicy::deny_all()),
            Some(NetworkSpec::Enabled(true)) => Network::Open,
            Some(NetworkSpec::Rules(r)) => {
                Network::Proxy(NetPolicy::from_rules(r).map_err(|e| format!("sandbox.network: {e}"))?)
            }
        };
        let mut p = Self {
            level,
            root: resolve(cwd).map_err(|e| e.to_string())?,
            extra,
            root_writable: spec.write.is_none(),
            exclude_tmpdir_env_var: spec.exclude_tmpdir_env_var,
            exclude_slash_tmp: spec.exclude_slash_tmp,
            writable: vec![],
            readable: resolve_all(&spec.readable)?,
            deny_read: spec.deny_read.iter().map(|p| super::deny_path::build(p, cwd)).collect::<Result<Vec<_>, _>>()?,
            restrict_read: spec.restrict_read,
            reads_pinned: false,
            network,
            profile: spec.profile.clone(),
            unix_sockets: resolve_all(&spec.unix_sockets)?,
            accept_partial: {
                let mut v = vec![];
                for n in &spec.accept_partial {
                    v.extend(Cap::parse_accept(n)?);
                }
                v.sort();
                v.dedup();
                v
            },
            project_protected: project_resource_protected(cwd).map_err(|e| e.to_string())?,
        };
        p.writable = p.compute_writable();
        Ok(p)
    }
}

#[cfg(test)]
impl SandboxSpec {
    /// A spec setting only `network` (tests building a policy for a bare level).
    pub(crate) fn network_only(open: bool) -> Self {
        Self { network: Some(NetworkSpec::Enabled(open)), ..Self::default() }
    }
}
