//! Command construction, sandbox wrapping, and non-Lua confined spawning for `mare.proc`.

use std::process::Stdio;

use mlua::{Lua, Table, Value};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use super::super::ossandbox::Prepared;
use super::super::platform::{self, ProcessBackend};
use super::attach_monitor;
use mare_shared::lua::rt_err;

/// Give normal protection cleanup a brief chance to finish without making a finished command
/// wait indefinitely for procfs visibility. The independent monitor retains the lease afterwards.
pub(super) const PROTECTION_CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

pub(crate) struct SpawnOpts {
    pub(crate) cmd: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) clear_env: bool,
    /// scrub adjustments: names kept / dropped beyond the default rule
    pub(crate) env_policy: super::super::subenv::EnvPolicy,
    pub(crate) stdin: bool,
    pub(crate) sandbox: Value,
    /// set by [`build`]: the sandbox policy + network proxy; the caller keeps it alive for as
    /// long as the process runs (`o.prepared.take()`)
    pub(crate) prepared: std::cell::RefCell<Option<Prepared>>,
}

pub(crate) fn parse_opts(t: &Table) -> mlua::Result<SpawnOpts> {
    let cmd: String = t.get("cmd")?;
    let args: Vec<String> = t.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let cwd: Option<String> = t.get("cwd")?;
    let mut env = vec![];
    if let Some(e) = t.get::<Option<Table>>("env")? {
        for p in e.pairs::<String, String>() {
            env.push(p?);
        }
    }
    Ok(SpawnOpts {
        cmd,
        args,
        cwd,
        env,
        clear_env: t.get::<Option<bool>>("clear_env")?.unwrap_or(false),
        env_policy: super::super::subenv::policy_from(t)?,
        stdin: t.get::<Option<bool>>("stdin")?.unwrap_or(false),
        // inside a tool call the core forces the context policy
        sandbox: crate::exec_ctx::spawn_sandbox(t, t.get("sandbox")?)?,
        prepared: Default::default(),
    })
}

pub(crate) fn build(lua: &Lua, o: &SpawnOpts, default_cwd: &str) -> mlua::Result<Command> {
    let cwd = o.cwd.clone().unwrap_or_else(|| default_cwd.to_string());
    let prepared = Prepared::new(lua, &o.sandbox, std::path::Path::new(&cwd))?;
    let c = build_with_prepared(&o.cmd, &o.args, &cwd, &o.env, o.clear_env, &o.env_policy, o.stdin, prepared.as_ref())?;
    *o.prepared.borrow_mut() = prepared;
    Ok(c)
}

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
pub(super) fn spawn_monitored(
    cmd: &mut Command,
    sandbox: Option<&Prepared>,
    err_prefix: &str,
) -> mlua::Result<(Child, Option<super::super::ossandbox::ProtectionMonitor>)> {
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

/// Spawned sandbox-aware process components for non-Lua callers (e.g. `proc.spawn`).
pub struct RawProcess {
    pub pid: Option<u32>,
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    pub sandbox: Option<Prepared>,
    monitor: Option<super::super::ossandbox::ProtectionMonitor>,
    pub tree: super::super::trees::Tree,
}

/// Surviving process tree and its associated sandbox/network-proxy guard for a process
/// whose root exited while background descendants continue running.
pub struct LingeringProcess {
    tree: super::super::trees::Tree,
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
    policy: Option<super::super::ossandbox::Policy>,
    owner: Option<super::super::trees::Owner>,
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
    let (mut child, monitor) = spawn_monitored(&mut cmd, sandbox.as_ref(), &format!("spawn {prog}"))?;
    let pid = child.id();
    let tree = super::super::trees::Tree::new(pid, owner);
    let monitor = attach_monitor(monitor, &mut child, tree.identity())?;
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
    owner: Option<super::super::trees::Owner>,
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
    let _tree = super::super::trees::Tree::new(pid, owner);
    let _monitor = super::attach_monitor_with(monitor, pid, _tree.identity(), || {
        let _ = child.kill();
        let _ = child.wait();
    })?;
    // `_monitor` and `_tree` remain alive across `wait_with_output()` and clean up on return.
    child.wait_with_output().map_err(|e| rt_err(format!("wait {prog}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cmd_shell_invocation_matches_cmd_d_s_c_and_keeps_direct_argv_untouched() {
        let quoted = r#""C:\Program Files\Tools\status.exe" --short"#;
        let args: Vec<String> = ["/d", "/s", "/c", quoted].into_iter().map(str::to_string).collect();
        let matched = windows_cmd_shell_invocation(r"C:\Windows\System32\cmd.exe", &args);
        assert_eq!(matched, Some((&args[..3], quoted)));

        // Direct argv invocations must never take the cmd raw-arg path.
        let direct_args = vec!["--short".to_string()];
        assert_eq!(windows_cmd_shell_invocation(r"C:\Program Files\Tools\status.exe", &direct_args), None);

        // Plain `/c` without `/s` keeps standard argv handling.
        let no_s: Vec<String> = ["/c", quoted].into_iter().map(str::to_string).collect();
        assert_eq!(windows_cmd_shell_invocation("cmd.exe", &no_s), None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_cmd_shell_executes_quoted_path_with_spaces_real_child() {
        let dir = tempfile::tempdir().unwrap();
        let spaced_dir = dir.path().join("Program Tools");
        std::fs::create_dir_all(&spaced_dir).unwrap();
        let script = spaced_dir.join("status tool.cmd");
        std::fs::write(&script, "@echo off\r\necho OK %*\r\nexit /b 0\r\n").unwrap();

        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        let cmd_str = format!("\"{}\" --short", script.display());
        let args = vec!["/d".into(), "/s".into(), "/c".into(), cmd_str];
        let mut cmd = build_with_prepared(
            &comspec,
            &args,
            dir.path().to_str().unwrap(),
            &[],
            false,
            &super::super::super::subenv::EnvPolicy::default(),
            false,
            None,
        )
        .unwrap();
        // `build_with_prepared` isolates the child with `CREATE_SUSPENDED` on Windows, so it
        // must be spawned through `platform::spawn` to adopt it into its Job Object and resume it.
        let child = platform::spawn(&mut cmd).expect("spawn isolated cmd child");
        let out = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("cmd child timed out waiting to exit")
            .expect("wait_with_output failed");
        assert!(out.status.success(), "cmd failed: stderr={}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let first_line = stdout.split('\n').next().unwrap_or("").trim_end_matches('\r');
        assert_eq!(first_line, "OK --short", "unexpected stdout: {stdout:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_sandboxed_output_sync_enforces_restrict_read() {
        if crate::ossandbox::backend() == crate::ossandbox::Backend::None {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "top-secret\n").unwrap();

        let lua = mlua::Lua::new();
        let policy_tbl = lua.create_table().unwrap();
        policy_tbl.set("level", "read-only").unwrap();
        policy_tbl.set("restrict_read", true).unwrap();
        let readable = lua.create_table().unwrap();
        readable.push(ws.to_string_lossy().as_ref()).unwrap();
        policy_tbl.set("readable", readable).unwrap();
        let policy = crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(policy_tbl), &ws).unwrap().unwrap();
        let prepared = Prepared::from_policy(policy, &ws).unwrap();

        let args = vec![secret.to_string_lossy().into_owned()];
        let owner = crate::trees::Owner::of(&lua);
        crate::trees::clear_recorded_pids_for_test();
        let sandboxed =
            run_sandboxed_output_sync("cat", &args, &ws, &[], Some(&prepared), Some(owner.clone())).unwrap();
        assert!(
            !sandboxed.status.success(),
            "sandboxed command must not read outside readable roots: stdout={}",
            String::from_utf8_lossy(&sandboxed.stdout)
        );
        let unsandboxed = run_sandboxed_output_sync("cat", &args, &ws, &[], None, Some(owner.clone())).unwrap();
        assert!(unsandboxed.status.success());
        assert_eq!(String::from_utf8_lossy(&unsandboxed.stdout), "top-secret\n");
        let pids = crate::trees::take_recorded_pids_for_test();
        assert!(!pids.is_empty(), "expected child PIDs to be recorded");
        let live = crate::trees::live_snapshot();
        for pid in &pids {
            assert!(!live.contains(pid), "LIVE must release completed short command pid {pid}");
        }
        assert!(owner.is_empty(), "Owner must release completed short commands");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_sandboxed_output_sync_cleans_up_tree_registry_across_consecutive_commands() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let lua = mlua::Lua::new();
        let owner = crate::trees::Owner::of(&lua);

        for i in 0..4 {
            let script = if i % 2 == 0 { "echo ok" } else { "exit 7" };
            let args = vec!["-c".to_string(), script.to_string()];
            crate::trees::clear_recorded_pids_for_test();
            let out = run_sandboxed_output_sync("sh", &args, ws, &[], None, Some(owner.clone())).unwrap();
            assert_eq!(out.status.success(), i % 2 == 0);
            let pids = crate::trees::take_recorded_pids_for_test();
            assert!(!pids.is_empty(), "expected child PID to be recorded for short command #{i}");
            let live = crate::trees::live_snapshot();
            for pid in &pids {
                assert!(!live.contains(pid), "LIVE must release pid {pid} after short command #{i}");
            }
            assert!(owner.is_empty(), "Owner must release pid after short command #{i}");
        }

        crate::trees::clear_recorded_pids_for_test();
        let err = run_sandboxed_output_sync("/nonexistent/mare-missing-bin", &[], ws, &[], None, Some(owner.clone()));
        assert!(err.is_err());
        let pids = crate::trees::take_recorded_pids_for_test();
        let live = crate::trees::live_snapshot();
        for pid in &pids {
            assert!(!live.contains(pid), "LIVE must release failed command pid {pid}");
        }
        assert!(owner.is_empty());
    }
}
