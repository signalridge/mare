//! Linux bubblewrap: a policy's arguments.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::level::Level;
use super::{Network, Policy};

pub(super) struct ProtectionPlan {
    pub binds: Vec<PathBuf>,
    pub masks: Vec<PathBuf>,
    pub grants: Vec<PathBuf>,
}

// Do not pass `--new-session`: PTY children run inside mare's own PTY, and detaching the
// controlling terminal breaks ^C (SIGINT), job control, and `/dev/tty`.
const BWRAP_BASE_NO_USERNS: &[&str] = &[
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--unshare-pid",
    "--proc",
    "/proc",
    "--die-with-parent",
    "--unshare-ipc",
    "--cap-drop",
    "ALL",
];

const BWRAP_BASE_WITH_USERNS: &[&str] = &[
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--unshare-pid",
    "--proc",
    "/proc",
    "--die-with-parent",
    "--unshare-ipc",
    "--cap-drop",
    "ALL",
    "--unshare-user",
];

/// Trusted absolute path to `bwrap`, probed once before any `PATH` mutation (e.g. askpass shims).
fn is_safe_exec(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(p) else { return false };
        if !meta.is_file() || (meta.mode() & 0o111) == 0 || (meta.mode() & 0o002) != 0 {
            return false;
        }
        if let Some(parent) = p.parent()
            && let Ok(pm) = std::fs::metadata(parent)
            && (pm.mode() & 0o002) != 0
        {
            return false;
        }
        true
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

pub(crate) fn bwrap_exec() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        const TRUSTED: &[&str] =
            &["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap", "/run/current-system/sw/bin/bwrap"];
        for cand in TRUSTED {
            let p = Path::new(cand);
            if is_safe_exec(p) {
                return (*cand).to_string();
            }
        }
        if let Ok(found) = which::which("bwrap")
            && found.is_absolute()
            && !found.to_string_lossy().contains("mare-askpass")
            && is_safe_exec(&found)
        {
            return found.to_string_lossy().into_owned();
        }
        "bwrap".to_string()
    })
}

/// Base bubblewrap flags, enabling `--unshare-user` unless unprivileged user namespaces are
/// kernel-blocked in this environment (fallback only when the probe fails).
pub(super) fn bwrap_base_args() -> &'static [&'static str] {
    static USE_USERNS: OnceLock<bool> = OnceLock::new();
    let ok = *USE_USERNS.get_or_init(|| {
        let mut args = BWRAP_BASE_WITH_USERNS.to_vec();
        args.extend(["--", "true"]);
        let supported = std::process::Command::new(bwrap_exec())
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !supported {
            tracing::warn!("bwrap --unshare-user unavailable in this environment; falling back without --unshare-user");
        }
        supported
    });
    if ok { BWRAP_BASE_WITH_USERNS } else { BWRAP_BASE_NO_USERNS }
}

impl Policy {
    /// bubblewrap arguments: host root read-only, fresh /dev, private PID
    /// namespace with its own /proc; workspace-write mounts an intentional private ephemeral
    /// `--tmpfs /tmp` (isolating host `/tmp` from child `/tmp`), binds workspace roots, and binds
    /// or materializes `$TMPDIR` when enabled.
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
        let tmpdir_env = std::env::var_os("TMPDIR").filter(|v| !v.is_empty());
        self.bwrap_args_with_plan_for_tmpdir(cwd, bridge, plan, tmpdir_env.as_deref())
    }

    pub(super) fn bwrap_args_with_plan_for_tmpdir(
        &self,
        cwd: &Path,
        bridge: Option<&[&Path]>,
        plan: Option<&ProtectionPlan>,
        tmpdir_env: Option<&std::ffi::OsStr>,
    ) -> Vec<String> {
        let mut a: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
        // restricted reads: an empty root with only the readable roots on it (crate::read_mask)
        let masked = crate::read_mask::visible(self).is_some_and(|v| crate::read_mask::bwrap_mask(&mut a, &v));
        let bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        };
        let ro_bind = |a: &mut Vec<String>, p: &Path| {
            let s = p.to_string_lossy().into_owned();
            a.extend(["--ro-bind".into(), s.clone(), s]);
        };
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        let (writable_binds, emitted_parent_ro, parent_ro_binds, host_entries) = if self.level == Level::WorkspaceWrite
        {
            let mut ws_ordered = self.workspace_roots();
            // Mount shallower workspace roots before nested descendants so outer binds do not
            // overmount inner workspace binds or parent locks sitting between them.
            ws_ordered.sort_by_key(|w| w.components().count());
            let ws_res: Vec<PathBuf> =
                ws_ordered.iter().map(|w| crate::realpath::resolve(w).unwrap_or_else(|_| w.clone())).collect();
            let tmpdir = bwrap_tmpdir_actions_with_env(self, &ws_ordered, tmpdir_env);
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
            let writable_binds = bwrap_writable_binds_from(&ws_ordered, &tmpdir.binds, &plan.grants);
            let (parent_ro_binds, host_entries) = collect_host_protection_mounts(self, &writable_binds);
            let mut emitted_parent_ro = vec![false; parent_ro_binds.len()];

            if !self.exclude_slash_tmp {
                a.extend(["--tmpfs".into(), "/tmp".into()]);
            }
            // Bind/materialize TMPDIR before workspace roots so an ancestor TMPDIR (such as a
            // test runner scratch root) cannot overmount workspace directories underneath it.
            for r in &tmpdir.binds {
                bind(&mut a, r);
            }
            for d in &tmpdir.dirs {
                a.extend(["--dir".into(), d.to_string_lossy().into_owned()]);
            }
            if let Some(dir) = &tmpdir.setenv_tmpdir {
                a.extend(["--setenv".into(), "TMPDIR".into(), dir.to_string_lossy().into_owned()]);
            }
            // Lock any ancestor parent directories (e.g. a shared scratch dir under TMPDIR
            // holding both MARE_HOME and workspace) BEFORE mounting descendant workspace binds,
            // so the parent entry stays immutable while the workspace bind mounts writable on top.
            for (i, p) in parent_ro_binds.iter().enumerate() {
                if !ws_res.iter().any(|w| p != w && p.starts_with(w)) && ws_res.iter().any(|w| w.starts_with(p)) {
                    ro_bind(&mut a, p);
                    emitted_parent_ro[i] = true;
                }
            }
            for (idx, r) in ws_ordered.iter().enumerate() {
                bind(&mut a, r);
                for (i, p) in parent_ro_binds.iter().enumerate() {
                    if !emitted_parent_ro[i]
                        && !ws_res[idx + 1..].iter().any(|w| p != w && p.starts_with(w))
                        && ws_res[idx + 1..].iter().any(|w| w.starts_with(p))
                    {
                        ro_bind(&mut a, p);
                        emitted_parent_ro[i] = true;
                    }
                }
            }
            for p in &plan.masks {
                let s = p.to_string_lossy().into_owned();
                a.extend(["--perms".into(), "555".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
            }
            for p in &plan.binds {
                ro_bind(&mut a, p);
            }
            for g in &plan.grants {
                bind(&mut a, g);
            }
            (writable_binds, emitted_parent_ro, parent_ro_binds, host_entries)
        } else {
            let (parent_ro_binds, host_entries) = collect_host_protection_mounts(self, &[]);
            let emitted_parent_ro = vec![false; parent_ro_binds.len()];
            (Vec::new(), emitted_parent_ro, parent_ro_binds, host_entries)
        };
        // after the /tmp tmpfs and the empty root's binds, before the seal: visible either way
        for p in bridge.unwrap_or_default() {
            ro_bind(&mut a, p);
        }
        // In an unprivileged user namespace, host root (UID 0) is unmapped and appears as
        // overflowuid (65534). OpenSSH rejects included system config files unless owned by
        // UID 0 or `getuid()`. Mirror readable, safe, root-owned OpenSSH system client configs
        // as read-only user-owned copies before `deny_read` and `BWRAP_SEAL`.
        #[cfg(target_os = "linux")]
        {
            let (ssh_mounts, lock_staging_dir) = openssh_userns_mounts(self, &writable_binds);
            for (staged, dest) in ssh_mounts {
                a.extend([
                    "--ro-bind".into(),
                    staged.to_string_lossy().into_owned(),
                    dest.to_string_lossy().into_owned(),
                ]);
            }
            if let Some(dir) = lock_staging_dir {
                ro_bind(&mut a, &dir);
            }
        }
        // Lock down remaining parent directories of `host_protected` inside any writable bind
        // BEFORE `deny_read` and `host_protected` masks so a confined process cannot rename a
        // parent directory (e.g. `MARE_HOME/state`) and replace it with a symlink.
        for (i, p) in parent_ro_binds.iter().enumerate() {
            if !emitted_parent_ro[i] {
                ro_bind(&mut a, p);
            }
        }
        // Apply denies (explicit and default credential stores) after every host bind and bridge
        // mount. Also mask registered host secret paths from `protected::host_protected()`
        // unconditionally so confined commands cannot read tokens even if generated after the
        // sandbox starts.
        let mut covered: Vec<PathBuf> = Vec::new();
        let credentials = self.credential_masks();
        let mut entries: Vec<_> = self.deny_read.iter().chain(&credentials).collect();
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
        for (entry, resolved) in host_entries {
            if covered.iter().any(|parent| resolved.starts_with(parent)) {
                continue;
            }
            let s = resolved.to_string_lossy().into_owned();
            match entry.shape {
                super::protected::HostShape::Dir if std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) => {
                    a.extend(["--perms".into(), "000".into(), "--tmpfs".into(), s.clone(), "--remount-ro".into(), s]);
                    covered.push(resolved);
                }
                super::protected::HostShape::Dir | super::protected::HostShape::File if resolved.exists() => {
                    a.extend(["--ro-bind".into(), "/dev/null".into(), s]);
                }
                super::protected::HostShape::Dir | super::protected::HostShape::File => {}
            }
        }
        // Mask WSL2/WSLg host-bridge and duplicate distro root if present so confined commands
        // cannot invoke unconfined Windows binaries or bypass masked paths through them.
        for wsl_path in ["/run/WSL", "/mnt/wslg/distro"] {
            if Path::new(wsl_path).exists() {
                a.extend([
                    "--perms".into(),
                    "000".into(),
                    "--tmpfs".into(),
                    wsl_path.into(),
                    "--remount-ro".into(),
                    wsl_path.into(),
                ]);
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

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TmpdirBwrapActions {
    pub binds: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    pub setenv_tmpdir: Option<PathBuf>,
}

fn is_slash_tmp(path: &Path, slash_tmp_canon: Option<&Path>) -> bool {
    path == Path::new("/tmp") || slash_tmp_canon.is_some_and(|st| path == st)
}

/// Whether any non-root prefix of `raw` refers to `/tmp` (lexically or physically), catching
/// paths such as `/var/../tmp/alias/../..` whose canonical and lexical targets both leave `/tmp`.
fn traverses_slash_tmp(raw: &Path, slash_tmp: Option<&Path>) -> bool {
    let mut prefix = PathBuf::new();
    for comp in raw.components() {
        prefix.push(comp);
        if matches!(comp, std::path::Component::RootDir) {
            continue;
        }
        if mare_shared::paths::lexical(&prefix) == Path::new("/tmp")
            || is_slash_tmp(&prefix, slash_tmp)
            || dunce::canonicalize(&prefix).ok().is_some_and(|canon| is_slash_tmp(&canon, slash_tmp))
        {
            return true;
        }
    }
    false
}

fn bwrap_tmpdir_actions(policy: &Policy, writable_roots: &[PathBuf]) -> TmpdirBwrapActions {
    let tmpdir_env = std::env::var_os("TMPDIR");
    bwrap_tmpdir_actions_with_env(policy, writable_roots, tmpdir_env.as_deref())
}

fn bwrap_tmpdir_actions_with_env(
    policy: &Policy,
    writable_roots: &[PathBuf],
    tmpdir_env: Option<&std::ffi::OsStr>,
) -> TmpdirBwrapActions {
    if policy.level != Level::WorkspaceWrite || policy.exclude_tmpdir_env_var {
        return TmpdirBwrapActions::default();
    }
    let tmpdir_env = tmpdir_env.filter(|v| !v.is_empty());
    let fallback = tmpdir_env.is_none().then(std::env::temp_dir);
    bwrap_tmpdir_actions_for(policy, writable_roots, tmpdir_env, fallback.as_deref())
}

pub(super) fn bwrap_tmpdir_actions_for(
    policy: &Policy,
    writable_roots: &[PathBuf],
    tmpdir_env: Option<&std::ffi::OsStr>,
    fallback_temp_dir: Option<&Path>,
) -> TmpdirBwrapActions {
    let mut actions = TmpdirBwrapActions::default();
    if policy.level != Level::WorkspaceWrite || policy.exclude_tmpdir_env_var {
        return actions;
    }
    let slash_tmp = dunce::canonicalize("/tmp").ok();
    let visible = (policy.restrict_read && policy.reads_pinned).then(|| crate::read_mask::visible(policy)).flatten();
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(value) = tmpdir_env.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            candidates.push((path, true));
        }
    }
    if let Some(std_tmp) = fallback_temp_dir
        && std_tmp.is_absolute()
    {
        let std_canon = dunce::canonicalize(std_tmp).ok();
        if std_canon.as_deref() != slash_tmp.as_deref() && !is_slash_tmp(std_tmp, slash_tmp.as_deref()) {
            candidates.push((std_tmp.to_path_buf(), false));
        }
    }

    for (raw, from_tmpdir_env) in candidates {
        match dunce::canonicalize(&raw) {
            Ok(canon) if canon.is_dir() => {
                let lex = mare_shared::paths::lexical(&raw);
                let hits_slash_tmp = traverses_slash_tmp(&raw, slash_tmp.as_deref());
                if is_slash_tmp(&canon, slash_tmp.as_deref()) {
                    if from_tmpdir_env
                        && !policy.exclude_slash_tmp
                        && hits_slash_tmp
                        && raw != Path::new("/tmp")
                        && !is_slash_tmp(&raw, slash_tmp.as_deref())
                        && actions.setenv_tmpdir.is_none()
                    {
                        actions.setenv_tmpdir = Some(PathBuf::from("/tmp"));
                    }
                    // Intentional private `--tmpfs /tmp` isolates `/tmp`; never bind host `/tmp` over it.
                    continue;
                }
                let hidden_tmp_symlink = from_tmpdir_env && !policy.exclude_slash_tmp && hits_slash_tmp && raw != canon;
                if writable_roots.iter().any(|w| canon.starts_with(w)) {
                    if hidden_tmp_symlink && actions.setenv_tmpdir.is_none() {
                        actions.setenv_tmpdir = Some(canon);
                    }
                    continue;
                }
                if let Some(vis) = &visible
                    && !vis.iter().any(|v| canon.starts_with(v))
                {
                    if !policy.exclude_slash_tmp
                        && lex.starts_with("/tmp")
                        && !is_slash_tmp(&lex, slash_tmp.as_deref())
                        && !actions.dirs.contains(&lex)
                    {
                        actions.dirs.push(lex);
                    }
                    continue;
                }
                if !actions.binds.contains(&canon) {
                    actions.binds.push(canon.clone());
                }
                if hidden_tmp_symlink && actions.setenv_tmpdir.is_none() {
                    actions.setenv_tmpdir = Some(canon);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let lex = mare_shared::paths::lexical(&raw);
                if !policy.exclude_slash_tmp
                    && lex.starts_with("/tmp")
                    && !is_slash_tmp(&lex, slash_tmp.as_deref())
                    && !writable_roots.iter().any(|w| lex.starts_with(w))
                    && !actions.dirs.contains(&lex)
                {
                    actions.dirs.push(lex);
                }
            }
            Err(_) => {}
        }
    }
    actions
}

fn bwrap_writable_binds_from(workspace: &[PathBuf], tmpdir_binds: &[PathBuf], grants: &[PathBuf]) -> Vec<PathBuf> {
    let mut binds = Vec::with_capacity(workspace.len() + tmpdir_binds.len() + grants.len());
    binds.extend(workspace.iter().cloned());
    binds.extend(tmpdir_binds.iter().cloned());
    binds.extend(grants.iter().cloned());
    binds
}

fn bwrap_writable_binds(policy: &Policy, grants: Option<&[PathBuf]>) -> Vec<PathBuf> {
    if policy.level != Level::WorkspaceWrite {
        return Vec::new();
    }
    let workspace = policy.workspace_roots();
    let tmpdir = bwrap_tmpdir_actions(policy, &workspace);
    match grants {
        Some(g) => bwrap_writable_binds_from(&workspace, &tmpdir.binds, g),
        None => {
            let owned = policy.granted_in_protected();
            bwrap_writable_binds_from(&workspace, &tmpdir.binds, &owned)
        }
    }
}

fn collect_host_protection_mounts(
    policy: &Policy,
    writable_binds: &[PathBuf],
) -> (Vec<PathBuf>, Vec<(super::protected::HostPath, PathBuf)>) {
    let mut parent_ro_binds: Vec<PathBuf> = Vec::new();
    let mut host_entries: Vec<(super::protected::HostPath, PathBuf)> = Vec::new();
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
        let Ok(resolved) = crate::realpath::resolve(&entry.path) else { continue };
        if resolved.starts_with("/proc") || resolved.starts_with("/dev") {
            continue;
        }
        let aliases = match host_protection_aliases(policy, &resolved, writable_binds) {
            Ok(aliases) => aliases,
            Err(e) => {
                tracing::warn!(
                    path = %resolved.display(),
                    error = %e,
                    "bwrap: cannot prove mount aliases for protected host path"
                );
                vec![resolved.clone()]
            }
        };
        for alias in aliases {
            if alias.starts_with("/proc") || alias.starts_with("/dev") {
                continue;
            }
            if entry.shape == super::protected::HostShape::Dir {
                for w in writable_binds {
                    if has_symlink_ancestor_under(&entry.path, w) || has_symlink_ancestor_under(&alias, w) {
                        continue;
                    }
                    if let Some(lock_target) = parent_lock_target(&alias, w)
                        && !parent_ro_binds.contains(&lock_target)
                    {
                        parent_ro_binds.push(lock_target);
                    }
                }
            }
            host_entries.push((entry.clone(), alias));
        }
    }
    (parent_ro_binds, host_entries)
}

#[cfg(target_os = "linux")]
const OPENSSH_SYSTEM_CONFIG_FILES: &[&str] = &["/etc/ssh/ssh_config", "/usr/etc/ssh/ssh_config"];
#[cfg(target_os = "linux")]
const OPENSSH_SYSTEM_CONFIG_DIRS: &[&str] = &["/etc/ssh/ssh_config.d", "/usr/etc/ssh/ssh_config.d"];
#[cfg(target_os = "linux")]
const MAX_OPENSSH_CONFIG_FILES: usize = 128;
#[cfg(target_os = "linux")]
const MAX_OPENSSH_CONFIG_BYTES: u64 = 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_OPENSSH_CONFIG_DEPTH: usize = 4;

#[cfg(target_os = "linux")]
fn bwrap_uses_userns() -> bool {
    use std::os::unix::fs::MetadataExt;
    if bwrap_base_args().contains(&"--unshare-user") {
        return true;
    }
    // Non-setuid bwrap implicitly creates an unprivileged user namespace even without `--unshare-user`.
    std::fs::metadata(bwrap_exec()).is_ok_and(|m| (m.mode() & 0o4000) == 0)
}

#[cfg(target_os = "linux")]
fn openssh_system_config_allowed(policy: &Policy, dest: &Path, visible_roots: Option<&[PathBuf]>) -> bool {
    if !policy.deny_read.is_empty() {
        if policy.deny_read.iter().any(|d| d.is_dir.is_none() || super::deny_path::validate(d).is_err()) {
            return false;
        }
        let Some(p) = super::deny_path::access_path(dest) else { return false };
        if policy.deny_read.iter().any(|d| super::path_within(&p, &d.target)) {
            return false;
        }
    }
    if let Some(vis) = visible_roots {
        let Ok(resolved) = crate::realpath::resolve(dest) else { return false };
        if !vis.iter().any(|r| resolved.starts_with(r)) {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn collect_openssh_dir(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_OPENSSH_CONFIG_DEPTH || out.len() >= MAX_OPENSSH_CONFIG_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if out.len() >= MAX_OPENSSH_CONFIG_FILES {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.is_file() {
            out.push(path);
        } else if meta.is_dir() {
            collect_openssh_dir(&path, depth + 1, out);
        }
    }
}

#[cfg(target_os = "linux")]
fn collect_openssh_system_configs(files: &[&Path], dirs: &[&Path]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for f in files {
        if out.len() >= MAX_OPENSSH_CONFIG_FILES {
            break;
        }
        if std::fs::metadata(f).is_ok_and(|m| m.is_file()) {
            out.push((*f).to_path_buf());
        }
    }
    for d in dirs {
        if std::fs::metadata(d).is_ok_and(|m| m.is_dir()) {
            collect_openssh_dir(d, 0, &mut out);
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn is_stageable_openssh_file(meta: &std::fs::Metadata, require_uid: Option<u32>) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file()
        && meta.len() <= MAX_OPENSSH_CONFIG_BYTES
        && require_uid.is_none_or(|uid| meta.uid() == uid)
        && (meta.mode() & 0o022) == 0
}

#[cfg(target_os = "linux")]
fn openssh_staging_dir() -> std::io::Result<PathBuf> {
    let dir = mare_shared::paths::cache_dir().join("bwrap-ssh");
    mare_shared::private::create_dir_all(&dir)?;
    if !mare_shared::private::is_private_owned_dir(&dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "OpenSSH bwrap staging directory has unsafe ownership or permissions",
        ));
    }
    Ok(dir)
}

#[cfg(target_os = "linux")]
fn stage_openssh_file(staging_dir: &Path, dest: &Path, require_uid: Option<u32>) -> std::io::Result<Option<PathBuf>> {
    use sha2::{Digest, Sha256};

    let meta = match std::fs::metadata(dest) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !is_stageable_openssh_file(&meta, require_uid) {
        return Ok(None);
    }
    let bytes = std::fs::read(dest)?;
    if bytes.len() as u64 > MAX_OPENSSH_CONFIG_BYTES {
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    hasher.update(dest.as_os_str().as_encoded_bytes());
    hasher.update([0u8]);
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let staged = staging_dir.join(format!("{}.conf", hex::encode(&digest[..16])));
    if mare_shared::private::is_private_owned_file(&staged)
        && std::fs::read(&staged).ok().as_deref() == Some(bytes.as_slice())
    {
        return Ok(Some(staged));
    }

    mare_shared::paths::write_atomic_cache(&staged, &bytes, mare_shared::paths::WriteMode::Private)?;
    Ok(Some(staged))
}

#[cfg(target_os = "linux")]
fn resolve_openssh_bind_target(policy: &Policy, dest: &Path, visible_roots: Option<&[PathBuf]>) -> Option<PathBuf> {
    if !openssh_system_config_allowed(policy, dest, visible_roots) {
        return None;
    }
    // `bwrap --ro-bind SRC DEST` calls `ensure_file(DEST)` before `pivot_root`. When `DEST` is a
    // symlink (e.g. Ubuntu 24.04's `/etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf -> /usr/...`),
    // `ensure_file` fails with ENOENT (`Can't create file at ...`). Bind onto the canonical target
    // instead so the symlink inside the sandbox resolves directly to the user-owned staged file.
    let resolved = dunce::canonicalize(dest).ok()?;
    let meta = std::fs::symlink_metadata(&resolved).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    if resolved.starts_with("/proc") || resolved.starts_with("/dev") {
        return None;
    }
    if policy.level == Level::WorkspaceWrite && !policy.exclude_slash_tmp && resolved.starts_with("/tmp") {
        return None;
    }
    if !openssh_system_config_allowed(policy, &resolved, visible_roots) {
        return None;
    }
    Some(resolved)
}

#[cfg(target_os = "linux")]
fn openssh_userns_mounts(policy: &Policy, writable_binds: &[PathBuf]) -> (Vec<(PathBuf, PathBuf)>, Option<PathBuf>) {
    if !bwrap_uses_userns() || matches!(&policy.network, Network::Proxy(n) if n.is_deny_all()) {
        return (Vec::new(), None);
    }
    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        return (Vec::new(), None);
    }
    let visible_roots = crate::read_mask::visible(policy);
    let files: Vec<&Path> = OPENSSH_SYSTEM_CONFIG_FILES.iter().map(Path::new).collect();
    let dirs: Vec<&Path> = OPENSSH_SYSTEM_CONFIG_DIRS.iter().map(Path::new).collect();
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<PathBuf> = collect_openssh_system_configs(&files, &dirs)
        .into_iter()
        .filter_map(|dest| resolve_openssh_bind_target(policy, &dest, visible_roots.as_deref()))
        .filter(|target| {
            seen.insert(target.clone())
                && std::fs::metadata(target).is_ok_and(|m| is_stageable_openssh_file(&m, Some(0)))
        })
        .collect();
    if candidates.is_empty() {
        return (Vec::new(), None);
    }
    let staging_dir = match openssh_staging_dir() {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "bwrap: cannot prepare user-owned OpenSSH system config staging directory; \
                 ssh inside user namespace may reject root-owned includes as unmapped UID 65534"
            );
            return (Vec::new(), None);
        }
    };
    let mut mounts = Vec::new();
    for target in candidates {
        match stage_openssh_file(&staging_dir, &target, Some(0)) {
            Ok(Some(staged)) => mounts.push((staged, target)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    path = %target.display(),
                    error = %e,
                    "bwrap: failed to stage user-owned OpenSSH system config copy; \
                     ssh inside user namespace may reject root-owned includes as unmapped UID 65534"
                );
            }
        }
    }
    if mounts.is_empty() {
        return (mounts, None);
    }
    let staging_resolved = crate::realpath::resolve(&staging_dir).unwrap_or_else(|_| staging_dir.clone());
    let in_writable_bind = writable_binds.iter().any(|w| {
        let w_res = crate::realpath::resolve(w).unwrap_or_else(|_| w.clone());
        staging_resolved.starts_with(&w_res)
    });
    let shadowed_by_tmpfs = policy.level == Level::WorkspaceWrite
        && !policy.exclude_slash_tmp
        && staging_resolved.starts_with("/tmp")
        && !in_writable_bind;
    let needs_lock = !shadowed_by_tmpfs && in_writable_bind;
    (mounts, needs_lock.then_some(staging_dir))
}

fn host_protection_aliases(
    policy: &Policy,
    resolved: &Path,
    writable_binds: &[PathBuf],
) -> std::io::Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let visible_roots = match crate::read_mask::visible(policy) {
            Some(mut roots) => {
                roots.extend(writable_binds.iter().cloned());
                roots.push(resolved.to_path_buf());
                roots
            }
            None => vec![PathBuf::from("/")],
        };
        super::mount_inspection::protection_aliases(&[resolved.to_path_buf()], &visible_roots)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, writable_binds);
        Ok(vec![resolved.to_path_buf()])
    }
}

fn has_symlink_ancestor_under(path: &Path, root: &Path) -> bool {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    let abs =
        if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let Ok(root_res) = crate::realpath::resolve(root) else { return true };
    let root_abs = mare_shared::paths::lexical(&if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(root)
    });

    let mut pending: VecDeque<OsString> = VecDeque::new();
    let mut out = PathBuf::new();
    let mut prefix_len = 0usize;
    for c in abs.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => {
                out.push(c.as_os_str());
                prefix_len = out.components().count();
            }
            other => pending.push_back(other.as_os_str().to_os_string()),
        }
    }

    let mut hops = 0usize;
    while let Some(name) = pending.pop_front() {
        if name == "." {
            continue;
        }
        if name == ".." {
            if out.components().count() > prefix_len {
                out.pop();
            }
            continue;
        }
        let cand = out.join(&name);
        let under_root =
            (cand != root_res && cand.starts_with(&root_res)) || (cand != root_abs && cand.starts_with(&root_abs));
        match std::fs::symlink_metadata(&cand) {
            Ok(m) if m.file_type().is_symlink() => {
                if under_root {
                    return true;
                }
                hops += 1;
                if hops > 40 {
                    out = cand;
                    continue;
                }
                let Ok(target) = std::fs::read_link(&cand) else {
                    out = cand;
                    continue;
                };
                let mut front: Vec<OsString> = Vec::new();
                if target.is_absolute() {
                    out = PathBuf::new();
                    prefix_len = 0;
                    for c in target.components() {
                        match c {
                            Component::Prefix(_) | Component::RootDir => {
                                out.push(c.as_os_str());
                                prefix_len = out.components().count();
                            }
                            other => front.push(other.as_os_str().to_os_string()),
                        }
                    }
                } else {
                    front.extend(target.components().map(|c| c.as_os_str().to_os_string()));
                }
                for f in front.into_iter().rev() {
                    pending.push_front(f);
                }
            }
            Ok(_) => out = cand,
            Err(_) => break,
        }
    }
    false
}

fn parent_lock_target(resolved_protected: &Path, writable_root: &Path) -> Option<PathBuf> {
    let w_res = crate::realpath::resolve(writable_root).ok()?;
    if !resolved_protected.starts_with(&w_res) || resolved_protected == w_res {
        return None;
    }
    let rel = resolved_protected.strip_prefix(&w_res).ok()?;
    let first = rel.components().next()?;
    let target = w_res.join(first);
    (target != resolved_protected).then_some(target)
}

/// Whether `args` contains an unconditional `--perms 000 --tmpfs <dir> --remount-ro <dir>` mask
/// covering every `Refuse` `Dir` entry in [`super::protected::host_protected`] (including all
/// visible bind-mount aliases, either directly or via an ancestor `deny_read` mask) AND locks down
/// any parent directory inside writable binds against rename/symlink redirection.
pub(super) fn args_mask_host_protected(policy: &Policy, args: &[String], grants: Option<&[PathBuf]>) -> bool {
    let masked_dirs: Vec<&Path> = args
        .windows(6)
        .filter_map(|w| {
            if w[0] == "--perms" && w[1] == "000" && w[2] == "--tmpfs" && w[4] == "--remount-ro" && w[3] == w[5] {
                Some(Path::new(w[3].as_str()))
            } else {
                None
            }
        })
        .collect();
    let ro_binds: Vec<&Path> = args
        .windows(3)
        .filter_map(|w| if w[0] == "--ro-bind" && w[1] == w[2] { Some(Path::new(w[1].as_str())) } else { None })
        .collect();
    let ro_dev_null_binds: Vec<&Path> = args
        .windows(3)
        .filter_map(|w| if w[0] == "--ro-bind" && w[1] == "/dev/null" { Some(Path::new(w[2].as_str())) } else { None })
        .collect();
    let writable_binds = bwrap_writable_binds(policy, grants);

    super::protected::host_protected()
        .into_iter()
        .filter(|e| e.on_gap == super::protected::GapAction::Refuse && e.shape == super::protected::HostShape::Dir)
        .all(|entry| {
            let Ok(resolved) = crate::realpath::resolve(&entry.path) else { return false };
            if resolved.starts_with("/proc") || resolved.starts_with("/dev") {
                return false;
            }
            if !std::fs::symlink_metadata(&entry.path)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            {
                return false;
            }
            if writable_binds.iter().any(|w| has_symlink_ancestor_under(&entry.path, w)) {
                return false;
            }
            let Ok(aliases) = host_protection_aliases(policy, &resolved, &writable_binds) else {
                return false;
            };
            aliases.iter().all(|alias| {
                if alias.starts_with("/proc") || alias.starts_with("/dev") {
                    return false;
                }
                let is_masked = if std::fs::metadata(alias).is_ok_and(|m| m.is_dir()) {
                    masked_dirs.iter().any(|m| alias.starts_with(m))
                } else {
                    ro_dev_null_binds.contains(&alias.as_path()) || masked_dirs.iter().any(|m| alias.starts_with(m))
                };
                if !is_masked {
                    return false;
                }
                writable_binds.iter().all(|w| {
                    if has_symlink_ancestor_under(alias, w) {
                        return false;
                    }
                    match parent_lock_target(alias, w) {
                        Some(lock_target) => {
                            masked_dirs.iter().any(|m| lock_target.starts_with(m))
                                || ro_binds.contains(&lock_target.as_path())
                        }
                        None => true,
                    }
                })
            })
        })
}

#[cfg(all(test, target_os = "linux"))]
mod bwrap_helper_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn is_safe_exec_rejects_world_writable_and_non_executable_files() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("bin");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_safe_exec(&f), "non-executable file must be rejected");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!is_safe_exec(&f), "world-writable file must be rejected");
    }

    #[test]
    fn has_symlink_ancestor_under_handles_relative_absolute_dotdot_and_loops() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let real = root.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        // Relative symlink inside root
        let rel_link = root.join("rel_link");
        std::os::unix::fs::symlink("real", &rel_link).unwrap();
        assert!(has_symlink_ancestor_under(&rel_link.join("sub/file"), &root));
        // Absolute symlink inside root
        let abs_link = root.join("abs_link");
        std::os::unix::fs::symlink(&real, &abs_link).unwrap();
        assert!(has_symlink_ancestor_under(&abs_link.join("sub/file"), &root));
        // `.` and `..` without symlinks under root -> false
        assert!(!has_symlink_ancestor_under(&real.join("./sub/../sub/file"), &root));
        // Symlink loop does not hang
        let loop_a = root.join("loop_a");
        let loop_b = root.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        assert!(has_symlink_ancestor_under(&loop_a.join("child"), &root));
    }

    #[test]
    fn openssh_system_include_works_inside_bwrap_userns() {
        let sys_cfg = Path::new("/etc/ssh/ssh_config");
        if !sys_cfg.exists() || which::which("ssh").is_err() || !bwrap_base_args().contains(&"--unshare-user") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let cfg = cwd.join("ssh_user_config");
        std::fs::write(&cfg, "Include /etc/ssh/ssh_config\nHost example.com\n  User tester\n").unwrap();
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();

        let host_out = std::process::Command::new("ssh")
            .args(["-F", cfg.to_str().unwrap(), "-G", "example.com"])
            .output()
            .unwrap();
        assert!(host_out.status.success(), "host ssh -G should succeed: {}", String::from_utf8_lossy(&host_out.stderr));

        let sys_cfg_target = dunce::canonicalize(sys_cfg).unwrap();
        let sys_cfg_target_s = sys_cfg_target.to_string_lossy().into_owned();
        let policy = Policy::build(Level::WorkspaceWrite, &cwd, None, &mlua::Value::Boolean(true)).unwrap();
        let base_args = policy.bwrap_args(&cwd);
        assert!(base_args.contains(&"--unshare-user".to_string()), "expected --unshare-user in {base_args:?}");
        assert!(
            base_args.windows(3).any(|w| w[0] == "--ro-bind" && w[1].contains("bwrap-ssh") && w[2] == sys_cfg_target_s),
            "expected staged --ro-bind for {sys_cfg_target_s} in {base_args:?}"
        );

        let mut args = base_args.clone();
        args.extend([
            "--".into(),
            "ssh".into(),
            "-F".into(),
            cfg.to_string_lossy().into_owned(),
            "-G".into(),
            "example.com".into(),
        ]);
        let out = std::process::Command::new(bwrap_exec()).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "ssh inside bwrap userns failed (status={:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.lines().any(|l| l == "user tester"), "expected resolved ssh user: {stdout}");

        // Verify inside the entered user namespace that:
        // 1. `/proc/self/uid_map` maps only the current non-root UID (length 1; UID 0 unmapped),
        // 2. an unstaged host root-owned file (`/etc/passwd`) appears as unmapped overflowuid,
        // 3. `/etc/ssh/ssh_config` is owned by the current UID (staged user-owned bind),
        // 4. `/proc/self/mountinfo` mounts the target with read-only (`ro`) mount options,
        // 5. opening `/etc/ssh/ssh_config` for append fails with EROFS ("Read-only file system")
        //    even though the staged file itself is mode 0600 owned by the current user.
        let mut inspect_args = base_args;
        inspect_args.extend([
            "--".into(),
            "sh".into(),
            "-c".into(),
            "echo UID=$(id -u); \
             echo FILE_UID=$(stat -L -c %u /etc/ssh/ssh_config); \
             echo ROOT_FILE_UID=$(stat -c %u /etc/passwd); \
             echo UID_MAP=$(tr -s ' ' < /proc/self/uid_map); \
             awk -v target=\"$1\" '$5 == target { print \"MOUNT_OPTS=\" $6 }' /proc/self/mountinfo; \
             (exec 3>>/etc/ssh/ssh_config) 2>&1 || true"
                .into(),
            "sh".into(),
            sys_cfg_target_s,
        ]);
        let inspect = std::process::Command::new(bwrap_exec()).args(&inspect_args).output().unwrap();
        assert!(inspect.status.success(), "inspect script failed: {}", String::from_utf8_lossy(&inspect.stderr));
        let report = String::from_utf8_lossy(&inspect.stdout);
        let uid = report.lines().find_map(|l| l.strip_prefix("UID=")).expect("UID line");
        let file_uid = report.lines().find_map(|l| l.strip_prefix("FILE_UID=")).expect("FILE_UID line");
        let root_file_uid = report.lines().find_map(|l| l.strip_prefix("ROOT_FILE_UID=")).expect("ROOT_FILE_UID line");
        let uid_map = report.lines().find_map(|l| l.strip_prefix("UID_MAP=")).expect("UID_MAP line");
        let mount_opts = report.lines().find_map(|l| l.strip_prefix("MOUNT_OPTS=")).expect("MOUNT_OPTS line");
        assert_eq!(file_uid, uid, "staged /etc/ssh/ssh_config should be user-owned inside userns: {report}");
        assert_ne!(root_file_uid, "0", "host root-owned file must appear unmapped inside userns: {report}");
        assert_ne!(root_file_uid, uid, "host root-owned file must not match current user inside userns: {report}");
        let map_fields: Vec<&str> = uid_map.split_whitespace().collect();
        assert!(
            map_fields.len() == 3 && map_fields[0] == uid && map_fields[2] == "1",
            "expected single-UID unprivileged userns uid_map: {report}"
        );
        assert!(
            mount_opts.split(',').any(|o| o == "ro"),
            "expected read-only bind mount for /etc/ssh/ssh_config in mountinfo: {report}"
        );
        assert!(
            report.to_ascii_lowercase().contains("read-only file system"),
            "opening user-owned 0600 /etc/ssh/ssh_config for append must fail with EROFS: {report}"
        );
    }

    #[test]
    fn openssh_staging_respects_deny_read_and_blocked_network() {
        let sys_cfg = Path::new("/etc/ssh/ssh_config");
        if !sys_cfg.exists() || !bwrap_uses_userns() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();

        // Network blocked (deny-all): must NOT stage /etc/ssh/ssh_config and must still unshare net.
        let blocked = Policy::build(Level::WorkspaceWrite, &cwd, None, &mlua::Value::Boolean(false)).unwrap();
        let blocked_args = blocked.bwrap_args(&cwd);
        assert!(blocked_args.contains(&"--unshare-net".to_string()));
        assert!(
            !blocked_args.windows(3).any(|w| w[0] == "--ro-bind" && w[2] == "/etc/ssh/ssh_config"),
            "deny-all network policy should not stage /etc/ssh/ssh_config: {blocked_args:?}"
        );

        // Explicit deny_read on /etc/ssh/ssh_config: must NOT stage it, and /dev/null mask remains.
        let lua = mlua::Lua::new();
        let spec: mlua::Value = lua
            .load(r#"{ level = "workspace-write", network = true, deny_read = { "/etc/ssh/ssh_config" } }"#)
            .eval()
            .unwrap();
        let denied = Policy::from_lua(&lua, &spec, &cwd).unwrap().unwrap();
        let denied_args = denied.bwrap_args(&cwd);
        assert!(
            denied_args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", "/etc/ssh/ssh_config"]),
            "deny_read mask must be present: {denied_args:?}"
        );
        assert!(
            !denied_args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] != "/dev/null" && w[2] == "/etc/ssh/ssh_config"),
            "denied /etc/ssh/ssh_config must not be staged: {denied_args:?}"
        );
    }

    #[test]
    fn openssh_staging_handles_config_d_and_rejects_unsafe_permissions() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let staging = root.join("staging");
        mare_shared::private::create_dir_all(&staging).unwrap();

        let main_cfg = root.join("ssh_config");
        let cfg_d = root.join("ssh_config.d");
        std::fs::create_dir_all(&cfg_d).unwrap();
        let safe_inc = cfg_d.join("10-safe.conf");
        let group_writable = cfg_d.join("20-group-write.conf");
        let world_writable = cfg_d.join("30-world-write.conf");

        std::fs::write(&main_cfg, "Include ssh_config.d/*.conf\n").unwrap();
        std::fs::write(&safe_inc, "SendEnv LANG\n").unwrap();
        std::fs::write(&group_writable, "ForwardAgent yes\n").unwrap();
        std::fs::write(&world_writable, "ForwardAgent yes\n").unwrap();

        std::fs::set_permissions(&main_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&safe_inc, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&group_writable, std::fs::Permissions::from_mode(0o664)).unwrap();
        std::fs::set_permissions(&world_writable, std::fs::Permissions::from_mode(0o666)).unwrap();

        let collected = collect_openssh_system_configs(&[&main_cfg], &[&cfg_d]);
        assert_eq!(collected, vec![main_cfg.clone(), safe_inc.clone(), group_writable.clone(), world_writable.clone()]);

        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let staged_safe = stage_openssh_file(&staging, &safe_inc, Some(euid)).unwrap().unwrap();
        let meta = std::fs::symlink_metadata(&staged_safe).unwrap();
        assert_eq!(meta.uid(), euid);
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert!(mare_shared::private::is_private_owned_file(&staged_safe));
        assert_eq!(std::fs::read_to_string(&staged_safe).unwrap(), "SendEnv LANG\n");

        assert_eq!(stage_openssh_file(&staging, &group_writable, Some(euid)).unwrap(), None);
        assert_eq!(stage_openssh_file(&staging, &world_writable, Some(euid)).unwrap(), None);
        assert_eq!(stage_openssh_file(&staging, &safe_inc, Some(euid.wrapping_add(1))).unwrap(), None);
    }

    #[test]
    fn openssh_staging_resolves_symlinked_config_d_target_and_skips_dangling() {
        if !bwrap_base_args().contains(&"--unshare-user") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let staging = root.join("staging");
        mare_shared::private::create_dir_all(&staging).unwrap();

        let target_dir = root.join("usr_lib_systemd");
        let cfg_d = root.join("etc_ssh/ssh_config.d");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&cfg_d).unwrap();

        let real_target = target_dir.join("20-systemd-ssh-proxy.conf");
        std::fs::write(&real_target, "Host proxy-test\n  User proxyuser\n").unwrap();
        std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o644)).unwrap();

        let symlink_entry = cfg_d.join("20-systemd-ssh-proxy.conf");
        std::os::unix::fs::symlink(&real_target, &symlink_entry).unwrap();

        let dangling_entry = cfg_d.join("99-dangling.conf");
        std::os::unix::fs::symlink(root.join("missing/target.conf"), &dangling_entry).unwrap();

        // Collect skips dangling symlinks and keeps valid symlinked config entries.
        let collected = collect_openssh_system_configs(&[], &[&cfg_d]);
        assert_eq!(collected, vec![symlink_entry.clone()]);

        let mut policy = Policy::build(Level::WorkspaceWrite, &root, None, &mlua::Value::Boolean(true)).unwrap();
        policy.exclude_slash_tmp = true;

        // Resolving produces the canonical physical target (never the symlink path itself).
        let resolved = resolve_openssh_bind_target(&policy, &symlink_entry, None);
        assert_eq!(resolved.as_deref(), Some(real_target.as_path()));
        assert_eq!(resolve_openssh_bind_target(&policy, &dangling_entry, None), None);

        // Explicit deny_read on either the symlink or its target prevents staging.
        let lua = mlua::Lua::new();
        lua.globals().set("DENY_LINK", symlink_entry.to_string_lossy().to_string()).unwrap();
        let spec: mlua::Value =
            lua.load(r#"{ level = "workspace-write", network = true, deny_read = { DENY_LINK } }"#).eval().unwrap();
        let denied_policy = Policy::from_lua(&lua, &spec, &root).unwrap().unwrap();
        assert_eq!(resolve_openssh_bind_target(&denied_policy, &symlink_entry, None), None);

        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let staged = stage_openssh_file(&staging, &real_target, Some(euid)).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), "Host proxy-test\n  User proxyuser\n");

        // Reproduce why Ubuntu 24.04 failed: binding directly onto a symlink destination fails in
        // bwrap (exact error message differs across bubblewrap versions, so check exit status only).
        let mut bad_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
        bad_args.extend([
            "--ro-bind".into(),
            staged.to_string_lossy().into_owned(),
            symlink_entry.to_string_lossy().into_owned(),
            "--".into(),
            "true".into(),
        ]);
        let bad_out = std::process::Command::new(bwrap_exec()).args(&bad_args).output().unwrap();
        assert!(
            !bad_out.status.success(),
            "binding directly onto an absolute symlink path in bwrap should fail (stderr={})",
            String::from_utf8_lossy(&bad_out.stderr)
        );

        // Binding onto the canonical target succeeds in bwrap, and following the symlink inside
        // the sandbox exposes the staged user-owned file cleanly to OpenSSH. Use distinct staged
        // contents when invoking `ssh -G` to prove OpenSSH reads the staged bind mount rather than
        // the underlying host target file.
        let staged_distinct = staging.join("distinct-staged.conf");
        mare_shared::paths::write_atomic_cache(
            &staged_distinct,
            b"Host proxy-test\n  User stageduser\n",
            mare_shared::paths::WriteMode::Private,
        )
        .unwrap();

        let user_cfg = root.join("user_ssh_config");
        std::fs::write(&user_cfg, format!("Include {}/*.conf\n", cfg_d.display())).unwrap();
        std::fs::set_permissions(&user_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut good_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
        good_args.extend([
            "--ro-bind".into(),
            staged_distinct.to_string_lossy().into_owned(),
            real_target.to_string_lossy().into_owned(),
            "--".into(),
            "sh".into(),
            "-c".into(),
            "echo FILE_UID=$(stat -L -c %u \"$1\") && echo UID=$(id -u) && \
             awk -v target=\"$2\" '$5 == target { print \"MOUNT_OPTS=\" $6 }' /proc/self/mountinfo"
                .into(),
            "sh".into(),
            symlink_entry.to_string_lossy().into_owned(),
            real_target.to_string_lossy().into_owned(),
        ]);
        let good_out = std::process::Command::new(bwrap_exec()).args(&good_args).output().unwrap();
        assert!(
            good_out.status.success(),
            "binding onto canonical symlink target failed: {}",
            String::from_utf8_lossy(&good_out.stderr)
        );
        let report = String::from_utf8_lossy(&good_out.stdout);
        let uid = report.lines().find_map(|l| l.strip_prefix("UID=")).expect("UID");
        let file_uid = report.lines().find_map(|l| l.strip_prefix("FILE_UID=")).expect("FILE_UID");
        let mount_opts = report.lines().find_map(|l| l.strip_prefix("MOUNT_OPTS=")).expect("MOUNT_OPTS");
        assert_eq!(file_uid, uid, "symlink should resolve to user-owned staged file: {report}");
        assert!(mount_opts.split(',').any(|o| o == "ro"), "expected read-only mount on canonical target: {report}");

        if which::which("ssh").is_ok() {
            let mut ssh_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
            ssh_args.extend([
                "--ro-bind".into(),
                staged_distinct.to_string_lossy().into_owned(),
                real_target.to_string_lossy().into_owned(),
                "--".into(),
                "ssh".into(),
                "-F".into(),
                user_cfg.to_string_lossy().into_owned(),
                "-G".into(),
                "proxy-test".into(),
            ]);
            let ssh_out = std::process::Command::new(bwrap_exec()).args(&ssh_args).output().unwrap();
            assert!(
                ssh_out.status.success(),
                "ssh -G through symlinked ssh_config.d entry failed: {}",
                String::from_utf8_lossy(&ssh_out.stderr)
            );
            let stdout = String::from_utf8_lossy(&ssh_out.stdout);
            assert!(
                stdout.lines().any(|l| l == "user stageduser"),
                "expected ssh -G to read staged bind content (user stageduser): {stdout}"
            );
        }
    }

    #[test]
    fn tmpdir_symlink_under_slash_tmp_emits_setenv_to_mounted_target() {
        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let ext_canon = dunce::canonicalize(ext_dir.path()).unwrap();
        let ws_sub = ws_canon.join("ws-tmp");
        std::fs::create_dir_all(&ws_sub).unwrap();

        let link_holder = tempfile::Builder::new().prefix("mare-tmpdir-link-").tempdir_in("/tmp").unwrap();
        let tmp_link_ext = link_holder.path().join("ext-link");
        std::os::unix::fs::symlink(&ext_canon, &tmp_link_ext).unwrap();
        let tmp_link_ws = link_holder.path().join("ws-link");
        std::os::unix::fs::symlink(&ws_sub, &tmp_link_ws).unwrap();

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();

        // Symlink under /tmp pointing to external dir: binds target AND sets TMPDIR to mounted target.
        let act_ext = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
        assert_eq!(act_ext.binds, vec![ext_canon.clone()]);
        assert_eq!(act_ext.setenv_tmpdir.as_deref(), Some(ext_canon.as_path()));

        let args_ext = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_ext.as_os_str()));
        let ext_s = ext_canon.to_string_lossy().into_owned();
        assert!(args_ext.windows(3).any(|w| w == ["--bind", ext_s.as_str(), ext_s.as_str()]), "{args_ext:?}");
        assert!(args_ext.windows(3).any(|w| w == ["--setenv", "TMPDIR", ext_s.as_str()]), "{args_ext:?}");

        // Symlink under /tmp pointing inside workspace: workspace is already bind-mounted, still sets TMPDIR.
        let act_ws = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_ws.as_os_str()), None);
        assert!(act_ws.binds.is_empty());
        assert_eq!(act_ws.setenv_tmpdir.as_deref(), Some(ws_sub.as_path()));
        let args_ws = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_ws.as_os_str()));
        let ws_sub_s = ws_sub.to_string_lossy().into_owned();
        assert!(args_ws.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_sub_s.as_str()]), "{args_ws:?}");

        // With exclude_slash_tmp = true, /tmp is not replaced so symlink remains visible (no --setenv).
        let mut excl_slash_tmp = policy.clone();
        excl_slash_tmp.exclude_slash_tmp = true;
        let act_no_tmpfs = bwrap_tmpdir_actions_for(&excl_slash_tmp, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
        assert_eq!(act_no_tmpfs.setenv_tmpdir, None);

        // With pinned restricted reads that exclude ext_canon, ext_canon is not bind-mounted (no --setenv).
        let mut pinned = policy.clone();
        pinned.restrict_read = true;
        pinned.reads_pinned = true;
        pinned.readable = vec![ws_canon.clone()];
        let act_pinned = bwrap_tmpdir_actions_for(&pinned, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
        assert!(act_pinned.binds.is_empty());
        assert_eq!(act_pinned.setenv_tmpdir, None);

        // Live bwrap smoke check: child observes mounted canonical TMPDIR instead of hidden /tmp symlink.
        if bwrap_base_args().contains(&"--unshare-user") {
            let mut live_args = args_ext;
            live_args.extend([
                "--".into(),
                "sh".into(),
                "-c".into(),
                "printf '%s' \"$TMPDIR\" && test -d \"$TMPDIR\"".into(),
            ]);
            let out = std::process::Command::new(bwrap_exec())
                .args(&live_args)
                .env("TMPDIR", &tmp_link_ext)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "live bwrap TMPDIR symlink check failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), ext_s);
        }
    }

    #[test]
    fn tmpdir_symlink_to_slash_tmp_emits_setenv_slash_tmp() {
        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

        let link_holder = tempfile::Builder::new().prefix("mare-tmpdir-slash-").tempdir_in("/tmp").unwrap();
        let tmp_link_slash_tmp = link_holder.path().join("slash-tmp-link");
        std::os::unix::fs::symlink("/tmp", &tmp_link_slash_tmp).unwrap();

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();

        let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_slash_tmp.as_os_str()), None);
        assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
        assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

        let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_slash_tmp.as_os_str()));
        assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");

        // Plain `/tmp` itself is already visible under `--tmpfs /tmp` and needs no `--setenv`.
        let act_plain = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(std::ffi::OsStr::new("/tmp")), None);
        assert!(act_plain.binds.is_empty());
        assert_eq!(act_plain.setenv_tmpdir, None);

        // With `exclude_slash_tmp = true`, host `/tmp` symlink stays visible (no `--setenv`).
        let mut excl = policy.clone();
        excl.exclude_slash_tmp = true;
        let act_excl = bwrap_tmpdir_actions_for(&excl, &ws_roots, Some(tmp_link_slash_tmp.as_os_str()), None);
        assert_eq!(act_excl.setenv_tmpdir, None);

        if bwrap_base_args().contains(&"--unshare-user") {
            let mut live_args = args;
            live_args.extend([
                "--".into(),
                "sh".into(),
                "-c".into(),
                "printf '%s' \"$TMPDIR\" && test -d \"$TMPDIR\"".into(),
            ]);
            let out = std::process::Command::new(bwrap_exec())
                .args(&live_args)
                .env("TMPDIR", &tmp_link_slash_tmp)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "live bwrap TMPDIR=/tmp/symlink_to_slash_tmp failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), "/tmp");
        }
    }

    #[test]
    fn tmpdir_dotdot_through_slash_tmp_alias_emits_setenv_slash_tmp() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

        let target_in_tmp = tempfile::Builder::new().prefix("mare-tmpdir-dotdot-sub-").tempdir_in("/tmp").unwrap();
        let alias = PathBuf::from(format!("/tmp/mare-tmpdir-alias-{}", std::process::id()));
        let _cleanup = RemoveOnDrop(alias.clone());
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(target_in_tmp.path(), &alias).unwrap();
        let raw_tmpdir = alias.join("..");

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();

        let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
        assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
        assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

        let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
        assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");
    }

    #[test]
    fn tmpdir_dotdot_via_parent_into_slash_tmp_alias_emits_setenv_slash_tmp() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

        let alias_name = format!("mare-tmpdir-var-dotdot-alias-{}", std::process::id());
        let alias = PathBuf::from("/tmp").join(&alias_name);
        let _cleanup = RemoveOnDrop(alias.clone());
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink("/tmp", &alias).unwrap();
        let raw_tmpdir = PathBuf::from(format!("/var/../tmp/{alias_name}"));

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();

        let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
        assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
        assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

        let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
        assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");
    }

    #[test]
    fn tmpdir_dotdot_through_slash_tmp_workspace_symlink_emits_setenv_workspace() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
        let ws_sub = ws_canon.join("sub");
        std::fs::create_dir_all(&ws_sub).unwrap();

        let alias_name = format!("mare-tmpdir-ws-dotdot-alias-{}", std::process::id());
        let alias = PathBuf::from("/tmp").join(&alias_name);
        let _cleanup = RemoveOnDrop(alias.clone());
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(&ws_sub, &alias).unwrap();

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();
        let ws_s = ws_canon.to_string_lossy().into_owned();

        for raw_tmpdir in [alias.join(".."), PathBuf::from(format!("/var/../tmp/{alias_name}/.."))] {
            let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
            assert!(act.binds.is_empty(), "workspace is already mounted: {raw_tmpdir:?} {:?}", act.binds);
            assert_eq!(
                act.setenv_tmpdir.as_deref(),
                Some(ws_canon.as_path()),
                "expected setenv TMPDIR={ws_canon:?} for {raw_tmpdir:?}"
            );

            let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
            assert!(
                args.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_s.as_str()]),
                "missing --setenv TMPDIR {ws_s} for {raw_tmpdir:?}: {args:?}"
            );
        }
    }

    #[test]
    fn tmpdir_double_dotdot_through_var_and_slash_tmp_symlink_emits_setenv_workspace() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
        let ws_nested = ws_canon.join("a/b");
        std::fs::create_dir_all(&ws_nested).unwrap();

        let alias_name = format!("mare-tmpdir-ws-dotdot2-alias-{}", std::process::id());
        let alias = PathBuf::from("/tmp").join(&alias_name);
        let _cleanup = RemoveOnDrop(alias.clone());
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(&ws_nested, &alias).unwrap();

        let policy = Policy::build(Level::WorkspaceWrite, &ws_canon, None, &mlua::Value::Boolean(false)).unwrap();
        let ws_roots = policy.workspace_roots();
        let ws_s = ws_canon.to_string_lossy().into_owned();

        let raw_tmpdir = PathBuf::from(format!("/var/../tmp/{alias_name}/../.."));
        assert_eq!(mare_shared::paths::lexical(&raw_tmpdir), Path::new("/"));
        let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
        assert!(act.binds.is_empty(), "workspace is already mounted: {raw_tmpdir:?} {:?}", act.binds);
        assert_eq!(
            act.setenv_tmpdir.as_deref(),
            Some(ws_canon.as_path()),
            "expected setenv TMPDIR={ws_canon:?} for {raw_tmpdir:?}"
        );

        let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
        assert!(
            args.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_s.as_str()]),
            "missing --setenv TMPDIR {ws_s} for {raw_tmpdir:?}: {args:?}"
        );
    }
}
