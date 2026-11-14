//! `mare.pty`: pseudo-terminal processes (interactive programs; SPEC §5.1, phase two).
//! Reads happen on a blocking thread (or a task) and arrive through a channel, so Lua awaits them.
//!
//! Under a sandbox policy (a confined tool call, or an explicit `sandbox` option) the terminal's
//! child is confined like `mare.proc` (SPEC §3.6 / §5.9):
//! - Seatbelt / bubblewrap: the wrapper itself runs inside the PTY and execs the command (under
//!   bubblewrap with a restricted network, plus the seccomp Unix-socket filter `mare.proc` adds);
//! - Landlock: the ruleset and seccomp filter go on in the terminal's own pre-exec step, as for
//!   `mare.proc`; the terminal device (`/dev/tty`) stays writable;
//! - Windows (restricted token / sandbox account): the console can't be shared with the confined
//!   process, so the sandbox runner creates the ConPTY itself and bridges it over its stdio
//!   ([`crate::ptybridge`]: raw output back, framed input + resizes in);

use std::io::{Read, Write};
use std::sync::Mutex;

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use super::ossandbox::{Backend, Prepared};
#[cfg(unix)]
use super::platform::PreExec;
use super::platform::{self, Terminal, TerminalCommand};
/// no pre-exec step on Windows (a confined terminal is bridged by the sandbox runner)
#[cfg(windows)]
type PreExec = std::convert::Infallible;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use mare_shared::lua::rt_err;

enum Inner {
    /// a terminal mare created and started itself ([`Terminal`]: contained from the first
    /// instruction — session + PDEATHSIG on Unix, a job on Windows)
    Native {
        term: Mutex<Terminal>,
        /// input for the writer thread: a program that isn't reading fills the terminal's
        /// input queue, and a blocking write must never stall the (single-threaded) runtime
        /// (Codex utils/pty: writer channel + thread)
        writer: std::sync::mpsc::Sender<Vec<u8>>,
    },
    /// sandbox runner owning the ConPTY: frames to its stdin, terminal output from its stdout
    Bridged { input: mpsc::UnboundedSender<Vec<u8>>, child: Box<Mutex<tokio::process::Child>>, pid: Option<u32> },
}

pub struct Pty {
    inner: Inner,
    rx: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    /// policy + network proxy: live as long as the terminal
    _sandbox: Option<Prepared>,
    /// the terminal's whole tree ends with this object, the host or mare (SPEC §8.1): closing
    /// the terminal only hangs up its foreground group
    _tree: super::trees::Tree,
}

impl Pty {
    /// Write raw bytes to the terminal input.
    pub fn write(&self, data: &[u8]) -> mlua::Result<()> {
        match &self.inner {
            Inner::Native { writer, .. } => writer.send(data.to_vec()).map_err(|_| rt_err("terminal closed")),
            Inner::Bridged { input, .. } => {
                input.send(crate::ptybridge::encode_data(data)).map_err(|_| rt_err("terminal closed"))
            }
        }
    }

    /// Resize the pseudo-terminal window.
    pub fn resize(&self, cols: u16, rows: u16) -> mlua::Result<()> {
        match &self.inner {
            Inner::Native { term, .. } => term.lock().unwrap().resize(cols, rows).map_err(rt_err),
            Inner::Bridged { input, .. } => {
                input.send(crate::ptybridge::encode_resize(cols, rows)).map_err(|_| rt_err("terminal closed"))
            }
        }
    }

    /// Exit code once the process ended.
    pub fn try_wait(&self) -> mlua::Result<Option<u32>> {
        match &self.inner {
            Inner::Native { term, .. } => term.lock().unwrap().try_wait().map_err(rt_err),
            Inner::Bridged { child, .. } => {
                Ok(child.lock().unwrap().try_wait().map_err(rt_err)?.map(|s| s.code().unwrap_or(1) as u32))
            }
        }
    }

    /// Kill the terminal process tree.
    pub fn kill(&self) -> mlua::Result<()> {
        match &self.inner {
            Inner::Native { term, .. } => {
                // the pty child leads its own session/group: end the whole tree, not just it
                let mut t = term.lock().unwrap();
                platform::signal_tree(Some(t.pid()), platform::Signal::Kill);
                t.kill().map_err(rt_err)
            }
            Inner::Bridged { child, pid, .. } => {
                // the runner and the confined command share one tree (job / process group)
                platform::signal_tree(*pid, platform::Signal::Kill);
                let _ = child.lock().unwrap().start_kill();
                Ok(())
            }
        }
    }

    /// Child process ID when known.
    pub fn pid(&self) -> Option<u32> {
        match &self.inner {
            Inner::Native { term, .. } => Some(term.lock().unwrap().pid()),
            Inner::Bridged { pid, .. } => *pid,
        }
    }

    /// Read the next output chunk from the terminal, returning `None` at EOF/exit.
    pub async fn read_chunk(&self) -> Option<Vec<u8>> {
        let mut rx = self.rx.lock().await;
        loop {
            tokio::select! {
                chunk = rx.recv() => {
                    return chunk;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                    if self.try_wait().ok().flatten().is_some() {
                        // give the reader a moment to deliver the tail
                        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                        return rx.try_recv().ok();
                    }
                }
            }
        }
    }

    /// Spawn a PTY process directly from an explicit sandbox [`super::ossandbox::Policy`].
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_confined(
        prog: &str,
        args: &[String],
        cwd: &str,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
        policy: Option<super::ossandbox::Policy>,
        owner: Option<super::trees::Owner>,
    ) -> mlua::Result<Self> {
        let sandbox = policy.map(|p| Prepared::from_policy(p, std::path::Path::new(cwd))).transpose()?;
        let s = Spec {
            cmd: prog.to_string(),
            args: args.to_vec(),
            cwd: cwd.to_string(),
            env: env.to_vec(),
            env_policy: Default::default(),
            cols,
            rows,
        };
        Self::spawn_from_spec(&s, sandbox, owner)
    }

    fn spawn_from_spec(s: &Spec, sandbox: Option<Prepared>, owner: Option<super::trees::Owner>) -> mlua::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (inner, _tree) = match &sandbox {
            None => {
                let inner = spawn_native(s, &s.cmd, &s.args, &[], None, tx, None)?;
                let pid = match &inner {
                    Inner::Native { term, .. } => Some(term.lock().unwrap().pid()),
                    Inner::Bridged { pid, .. } => *pid,
                };
                (inner, super::trees::Tree::new(pid, owner))
            }
            Some(p) => match p.backend {
                Backend::WinAcl | Backend::WinUser => spawn_bridged(s, p, tx, owner)?,
                // Seatbelt / bubblewrap: the wrapper runs in the PTY and execs the command confined;
                // Landlock: the command itself, restricted in the terminal's pre-exec step
                _ => {
                    #[allow(unused_mut)]
                    let mut w = p.wrap_monitored(&s.cmd, &s.args);
                    // a terminal program reopens its controlling terminal by name (`/dev/tty`: ssh,
                    // sudo, editors); the device is its own, so writing it confines nothing
                    if let Some(g) = w.landlock.as_mut() {
                        g.rw.push("/dev/tty".into());
                    }
                    let restrict = pre_exec_restrict(&w)?;
                    let inner = spawn_native(s, &w.prog, &w.args, &w.env, restrict, tx, Some(p))?;
                    let pid = match &inner {
                        Inner::Native { term, .. } => Some(term.lock().unwrap().pid()),
                        Inner::Bridged { pid, .. } => *pid,
                    };
                    (inner, super::trees::Tree::new(pid, owner))
                }
            },
        };
        Ok(Self { inner, rx: AsyncMutex::new(rx), _sandbox: sandbox, _tree })
    }
}

impl UserData for Pty {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("write", |_, this, data: mlua::LuaString| this.write(&data.as_bytes()));
        // read() -> next output chunk | nil when the process closed the terminal
        // (EOF on a pty master can lag behind the child's exit, so exit + drained buffer also ends)
        m.add_async_method("read", |lua, this, ()| async move {
            match this.read_chunk().await {
                Some(b) => Ok(Value::String(lua.create_string(&b)?)),
                None => Ok(Value::Nil),
            }
        });
        m.add_method("resize", |_, this, (cols, rows): (u16, u16)| this.resize(cols, rows));
        m.add_method("kill", |_, this, ()| this.kill());
        // stop{grace_ms?} -> {stopped, stop_unconfirmed}: SIGTERM the tree, wait grace_ms
        // (default 3000), SIGKILL / end the job, then wait (bounded) for the exit and for the rest
        // of the group (SPEC §3.6 part five). Unconfirmed: don't reuse this terminal.
        m.add_async_method("stop", |lua, this, opts: Option<Table>| async move {
            let grace = opts
                .and_then(|o| o.get::<Option<f64>>("grace_ms").ok().flatten())
                .map(|ms| std::time::Duration::from_millis(ms.max(0.0) as u64))
                .unwrap_or(crate::proc::STOP_GRACE);
            let pid = this.pid();
            let exited = |this: &Self| matches!(this.try_wait(), Ok(Some(_)));
            async fn until(d: std::time::Duration, mut f: impl FnMut() -> bool) -> bool {
                let end = tokio::time::Instant::now() + d;
                loop {
                    if f() {
                        return true;
                    }
                    if tokio::time::Instant::now() >= end {
                        return false;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
            // the interrupt character first, as a user's Ctrl+C would (Codex unified_exec; on
            // Windows the only interrupt a ConPTY child understands), then the hard stop
            let _ = this.write(b"\x03");
            let mut done = until(std::time::Duration::from_millis(500).min(grace), || exited(&this)).await;
            if !done {
                platform::signal_tree(pid, platform::Signal::Term);
                done = until(grace, || exited(&this)).await;
            }
            if !done || platform::tree_alive(pid) {
                let _ = this.kill();
            }
            if !done {
                done = until(crate::proc::REAP_TIMEOUT, || exited(&this)).await;
            }
            let gone = until(crate::proc::REAP_TIMEOUT, || !platform::tree_alive(pid)).await;
            let confirmed = done && gone;
            let t = lua.create_table()?;
            t.set("stopped", confirmed)?;
            t.set("stop_unconfirmed", !confirmed)?;
            Ok(t)
        });
        // try_wait() -> exit code | nil while running
        m.add_method("try_wait", |_, this, ()| this.try_wait());
        m.add_method("pid", |_, this, ()| Ok(this.pid()));
        // sandbox() -> what the confinement actually enforces (nil when unconfined)
        m.add_method("sandbox", |lua, this, ()| this._sandbox.as_ref().map(|p| p.report(lua)).transpose());
    }
}

struct Spec {
    cmd: String,
    args: Vec<String>,
    cwd: String,
    env: Vec<(String, String)>,
    env_policy: super::subenv::EnvPolicy,
    cols: u16,
    rows: u16,
}

fn spec(opts: &Table, default_cwd: &str) -> mlua::Result<Spec> {
    let mut env = vec![];
    if let Some(t) = opts.get::<Option<Table>>("env")? {
        for p in t.pairs::<String, String>() {
            env.push(p?);
        }
    }
    Ok(Spec {
        cmd: opts.get("cmd")?,
        args: opts.get::<Option<Vec<String>>>("args")?.unwrap_or_default(),
        cwd: opts.get::<Option<String>>("cwd")?.unwrap_or_else(|| default_cwd.to_string()),
        env,
        env_policy: super::subenv::policy_from(opts)?,
        cols: opts.get::<Option<u16>>("cols")?.unwrap_or(80),
        rows: opts.get::<Option<u16>>("rows")?.unwrap_or(24),
    })
}

#[cfg(test)]
thread_local! {
    static FAIL_PTY_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn spawn_pty_worker<F>(name: &str, f: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    #[cfg(test)]
    if FAIL_PTY_WORKER.with(|flag| flag.replace(false)) {
        return Err(std::io::Error::other("injected PTY worker failure"));
    }
    std::thread::Builder::new().name(name.into()).spawn(f)
}

/// Never return a failed PTY initialization while its child is still running.
fn stop_failed_terminal(term: &mut Terminal) {
    let pid = Some(term.pid());
    platform::signal_tree(pid, platform::Signal::Kill);
    let _ = term.kill();
    loop {
        if matches!(term.try_wait(), Ok(Some(_))) && !super::ossandbox::failed_spawn_tree_alive(pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A PTY mare opens and starts `prog args…` on ([`Terminal`]); output goes to `tx`.
fn spawn_native(
    s: &Spec,
    prog: &str,
    args: &[String],
    extra_env: &[(String, String)],
    restrict: Option<PreExec>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    sandbox: Option<&Prepared>,
) -> mlua::Result<Inner> {
    // scrubbed parent environment first, explicit variables after (SPEC §3.6 part two.6)
    let env = super::subenv::scrubbed_parent_env(&s.env_policy)
        .into_iter()
        .chain(s.env.iter().chain(extra_env).map(|(k, v)| (k.into(), v.into())))
        .collect();
    let c = TerminalCommand { prog, args, cwd: &s.cwd, env, cols: s.cols, rows: s.rows };
    let monitor = sandbox.map(|sb| sb.start_monitor()).transpose()?.flatten();
    #[cfg(unix)]
    let started = match restrict {
        Some(r) => Terminal::spawn_restricted(c, r),
        None => Terminal::spawn(c),
    };
    #[cfg(windows)]
    let started = match restrict {
        Some(never) => match never {},
        None => Terminal::spawn(c),
    };
    let (mut term, mut reader, mut w) = match started {
        Ok(started) => started,
        Err(e) => {
            if let Some(monitor) = &monitor {
                monitor.after_kill();
            }
            return Err(rt_err(format!("spawn {prog}: {e}")));
        }
    };
    if let Some(monitor) = monitor
        && let Err(e) = monitor.attach(Some(term.pid()))
    {
        stop_failed_terminal(&mut term);
        monitor.after_kill();
        return Err(rt_err(e));
    }
    let (writer, input) = std::sync::mpsc::channel::<Vec<u8>>();
    let writer_thread = spawn_pty_worker("mare-pty-writer", move || {
        // ends when the terminal is dropped (sender gone) or the program closed it
        while let Ok(data) = input.recv() {
            if w.write_all(&data).and_then(|()| w.flush()).is_err() {
                break;
            }
        }
    });
    if let Err(e) = writer_thread {
        stop_failed_terminal(&mut term);
        return Err(rt_err(e));
    }
    let reader_thread = spawn_pty_worker("mare-pty", move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // EOF, or EIO once the program closed the slave (Linux)
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    if let Err(e) = reader_thread {
        stop_failed_terminal(&mut term);
        return Err(rt_err(e));
    }
    Ok(Inner::Native { term: Mutex::new(term), writer })
}

/// The Windows sandbox runner in PTY mode, on pipes: it owns the ConPTY (SPEC §2.2).
fn spawn_bridged(
    s: &Spec,
    p: &Prepared,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    owner: Option<super::trees::Owner>,
) -> mlua::Result<(Inner, super::trees::Tree)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let w = p.wrap_with(&s.cmd, &s.args, Some((s.cols, s.rows)));
    let mut cmd = tokio::process::Command::new(&w.prog);
    cmd.args(&w.args)
        .current_dir(&s.cwd)
        .env_clear()
        .envs(super::subenv::scrubbed_parent_env(&s.env_policy))
        .envs(s.env.iter().cloned())
        .envs(w.env.iter().cloned())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    <platform::Process as platform::ProcessBackend>::isolate(&mut cmd);
    let mut child = platform::spawn(&mut cmd).map_err(|e| rt_err(format!("spawn {}: {e}", w.prog)))?;
    let pid = child.id();
    let tree = super::trees::Tree::new(pid, owner);
    let (input, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut stdin = child.stdin.take().ok_or_else(|| rt_err("runner stdin"))?;
    tokio::spawn(async move {
        while let Some(frame) = input_rx.recv().await {
            if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });
    let mut stdout = child.stdout.take().ok_or_else(|| rt_err("runner stdout"))?;
    let out_tx = tx.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    // the runner's own diagnostics (sandbox failed to start) show up in the terminal output
    if let Some(mut stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    Ok((Inner::Bridged { input, child: Box::new(Mutex::new(child)), pid }, tree))
}

/// The sandbox restrictions a confined child gets right before exec, exactly as `mare.proc`
/// installs them (proc.rs `build`): Landlock children always get the seccomp filter (its base
/// set: no ptrace / process_vm_*); bubblewrap only when Unix sockets are restricted.
#[cfg(target_os = "linux")]
fn pre_exec_restrict(w: &super::ossandbox::Wrapped) -> mlua::Result<Option<PreExec>> {
    if w.landlock.is_none() && !w.socket_block.any() && w.lifecycle_fds.is_none() {
        return Ok(None);
    }
    let rw = w.landlock.clone();
    let filter = if w.landlock.is_some() || w.socket_block.any() {
        Some(super::ossandbox::seccomp_filter(w.socket_block).map_err(rt_err)?)
    } else {
        None
    };
    let lifecycle_fds = w.lifecycle_fds;
    Ok(Some(Box::new(move || {
        if let Some(fds) = lifecycle_fds {
            super::ossandbox::inherit_lifecycle(fds)?;
        }
        super::ossandbox::child_restrict(rw.as_ref(), filter.as_deref())
    })))
}

/// Only Linux backends restrict in the child (Seatbelt wraps; Windows bridges).
#[cfg(not(target_os = "linux"))]
fn pre_exec_restrict(w: &super::ossandbox::Wrapped) -> mlua::Result<Option<PreExec>> {
    let _ = (&w.landlock, w.socket_block);
    Ok(None)
}

/// spawn{cmd, args, cwd, env, cols=80, rows=24, sandbox?} -> Pty
fn spawn(lua: &Lua, opts: Table, default_cwd: &str) -> mlua::Result<Pty> {
    let s = spec(&opts, default_cwd)?;
    // the tool call's policy (or the caller's own `sandbox` option), exactly like mare.proc
    let requested = crate::exec_ctx::spawn_sandbox(&opts, opts.get::<Value>("sandbox")?)?;
    let sandbox = Prepared::new(lua, &requested, std::path::Path::new(&s.cwd))?;
    Pty::spawn_from_spec(&s, sandbox, Some(super::trees::Owner::of(lua)))
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(move |lua, opts: Table| spawn(lua, opts, &cwd))?)?;
    mare.set("pty", t)?;
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// A ConPTY child is in its own Job Object (only job members count for `tree_alive` on
    /// Windows), and killing the terminal ends the tree: `ping` under `cmd` goes too.
    #[test]
    fn conpty_children_are_in_a_job_and_die_with_it() {
        let s = Spec {
            cmd: "cmd".into(),
            args: vec!["/c".into(), "ping -n 30 127.0.0.1 >NUL".into()],
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            env: vec![],
            env_policy: Default::default(),
            cols: 80,
            rows: 24,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = spawn_native(&s, &s.cmd, &s.args, &[], None, tx, None).expect("spawn");
        let pty = Pty { inner, rx: AsyncMutex::new(rx), _sandbox: None, _tree: crate::trees::Tree::new(None, None) };
        let pid = pty.pid();
        assert!(platform::tree_alive(pid), "the ConPTY child must be inside a Job Object");
        pty.kill().expect("kill");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while platform::tree_alive(pid) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!platform::tree_alive(pid), "the job (cmd + ping) outlived the kill");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_failure_tests {
    use super::*;
    use crate::ossandbox::{Backend, Policy};

    #[test]
    fn worker_initialization_failure_stops_child_before_returning() {
        if crate::ossandbox::backend() != Backend::Bwrap {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lua = mlua::Lua::new();
        let spec = lua.create_table().unwrap();
        spec.set("level", "workspace-write").unwrap();
        spec.set("network", true).unwrap();
        let policy = Policy::from_lua(&lua, &mlua::Value::Table(spec), dir.path()).unwrap().unwrap();
        let prepared = Prepared::from_policy(policy, dir.path()).unwrap();
        let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "sleep 1; touch continued".into()]);
        let s = Spec {
            cmd: "sh".into(),
            args: vec![],
            cwd: dir.path().to_string_lossy().into_owned(),
            env: vec![],
            env_policy: Default::default(),
            cols: 80,
            rows: 24,
        };
        let (tx, _) = mpsc::unbounded_channel();
        FAIL_PTY_WORKER.with(|flag| flag.set(true));
        let restrict = pre_exec_restrict(&wrapped).unwrap();
        assert!(spawn_native(&s, &wrapped.prog, &wrapped.args, &wrapped.env, restrict, tx, Some(&prepared)).is_err());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(!dir.path().join("continued").exists(), "child continued after an error return");
        for _ in 0..100 {
            if !dir.path().join(".mare").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!dir.path().join(".mare").exists());
    }
}
