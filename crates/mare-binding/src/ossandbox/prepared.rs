//! A command wrapped for its backend: capability matching, proxy, grants, the per-backend wrapper.

use std::path::{Path, PathBuf};

use mare_shared::lua::rt_err;
use mlua::{Lua, Table, Value};

use super::backend::backend;
use super::caps::Cap;
use super::classify::classify;
use super::level::Level;
use super::prexec::SocketBlock;
use super::seatbelt::SEATBELT_EXEC;
use super::{Backend, Denial, Network, Policy, SANDBOX_INSUFFICIENT, SANDBOX_UNAVAILABLE};
use crate::netproxy::ProxyHandle;

/// How a command is wrapped for its backend.
pub struct Wrapped {
    pub prog: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Landlock: the grants, applied in the child right before exec
    pub landlock: Option<crate::read_mask::LandlockGrants>,
    /// Linux: socket families blocked in the child (seccomp)
    pub socket_block: SocketBlock,
}

/// A parsed policy plus the proxy serving it, owned by the spawned process.
pub struct Prepared {
    pub policy: Policy,
    pub proxy: Option<ProxyHandle>,
    pub cwd: PathBuf,
    pub backend: Backend,
    /// Windows: capability SIDs granted on the writable roots (the runner restricts to them)
    pub win_sids: Vec<String>,
    /// Missing `.mare` mount points owned by this prepared sandbox.
    #[cfg(target_os = "linux")]
    protected_mounts: std::sync::Mutex<Vec<std::sync::Arc<super::bwrap_guard::SyntheticMount>>>,
    /// A per-call protection failure accepted explicitly after preflight.
    protection_failure: Option<String>,
    required_caps: Vec<Cap>,
    missing_caps: Vec<Cap>,
    /// Linux bubblewrap with a filtered network: the bridge from the command's loopback-only
    /// network namespace to `proxy` (SPEC §5.9 `net_proxy`; [`super::netns`])
    #[cfg(target_os = "linux")]
    pub netns: Option<super::netns::NetnsBridge>,
}

impl Prepared {
    /// Parse the `sandbox` option; `None` = run unconfined. Errors with `SANDBOX_UNAVAILABLE`
    /// when no backend can enforce the level, `SANDBOX_INVALID_ROOT` for a bad extra root.
    pub fn new(lua: &Lua, v: &Value, cwd: &Path) -> mlua::Result<Option<Self>> {
        let Some(policy) = Policy::from_lua(lua, v, cwd)? else { return Ok(None) };
        Self::from_policy(policy, cwd).map(Some)
    }

    pub fn from_policy(policy: Policy, cwd: &Path) -> mlua::Result<Self> {
        let backend = ensure_supported(&policy)?;
        policy.revalidate().map_err(rt_err)?;
        if backend == Backend::Bwrap {
            crate::read_mask::bwrap_check(&policy).map_err(rt_err)?;
        }
        let proxy = match &policy.network {
            Network::Proxy(np) => {
                let range = (backend == Backend::WinUser).then_some(crate::winsandbox_user::PROXY_PORT_RANGE);
                Some(ProxyHandle::start_in(np.clone(), range).map_err(|e| rt_err(format!("sandbox proxy: {e}")))?)
            }
            Network::Open => None,
        };
        // fail closed: when the bridge can't start the call is refused, never run unconfined
        #[cfg(target_os = "linux")]
        let netns = match (&proxy, &policy.network) {
            (Some(p), Network::Proxy(np))
                if backend == Backend::Bwrap && !np.is_deny_all() && backend.caps().contains(&Cap::NetProxy) =>
            {
                Some(super::netns::NetnsBridge::start(p.port()).map_err(|e| {
                    rt_err(format!(
                        "{SANDBOX_UNAVAILABLE}: the sandbox network bridge could not start ({e}); refusing to run \
                         the command with its network unconfined"
                    ))
                })?)
            }
            _ => None,
        };
        let win = matches!(backend, Backend::WinAcl | Backend::WinUser);
        let win_sids = if win && policy.level == Level::WorkspaceWrite {
            let temp = crate::winsandbox::session_temp_dir()
                .map_err(|e| rt_err(format!("{}{e}", crate::winsandbox::RUNNER_SIGNATURE)))?;
            crate::winsandbox::prepare_grants(&policy.workspace_roots(), &temp).map_err(|e| {
                rt_err(format!("{}granting the writable roots: {e}", crate::winsandbox::RUNNER_SIGNATURE))
            })?
        } else {
            vec![]
        };
        // enhanced tier: the sandbox accounts must also pass the normal access check
        #[cfg(windows)]
        if backend == Backend::WinUser
            && let crate::winsandbox_user::Gate::Full(s) = crate::winsandbox_user::gate()
        {
            let mut writable = if policy.level == Level::WorkspaceWrite { policy.workspace_roots() } else { vec![] };
            // a root containing %TEMP% already covers the private temp directory (SPEC §3.6)
            if policy.level == Level::WorkspaceWrite
                && let Ok(t) = crate::winsandbox::session_temp_dir()
                && crate::winsandbox::session_temp_grant(&writable) == Ok(crate::winsandbox::TempGrant::Isolated)
            {
                writable.push(t);
            }
            let mut readable = policy.readable.clone();
            readable.push(cwd.to_path_buf());
            crate::winsandbox_user::win::grant_group(&s.group_sid, &writable, &readable).map_err(|e| {
                rt_err(format!("{}granting the sandbox accounts: {e}", crate::winsandbox::RUNNER_SIGNATURE))
            })?;
        }
        #[cfg(target_os = "linux")]
        let mut protection_failure = None;
        #[cfg(not(target_os = "linux"))]
        let protection_failure = None;
        #[cfg(target_os = "linux")]
        let protected_mounts = if backend == Backend::Bwrap && backend.caps().contains(&Cap::FsProtect) {
            match super::bwrap_guard::prepare(&policy) {
                Ok(mounts) => {
                    // A concurrently created symlink cannot become an unreported protection gap.
                    ensure_supported(&policy)?;
                    mounts.into_iter().map(std::sync::Arc::new).collect()
                }
                Err(e) if policy.accept_partial.contains(&Cap::FsProtect) => {
                    protection_failure = Some(e);
                    vec![]
                }
                Err(e) => return Err(rt_err(format!("{SANDBOX_INSUFFICIENT}: fs_protect: {e}"))),
            }
        } else {
            vec![]
        };
        let required_caps = policy.required();
        let missing_caps = policy.missing(backend);
        Ok(Self {
            policy,
            proxy,
            cwd: cwd.to_path_buf(),
            backend,
            win_sids,
            protection_failure,
            required_caps,
            missing_caps,
            #[cfg(target_os = "linux")]
            protected_mounts: std::sync::Mutex::new(protected_mounts),
            #[cfg(target_os = "linux")]
            netns,
        })
    }

    /// Keep mount leases until the bubblewrap process has actually exited, even if its Lua
    /// owner is collected or its caller is cancelled. A failed monitor retains the lease until
    /// process exit: early cleanup could otherwise expose a running sandbox.
    #[cfg(target_os = "linux")]
    pub(crate) fn protect_process(&self, pid: Option<u32>) -> mlua::Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let mounts = std::mem::take(&mut *self.protected_mounts.lock().unwrap());
        if mounts.is_empty() {
            return Ok(());
        }
        let Some(pid) = pid else {
            tracing::warn!("sandbox: retaining protection lease because child PID is unavailable");
            std::mem::forget(mounts);
            return Ok(());
        };
        for mount in &mounts {
            if let Err(e) = mount.mark_child(pid) {
                tracing::warn!("sandbox: retaining protection lease; cannot record child: {e}");
                std::mem::forget(mounts);
                return Ok(());
            }
        }
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
        if raw < 0 {
            std::mem::forget(mounts);
            return Err(rt_err(format!(
                "sandbox: cannot monitor protected process: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let backup = mounts.clone();
        let started = std::thread::Builder::new().name("mare-protection-wait".into()).spawn(move || {
            let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            loop {
                let ret = unsafe { libc::poll(&mut poll, 1, -1) };
                if ret > 0 {
                    break;
                }
                if ret < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                std::mem::forget(mounts);
                return;
            }
            drop(mounts);
        });
        if let Err(err) = started {
            tracing::warn!("sandbox: retaining protection lease; cannot start monitor: {err}");
            std::mem::forget(backup);
            return Ok(());
        }
        drop(backup);
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn protect_process(&self, _pid: Option<u32>) -> mlua::Result<()> {
        Ok(())
    }

    /// Linux: the bridge's read-only mounts and the command line run through it, when the
    /// network goes through the namespace bridge.
    fn bridged(&self, cmd: &str, args: &[String]) -> Option<(Vec<PathBuf>, Vec<String>)> {
        #[cfg(target_os = "linux")]
        if let Some(b) = &self.netns {
            return Some((b.mounts().map(Path::to_path_buf).to_vec(), b.argv(cmd, args)));
        }
        let _ = (cmd, args);
        None
    }

    /// The command to run in place of `cmd args…`, plus extra environment.
    pub fn wrap(&self, cmd: &str, args: &[String]) -> Wrapped {
        self.wrap_with(cmd, args, None)
    }

    /// Like [`Prepared::wrap`]; `pty = Some((cols, rows))` asks the Windows runner to attach the
    /// command to a ConPTY and bridge it (Unix wrappers run inside the caller's PTY as they are).
    pub fn wrap_with(&self, cmd: &str, args: &[String], pty: Option<(u16, u16)>) -> Wrapped {
        let env = self.proxy.as_ref().map(ProxyHandle::env).unwrap_or_default();
        let restricted_net = matches!(self.policy.network, Network::Proxy(_));
        let blocked_net = matches!(&self.policy.network, Network::Proxy(n) if n.is_deny_all());
        match self.backend {
            Backend::Bwrap => {
                let bridged = self.bridged(cmd, args);
                let via_bridge = bridged.is_some();
                let mounts: Option<Vec<&Path>> =
                    bridged.as_ref().map(|(m, _)| m.iter().map(PathBuf::as_path).collect());
                #[cfg(target_os = "linux")]
                let masks: Vec<PathBuf> = self
                    .protected_mounts
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m.synthetic_path().map(Path::to_path_buf))
                    .collect();
                #[cfg(not(target_os = "linux"))]
                let masks: Vec<PathBuf> = vec![];
                let mut a = self.policy.bwrap_args_with_masks(&self.cwd, mounts.as_deref(), &masks);
                a.push("--".into());
                match bridged {
                    Some((_, argv)) => a.extend(argv),
                    None => {
                        a.push(cmd.into());
                        a.extend(args.iter().cloned());
                    }
                }
                Wrapped {
                    prog: "bwrap".into(),
                    args: a,
                    env,
                    landlock: None,
                    // the network namespace handles inet; Unix sockets on the (read-only) host
                    // filesystem are still reachable without seccomp. Through the bridge, its
                    // inner half installs the AF_UNIX filter itself right before exec'ing the
                    // command (the bridge must still reach the host's socket)
                    socket_block: SocketBlock { unix: restricted_net && !via_bridge, inet: false },
                }
            }
            Backend::Landlock { .. } => Wrapped {
                prog: cmd.into(),
                args: args.to_vec(),
                env,
                landlock: Some(self.policy.landlock_grants()),
                socket_block: SocketBlock { unix: restricted_net, inet: blocked_net },
            },
            Backend::WinAcl | Backend::WinUser => {
                let mut env = env;
                if let Ok(t) = crate::winsandbox::session_temp_dir() {
                    let t = t.to_string_lossy().into_owned();
                    env.push(("TEMP".into(), t.clone()));
                    env.push(("TMP".into(), t));
                }
                let mut argv = vec![cmd.to_string()];
                argv.extend(args.iter().cloned());
                let ra = crate::winsandbox::RunnerArgs {
                    mode: if self.policy.level == Level::WorkspaceWrite { "workspace-write" } else { "read-only" }
                        .into(),
                    sids: self.win_sids.clone(),
                    cwd: self.cwd.clone(),
                    argv,
                    as_user: (self.backend == Backend::WinUser).then(|| {
                        if matches!(self.policy.network, Network::Open) { "online" } else { "offline" }.into()
                    }),
                    // the outer runner hands the account SID to the inner one (winsandbox_user)
                    account: None,
                    pty,
                };
                let mut a = vec![crate::winsandbox::RUNNER_ARG.to_string()];
                a.extend(ra.to_args());
                Wrapped {
                    prog: crate::winsandbox::helper_exe().to_string_lossy().into_owned(),
                    args: a,
                    env,
                    landlock: None,
                    socket_block: SocketBlock::default(),
                }
            }
            // ensure_supported refused Backend::None; seatbelt is the remaining case
            Backend::Seatbelt | Backend::None => {
                let profile = self.policy.seatbelt(self.proxy.as_ref().map(ProxyHandle::port));
                let mut a = vec!["-p".to_string(), profile, cmd.to_string()];
                a.extend(args.iter().cloned());
                Wrapped {
                    prog: SEATBELT_EXEC.into(),
                    args: a,
                    env,
                    landlock: None,
                    socket_block: SocketBlock::default(),
                }
            }
        }
    }

    pub fn report(&self, lua: &Lua) -> mlua::Result<Table> {
        let report = self.policy.report_with_caps(
            lua,
            self.proxy.as_ref(),
            self.backend,
            &self.required_caps,
            &self.missing_caps,
        )?;
        if let Some(reason) = &self.protection_failure {
            let enforced = report.get::<Table>("enforced")?;
            let filtered = lua.create_table()?;
            for cap in enforced.sequence_values::<String>() {
                let cap = cap?;
                if cap != Cap::FsProtect.name() {
                    filtered.push(cap)?;
                }
            }
            let unavailable = report.get::<Table>("unavailable")?;
            if !unavailable.clone().sequence_values::<String>().any(|v| v.is_ok_and(|v| v == Cap::FsProtect.name())) {
                unavailable.push(Cap::FsProtect.name())?;
            }
            report.set("enforced", filtered)?;
            report.set("accepted_partial", unavailable.clone())?;
            report.set("enforcement", "partial")?;
            report.set("protected_paths", reason.clone())?;
        }
        Ok(report)
    }

    /// The sandbox itself failed to start (as opposed to denying the command): the runner's own
    /// diagnostic on stderr with a non-zero exit.
    pub fn start_failure(&self, code: Option<i32>, stderr: &str) -> Option<String> {
        if matches!(code, None | Some(0)) {
            return None;
        }
        let runner = code == Some(crate::winsandbox::RUNNER_FAILURE_EXIT);
        let sigs: &[&str] = match self.backend {
            Backend::Seatbelt => &["sandbox-exec: "],
            // bubblewrap itself, or the network bridge's inner half (super::netns_inner)
            Backend::Bwrap if runner => &["bwrap: ", crate::winsandbox::RUNNER_SIGNATURE],
            Backend::Bwrap => &["bwrap: "],
            Backend::WinAcl | Backend::WinUser if runner => &[crate::winsandbox::RUNNER_SIGNATURE],
            _ => return None,
        };
        stderr
            .lines()
            .find(|l| {
                let l = l.to_ascii_lowercase();
                sigs.iter().any(|s| l.starts_with(s))
            })
            .map(str::to_string)
    }

    pub fn classify(&self, output: &str) -> Option<Denial> {
        let host = self.proxy.as_ref().and_then(|p| p.denied().into_iter().next()).map(|(h, _)| h);
        classify(&self.policy, &self.cwd, output, host, self.backend)
    }
}

/// Match `policy` against the usable backend (SPEC §3.6 part 2.4): no backend →
/// `SANDBOX_UNAVAILABLE`; a required dimension the backend can't enforce and the user didn't
/// accept → `SANDBOX_INSUFFICIENT` naming it. Never silently runs with weaker constraints.
pub fn ensure_supported(policy: &Policy) -> mlua::Result<Backend> {
    let b = backend();
    if b == Backend::None {
        return Err(rt_err(format!(
            "{SANDBOX_UNAVAILABLE}: a confined sandbox level is requested but no sandbox backend is usable on this \
             host; refusing to run the command unconfined. Install bubblewrap or use a Landlock-enabled kernel \
             (Linux), make sure sandbox-exec works (macOS), or switch to danger-full-access{}",
            if cfg!(windows) { " (Windows: the restricted-token backend could not be used on this host)" } else { "" }
        )));
    }
    let refused: Vec<Cap> = policy.missing(b).into_iter().filter(|c| !policy.accept_partial.contains(c)).collect();
    if policy.reads_pinned && refused.contains(&Cap::FsRead) {
        return Err(rt_err(crate::deny_read::refusal(b)));
    }
    if !refused.is_empty() {
        let dims = refused.iter().map(|c| format!("{} ({})", c.name(), c.why())).collect::<Vec<_>>().join(", ");
        return Err(rt_err(format!(
            "{SANDBOX_INSUFFICIENT}: the {} sandbox can't enforce what this call requires: {dims}; refusing to run \
             with weaker constraints. To run anyway with these left unenforced, accept them explicitly: \
             mare.plugin(\"permissions\", {{ accept_partial = {{ {} }} }})",
            b.name(),
            refused.iter().map(|c| format!("\"{}\"", c.name())).collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(b)
}
