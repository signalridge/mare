//! `mare.proc`: spawn processes with async stdio, signals, exit codes, open URLs.
//! Optional OS sandbox via `sandbox = { level, writable, readable, network, ... }` — see
//! [`crate::ossandbox`] (SPEC §5.9).

use std::process::Stdio;
use std::time::Duration;

use mlua::{Function, Lua, Table, UserData, UserDataMethods, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use super::headtail::HeadTail;
use super::ossandbox::Prepared;
use super::platform::{self, ProcessBackend, Signal};
use super::task::opt_token;
use mare_shared::lua::rt_err;

pub(crate) struct SpawnOpts {
    pub(crate) cmd: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) clear_env: bool,
    /// scrub adjustments (SPEC §3.6 part two.6): names kept / dropped beyond the default rule
    pub(crate) env_policy: super::subenv::EnvPolicy,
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
        env_policy: super::subenv::policy_from(t)?,
        stdin: t.get::<Option<bool>>("stdin")?.unwrap_or(false),
        // inside a tool call the core forces the context policy (SPEC §3.6)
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_with_prepared(
    prog: &str,
    args: &[String],
    cwd: &str,
    env: &[(String, String)],
    clear_env: bool,
    env_policy: &super::subenv::EnvPolicy,
    stdin: bool,
    prepared: Option<&Prepared>,
) -> mlua::Result<Command> {
    let mut extra_env = vec![];
    let mut c = match prepared {
        Some(sb) => {
            let w = sb.wrap_monitored(prog, args);
            extra_env = w.env;
            let mut c = Command::new(w.prog);
            c.args(w.args);
            #[cfg(target_os = "linux")]
            if w.landlock.is_some() || w.socket_block.any() || w.lifecycle_fds.is_some() {
                // restrict the child right before exec: Landlock (its read and write grants) and the seccomp filter, both built here in the parent. Landlock
                // children always get the filter (its base set: no ptrace / process_vm_*);
                // bubblewrap only when sockets are restricted — `--unshare-pid` already hides
                // every process outside the sandbox, and no_new_privs would break a setuid bwrap
                let rw = w.landlock;
                let lifecycle_fds = w.lifecycle_fds;
                let filter = if w.socket_block.any() || rw.is_some() {
                    Some(super::ossandbox::seccomp_filter(w.socket_block).map_err(rt_err)?)
                } else {
                    None
                };
                unsafe {
                    c.pre_exec(move || {
                        if let Some(fds) = lifecycle_fds {
                            super::ossandbox::inherit_lifecycle(fds)?;
                        }
                        super::ossandbox::child_restrict(rw.as_ref(), filter.as_deref())
                    });
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (w.landlock, w.socket_block);
            c
        }
        None => {
            let mut c = Command::new(prog);
            c.args(args);
            c
        }
    };
    c.current_dir(cwd);
    // every child starts from the scrubbed parent environment (dsh scrubbedParentEnv); explicit
    // variables merge after it, so deliberately forwarded credentials still work
    c.env_clear();
    if !clear_env {
        c.envs(super::subenv::scrubbed_parent_env(env_policy));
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

/// Spawned sandbox-aware process components for non-Lua callers (e.g. JSON-RPC `process.spawn`).
pub struct RawProcess {
    pub pid: Option<u32>,
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    pub sandbox: Option<Prepared>,
    monitor: Option<super::ossandbox::ProtectionMonitor>,
    pub tree: super::trees::Tree,
}

impl RawProcess {
    /// Wait briefly for protection-monitor cleanup after the child exits.
    pub async fn finish_monitor(self) {
        if let Some(monitor) = self.monitor {
            let _ = tokio::time::timeout(PROTECTION_CLEANUP_GRACE, monitor.finished()).await;
        }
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
    policy: Option<super::ossandbox::Policy>,
    owner: Option<super::trees::Owner>,
    approver: Option<super::netauth::NetApprover>,
) -> mlua::Result<RawProcess> {
    let sandbox =
        policy.map(|p| Prepared::from_policy_with_approver(p, std::path::Path::new(cwd), approver)).transpose()?;
    let mut cmd = build_with_prepared(
        prog,
        args,
        cwd,
        env,
        false,
        &super::subenv::EnvPolicy::default(),
        stdin,
        sandbox.as_ref(),
    )?;
    let monitor = sandbox.as_ref().map(|sb| sb.start_monitor()).transpose()?.flatten();
    let mut child = match platform::spawn(&mut cmd) {
        Ok(child) => child,
        Err(e) => {
            if let Some(monitor) = &monitor {
                monitor.after_kill();
            }
            return Err(rt_err(format!("spawn {prog}: {e}")));
        }
    };
    let monitor = attach_monitor(monitor, &mut child)?;
    let pid = child.id();
    let tree = super::trees::Tree::new(pid, owner);
    let stdin_h = child.stdin.take();
    let stdout_h = child.stdout.take();
    let stderr_h = child.stderr.take();
    Ok(RawProcess { pid, child, stdin: stdin_h, stdout: stdout_h, stderr: stderr_h, sandbox, monitor, tree })
}

pub(crate) fn signal_num(s: &str) -> Signal {
    Signal::parse(s)
}

/// Signal the whole process tree (bash children included).
pub(crate) fn kill_group(pid: Option<u32>, sig: Signal) {
    platform::signal_tree(pid, sig);
}

/// Grace between the polite stop and SIGKILL / ending the job (dsh `stopGraceMs`, SPEC §3.6
/// part five).
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(3);
/// After an interrupt's SIGINT, how long the group gets to stop before SIGTERM (SPEC §6.8.1
/// row 4).
pub(crate) const INTERRUPT_WAIT: Duration = Duration::from_secs(1);
/// How long to wait for the reap and for leftovers of the group after SIGKILL.
pub(crate) const REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// Give normal protection cleanup a brief chance to finish without making a finished command
/// wait indefinitely for procfs visibility. The independent monitor retains the lease afterwards.
const PROTECTION_CLEANUP_GRACE: Duration = Duration::from_millis(100);

/// Hard stop of a child process tree (SPEC §3.6 part five, after dsh ptc-runtime and Codex
/// code-mode-host): SIGTERM the group, wait `grace` for the exit, SIGKILL the group, then wait
/// (bounded) for the reap and for the rest of the group to disappear. Returns the exit status
/// when it was reaped, and whether the stop is confirmed — `false` means `stop_unconfirmed`
/// (not reaped, or group members left): callers report it and never reuse the resource.
pub(crate) async fn stop_tree(
    child: &mut Child,
    pid: Option<u32>,
    grace: Duration,
) -> (Option<std::process::ExitStatus>, bool) {
    kill_group(pid, Signal::Term);
    let mut status = tokio::time::timeout(grace, child.wait()).await.ok().and_then(Result::ok);
    // the leader may exit on SIGTERM while others in its group ignore it
    if status.is_none() || platform::tree_alive(pid) {
        kill_group(pid, Signal::Kill);
    }
    if status.is_none() {
        status = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await.ok().and_then(Result::ok);
    }
    let deadline = tokio::time::Instant::now() + REAP_TIMEOUT;
    while platform::tree_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let confirmed = status.is_some() && !platform::tree_alive(pid);
    (status, confirmed)
}

/// A child whose protection monitor could not attach must not outlive an error return.
pub(crate) fn attach_monitor(
    monitor: Option<super::ossandbox::ProtectionMonitor>,
    child: &mut Child,
) -> mlua::Result<Option<super::ossandbox::ProtectionMonitor>> {
    let Some(monitor) = monitor else { return Ok(None) };
    let pid = child.id();
    if let Err(e) = monitor.attach(pid) {
        kill_group(pid, Signal::Kill);
        let _ = child.start_kill();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        while super::ossandbox::failed_spawn_tree_alive(pid) {
            std::thread::sleep(Duration::from_millis(10));
        }
        monitor.after_kill();
        return Err(rt_err(e));
    }
    Ok(Some(monitor))
}

pub struct Process {
    pid: Option<u32>,
    child: AsyncMutex<Child>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    stdout: AsyncMutex<Option<BufReader<ChildStdout>>>,
    stderr: AsyncMutex<Option<BufReader<ChildStderr>>>,
    sandbox: Option<Prepared>,
    /// the whole tree ends with this process object, the host or mare (SPEC §8.1); declared
    /// last: dropped after the child
    _tree: super::trees::Tree,
}

pub(crate) fn status_table(lua: &Lua, st: std::process::ExitStatus) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("code", st.code())?;
    t.set("signal", <platform::Process as ProcessBackend>::exit_signal(&st))?;
    t.set("success", st.success())?;
    Ok(t)
}

impl UserData for Process {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("pid", |_, this, ()| Ok(this.pid));
        // sandbox() -> what is enforced on this platform (nil when unsandboxed)
        m.add_method("sandbox", |lua, this, ()| this.sandbox.as_ref().map(|p| p.report(lua)).transpose());
        // sandbox_denied(output?) -> {sandbox_denied, path, host} | nil — only real sandbox refusals
        m.add_method("sandbox_denied", |lua, this, output: Option<String>| {
            let Some(p) = &this.sandbox else { return Ok(None) };
            p.classify(output.as_deref().unwrap_or("")).map(|d| d.to_lua(lua)).transpose()
        });
        m.add_async_method("write", |_, this, data: mlua::LuaString| async move {
            let mut g = this.stdin.lock().await;
            let w = g.as_mut().ok_or_else(|| rt_err("stdin is closed"))?;
            w.write_all(&data.as_bytes()).await.map_err(rt_err)?;
            w.flush().await.map_err(rt_err)?;
            Ok(())
        });
        m.add_async_method("close_stdin", |_, this, ()| async move {
            this.stdin.lock().await.take();
            Ok(())
        });
        // read_line() -> string (without newline) | nil at EOF
        m.add_async_method("read_line", |_, this, ()| async move {
            let mut g = this.stdout.lock().await;
            let Some(r) = g.as_mut() else { return Ok(None) };
            let mut buf = String::new();
            let n = r.read_line(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(None);
            }
            if buf.ends_with('\n') {
                buf.pop();
                if buf.ends_with('\r') {
                    buf.pop();
                }
            }
            Ok(Some(buf))
        });
        // read() -> next chunk | nil at EOF
        m.add_async_method("read", |lua, this, ()| async move {
            let mut g = this.stdout.lock().await;
            let Some(r) = g.as_mut() else { return Ok(Value::Nil) };
            let mut buf = vec![0u8; 16384];
            let n = r.read(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(Value::Nil);
            }
            Ok(Value::String(lua.create_string(&buf[..n])?))
        });
        m.add_async_method("read_stderr_line", |_, this, ()| async move {
            let mut g = this.stderr.lock().await;
            let Some(r) = g.as_mut() else { return Ok(None) };
            let mut buf = String::new();
            let n = r.read_line(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(None);
            }
            Ok(Some(buf.trim_end_matches(['\n', '\r']).to_string()))
        });
        m.add_async_method("wait", |lua, this, ()| async move {
            let st = this.child.lock().await.wait().await.map_err(rt_err)?;
            status_table(&lua, st)
        });
        m.add_method("kill", |_, this, sig: Option<String>| {
            kill_group(this.pid, signal_num(sig.as_deref().unwrap_or("TERM")));
            Ok(())
        });
    }
}

/// `path` if it names a spill file directly inside `<state>/spill` (`bash-*.log`), else an error.
fn spill_path(path: &str) -> mlua::Result<std::path::PathBuf> {
    let p = std::path::Path::new(path);
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let dir = mare_shared::paths::state_dir().join("spill");
    if p.parent() == Some(dir.as_path()) && name.starts_with("bash-") && name.ends_with(".log") {
        Ok(p.to_path_buf())
    } else {
        Err(rt_err(format!("not a spill file: {path}")))
    }
}

/// Arbitrary spill paths obey the write policy. The dedicated housekeeping path keeps its
/// existing exemption from writable roots, but never from an explicit deny-read subtree.
pub(crate) fn checked_spill_path(lua: &Lua, path: &str) -> mlua::Result<std::path::PathBuf> {
    let Some(a) = crate::exec_ctx::active(lua)? else { return Ok(path.into()) };
    let p = std::path::PathBuf::from(path);
    let p = if p.is_absolute() { p } else { std::env::current_dir().map_err(rt_err)?.join(p) };
    if spill_path(&p.to_string_lossy()).is_ok() {
        if !a.policy.can_write_deny_read(&p) {
            return Err(rt_err("sandbox: spill path intersects deny_read"));
        }
    } else {
        crate::exec_ctx::check_with(lua, &a, "write", &p.to_string_lossy())?;
    }
    Ok(p)
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // alive(pid) -> whether a process with this pid exists (spill-file cleanup, stale records)
    t.set("alive", lua.create_function(|_, pid: u32| Ok(super::peers::alive(pid)))?)?;
    // spill_write(path, data, append?) / spill_remove(path): mare's own spill files
    // (`<state>/spill/bash-*.log`, the complete output of a shell command). Not sandbox-checked
    // like `mare.fs`: inside a tool call that check would refuse mare's own housekeeping, record
    // it as a denial and turn it into a bogus "request write access to the spill dir" hint
    // (SPEC §5.9). Any other path is refused.
    t.set(
        "spill_write",
        lua.create_function(|lua, (path, data, append): (String, mlua::LuaString, Option<bool>)| {
            let p = spill_path(&path)?;
            let p = checked_spill_path(lua, &p.to_string_lossy())?;
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d).map_err(rt_err)?;
            }
            let mut o = std::fs::OpenOptions::new();
            o.create(true).write(true);
            if append == Some(true) {
                o.append(true)
            } else {
                o.truncate(true)
            };
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            std::io::Write::write_all(&mut o.open(&p).map_err(rt_err)?, &data.as_bytes()).map_err(rt_err)
        })?,
    )?;
    t.set(
        "spill_remove",
        lua.create_function(|lua, path: String| {
            let p = spill_path(&path)?;
            let p = checked_spill_path(lua, &p.to_string_lossy())?;
            let _ = std::fs::remove_file(p);
            Ok(())
        })?,
    )?;
    // env{env_include?, env_exclude?} -> the scrubbed parent environment every child starts from
    // (SPEC §3.6 part two.6) — for spawners outside mare.proc/job/pty (MCP servers, sub-agents)
    t.set(
        "env",
        lua.create_function(|lua, opts: Option<Table>| {
            let policy = match &opts {
                Some(o) => super::subenv::policy_from(o)?,
                None => Default::default(),
            };
            let out = lua.create_table()?;
            for (k, v) in super::subenv::scrubbed_parent_env(&policy) {
                out.set(k.to_string_lossy().to_string(), v.to_string_lossy().to_string())?;
            }
            Ok(out)
        })?,
    )?;
    let cwd2 = cwd.clone();
    t.set(
        "spawn",
        lua.create_function(move |lua, opts: Table| {
            let o = parse_opts(&opts)?;
            let mut cmd = build(lua, &o, &cwd2)?;
            let sandbox = o.prepared.take();
            let monitor = sandbox.as_ref().map(|sb| sb.start_monitor()).transpose()?.flatten();
            let mut child = match platform::spawn(&mut cmd) {
                Ok(child) => child,
                Err(e) => {
                    if let Some(monitor) = &monitor {
                        monitor.after_kill();
                    }
                    return Err(rt_err(format!("spawn {}: {e}", o.cmd)));
                }
            };
            let tree = super::trees::Tree::new(child.id(), Some(super::trees::Owner::of(lua)));
            let _ = attach_monitor(monitor, &mut child)?;
            Ok(Process {
                sandbox,
                pid: child.id(),
                _tree: tree,
                stdin: AsyncMutex::new(child.stdin.take()),
                stdout: AsyncMutex::new(child.stdout.take().map(BufReader::new)),
                stderr: AsyncMutex::new(child.stderr.take().map(BufReader::new)),
                child: AsyncMutex::new(child),
            })
        })?,
    )?;

    // run{cmd, args, cwd, env, input, timeout_ms, kill_grace_ms, cancel, on_output=fn(chunk), max_output}
    //   -> {code, signal, stdout, stderr, timed_out, cancelled, stop_unconfirmed?, dropped}
    let cwd3 = cwd.clone();
    t.set(
        "run",
        lua.create_async_function(move |lua, opts: Table| {
            let cwd = cwd3.clone();
            async move {
                let ectx = mare_shared::exec_ctx::current(&lua);
                let o = parse_opts(&opts)?;
                let input: Option<mlua::LuaString> = opts.get("input")?;
                let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
                // stop: SIGTERM, then SIGKILL after `kill_grace_ms` (default 3s, SPEC §3.6 part five)
                let grace = opts
                    .get::<Option<f64>>("kill_grace_ms")?
                    .map(|ms| Duration::from_millis(ms.max(0.0) as u64))
                    .unwrap_or(STOP_GRACE);
                let on_output: Option<Function> = opts.get("on_output")?;
                let max = opts.get::<Option<usize>>("max_output")?.unwrap_or(4 * 1024 * 1024);
                // spill: stream the complete stdout(+merged stderr) to this file while reading, so a
                // "full output" file is really complete even when the in-memory buffer drops data
                let token = opt_token(&Some(opts.clone()));
                let so = SpawnOpts { stdin: input.is_some(), ..o };
                let mut cmd = build(&lua, &so, &cwd)?;
                let mut spill = match opts.get::<Option<String>>("spill")? {
                    Some(p) => {
                        let p = checked_spill_path(&lua, &p)?;
                        if let Some(d) = p.parent() {
                            let _ = std::fs::create_dir_all(d);
                        }
                        Some(tokio::fs::File::create(&p).await.map_err(rt_err)?)
                    }
                    None => None,
                };
                let sandbox = so.prepared.take();
                let monitor = sandbox.as_ref().map(|sb| sb.start_monitor()).transpose()?.flatten();
                let mut child = match platform::spawn(&mut cmd) {
                    Ok(child) => child,
                    Err(e) => {
                        if let Some(monitor) = &monitor { monitor.after_kill(); }
                        return Err(rt_err(format!("spawn: {e}")));
                    }
                };
                let pid = child.id();
                // registered until the tree is gone: a run abandoned midway (its task aborted,
                // the runtime shutting down) ends the whole tree, not only the root
                let tree = super::trees::Tree::new(pid, Some(super::trees::Owner::of(&lua)));
                let monitor = attach_monitor(monitor, &mut child)?;
                if let (Some(inp), Some(mut w)) = (input, child.stdin.take()) {
                    let data = inp.as_bytes().to_vec();
                    tokio::spawn(async move {
                        let _ = w.write_all(&data).await;
                    });
                }
                let merge = opts.get::<Option<String>>("stderr")?.as_deref() == Some("merge");
                let mut out = child.stdout.take().unwrap();
                let mut err = child.stderr.take().unwrap();
                // head + tail are kept, the middle is dropped (first errors survive long output)
                let (mut ob, mut eb) = (HeadTail::new(max), HeadTail::new(max));
                let (mut obuf, mut ebuf) = (vec![0u8; 16384], vec![0u8; 16384]);
                let (mut o_done, mut e_done) = (false, false);
                // bytes → text per stream, characters split across reads kept whole; non-UTF-8
                // output decoded (Windows console code page / Codex guess) — pi-rust output_decode
                let (mut od, mut ed) = (super::outdecode::StreamDecoder::new(), super::outdecode::StreamDecoder::new());
                let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
                let mut timed_out = false;
                let mut cancelled = false;
                let never = CancellationTokenOpt(token);
                // the shell itself may exit while a background child keeps the pipes open: don't
                // wait for EOF — after a short grace, stop reading and say so (pi bash.ts)
                let mut exited: Option<std::process::ExitStatus> = None;
                let mut drain_until: Option<tokio::time::Instant> = None;
                let mut background_left = false;
                while !(o_done && e_done) {
                    tokio::select! {
                        s = child.wait(), if exited.is_none() => {
                            exited = s.ok();
                            drain_until = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        }
                        _ = async { tokio::time::sleep_until(drain_until.unwrap()).await }, if drain_until.is_some() => {
                            background_left = !(o_done && e_done);
                            break;
                        }
                        r = out.read(&mut obuf), if !o_done => {
                            let n = r.unwrap_or(0);
                            let text = if n == 0 { o_done = true; od.finish() } else { od.push(&obuf[..n]) };
                            if text.is_empty() { continue; }
                            ob.push(text.as_bytes());
                            if let Some(f) = spill.as_mut() {
                                let _ = f.write_all(text.as_bytes()).await;
                            }
                            if let Some(f) = &on_output {
                                let _ = mare_shared::exec_ctx::call_in::<()>(&lua, ectx.clone(), f.clone(), lua.create_string(&text)?).await;
                            }
                        }
                        r = err.read(&mut ebuf), if !e_done => {
                            let n = r.unwrap_or(0);
                            let text = if n == 0 { e_done = true; ed.finish() } else { ed.push(&ebuf[..n]) };
                            if text.is_empty() { continue; }
                            if merge {
                                ob.push(text.as_bytes());
                                if let Some(f) = spill.as_mut() {
                                    let _ = f.write_all(text.as_bytes()).await;
                                }
                                if let Some(f) = &on_output {
                                    let _ = mare_shared::exec_ctx::call_in::<()>(&lua, ectx.clone(), f.clone(), lua.create_string(&text)?).await;
                                }
                            } else {
                                eb.push(text.as_bytes());
                            }
                        }
                        _ = sleep_until(deadline) => {
                            timed_out = true;
                            break;
                        }
                        _ = never.cancelled() => {
                            cancelled = true;
                            break;
                        }
                    }
                }
                // Both streams may close while the process keeps running (e.g. `exec >&-`): the wait
                // for exit must still honour the deadline and the cancellation token.
                if !(timed_out || cancelled) && exited.is_none() {
                    tokio::select! {
                        s = child.wait() => exited = s.ok(),
                        _ = sleep_until(deadline) => timed_out = true,
                        _ = never.cancelled() => cancelled = true,
                    }
                }
                // hard stop: SIGTERM → grace → SIGKILL → bounded reap (SPEC §3.6 part five)
                let mut stop_unconfirmed = false;
                // registered while it lasts: a second Ctrl+C SIGKILLs the tree at once (§6.8.1)
                let _stopping = (timed_out || cancelled).then(|| super::stopping::Guard::new(pid));
                let st = if timed_out || cancelled {
                    // an interrupt is an interrupt first (Codex unified_exec: the interrupt
                    // character, then the hard stop): SIGINT to the group, a moment to stop
                    let mut early = None;
                    if cancelled {
                        kill_group(pid, Signal::Int);
                        early = tokio::time::timeout(INTERRUPT_WAIT, child.wait()).await.ok().and_then(|r| r.ok());
                    }
                    if early.is_some() && !platform::tree_alive(pid) {
                        early
                    } else {
                        let (st, confirmed) = stop_tree(&mut child, pid, grace).await;
                        stop_unconfirmed = !confirmed;
                        st
                    }
                } else if let Some(s) = exited {
                    Some(s)
                } else {
                    Some(child.wait().await.map_err(rt_err)?)
                };
                // what the command wrote while it was being stopped (an INT handler's last words)
                // is still in the pipes: drain it, bounded
                if timed_out || cancelled {
                    let until = tokio::time::Instant::now() + Duration::from_millis(300);
                    while !(o_done && e_done) {
                        tokio::select! {
                            r = out.read(&mut obuf), if !o_done => {
                                let n = r.unwrap_or(0);
                                let text = if n == 0 { o_done = true; od.finish() } else { od.push(&obuf[..n]) };
                                ob.push(text.as_bytes());
                                if let Some(f) = spill.as_mut() {
                                    let _ = f.write_all(text.as_bytes()).await;
                                }
                            }
                            r = err.read(&mut ebuf), if !e_done => {
                                let n = r.unwrap_or(0);
                                let text = if n == 0 { e_done = true; ed.finish() } else { ed.push(&ebuf[..n]) };
                                if merge { ob.push(text.as_bytes()) } else { eb.push(text.as_bytes()) }
                            }
                            _ = tokio::time::sleep_until(until) => break,
                        }
                    }
                }
                if let Some(f) = spill.as_mut() {
                    let _ = f.flush().await;
                }
                // Prefer completing ordinary cleanup before returning, but never tie a finished
                // command to procfs availability. On timeout the independent monitor still owns
                // the lease and will remove the target only after it can verify the group is gone.
                if !stop_unconfirmed && let Some(monitor) = monitor {
                    let _ = tokio::time::timeout(PROTECTION_CLEANUP_GRACE, monitor.finished()).await;
                }
                // what the command left running in the background still ends with the host
                tree.linger();
                // not reaped: report honestly instead of blocking forever on wait()
                let Some(st) = st else {
                    let t = lua.create_table()?;
                    t.set("code", mlua::Value::Nil)?;
                    t.set("stdout", lua.create_string(ob.finish())?)?;
                    t.set("stderr", lua.create_string(eb.finish())?)?;
                    t.set("timed_out", timed_out)?;
                    t.set("cancelled", cancelled)?;
                    t.set("stop_unconfirmed", true)?;
                    return Ok(t);
                };
                let dropped = ob.omitted() + eb.omitted();
                let (ob, eb) = (ob.finish(), eb.finish());
                let t = status_table(&lua, st)?;
                t.set("stdout", lua.create_string(&ob)?)?;
                t.set("stderr", lua.create_string(&eb)?)?;
                t.set("timed_out", timed_out)?;
                t.set("cancelled", cancelled)?;
                if stop_unconfirmed {
                    t.set("stop_unconfirmed", true)?;
                }
                t.set("dropped", dropped)?;
                if background_left {
                    t.set("background_left", true)?;
                }
                if let Some(sb) = &sandbox {
                    t.set("sandbox", sb.report(&lua)?)?;
                    let stderr_text = String::from_utf8_lossy(&eb);
                    if let Some(detail) = sb.start_failure(st.code(), &stderr_text) {
                        // the sandbox itself failed to start: not a denial of the command
                        t.set("sandbox_failed", detail.clone())?;
                        t.set("sandbox_marker", format!("[sandbox: failed to start ({}): {detail}]", sb.backend.name()))?;
                    } else if !st.success() || sb.proxy.as_ref().is_some_and(|p| !p.denied().is_empty()) {
                        let text = format!("{stderr_text}\n{}", String::from_utf8_lossy(&ob));
                        if let Some(d) = sb.classify(&text) {
                            let dt = d.to_lua(&lua)?;
                            dt.set("marker", sb.policy.denial_marker(&d))?;
                            t.set("sandbox_denied", d.kind)?;
                            t.set("sandbox_marker", sb.policy.denial_marker(&d))?;
                            t.set("denial", dt)?;
                        }
                    }
                }
                Ok(t)
            }
        })?,
    )?;

    t.set(
        "open",
        lua.create_function(|_, url: String| {
            open::that_detached(&url).map_err(rt_err)?;
            Ok(())
        })?,
    )?;
    t.set(
        "which",
        lua.create_function(|_, name: String| Ok(which::which(name).ok().map(|p| p.to_string_lossy().into_owned())))?,
    )?;
    super::ossandbox::install(lua, &t, cwd.clone())?;
    super::shell::install(lua, &t)?;
    mare.set("proc", t)?;
    Ok(())
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

struct CancellationTokenOpt(Option<tokio_util::sync::CancellationToken>);
impl CancellationTokenOpt {
    async fn cancelled(&self) {
        match &self.0 {
            Some(t) => t.cancelled().await,
            None => std::future::pending().await,
        }
    }
}
