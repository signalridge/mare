//! Policy-layer access checks, with the rules the spawned sandbox enforces.

use std::path::{Path, PathBuf};

use super::backend::backend;
use super::caps::Cap;
use super::roots::{SYSTEM_READ_ROOTS, is_write_device};
use super::{Backend, Denial, Network, Policy, SANDBOX_INSUFFICIENT, SANDBOX_UNAVAILABLE};
use crate::realpath::{expand, path_within, resolve};

#[derive(Clone)]
pub(crate) struct ProtectedHostMatcher {
    entries: Vec<(PathBuf, Option<PathBuf>, super::protected::HostShape)>,
}

impl ProtectedHostMatcher {
    pub(crate) fn load() -> Self {
        let entries = super::protected::host_protected()
            .into_iter()
            .map(|entry| {
                let resolved = resolve(&entry.path).ok();
                (entry.path, resolved, entry.shape)
            })
            .collect();
        Self { entries }
    }

    pub(crate) fn matches_part(&self, part: &Path) -> bool {
        self.entries.iter().any(|(raw, resolved, _)| {
            path_within(part, raw) || resolved.as_ref().is_none_or(|resolved_entry| path_within(part, resolved_entry))
        })
    }

    pub(crate) fn matches_resolved(&self, resolved_path: &Path, include_ancestors: bool) -> bool {
        self.entries.iter().any(|(_, resolved, shape)| {
            let Some(resolved_entry) = resolved else {
                return true;
            };
            match shape {
                super::protected::HostShape::Dir => {
                    path_within(resolved_path, resolved_entry)
                        || (include_ancestors && path_within(resolved_entry, resolved_path))
                }
                super::protected::HostShape::File => {
                    resolved_path == resolved_entry || (include_ancestors && path_within(resolved_entry, resolved_path))
                }
            }
        })
    }
}

fn is_protected_host_token_path(path: &Path, include_ancestors: bool) -> bool {
    let Some(resolved_path) = super::deny_path::access_path(path) else {
        return true;
    };
    ProtectedHostMatcher::load().matches_resolved(&resolved_path, include_ancestors)
}

#[derive(Debug)]
pub enum ReadCheckError {
    Denied { denial: Denial, host_protected: bool },
    Io(std::io::Error),
}

/// Failure from resolving and checking a path across one or more sandbox read policies.
#[derive(Debug)]
pub enum ReadPoliciesError {
    Denied { policy_index: usize, denial: Denial, host_protected: bool },
    Io(std::io::Error),
}

pub(crate) fn resolve_and_check_read_policies(
    policies: &[&Policy],
    path: &Path,
    cwd: &Path,
) -> Result<mare_shared::paths::ResolvedPath, ReadPoliciesError> {
    if policies.is_empty() {
        return mare_shared::paths::resolve_path(path).map_err(ReadPoliciesError::Io);
    }

    let p = expand(&path.to_string_lossy(), cwd);
    let deny = |policy_index: usize, denied_path: &Path, host_protected: bool| ReadPoliciesError::Denied {
        policy_index,
        denial: Denial { kind: "read", path: Some(denied_path.to_string_lossy().into_owned()), host: None },
        host_protected,
    };

    for (idx, pol) in policies.iter().enumerate() {
        if !pol.deny_read.is_empty()
            && pol.deny_read.iter().any(|d| d.is_dir.is_none() || super::deny_path::validate(d).is_err())
        {
            return Err(deny(idx, &p, false));
        }
    }

    let protected = ProtectedHostMatcher::load();
    let mut policy_denied: Option<(usize, bool)> = None;
    let mut last_part: Option<PathBuf> = None;
    let resolved = mare_shared::paths::resolve_path_checked(&p, |part| {
        let is_host = protected.matches_part(part);
        for (idx, pol) in policies.iter().enumerate() {
            if pol.deny_read.iter().any(|d| path_within(part, &d.input) || path_within(part, &d.target)) {
                policy_denied = Some((idx, false));
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied by sandbox policy"));
            }
        }
        if is_host {
            policy_denied = Some((0, true));
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied by sandbox policy"));
        }
        last_part = Some(part.to_path_buf());
        Ok(())
    });

    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(io_err) => {
            if let Some((idx, host_protected)) = policy_denied {
                return Err(deny(idx, &p, host_protected));
            }
            let probe = last_part.as_deref().unwrap_or(&p);
            for (idx, pol) in policies.iter().enumerate() {
                if pol.restrict_read && !pol.path_in_allowed_read_roots(probe) {
                    return Err(deny(idx, &p, false));
                }
            }
            return Err(ReadPoliciesError::Io(io_err));
        }
    };

    for candidate in [&resolved.logical, &resolved.physical] {
        let is_host = protected.matches_resolved(candidate, false);
        for (idx, pol) in policies.iter().enumerate() {
            if pol.deny_read.iter().any(|d| path_within(candidate, &d.target)) {
                return Err(deny(idx, candidate, false));
            }
        }
        if is_host {
            return Err(deny(0, candidate, true));
        }
    }
    for (idx, pol) in policies.iter().enumerate() {
        if pol.restrict_read && !pol.path_in_allowed_read_roots(&resolved.physical) {
            return Err(deny(idx, &resolved.physical, false));
        }
    }
    Ok(resolved)
}

/// Evaluate `policies` for a dangling symlink (`link_path` -> `target`) without failing on
/// `NotFound` of the dangling target itself. Returns `Ok(true)` if allowed, `Ok(false)` if
/// matched as a host-protected secret path (which directory listings omit silently), or `Err` on
/// an explicit policy denial or non-`NotFound` ancestor I/O failure.
pub(crate) fn check_dangling_read_policies(
    policies: &[Policy],
    link_path: &Path,
    target: &Path,
    cwd: &Path,
) -> Result<bool, ReadPoliciesError> {
    if policies.is_empty() {
        return Ok(true);
    }

    let refs: Vec<&Policy> = policies.iter().collect();
    let protected = ProtectedHostMatcher::load();
    let deny = |policy_index: usize, denied_path: &Path| ReadPoliciesError::Denied {
        policy_index,
        denial: Denial { kind: "read", path: Some(denied_path.to_string_lossy().into_owned()), host: None },
        host_protected: false,
    };

    for (idx, pol) in policies.iter().enumerate() {
        if !pol.deny_read.is_empty()
            && pol.deny_read.iter().any(|d| d.is_dir.is_none() || super::deny_path::validate(d).is_err())
        {
            return Err(deny(idx, link_path));
        }
    }

    let link_expanded = expand(&link_path.to_string_lossy(), cwd);
    let link_lexical = mare_shared::paths::lexical(&link_expanded);

    let check_one = |candidate: &Path, is_link_self: bool| -> Result<bool, ReadPoliciesError> {
        let mut expanded = expand(&candidate.to_string_lossy(), cwd);
        let mut lexical = mare_shared::paths::lexical(&expanded);
        // `link_path -> target` already consumed 1 hop when evaluating `target`.
        let mut hops = usize::from(!is_link_self);

        'hop: loop {
            if protected.matches_part(&lexical) || protected.matches_resolved(&lexical, false) {
                return Ok(false);
            }
            for (idx, pol) in policies.iter().enumerate() {
                if pol.deny_read.iter().any(|d| {
                    path_within(&lexical, &d.input)
                        || path_within(&lexical, &d.target)
                        || path_within(&expanded, &d.input)
                        || path_within(&expanded, &d.target)
                }) {
                    return Err(deny(idx, &lexical));
                }
            }

            // Walk up to the deepest existing non-self ancestor so we resolve symlinks in real
            // ancestor directories without failing `NotFound` on dangling symlink targets.
            let mut anc =
                if is_link_self { lexical.parent().unwrap_or(&lexical).to_path_buf() } else { lexical.clone() };
            let mut tail: Vec<std::ffi::OsString> = if is_link_self {
                lexical.file_name().map(|n| vec![n.to_os_string()]).unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut anc_resolved = None;
            loop {
                let skip_self = !is_link_self && anc == link_lexical;
                if !skip_self {
                    match std::fs::symlink_metadata(&anc) {
                        Ok(m) => match resolve_and_check_read_policies(&refs, &anc, cwd) {
                            Ok(r) => {
                                anc_resolved = Some(r);
                                break;
                            }
                            Err(ReadPoliciesError::Denied { host_protected: true, .. }) => return Ok(false),
                            Err(ReadPoliciesError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                                // `anc` itself (or an intermediate symlink) is another dangling symlink:
                                // check its resolved parent + link entry first, then hop to its target.
                                if !is_link_self && m.file_type().is_symlink() {
                                    hops += 1;
                                    if hops > 40 {
                                        return Err(ReadPoliciesError::Io(std::io::Error::new(
                                            std::io::ErrorKind::InvalidInput,
                                            "too many symbolic links",
                                        )));
                                    }
                                    let link_base = if let (Some(p), Some(name)) = (anc.parent(), anc.file_name()) {
                                        match resolve_and_check_read_policies(&refs, p, cwd) {
                                            Ok(rp) => {
                                                let entry_path = rp.physical.join(name);
                                                if protected.matches_part(&entry_path)
                                                    || protected.matches_resolved(&entry_path, false)
                                                {
                                                    return Ok(false);
                                                }
                                                for (idx, pol) in policies.iter().enumerate() {
                                                    if pol.deny_read.iter().any(|d| {
                                                        path_within(&entry_path, &d.input)
                                                            || path_within(&entry_path, &d.target)
                                                    }) {
                                                        return Err(deny(idx, &entry_path));
                                                    }
                                                    if pol.restrict_read && !pol.path_in_allowed_read_roots(&entry_path)
                                                    {
                                                        return Err(deny(idx, &entry_path));
                                                    }
                                                }
                                                rp.physical
                                            }
                                            Err(ReadPoliciesError::Denied { host_protected: true, .. }) => {
                                                return Ok(false);
                                            }
                                            Err(err) => return Err(err),
                                        }
                                    } else {
                                        anc.clone()
                                    };
                                    let raw_next = match std::fs::read_link(&anc) {
                                        Ok(t) => t,
                                        Err(re) if re.kind() == std::io::ErrorKind::NotFound => {
                                            // Race: treat missing link as missing suffix on resolved parent.
                                            let Some(name) = anc.file_name() else { break };
                                            tail.push(name.to_os_string());
                                            let Some(parent) = anc.parent() else { break };
                                            anc = parent.to_path_buf();
                                            continue;
                                        }
                                        Err(re) => return Err(ReadPoliciesError::Io(re)),
                                    };
                                    let mut next =
                                        if raw_next.is_absolute() { raw_next } else { link_base.join(&raw_next) };
                                    for comp in tail.into_iter().rev() {
                                        next.push(comp);
                                    }
                                    expanded = expand(&next.to_string_lossy(), cwd);
                                    lexical = mare_shared::paths::lexical(&expanded);
                                    continue 'hop;
                                }
                            }
                            Err(err) => return Err(err),
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(ReadPoliciesError::Io(e)),
                    }
                }
                let Some(name) = anc.file_name() else {
                    break;
                };
                tail.push(name.to_os_string());
                let Some(parent) = anc.parent() else {
                    break;
                };
                anc = parent.to_path_buf();
            }

            let mut full = anc_resolved.map(|r| r.physical).unwrap_or_else(|| anc.clone());
            for comp in tail.into_iter().rev() {
                full.push(comp);
            }
            if protected.matches_part(&full) || protected.matches_resolved(&full, false) {
                return Ok(false);
            }
            for (idx, pol) in policies.iter().enumerate() {
                if pol.deny_read.iter().any(|d| path_within(&full, &d.input) || path_within(&full, &d.target)) {
                    return Err(deny(idx, &full));
                }
                if pol.restrict_read && !pol.path_in_allowed_read_roots(&full) {
                    return Err(deny(idx, &full));
                }
            }
            return Ok(true);
        }
    };

    if !check_one(link_path, true)? {
        return Ok(false);
    }
    check_one(target, false)
}

impl Policy {
    pub fn can_write_deny_read(&self, path: &Path) -> bool {
        if is_protected_host_token_path(path, true) {
            return false;
        }
        if !self.deny_read.is_empty() {
            if self.deny_read.iter().any(|d| d.is_dir.is_none()) {
                return false;
            }
            if self.deny_read.iter().any(|d| super::deny_path::validate(d).is_err()) {
                return false;
            }
            let Some(p) = super::deny_path::access_path(path) else { return false };
            // Mutation of a denied path or one of its ancestors can move protected content
            // into view; snapshots also read pre-existing contents during writes and renames.
            if self.deny_read.iter().any(|d| path_within(&p, &d.target) || path_within(&d.target, &p)) {
                return false;
            }
        }
        true
    }

    pub fn can_write(&self, path: &Path) -> bool {
        if !self.can_write_deny_read(path) {
            return false;
        }
        let Ok(p) = resolve(path) else { return false };
        if is_write_device(&p) {
            return true;
        }
        if !self.writable.iter().any(|r| p.starts_with(r)) {
            return false;
        }
        // `.git` / `.mare` (and their ancestors against rename/removal) stay read-only inside
        // writable roots unless explicitly granted (
        // protocol/src/permissions.rs read-only subpaths); compared case-insensitively on
        // macOS/Windows, where `.GIT/config` is the same file.
        !self.protected_subpaths().iter().any(|s| path_within(&p, s) || path_within(s, &p))
            || self.granted_in_protected().iter().any(|g| path_within(&p, g))
    }

    pub fn is_host_protected_path(&self, path: &Path) -> bool {
        is_protected_host_token_path(path, false)
    }

    /// Compile an owned, reusable read matcher for directory walks/watches so protected host
    /// paths, `deny_read` validation, and canonical `read_roots` are resolved once per scan.
    pub(crate) fn read_matcher(&self) -> PolicyReadMatcher {
        #[cfg(test)]
        READ_MATCHER_BUILD_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let protected = ProtectedHostMatcher::load();
        let deny_valid = self.deny_read.is_empty()
            || !self.deny_read.iter().any(|d| d.is_dir.is_none() || super::deny_path::validate(d).is_err());
        let deny_targets =
            if deny_valid { self.deny_read.iter().map(|d| d.target.clone()).collect() } else { Vec::new() };
        let read_roots = if self.restrict_read { self.read_roots().unwrap_or_default() } else { Vec::new() };
        PolicyReadMatcher { protected, deny_valid, deny_targets, restrict_read: self.restrict_read, read_roots }
    }

    pub fn can_read(&self, path: &Path) -> bool {
        self.read_matcher().can_read(path)
    }

    fn path_in_allowed_read_roots(&self, candidate: &Path) -> bool {
        let roots = self.read_roots().unwrap_or_default();
        if roots.iter().any(|r| candidate.starts_with(r)) || SYSTEM_READ_ROOTS.iter().any(|r| candidate.starts_with(r))
        {
            return true;
        }
        if let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name())
            && let Ok(canon_parent) = dunce::canonicalize(parent)
        {
            let joined = canon_parent.join(name);
            return roots.iter().any(|r| joined.starts_with(r))
                || SYSTEM_READ_ROOTS.iter().any(|r| joined.starts_with(r));
        }
        false
    }

    /// Failure from resolving and checking a path across one or more sandbox read policies.
    pub fn resolve_and_check_read(
        &self,
        path: &Path,
        cwd: &Path,
    ) -> Result<mare_shared::paths::ResolvedPath, ReadCheckError> {
        match resolve_and_check_read_policies(&[self], path, cwd) {
            Ok(resolved) => Ok(resolved),
            Err(ReadPoliciesError::Denied { denial, host_protected, .. }) => {
                Err(ReadCheckError::Denied { denial, host_protected })
            }
            Err(ReadPoliciesError::Io(err)) => Err(ReadCheckError::Io(err)),
        }
    }
}

#[cfg(test)]
static READ_MATCHER_BUILD_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn take_read_matcher_build_count() -> usize {
    READ_MATCHER_BUILD_COUNT.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Precompiled per-scan read policy matcher avoiding repeated `ProtectedHostMatcher::load()`,
/// `deny_read` validation, `read_roots()` canonicalization, and duplicate path resolution.
#[derive(Clone)]
pub(crate) struct PolicyReadMatcher {
    protected: ProtectedHostMatcher,
    deny_valid: bool,
    deny_targets: Vec<PathBuf>,
    restrict_read: bool,
    read_roots: Vec<PathBuf>,
}

impl PolicyReadMatcher {
    pub(crate) fn can_read(&self, path: &Path) -> bool {
        if !self.deny_valid {
            return false;
        }
        let Some(resolved) = super::deny_path::access_path(path) else {
            return false;
        };
        if self.protected.matches_resolved(&resolved, false) {
            return false;
        }
        if self.deny_targets.iter().any(|target| path_within(&resolved, target)) {
            return false;
        }
        if !self.restrict_read {
            return true;
        }
        self.read_roots.iter().any(|r| resolved.starts_with(r))
            || SYSTEM_READ_ROOTS.iter().any(|r| resolved.starts_with(r))
    }
}

impl Policy {
    /// Resolve `path` component-by-component while enforcing protected host paths and `deny_read`
    /// across `policies` before touching metadata on any component, failing closed for restricted
    /// reads outside allowed read roots while preserving genuine OS I/O errors (`EACCES`, `ELOOP`,
    /// `ENOTDIR`, `ENOENT`) on paths allowed by all policies.
    pub fn resolve_and_check_read_policies(
        policies: &[&Self],
        path: &Path,
        cwd: &Path,
    ) -> Result<mare_shared::paths::ResolvedPath, ReadPoliciesError> {
        resolve_and_check_read_policies(policies, path, cwd)
    }

    /// The marker used in tool results for a refused file access.
    pub fn denied_marker(&self) -> String {
        self.level.marker()
    }

    /// The marker for one denial: file accesses are [`Level::marker`] plus the access and the
    /// denied path when the evidence names it (`[sandbox: file access denied under
    /// workspace-write mode: write /etc/x]`), so the user and the model see what was refused.
    ///
    /// [`Level::marker`]: crate::ossandbox::Level::marker
    pub fn denial_marker(&self, d: &Denial) -> String {
        match d.kind {
            "network" => format!(
                "[sandbox: network access{} denied under {} mode]",
                d.host.as_ref().map(|h| format!(" to {h}")).unwrap_or_default(),
                self.level.as_str()
            ),
            "unavailable" => format!("[sandbox: unavailable — {SANDBOX_UNAVAILABLE}]"),
            "insufficient" => format!(
                "[sandbox: {SANDBOX_INSUFFICIENT} — {} not enforceable here]",
                d.path.as_deref().unwrap_or("a required capability")
            ),
            kind @ ("write" | "read") if d.path.is_some() => format!(
                "[sandbox: file access denied under {} mode: {kind} {}]",
                self.level.as_str(),
                d.path.as_deref().unwrap_or_default()
            ),
            _ => self.level.marker(),
        }
    }

    /// Check one operation with the same rules the spawned sandbox enforces: `op` = "write" |
    /// "read" (target = path, relative to `cwd`), "network" (target = host, host:port or URL;
    /// "unix:<path>" for Unix sockets) or "exec" (refused only without a usable backend).
    pub fn check(&self, op: &str, target: &str, cwd: &Path) -> Result<(), Denial> {
        match op {
            "write" | "read" => {
                let p = expand(target, cwd);
                let ok = if op == "write" { self.can_write(&p) } else { self.can_read(&p) };
                if ok {
                    Ok(())
                } else {
                    Err(Denial {
                        kind: if op == "write" { "write" } else { "read" },
                        path: Some(p.to_string_lossy().into_owned()),
                        host: None,
                    })
                }
            }
            "network" => match &self.network {
                Network::Open => Ok(()),
                Network::Proxy(np) => {
                    // Unix sockets reach local daemons: under a restricted network only the
                    // explicitly listed ones — the same list the kernel profile allows
                    if let Some(sock) = target.strip_prefix("unix:") {
                        let Ok(p) = resolve(&expand(sock, cwd)) else {
                            return Err(Denial { kind: "network", path: None, host: Some("unix socket".into()) });
                        };
                        return if self.allowed_unix_sockets().contains(&p) {
                            Ok(())
                        } else {
                            Err(Denial { kind: "network", path: None, host: Some(format!("unix:{}", p.display())) })
                        };
                    }
                    let host = host_of(target);
                    if np.check_host(&host).is_ok() {
                        Ok(())
                    } else {
                        Err(Denial { kind: "network", path: None, host: Some(host) })
                    }
                }
            },
            // the same matching a spawn does
            "exec" => {
                let b = backend();
                if b == Backend::None {
                    return Err(Denial { kind: "unavailable", path: None, host: None });
                }
                let refused: Vec<&str> =
                    self.missing(b).into_iter().filter(|c| !self.accept_partial.contains(c)).map(Cap::name).collect();
                if refused.is_empty() {
                    Ok(())
                } else {
                    Err(Denial { kind: "insufficient", path: Some(refused.join(",")), host: None })
                }
            }
            _ => Err(Denial { kind: "write", path: Some(target.to_string()), host: None }),
        }
    }
}

/// `https://user@host:443/x` / `host:443` / `[::1]:80` / `unix:/p` → the host part.
pub(super) fn host_of(target: &str) -> String {
    if target.starts_with("unix:") {
        return target.to_string();
    }
    let t = target.split("://").nth(1).unwrap_or(target);
    let t = t.split(['/', '?', '#']).next().unwrap_or(t);
    let t = t.rsplit_once('@').map_or(t, |(_, h)| h);
    if let Some(rest) = t.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_string();
    }
    match t.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
        _ => t.to_string(),
    }
}
