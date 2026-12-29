//! Lua-free process core: build a (sandbox-wrapped) command, spawn it as the root of an owned
//! process tree, and stop the tree. `mare.proc`, `mare.job`, the process manager and callers
//! outside any Lua state (MCP, the sandbox worker) share it.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use super::super::ossandbox::{Policy, Prepared, ProtectionMonitor};
use super::super::platform::{self, ProcessBackend, Signal};
use super::super::trees::{self, Owner, Tree, TreeIdentity};
use mare_shared::lua::rt_err;

/// Grace between the polite stop and SIGKILL / ending the job.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(3);
/// After an interrupt's SIGINT, how long the group gets to stop before SIGTERM.
pub(crate) const INTERRUPT_WAIT: Duration = Duration::from_secs(1);
/// How long to wait for the reap and for leftovers of the group after SIGKILL.
pub(crate) const REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// Give normal protection cleanup a brief chance to finish without making a finished command
/// wait indefinitely for procfs visibility. The independent monitor retains the lease afterwards.
pub(crate) const PROTECTION_CLEANUP_GRACE: Duration = Duration::from_millis(100);
/// How long output pumps may keep draining after the process exited.
pub(crate) const IO_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Detect a Windows `cmd.exe /d /s /c <command>` shell invocation so `build_with_prepared` can
/// pass `<command>` via `CommandExt::raw_arg` without MSVC `\"` escaping while preserving direct
/// argv semantics for every other executable.
#[cfg(any(windows, test))]
fn windows_cmd_shell_invocation<'a>(prog: &str, args: &'a [String]) -> Option<(&'a [String], &'a str)> {
    let file = prog.rsplit(['\\', '/']).next().unwrap_or(prog);
    if !file.eq_ignore_ascii_case("cmd") && !file.eq_ignore_ascii_case("cmd.exe") {
        return None;
    }
    if args.len() < 3 {
        return None;
    }
    let (cmd_str, flags) = args.split_last()?;
    let (c_flag, leading_flags) = flags.split_last()?;
    if !c_flag.eq_ignore_ascii_case("/c") || cmd_str.contains('\0') {
        return None;
    }
    let mut saw_s = false;
    for flag in leading_flags {
        if flag.eq_ignore_ascii_case("/s") {
            saw_s = true;
        } else if !flag.eq_ignore_ascii_case("/d") {
            return None;
        }
    }
    saw_s.then_some((flags, cmd_str.as_str()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_with_prepared(
    prog: &str,
    args: &[String],
    cwd: &str,
    env: &[(String, String)],
    clear_env: bool,
    env_policy: &super::super::subenv::EnvPolicy,
    stdin: bool,
    prepared: Option<&Prepared>,
) -> mlua::Result<Command> {
    let (mut c, extra_env) = match prepared {
        Some(sb) => build_sandboxed_command(prog, args, sb)?,
        None => {
            #[cfg(windows)]
            let c = if let Some((flags, raw_cmd)) = windows_cmd_shell_invocation(prog, args) {
                let mut c = Command::new(prog);
                c.args(flags);
                // With `/s /c`, cmd.exe always strips one outer pair of quotes and executes the
                // interior command line verbatim, preserving quoted program paths with spaces.
                c.raw_arg(format!("\"{raw_cmd}\""));
                c
            } else {
                let mut c = Command::new(prog);
                c.args(args);
                c
            };
            #[cfg(not(windows))]
            let c = {
                let mut c = Command::new(prog);
                c.args(args);
                c
            };
            (c, vec![])
        }
    };
    c.current_dir(cwd);
    // every child starts from the scrubbed parent environment; explicit
    // variables merge after it, so deliberately forwarded credentials still work
    c.env_clear();
    if !clear_env {
        let mut base = super::super::subenv::scrubbed_parent_env(env_policy);
        if prepared.is_some() {
            super::super::subenv::strip_askpass_env(&mut base);
        }
        c.envs(base);
    }
    for (k, v) in env.iter().chain(extra_env.iter()) {
        c.env(k, v);
    }
    c.stdin(if stdin { Stdio::piped() } else { Stdio::null() });
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    c.kill_on_drop(true);
    <platform::Process as ProcessBackend>::isolate(&mut c);
    Ok(c)
}

fn build_sandboxed_command(
    prog: &str,
    args: &[String],
    sb: &Prepared,
) -> mlua::Result<(Command, Vec<(String, String)>)> {
    sb.confined_program_error(prog).map_err(rt_err)?;
    let w = sb.wrap_monitored(prog, args);
    let mut c = Command::new(w.prog);
    c.args(w.args);
    #[cfg(target_os = "linux")]
    {
        // Install Landlock (when applicable) and baseline seccomp unconditionally on Linux
        // right before exec.
        let rw = w.landlock;
        let lifecycle_fds = w.lifecycle_fds;
        let filter = Some(super::super::ossandbox::seccomp_filter(w.socket_block).map_err(rt_err)?);
        unsafe {
            c.pre_exec(move || {
                if let Some(fds) = lifecycle_fds {
                    super::super::ossandbox::inherit_lifecycle(fds)?;
                }
                super::super::ossandbox::child_restrict(rw.as_ref(), filter.as_deref())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (w.landlock, w.socket_block);
    Ok((c, w.env))
}

/// Start any protection monitor, spawn `cmd`, and clean up the monitor if spawning fails.
pub(crate) fn spawn_monitored(
    cmd: &mut Command,
    sandbox: Option<&Prepared>,
    err_prefix: &str,
) -> mlua::Result<(Child, Option<ProtectionMonitor>)> {
    let monitor = sandbox.map(|sb| sb.start_monitor()).transpose()?.flatten();
    match platform::spawn(cmd) {
        Ok(child) => Ok((child, monitor)),
        Err(e) => {
            if let Some(monitor) = &monitor {
                monitor.after_kill();
            }
            Err(rt_err(format!("{err_prefix}: {e}")))
        }
    }
}

/// Spawn `cmd` as the root of a process tree owned by `owner` (ending with it), with the
/// sandbox's protection monitor attached.
pub(crate) fn spawn_tree(
    cmd: &mut Command,
    sandbox: Option<&Prepared>,
    err_prefix: &str,
    owner: Option<Owner>,
) -> mlua::Result<(Child, Tree, Option<ProtectionMonitor>)> {
    let (mut child, monitor) = spawn_monitored(cmd, sandbox, err_prefix)?;
    let tree = Tree::new(child.id(), owner);
    let monitor = attach_monitor(monitor, &mut child, tree.identity())?;
    Ok((child, tree, monitor))
}

/// Spawned sandbox-aware process components for non-Lua callers (e.g. `proc.spawn`).
pub struct RawProcess {
    pub pid: Option<u32>,
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    pub sandbox: Option<Prepared>,
    monitor: Option<ProtectionMonitor>,
    pub tree: Tree,
}

/// Surviving process tree and its associated sandbox/network-proxy guard for a process
/// whose root exited while background descendants continue running.
pub struct LingeringProcess {
    tree: Tree,
    _sandbox: Option<Prepared>,
}

impl LingeringProcess {
    /// Returns whether any process in this lingering tree is still alive.
    pub fn is_alive(&self) -> bool {
        self.tree.is_alive()
    }
}

impl RawProcess {
    /// Wait briefly for protection-monitor cleanup after the child exits, returning
    /// the process-tree handle and sandbox/network-proxy guard so the caller can keep
    /// lingering descendants confined and networked until they exit or disconnect.
    pub async fn finish_monitor_into_lingering(self) -> LingeringProcess {
        let Self { monitor, tree, sandbox, .. } = self;
        if let Some(monitor) = monitor {
            let _ = tokio::time::timeout(PROTECTION_CLEANUP_GRACE, monitor.finished()).await;
        }
        LingeringProcess { tree, _sandbox: sandbox }
    }
}

/// Spawn a piped process confined by `policy` (when `Some`), inheriting process-tree ownership.
#[allow(clippy::too_many_arguments)]
pub fn spawn_confined(
    prog: &str,
    args: &[String],
    cwd: &str,
    env: &[(String, String)],
    stdin: bool,
    policy: Option<Policy>,
    owner: Option<Owner>,
    approver: Option<super::super::netauth::NetApprover>,
) -> mlua::Result<RawProcess> {
    let sandbox =
        policy.map(|p| Prepared::from_policy_with_approver(p, std::path::Path::new(cwd), approver)).transpose()?;
    let mut cmd = build_with_prepared(
        prog,
        args,
        cwd,
        env,
        false,
        &super::super::subenv::EnvPolicy::default(),
        stdin,
        sandbox.as_ref(),
    )?;
    let (mut child, tree, monitor) = spawn_tree(&mut cmd, sandbox.as_ref(), &format!("spawn {prog}"), owner)?;
    let pid = child.id();
    let stdin_h = child.stdin.take();
    let stdout_h = child.stdout.take();
    let stderr_h = child.stderr.take();
    Ok(RawProcess { pid, child, stdin: stdin_h, stdout: stdout_h, stderr: stderr_h, sandbox, monitor, tree })
}

/// Run a short-lived non-interactive command synchronously, confined by `prepared` when `Some`
/// and owned by a `Tree` guard so process-tree registries and Job Objects are always released.
pub(crate) fn run_sandboxed_output_sync(
    prog: &str,
    args: &[String],
    cwd: &std::path::Path,
    remove_env: &[&str],
    prepared: Option<&Prepared>,
    owner: Option<Owner>,
) -> mlua::Result<std::process::Output> {
    let cwd_str = cwd.to_string_lossy();
    let mut cmd = build_with_prepared(
        prog,
        args,
        &cwd_str,
        &[],
        false,
        &super::super::subenv::EnvPolicy::default(),
        false,
        prepared,
    )?;
    for key in remove_env {
        cmd.env_remove(key);
    }
    let monitor = prepared.map(|sb| sb.start_monitor()).transpose()?.flatten();
    let mut child = match platform::spawn_std(cmd.as_std_mut()) {
        Ok(c) => c,
        Err(e) => {
            if let Some(m) = &monitor {
                m.after_kill();
            }
            return Err(rt_err(format!("spawn {prog}: {e}")));
        }
    };
    let pid = Some(child.id());
    let _tree = Tree::new(pid, owner);
    let _monitor = attach_monitor_with(monitor, pid, _tree.identity(), || {
        let _ = child.kill();
        let _ = child.wait();
    })?;
    // `_monitor` and `_tree` remain alive across `wait_with_output()` and clean up on return.
    child.wait_with_output().map_err(|e| rt_err(format!("wait {prog}: {e}")))
}

/// Hard stop of a child process tree: SIGTERM the group, wait `grace` for the exit, SIGKILL the
/// group, then wait (bounded) for the reap and for the rest of the group to disappear. Returns the
/// exit status when it was reaped, and whether the stop is confirmed — `false` means
/// `stop_unconfirmed` (not reaped, or group members left): callers report it and never reuse the
/// resource.
pub(crate) async fn stop_tree(
    child: &mut Child,
    tree_id: Option<&TreeIdentity>,
    grace: Duration,
) -> (Option<ExitStatus>, bool) {
    trees::signal_tree_identity(tree_id, Signal::Term);
    let mut status = tokio::time::timeout(grace, child.wait()).await.ok().and_then(Result::ok);
    // the leader may exit on SIGTERM while others in its group ignore it
    if status.is_none() || trees::tree_alive_identity(tree_id) {
        trees::signal_tree_identity(tree_id, Signal::Kill);
    }
    if status.is_none() {
        status = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await.ok().and_then(Result::ok);
    }
    let deadline = tokio::time::Instant::now() + REAP_TIMEOUT;
    while trees::tree_alive_identity(tree_id) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let confirmed = status.is_some() && !trees::tree_alive_identity(tree_id);
    (status, confirmed)
}

/// [`stop_tree`], preceded for a user's interrupt by SIGINT to the group and [`INTERRUPT_WAIT`]
/// for it to exit (an interrupt is an interrupt first). Registered while it lasts: a second
/// Ctrl+C SIGKILLs the tree at once. Returns the reaped status and whether the stop is confirmed.
pub(crate) async fn interrupt_or_stop_tree(
    child: &mut Child,
    tree_id: Option<&TreeIdentity>,
    grace: Duration,
    interrupt: bool,
) -> (Option<ExitStatus>, bool) {
    let _stopping = super::super::stopping::Guard::new(tree_id.cloned());
    let mut early = None;
    if interrupt {
        trees::signal_tree_identity(tree_id, Signal::Int);
        early = tokio::time::timeout(INTERRUPT_WAIT, child.wait()).await.ok().and_then(|r| r.ok());
    }
    if early.is_some() && !trees::tree_alive_identity(tree_id) {
        (early, true)
    } else {
        stop_tree(child, tree_id, grace).await
    }
}

/// A child whose protection monitor could not attach must not outlive an error return.
pub(crate) fn attach_monitor_with(
    monitor: Option<ProtectionMonitor>,
    pid: Option<u32>,
    tree_id: Option<&TreeIdentity>,
    kill_and_reap: impl FnOnce(),
) -> mlua::Result<Option<ProtectionMonitor>> {
    let Some(monitor) = monitor else { return Ok(None) };
    if let Err(e) = monitor.attach(pid) {
        trees::signal_tree_identity(tree_id, Signal::Kill);
        kill_and_reap();
        let deadline = std::time::Instant::now() + REAP_TIMEOUT;
        while super::super::ossandbox::failed_spawn_tree_alive_identity(tree_id) && std::time::Instant::now() < deadline
        {
            trees::signal_tree_identity(tree_id, Signal::Kill);
            std::thread::sleep(Duration::from_millis(10));
        }
        monitor.after_kill();
        trees::unregister_if_unowned(tree_id);
        return Err(rt_err(e));
    }
    Ok(Some(monitor))
}

/// A child whose protection monitor could not attach must not outlive an error return.
pub(crate) fn attach_monitor(
    monitor: Option<ProtectionMonitor>,
    child: &mut Child,
    tree_id: Option<&TreeIdentity>,
) -> mlua::Result<Option<ProtectionMonitor>> {
    let pid = child.id();
    attach_monitor_with(monitor, pid, tree_id, || {
        let _ = child.start_kill();
        let deadline = std::time::Instant::now() + REAP_TIMEOUT;
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    })
}

/// Wait for the output pump tasks of an exited process under one shared deadline, aborting the
/// ones still running. Returns whether any of them timed out.
pub(crate) async fn drain_pipe_tasks(
    out_task: Option<tokio::task::JoinHandle<()>>,
    err_task: Option<tokio::task::JoinHandle<()>>,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    async fn drain_one(task: Option<tokio::task::JoinHandle<()>>, deadline: tokio::time::Instant) -> bool {
        let Some(mut task) = task else {
            return false;
        };
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
            return true;
        }
        false
    }
    let (out_timed_out, err_timed_out) = tokio::join!(drain_one(out_task, deadline), drain_one(err_task, deadline));
    out_timed_out || err_timed_out
}

#[cfg(test)]
#[path = "core_tests.rs"]
mod tests;
