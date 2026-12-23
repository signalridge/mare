//! `mare.proc`: spawn processes with async stdio, signals, exit codes, open URLs.
//! Optional OS sandbox via `sandbox = { level, writable, readable, network, ... }` — see
//! [`crate::ossandbox`].

mod build;
mod manager;
mod run;

use std::time::Duration;

#[cfg(any(windows, test))]
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use mlua::{Lua, Table, UserData, UserDataRegistry, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::Mutex as AsyncMutex;

use super::ossandbox::Prepared;
use super::platform::{self, ProcessBackend, Signal};
use mare_shared::lua::{reg, rt_err};

pub use build::{LingeringProcess, RawProcess, spawn_confined};
pub(crate) use build::{SpawnOpts, build, parse_opts, run_sandboxed_output_sync};
pub use manager::MAX_PROCS_PER_OWNER;
#[cfg(any(test, feature = "test-support"))]
pub use manager::{active_lingering_tree_count, active_proc_count, last_spawned_pid};

/// Grace between the polite stop and SIGKILL / ending the job.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(3);
/// After an interrupt's SIGINT, how long the group gets to stop before SIGTERM.
pub(crate) const INTERRUPT_WAIT: Duration = Duration::from_secs(1);
/// How long to wait for the reap and for leftovers of the group after SIGKILL.
pub(crate) const REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Hard stop of a child process tree: SIGTERM the group, wait `grace` for the exit, SIGKILL the
/// group, then wait (bounded) for the reap and for the rest of the group to disappear. Returns the
/// exit status when it was reaped, and whether the stop is confirmed — `false` means
/// `stop_unconfirmed` (not reaped, or group members left): callers report it and never reuse the
/// resource.
pub(crate) async fn stop_tree(
    child: &mut Child,
    tree_id: Option<&super::trees::TreeIdentity>,
    grace: Duration,
) -> (Option<std::process::ExitStatus>, bool) {
    super::trees::signal_tree_identity(tree_id, Signal::Term);
    let mut status = tokio::time::timeout(grace, child.wait()).await.ok().and_then(Result::ok);
    // the leader may exit on SIGTERM while others in its group ignore it
    if status.is_none() || super::trees::tree_alive_identity(tree_id) {
        super::trees::signal_tree_identity(tree_id, Signal::Kill);
    }
    if status.is_none() {
        status = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await.ok().and_then(Result::ok);
    }
    let deadline = tokio::time::Instant::now() + REAP_TIMEOUT;
    while super::trees::tree_alive_identity(tree_id) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let confirmed = status.is_some() && !super::trees::tree_alive_identity(tree_id);
    (status, confirmed)
}

/// A child whose protection monitor could not attach must not outlive an error return.
pub(crate) fn attach_monitor_with(
    monitor: Option<super::ossandbox::ProtectionMonitor>,
    pid: Option<u32>,
    tree_id: Option<&super::trees::TreeIdentity>,
    kill_and_reap: impl FnOnce(),
) -> mlua::Result<Option<super::ossandbox::ProtectionMonitor>> {
    let Some(monitor) = monitor else { return Ok(None) };
    if let Err(e) = monitor.attach(pid) {
        super::trees::signal_tree_identity(tree_id, Signal::Kill);
        kill_and_reap();
        let deadline = std::time::Instant::now() + REAP_TIMEOUT;
        while super::ossandbox::failed_spawn_tree_alive_identity(tree_id) && std::time::Instant::now() < deadline {
            super::trees::signal_tree_identity(tree_id, Signal::Kill);
            std::thread::sleep(Duration::from_millis(10));
        }
        monitor.after_kill();
        super::trees::unregister_if_unowned(tree_id);
        return Err(rt_err(e));
    }
    Ok(Some(monitor))
}

/// A child whose protection monitor could not attach must not outlive an error return.
pub(crate) fn attach_monitor(
    monitor: Option<super::ossandbox::ProtectionMonitor>,
    child: &mut Child,
    tree_id: Option<&super::trees::TreeIdentity>,
) -> mlua::Result<Option<super::ossandbox::ProtectionMonitor>> {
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

pub struct Process {
    pid: Option<u32>,
    child: AsyncMutex<Child>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    stdout: AsyncMutex<Option<BufReader<ChildStdout>>>,
    stderr: AsyncMutex<Option<BufReader<ChildStderr>>>,
    sandbox: Option<Prepared>,
    /// the whole tree ends with this process object, the host or mare; declared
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
    fn register(m: &mut UserDataRegistry<Self>) {
        reg::sync_method(m, "mare.Process", "pid", |_, this, ()| Ok(this.pid));
        // sandbox() -> what is enforced on this platform (nil when unsandboxed)
        reg::sync_method(m, "mare.Process", "sandbox", |lua, this, ()| {
            this.sandbox.as_ref().map(|p| p.report(lua)).transpose()
        });
        // sandbox_denied(output?) -> {sandbox_denied, path, host} | nil — only real sandbox refusals
        reg::sync_method(m, "mare.Process", "sandbox_denied", |lua, this, output: Option<String>| {
            let Some(p) = &this.sandbox else { return Ok(None) };
            p.classify(output.as_deref().unwrap_or("")).map(|d| d.to_lua(lua)).transpose()
        });
        reg::async_method(m, "mare.Process", "write", |_, this, data: mlua::LuaString| async move {
            let mut g = this.stdin.lock().await;
            let w = g.as_mut().ok_or_else(|| rt_err("stdin is closed"))?;
            w.write_all(&data.as_bytes()).await.map_err(rt_err)?;
            w.flush().await.map_err(rt_err)?;
            Ok(())
        });
        reg::async_method(m, "mare.Process", "close_stdin", |_, this, ()| async move {
            this.stdin.lock().await.take();
            Ok(())
        });
        // read_line() -> string (without newline) | nil at EOF
        reg::async_method(m, "mare.Process", "read_line", |_, this, ()| async move {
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
        reg::async_method(m, "mare.Process", "read", |lua, this, ()| async move {
            let mut g = this.stdout.lock().await;
            let Some(r) = g.as_mut() else { return Ok(Value::Nil) };
            let mut buf = vec![0u8; 16384];
            let n = r.read(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(Value::Nil);
            }
            Ok(Value::String(lua.create_string(&buf[..n])?))
        });
        reg::async_method(m, "mare.Process", "read_stderr_line", |_, this, ()| async move {
            let mut g = this.stderr.lock().await;
            let Some(r) = g.as_mut() else { return Ok(None) };
            let mut buf = String::new();
            let n = r.read_line(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(None);
            }
            Ok(Some(buf.trim_end_matches(['\n', '\r']).to_string()))
        });
        reg::async_method(m, "mare.Process", "wait", |lua, this, ()| async move {
            let st = this.child.lock().await.wait().await.map_err(rt_err)?;
            // Check liveness immediately after reaping so an empty tree is sealed against PID reuse.
            let _ = this._tree.is_alive();
            status_table(&lua, st)
        });
        reg::sync_method(m, "mare.Process", "kill", |_, this, sig: Option<String>| {
            this._tree.signal(Signal::parse(sig.as_deref().unwrap_or("TERM")));
            Ok(())
        });
    }
}

/// `path` if it names a spill file of `prefix` directly inside `<state>/spill`, else an error.
/// The caller names its own files: `prefix` is `[a-z0-9-]+` and the file name is
/// `<prefix>-*.log`. The path is taken as given (not resolved): anything but an absolute path
/// whose parent is exactly the spill directory - `..` components, a relative path, a
/// subdirectory - is refused.
fn spill_path(prefix: &str, path: &str) -> mlua::Result<std::path::PathBuf> {
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err(rt_err(format!("invalid spill prefix {prefix:?}: expected [a-z0-9-]+")));
    }
    let p = std::path::Path::new(path);
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let dir = mare_shared::paths::state_dir().join("spill");
    let named =
        name.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('-')).is_some_and(|rest| rest.ends_with(".log"));
    if p.parent() == Some(dir.as_path()) && named {
        Ok(p.to_path_buf())
    } else {
        Err(rt_err(format!("not a spill file of `{prefix}` (<state>/spill/{prefix}-*.log): {path}")))
    }
}

/// Arbitrary spill paths obey the write policy. A housekeeping spill file - one whose caller
/// names its `prefix` (`spill_path`) - keeps the exemption from writable roots, but never from an
/// explicit deny-read subtree: neither the active tool context's nor the spawned command's own
/// per-call `sandbox` (`call`, prepared before the spill is opened, so a refused sandbox
/// truncates nothing).
pub(crate) fn checked_spill_path(
    lua: &Lua,
    path: &str,
    prefix: Option<&str>,
    call: Option<&crate::ossandbox::Policy>,
) -> mlua::Result<std::path::PathBuf> {
    if let Some(prefix) = prefix {
        spill_path(prefix, path)?;
    }
    let p = std::path::PathBuf::from(path);
    let p = if p.is_absolute() { p } else { std::env::current_dir().map_err(rt_err)?.join(p) };
    if call.is_some_and(|c| !c.can_write_deny_read(&p)) {
        return Err(rt_err("sandbox: spill path intersects a protected or deny_read path"));
    }
    let Some(a) = crate::exec_ctx::active(lua)? else { return Ok(p) };
    if prefix.is_some() {
        if !a.policy.can_write_deny_read(&p) {
            return Err(rt_err("sandbox: spill path intersects a protected or deny_read path"));
        }
    } else {
        crate::exec_ctx::check_with(lua, &a, "write", &p.to_string_lossy())?;
    }
    Ok(p)
}

/// Open (truncate) the spill file only after the command's own sandbox was prepared: a refused
/// sandbox must leave the named file untouched, and its deny_read covers the spill too.
pub(crate) fn open_spill(
    lua: &Lua,
    path: Option<&str>,
    prefix: Option<&str>,
    sandbox: Option<&Prepared>,
) -> mlua::Result<Option<std::fs::File>> {
    let Some(p) = path else { return Ok(None) };
    let p = checked_spill_path(lua, p, prefix, sandbox.map(|sb| &sb.policy))?;
    if let Some(d) = p.parent() {
        mare_shared::private::create_dir_all(d).map_err(rt_err)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    mare_shared::private::open(&mut o, &p).map_err(rt_err).map(Some)
}

fn register_spill_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // spill_write(prefix, path, data, append?) / spill_remove(prefix, path): spill files that
    // mare or a plugin keeps (`<state>/spill/<prefix>-*.log`, the complete output of a command;
    // the caller names its prefix, e.g. the bash tool "bash", the hooks plugin "hooks"). Not
    // sandbox-checked like `mare.fs`: inside a tool call that check would refuse this
    // housekeeping, record it as a denial and turn it into a bogus "request write access to the
    // spill dir" hint. Any other path is refused.
    reg::set_sync_fn(
        lua,
        t,
        "mare.proc",
        "spill_write",
        |lua, (prefix, path, data, append): (String, String, mlua::LuaString, Option<bool>)| {
            let p = checked_spill_path(lua, &path, Some(&prefix), None)?;
            if let Some(d) = p.parent() {
                mare_shared::private::create_dir_all(d).map_err(rt_err)?;
            }
            let mut o = std::fs::OpenOptions::new();
            o.create(true).write(true);
            if append == Some(true) {
                o.append(true)
            } else {
                o.truncate(true)
            };
            std::io::Write::write_all(&mut mare_shared::private::open(&mut o, &p).map_err(rt_err)?, &data.as_bytes())
                .map_err(rt_err)
        },
    )?;
    reg::set_sync_fn(lua, t, "mare.proc", "spill_remove", |lua, (prefix, path): (String, String)| {
        let p = checked_spill_path(lua, &path, Some(&prefix), None)?;
        let _ = std::fs::remove_file(p);
        Ok(())
    })?;
    Ok(())
}

fn register_env(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // env{env_include?, env_exclude?} -> the scrubbed parent environment every child starts from
    // — for spawners outside mare.proc/job/pty (MCP servers, sub-agents)
    reg::set_sync_fn(lua, t, "mare.proc", "env", |lua, opts: Option<Table>| {
        let policy = match &opts {
            Some(o) => super::subenv::policy_from(o)?,
            None => Default::default(),
        };
        let out = lua.create_table()?;
        for (k, v) in super::subenv::scrubbed_parent_env(&policy) {
            out.set(k.to_string_lossy().to_string(), v.to_string_lossy().to_string())?;
        }
        Ok(out)
    })
}

fn register_spawn(lua: &Lua, t: &Table, cwd: String) -> mlua::Result<()> {
    reg::set_sync_fn(lua, t, "mare.proc", "spawn", move |lua, opts: Table| {
        let o = parse_opts(&opts)?;
        let mut cmd = build(lua, &o, &cwd)?;
        let sandbox = o.prepared.take();
        let (mut child, monitor) = build::spawn_monitored(&mut cmd, sandbox.as_ref(), &format!("spawn {}", o.cmd))?;
        let tree = super::trees::Tree::new(child.id(), Some(super::trees::Owner::of(lua)));
        let _ = attach_monitor(monitor, &mut child, tree.identity())?;
        Ok(Process {
            sandbox,
            pid: child.id(),
            _tree: tree,
            stdin: AsyncMutex::new(child.stdin.take()),
            stdout: AsyncMutex::new(child.stdout.take().map(BufReader::new)),
            stderr: AsyncMutex::new(child.stderr.take().map(BufReader::new)),
            child: AsyncMutex::new(child),
        })
    })
}

/// `mare.proc.which(name)`: the absolute path of an executable, or nil; no process is started
/// (Neovim `exepath()`). A bare name is looked up in `path_env` (PATH; on Windows with the
/// PATHEXT extensions); a name with a path separator is a path, relative to `cwd`, and is returned
/// only when it is an executable file.
pub fn which_path(name: &str, path_env: Option<std::ffi::OsString>, cwd: &std::path::Path) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    // a sub-agent's working directory may be relative (to the process's): make it absolute first,
    // so which_in's own cwd join is the only one and the result is absolute
    let cwd = std::path::absolute(cwd).ok()?;
    #[cfg(windows)]
    {
        let found = windows_which_path(name, path_env, &cwd, std::env::var_os("PATHEXT").as_deref())?;
        // Returning a lossy path would name a different file. Preserve PATH precedence by refusing
        // the first hit instead of silently selecting a later program.
        found.into_os_string().into_string().ok()
    }
    #[cfg(not(windows))]
    {
        which_unix_with(name, path_env, &cwd, &UnixWhichSys)
    }
}

#[cfg(not(windows))]
struct UnixWhichSys;

#[cfg(not(windows))]
impl which::sys::Sys for UnixWhichSys {
    type ReadDirEntry = std::fs::DirEntry;
    type Metadata = std::fs::Metadata;

    fn is_windows(&self) -> bool {
        false
    }
    fn current_dir(&self) -> std::io::Result<std::path::PathBuf> {
        which::sys::Sys::current_dir(&which::sys::RealSys)
    }
    fn home_dir(&self) -> Option<std::path::PathBuf> {
        which::sys::Sys::home_dir(&which::sys::RealSys)
    }
    fn env_split_paths(&self, paths: &std::ffi::OsStr) -> Vec<std::path::PathBuf> {
        which::sys::Sys::env_split_paths(&which::sys::RealSys, paths)
    }
    fn env_path(&self) -> Option<std::ffi::OsString> {
        // The caller supplies PATH explicitly; None must not fall back to the process PATH.
        None
    }
    fn env_path_ext(&self) -> Option<std::ffi::OsString> {
        None
    }
    fn metadata(&self, path: &std::path::Path) -> std::io::Result<Self::Metadata> {
        which::sys::Sys::metadata(&which::sys::RealSys, path)
    }
    fn symlink_metadata(&self, path: &std::path::Path) -> std::io::Result<Self::Metadata> {
        which::sys::Sys::symlink_metadata(&which::sys::RealSys, path)
    }
    fn read_dir(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn Iterator<Item = std::io::Result<Self::ReadDirEntry>>>> {
        which::sys::Sys::read_dir(&which::sys::RealSys, path)
    }
    fn is_valid_executable(&self, path: &std::path::Path) -> std::io::Result<bool> {
        which::sys::Sys::is_valid_executable(&which::sys::RealSys, path)
    }
}

#[cfg(not(windows))]
fn which_unix_with<S: which::sys::Sys>(
    name: &str,
    path_env: Option<std::ffi::OsString>,
    cwd: &std::path::Path,
    sys: &S,
) -> Option<String> {
    let mut cfg = which::WhichConfig::new_with_sys(sys).binary_name(name.into()).custom_cwd(cwd.to_path_buf());
    if let Some(paths) = path_env {
        cfg = cfg.custom_path_list(paths);
    }
    let found = cfg.first_result().ok()?;
    // Returning a lossy path would name a different file. Preserve PATH precedence by refusing
    // the first hit instead of silently selecting a later program.
    found.into_os_string().into_string().ok()
}

// `which`'s default Windows system caches PATHEXT and treats an empty value as no extensions.
// Supply the current value (or the Windows defaults) without changing the process environment,
// while retaining the crate's PATH, relative-path, and candidate ordering behavior.
#[cfg(any(windows, test))]
struct WindowsWhichSys(OsString);

#[cfg(any(windows, test))]
impl which::sys::Sys for WindowsWhichSys {
    type ReadDirEntry = std::fs::DirEntry;
    type Metadata = std::fs::Metadata;

    fn is_windows(&self) -> bool {
        true
    }
    fn current_dir(&self) -> std::io::Result<PathBuf> {
        which::sys::Sys::current_dir(&which::sys::RealSys)
    }
    fn home_dir(&self) -> Option<PathBuf> {
        which::sys::Sys::home_dir(&which::sys::RealSys)
    }
    fn env_split_paths(&self, paths: &OsStr) -> Vec<PathBuf> {
        which::sys::Sys::env_split_paths(&which::sys::RealSys, paths)
    }
    fn env_path(&self) -> Option<OsString> {
        // The caller supplies PATH explicitly; None must not fall back to the process PATH.
        None
    }
    fn env_path_ext(&self) -> Option<OsString> {
        Some(self.0.clone())
    }
    fn metadata(&self, path: &Path) -> std::io::Result<Self::Metadata> {
        which::sys::Sys::metadata(&which::sys::RealSys, path)
    }
    fn symlink_metadata(&self, path: &Path) -> std::io::Result<Self::Metadata> {
        which::sys::Sys::symlink_metadata(&which::sys::RealSys, path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Box<dyn Iterator<Item = std::io::Result<Self::ReadDirEntry>>>> {
        which::sys::Sys::read_dir(&which::sys::RealSys, path)
    }
    fn is_valid_executable(&self, path: &Path) -> std::io::Result<bool> {
        which::sys::Sys::is_valid_executable(&which::sys::RealSys, path)
    }
}

#[cfg(any(windows, test))]
fn windows_which_path(name: &str, path_env: Option<OsString>, cwd: &Path, pathext: Option<&OsStr>) -> Option<PathBuf> {
    const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
    let pathext = pathext.filter(|ext| !ext.is_empty()).unwrap_or(OsStr::new(DEFAULT_PATHEXT));
    let sys = WindowsWhichSys(pathext.to_owned());
    let extensions = which::sys::Sys::env_windows_path_ext(&sys);
    let search = which::WhichConfig::new_with_sys(sys).binary_name(name.into()).custom_cwd(cwd.to_path_buf());
    let search = match path_env {
        Some(path_env) => search.custom_path_list(path_env),
        None => search,
    };
    first_windows_which_match(search.all_results().ok()?, &extensions)
}

#[cfg(any(windows, test))]
fn first_windows_which_match(mut candidates: impl Iterator<Item = PathBuf>, extensions: &[String]) -> Option<PathBuf> {
    candidates.find(|path| {
        path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
            !ext.is_empty()
                && extensions
                    .iter()
                    .filter_map(|allowed| allowed.strip_prefix('.'))
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
    })
}

fn split_browser_cmd(raw: &str) -> Option<Vec<String>> {
    #[cfg(unix)]
    {
        shlex::split(raw)
    }
    #[cfg(windows)]
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Some(Vec::new());
        }
        if std::path::Path::new(trimmed).exists() {
            return Some(vec![trimmed.to_owned()]);
        }
        // Split on whitespace while preserving Windows backslashes inside paths.
        let mut parts = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        for ch in trimmed.chars() {
            match ch {
                '"' => in_quotes = !in_quotes,
                c if c.is_whitespace() && !in_quotes => {
                    if !cur.is_empty() {
                        parts.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
        if in_quotes {
            return None;
        }
        if !cur.is_empty() {
            parts.push(cur);
        }
        Some(parts)
    }
}

fn split_browser_candidates(raw: &str) -> Vec<&str> {
    #[cfg(unix)]
    {
        raw.split(':').map(str::trim).filter(|s| !s.is_empty()).collect()
    }
    #[cfg(windows)]
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() { Vec::new() } else { vec![trimmed] }
    }
}

fn expand_browser_arg(arg: &str, url: &str) -> (String, bool) {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars().peekable();
    let mut substituted = false;
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('s') => {
                    chars.next();
                    out.push_str(url);
                    substituted = true;
                }
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    (out, substituted)
}

fn resolve_browser_program(prog: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(prog);
    if p.components().count() > 1 || p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    which::which(prog).ok()
}

fn spawn_detached_browser(program: &std::path::Path, args: &[String]) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Detach into a new session via double-fork and reap the intermediate child so the
        // browser neither becomes a zombie nor receives SIGHUP when the terminal closes.
        unsafe {
            cmd.pre_exec(|| {
                match libc::fork() {
                    -1 => return Err(std::io::Error::last_os_error()),
                    0 => (),
                    _ => libc::_exit(0),
                }
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()?.wait().map(|_| ())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        cmd.spawn().map(|_| ())
    }
}

fn open_url_with(
    url: &str,
    browser_env: Option<&str>,
    fallback: impl FnOnce(&str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Some(browser) = browser_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback(url);
    };
    let candidates = split_browser_candidates(browser);
    if candidates.is_empty() {
        return fallback(url);
    }
    for candidate in candidates {
        let parts = split_browser_cmd(candidate).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid BROWSER command: {candidate:?}"))
        })?;
        let Some((prog, raw_args)) = parts.split_first() else {
            continue;
        };
        // Follow gh/git convention: `BROWSER=true` is a no-op on every platform (including Windows,
        // where `true` may not exist on PATH).
        if raw_args.is_empty() && prog == "true" {
            return Ok(());
        }
        let Some(resolved) = resolve_browser_program(prog) else {
            continue;
        };
        let mut substituted = false;
        let mut args = Vec::with_capacity(raw_args.len() + 1);
        for a in raw_args {
            let (expanded, did) = expand_browser_arg(a, url);
            substituted |= did;
            args.push(expanded);
        }
        if !substituted {
            args.push(url.to_owned());
        }
        match spawn_detached_browser(&resolved, &args) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    fallback(url)
}

fn validate_open_url(raw: &str) -> std::io::Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "mare.proc.open expects an http:// or https:// URL",
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "mare.proc.open expects a valid http:// or https:// URL")
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("mare.proc.open only permits http:// and https:// URLs (got {}://)", parsed.scheme()),
        ));
    }
    Ok(())
}

fn open_url(url: &str) -> std::io::Result<()> {
    validate_open_url(url)?;
    let browser = std::env::var("BROWSER").ok();
    open_url_with(url, browser.as_deref(), |u| open::that_detached(u))
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // alive(pid, expected_start_time?) -> whether the process (and optionally its start time) exists
    reg::set_sync_fn(lua, &t, "mare.proc", "alive", |_, (pid, expected_start): (u32, Option<u64>)| {
        Ok(super::peers::alive_with_start_time(pid, expected_start))
    })?;
    // start_time(pid?) -> process start time token (for PID-reuse-safe liveness checks)
    reg::set_sync_fn(lua, &t, "mare.proc", "start_time", |_, pid: Option<u32>| {
        Ok(super::peers::start_time(pid.unwrap_or_else(std::process::id)))
    })?;
    register_spill_ops(lua, &t)?;
    register_env(lua, &t)?;
    register_spawn(lua, &t, cwd.clone())?;
    run::register_run(lua, &t, cwd.clone())?;
    reg::set_sync_fn(lua, &t, "mare.proc", "open", |lua, url: String| {
        crate::exec_ctx::refuse_unconfinable(lua, "mare.proc.open")?;
        open_url(&url).map_err(rt_err)?;
        Ok(())
    })?;
    let which_cwd = cwd.clone();
    reg::set_sync_fn(lua, &t, "mare.proc", "which", move |_, name: String| {
        Ok(which_path(&name, std::env::var_os("PATH"), std::path::Path::new(&which_cwd)))
    })?;
    manager::install(lua, &t, cwd.clone())?;
    super::ossandbox::install(lua, &t, cwd)?;
    super::shell::install(lua, &t)?;
    mare.set("proc", t)?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn register_userdata(lua: &Lua) -> mlua::Result<()> {
    reg::register_userdata::<Process>(lua)?;
    reg::register_userdata::<manager::ProcManager>(lua)
}

#[cfg(test)]
mod which_tests;
