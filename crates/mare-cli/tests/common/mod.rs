//! Shared test support (after Codex `core/tests/common`): a per-test environment with its own
//! MARE_HOME and workspace, a Host builder, Lua helpers and a tiny scripted HTTP/SSE server.
//!
//! MARE_HOME (and a few MARE_* / API-key variables) are process-wide. `cargo nextest` runs every
//! test in its own process; under plain `cargo test` the [`TestEnv`] lock serializes tests that
//! touch the environment, so both runners stay correct.
#![allow(dead_code)]

mod pty;
pub use pty::{MareCmd, PtySession, render_screen, tail};
pub mod cassette;
#[cfg(test)]
mod line_rpc_tests;
pub mod rpc;
pub mod scripted;
mod scripted_render;

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Own a child started in its own process group (Unix) or Job Object (Windows).
/// Descendants remain owned even when the direct child has already exited or been reaped.
pub struct ChildGroup(pub std::process::Child);

impl ChildGroup {
    pub fn spawn(cmd: &mut std::process::Command) -> std::io::Result<Self> {
        mare_binding::platform::isolate_std(cmd);
        let child = cmd.spawn()?;
        if let Err(error) = mare_binding::platform::adopt_std(&child) {
            mare_binding::platform::signal_tree(Some(child.id()), mare_binding::platform::Signal::Kill);
            return Err(error);
        }
        Ok(Self(child))
    }
}

const CHILD_GROUP_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll `is_alive` until it reports the process tree is empty or `timeout` elapses.
pub fn confirm_tree_exited(mut is_alive: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !is_alive() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        // sleep-ok: polls another process tree for exit until the deadline; there is no event for it
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        use mare_binding::platform::{Process, ProcessBackend, Signal};

        let pid = self.0.id();
        if let Err(error) = <Process as ProcessBackend>::signal_tree(pid, Signal::Kill) {
            #[cfg(unix)]
            let ignorable = error.raw_os_error() == Some(libc::ESRCH);
            #[cfg(not(unix))]
            let ignorable = false;
            if !ignorable {
                eprintln!("test child group termination: {error}");
            }
        }
        if let Err(error) = self.0.wait() {
            eprintln!("test child reap: {error}");
        }
        if !confirm_tree_exited(|| mare_binding::platform::tree_alive(Some(pid)), CHILD_GROUP_REAP_TIMEOUT) {
            let msg = format!("test child group (pid {pid}) still alive after bounded kill wait");
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

/// Single-connection TCP listener barrier whose background `accept()` thread is woken and joined on drop.
pub struct AcceptBarrier {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AcceptBarrier {
    pub fn spawn(listener: std::net::TcpListener) -> Self {
        Self::spawn_with_done(listener, None)
    }

    pub fn spawn_with_done(listener: std::net::TcpListener, done: Option<Arc<std::sync::atomic::AtomicBool>>) -> Self {
        listener.set_nonblocking(true).expect("set_nonblocking");
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_thread = Arc::clone(&cancelled);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            loop {
                if cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, addr)) => {
                        let _ = stream.set_nonblocking(false);
                        if !cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tx.send(Ok((stream, addr)));
                        }
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(10));
                    }
                    Err(e) => {
                        if !cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tx.send(Err(e));
                        }
                        break;
                    }
                }
            }
            if let Some(done) = done {
                done.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        Self { cancelled, rx, thread: Some(thread) }
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for AcceptBarrier {
    fn drop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Lua is !Send: everything touching the VM runs on a LocalSet (actor model).
pub async fn local<F: Future>(f: F) -> F::Output {
    tokio::task::LocalSet::new().run_until(f).await
}

fn env_lock() -> Arc<tokio::sync::Mutex<()>> {
    static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(Default::default).clone()
}

/// A temp MARE_HOME + workspace, holding the process-wide environment lock for its lifetime.
pub struct TestEnv {
    pub home: tempfile::TempDir,
    pub work: tempfile::TempDir,
    /// canonical workspace path (the host's cwd)
    pub cwd: PathBuf,
    vars: Vec<String>,
    saved_vars: Vec<(String, Option<std::ffi::OsString>)>,
    keep_home: bool,
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

fn ensure_test_offline() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
            mare_binding::http::enable_test_offline();
        }
    });
}

/// Build a child `mare` `Command` with `MARE_TEST_OFFLINE=1` forwarded in the child environment
/// (unless `MARE_TEST_ALLOW_LIVE=1`), avoiding process-wide `set_var`.
pub fn mare_cmd() -> std::process::Command {
    ensure_test_offline();
    let mut cmd = std::process::Command::new(mare_bin());
    if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
        cmd.env("MARE_TEST_OFFLINE", "1");
    }
    cmd
}

impl TestEnv {
    pub async fn new() -> Self {
        ensure_test_offline();
        mare_shared::ui::install_hooks(mare_tui::hooks());
        let lock = env_lock().lock_owned().await;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(work.path()).unwrap();
        let mut env = Self { home, work, cwd, vars: vec![], saved_vars: vec![], keep_home: false, _lock: lock };
        let h = env.home.path().to_path_buf();
        env.set_var("MARE_HOME", h);
        env
    }

    /// Keep diagnostic files in MARE_HOME while still closing its index and cleaning work.
    pub fn preserve_home(&mut self) {
        self.keep_home = true;
        self.home.disable_cleanup(true);
    }

    /// Set an environment variable for this test only (removed on drop).
    pub fn set_var(&mut self, k: &str, v: impl AsRef<std::ffi::OsStr>) {
        // SAFETY: tests touching the environment hold the global lock (or run in their own process)
        unsafe { std::env::set_var(k, v) };
        self.vars.push(k.to_string());
    }

    /// Fix terminal capabilities for a test and restore the caller's environment on drop.
    pub fn color_terminal(&mut self) {
        for (name, value) in
            [("NO_COLOR", ""), ("TERM", "xterm-256color"), ("COLORTERM", "truecolor"), ("MARE_COLOR", "truecolor")]
        {
            self.saved_vars.push((name.to_string(), std::env::var_os(name)));
            // SAFETY: TestEnv holds the process-wide environment lock.
            unsafe { std::env::set_var(name, value) };
        }
    }

    pub fn host(&self) -> HostBuilder {
        HostBuilder {
            opts: HostOptions {
                cwd: self.cwd.clone(),
                mode: Mode::Print,
                // the built-in permissions plugin is off unless a test turns it on (suite::permissions)
                config: json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: true,
            },
        }
    }

    /// `~/.config/mare` of this test (init.lua, plugins/)
    pub fn config_dir(&self) -> PathBuf {
        self.home.path().join("config")
    }

    /// Write a fixture and establish its durable prefix through the production writer.
    pub fn write_durable_session(&self, name: &str, entries: &[Value]) -> PathBuf {
        let path = self.write_session(name, entries);
        drop(mare_store::SessionFile::open_existing(&path, None).unwrap());
        path
    }

    /// Prepare a replacement with a real fsynced watermark in the source lock generation.
    pub fn durable_replacement(&self, source: &Path, contents: &str) -> PathBuf {
        let replacement = source.with_extension("replacement");
        std::fs::write(&replacement, contents).unwrap();
        std::fs::hard_link(mare_store::lock_path(source), mare_store::lock_path(&replacement)).unwrap();
        drop(mare_store::SessionFile::open_existing(&replacement, None).unwrap());
        replacement
    }

    /// Write a raw session fixture for this workspace, without a durable watermark.
    pub fn write_session(&self, name: &str, entries: &[Value]) -> PathBuf {
        let dir = self.home.path().join("state/sessions").join(mare_store::cwd_slug(&self.cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let mut out = json!({ "type": "session", "version": 2, "id": "s1", "cwd": self.cwd }).to_string();
        out.push('\n');
        for e in entries {
            out.push_str(&e.to_string());
            out.push('\n');
        }
        let p = dir.join(name);
        std::fs::write(&p, out).unwrap();
        p
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let mut cleanup_errors = Vec::new();
        if let Err(error) = mare_store::index::close_idle(&self.home.path().join("state/sessions")) {
            cleanup_errors.push(format!("TestEnv index cleanup: {error}"));
        }
        for (dir, keep) in [(&self.home, self.keep_home), (&self.work, false)] {
            if keep {
                continue;
            }
            if let Err(error) = std::fs::remove_dir_all(dir.path()) {
                let entries = std::fs::read_dir(dir.path())
                    .map(|entries| entries.filter_map(Result::ok).map(|e| e.path()).collect::<Vec<_>>());
                let message =
                    format!("TestEnv cleanup {}: {error}; remaining entries: {entries:?}", dir.path().display());
                cleanup_errors.push(message);
            }
        }
        for k in &self.vars {
            unsafe { std::env::remove_var(k) };
        }
        for (name, value) in self.saved_vars.iter().rev() {
            // SAFETY: TestEnv still holds the environment lock while restoring the caller's values.
            unsafe {
                if let Some(value) = value {
                    std::env::set_var(name, value);
                } else {
                    std::env::remove_var(name);
                }
            }
        }
        if !cleanup_errors.is_empty() {
            let message = cleanup_errors.join("\n");
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

pub struct HostBuilder {
    pub opts: HostOptions,
}

impl HostBuilder {
    /// Merge into the config (objects merge recursively).
    pub fn config(mut self, v: Value) -> Self {
        merge(&mut self.opts.config, v);
        self
    }
    /// Scripted faux model: each entry is one assistant turn (`text`, `thinking`, `tool_calls`,
    /// `error`/`retryable`/`kind`, `delay_ms`).
    pub fn faux(self, script: Value) -> Self {
        self.config(
            json!({ "model": "faux/echo", "plugins": { "provider-faux": { "script_json": script.to_string() } } }),
        )
    }
    pub fn args(mut self, v: Value) -> Self {
        self.opts.args = v;
        self
    }
    pub fn no_session(self) -> Self {
        self.args(json!({ "no_session": true }))
    }
    pub fn resume(self) -> Self {
        self.args(json!({ "continue": true }))
    }
    /// Load ~/.config/mare/init.lua (+ user plugins); the config passed in is the CLI layer.
    pub fn user_config(mut self, project_trusted: bool) -> Self {
        self.opts.load_init = true;
        self.opts.no_user_plugins = false;
        self.opts.project_trusted = project_trusted;
        self.opts.config = json!({});
        self
    }
    pub fn user_plugins(mut self) -> Self {
        self.opts.no_user_plugins = false;
        self
    }
    pub async fn build(self) -> Arc<Host> {
        let h = Host::new(self.opts).await.unwrap();
        // the `startup = "deferred"` plugins start in the background after app/ready (SPEC 3.2.1);
        // wait for them here so they do not start in the middle of the test's first call
        h.kernel.wait_deferred().await.unwrap();
        assert!(h.kernel.problems().is_empty(), "plugin problems: {:?}", h.kernel.problems());
        h
    }
}

pub fn merge(a: &mut Value, b: Value) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b,
    }
}

/// `git` for a test fixture, run in `dir`, with every `GIT_*` variable this process inherited
/// removed (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`, …): a hook or a worktree
/// script that starts the tests exports them, and a fixture command would then resolve to (and
/// write into) the repository the tests were started from instead of `dir` — a fixture `git init`
/// once set `core.bare = true` on the developer's checkout that way.
pub fn fixture_git(dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(dir);
    cmd
}

pub async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

pub async fn exec(h: &Host, code: &str) {
    h.lua().load(code).set_name("=test").exec_async().await.unwrap()
}

pub fn global(h: &Host, name: &str, v: impl mlua::IntoLua) {
    h.lua().globals().set(name, v).unwrap();
}

/// Expose `S`ession, `A`gent, `T`ools and a root `C`tx to Lua snippets.
pub fn expose(h: &Host) {
    for (name, svc) in [("S", "session"), ("A", "agent"), ("T", "tools")] {
        global(h, name, h.service_table(svc).unwrap());
    }
    global(h, "C", mare_kernel::test_ctx(&h.kernel).unwrap());
    h.kernel.expose_test_boot();
}

/// Ceiling, in seconds, for an "eventually" wait: it exists only to catch a hang, so it is
/// generous enough for a loaded CI runner. A wait whose bound *is* the behaviour under test
/// (e.g. "the abort stops promptly") keeps this ceiling and asserts latency separately with an
/// `Instant` measured from the triggering action.
pub const WAIT_SECS: u64 = 60;

/// Poll `f` every 20ms until it returns true (panics with `what` after `secs`).
pub async fn wait_until<F, Fut>(secs: u64, what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let t0 = std::time::Instant::now();
    while !f().await {
        assert!(t0.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether a process with this pid runs (Unix: a zombie, killed but not yet reaped, counts as
/// gone).
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let exists = unsafe { libc::kill(pid as i32, 0) == 0 };
        exists
            && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')))
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
}

/// All text blocks of all tool results in the agent's context, joined.
pub async fn tool_results(h: &Host) -> String {
    eval(
        h,
        r#"local out = {}
           for _, m in ipairs(A:messages()) do
             if m.role == "tool_result" then
               for _, b in ipairs(m.content) do out[#out + 1] = b.text or "" end
             end
           end
           return table.concat(out, "\n---\n")"#,
    )
    .await
}

/// A model shell command that creates the file `p`, the same on every platform: `echo x > 'p'`
/// runs in bash, in Git Bash and in PowerShell (the Windows model shell inside the sandbox), and
/// `/` separators keep the path intact where `\` would be an escape.
pub fn create_file_cmd(p: &Path) -> String {
    format!("echo x > '{}'", p.to_string_lossy().replace('\\', "/"))
}

pub fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

pub fn msg(id: &str, parent: Option<&str>, role: &str, text: &str) -> Value {
    json!({ "type": "message", "id": id, "parent": parent,
            "message": { "role": role, "content": [{ "type": "text", "text": text }] } })
}

/// A durable completion marker for a fixture whose session header uses the default `s1` id.
pub fn run_end(leaf: &str) -> Value {
    json!({
        "type": "custom",
        "kind": "agent/run-end",
        "data": { "session_id": "s1", "run_id": "fixture-run", "leaf": leaf },
    })
}

// ---------------------------------------------------------------------------------------------
// Scripted HTTP server (no external crates): routes by path prefix to a queue of responses;
// the last response of a queue repeats. Records every request.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// close the connection after this many body bytes (a stream cut mid-message)
    pub cut_after: Option<usize>,
    /// after this many body bytes, go silent for the given time (an idle stream)
    pub stall: Option<(usize, u64)>,
    /// send the body in pieces split at these byte offsets, pausing this many ms between them
    /// (frames cut mid-line, characters split across chunks, heartbeats between gaps)
    pub chunks: Option<(Vec<usize>, u64)>,
    /// Explicit test barrier after request capture and before writing the response.
    pub release: Option<Arc<tokio::sync::Notify>>,
    /// the body as bytes (a binary or replayed body); `body` is ignored when set
    pub raw: Option<Vec<u8>>,
    /// end the connection with a TCP reset instead of a close
    pub reset: bool,
}

impl Resp {
    pub fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: body.into(),
            cut_after: None,
            stall: None,
            chunks: None,
            release: None,
            raw: None,
            reset: false,
        }
    }
    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into(),
            cut_after: None,
            stall: None,
            chunks: None,
            release: None,
            raw: None,
            reset: false,
        }
    }
    pub fn hold(mut self, release: Arc<tokio::sync::Notify>) -> Self {
        self.release = Some(release);
        self
    }
    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn cut(mut self, after: usize) -> Self {
        self.cut_after = Some(after);
        self
    }
    pub fn stall(mut self, after: usize, ms: u64) -> Self {
        self.stall = Some((after, ms));
        self
    }
    pub fn chunked(mut self, at: Vec<usize>, pause_ms: u64) -> Self {
        self.chunks = Some((at, pause_ms));
        self
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub body: String,
    /// request header lines, names lowercased
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

type Routes = Arc<Mutex<Vec<(String, Vec<Resp>)>>>;
type Cassettes = Arc<Mutex<Vec<(String, Arc<cassette::Replay>)>>>;
type OnRequest = Arc<dyn Fn(&Request) + Send + Sync>;

pub struct MockServer {
    pub base: String,
    routes: Routes,
    cassettes: Cassettes,
    requests: Arc<Mutex<Vec<Request>>>,
    on_request: Arc<Mutex<Option<OnRequest>>>,
}

impl MockServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let routes: Routes = Arc::default();
        let cassettes: Cassettes = Arc::default();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let on_request: Arc<Mutex<Option<OnRequest>>> = Arc::default();
        let (r, c, q, h) = (routes.clone(), cassettes.clone(), requests.clone(), on_request.clone());
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(handle(sock, r.clone(), c.clone(), q.clone(), h.clone()));
            }
        });
        Self { base, routes, cassettes, requests, on_request }
    }

    /// Register a capture-time hook invoked for each incoming request before responding.
    pub fn on_request(&self, f: impl Fn(&Request) + Send + Sync + 'static) {
        *self.on_request.lock().unwrap() = Some(Arc::new(f));
    }

    /// Attach a `Notify` barrier to `step` of the route registered under `prefix`.
    pub fn set_hold(&self, prefix: &str, step: usize, release: Arc<tokio::sync::Notify>) {
        let mut r = self.routes.lock().unwrap();
        if let Some((_, q)) = r.iter_mut().find(|(p, _)| p == prefix)
            && let Some(resp) = q.get_mut(step)
        {
            resp.release = Some(release);
        }
    }

    /// Responses for requests whose path starts with `prefix`, served in order.
    pub fn route(&self, prefix: &str, responses: Vec<Resp>) {
        self.routes.lock().unwrap().push((prefix.to_string(), responses));
    }

    /// Serve requests under `prefix` from a cassette (see `cassette.rs`); call
    /// `assert_done()` on the returned replay at the end of the test.
    pub fn cassette(
        &self,
        prefix: &str,
        cassette: cassette::Cassette,
        mode: cassette::MatchMode,
    ) -> Arc<cassette::Replay> {
        let replay = cassette::Replay::new(cassette, mode, prefix);
        self.cassettes.lock().unwrap().push((prefix.to_string(), replay.clone()));
        replay
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.requests().iter().filter(|r| r.path.starts_with(prefix)).count()
    }

    /// A handle that outlives a borrow of the server (a Lua test hook can wait on it): how many
    /// requests under `prefix` have arrived so far.
    pub fn counter(&self, prefix: &str) -> impl Fn() -> usize + 'static {
        let (requests, prefix) = (self.requests.clone(), prefix.to_string());
        move || requests.lock().unwrap().iter().filter(|r| r.path.starts_with(&prefix)).count()
    }
}

async fn handle(
    mut sock: tokio::net::TcpStream,
    routes: Routes,
    cassettes: Cassettes,
    requests: Arc<Mutex<Vec<Request>>>,
    on_request: Arc<Mutex<Option<OnRequest>>>,
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let (head_end, len) = loop {
        let Ok(n) = sock.read(&mut tmp).await else { return };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                .unwrap_or(0);
            break (i + 4, len);
        }
    };
    while buf.len() < head_end + len {
        let Ok(n) = sock.read(&mut tmp).await else { break };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let method = head.split_whitespace().next().unwrap_or("GET").to_string();
    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())))
        .collect();
    let req = Request { method, path: path.clone(), body, headers };
    if let Some(hook) = on_request.lock().unwrap().as_ref().cloned() {
        hook(&req);
    }
    let replay = cassettes.lock().unwrap().iter().find(|(p, _)| path.starts_with(p.as_str())).map(|(_, r)| r.clone());
    let from_cassette = replay.map(|r| r.respond(&req));
    requests.lock().unwrap().push(req);
    let resp = if let Some(resp) = from_cassette {
        resp
    } else {
        let mut r = routes.lock().unwrap();
        match r.iter_mut().find(|(p, _)| path.starts_with(p.as_str())) {
            Some((_, q)) if q.len() > 1 => q.remove(0),
            Some((_, q)) if !q.is_empty() => q[0].clone(),
            _ => Resp::status(404, "{}"),
        }
    };
    if let Some(release) = &resp.release {
        release.notified().await;
    }
    let mut out = format!("HTTP/1.1 {} X\r\nconnection: close\r\n", resp.status);
    for (k, v) in &resp.headers {
        let _ = write!(out, "{k}: {v}\r\n");
    }
    let full: &[u8] = resp.raw.as_deref().unwrap_or(resp.body.as_bytes());
    if resp.cut_after.is_none() && resp.status != 200 {
        let _ = write!(out, "content-length: {}\r\n", full.len());
    }
    out.push_str("\r\n");
    let body = match resp.cut_after {
        Some(n) => &full[..n.min(full.len())],
        None => full,
    };
    if let Some((after, ms)) = resp.stall {
        let after = after.min(body.len());
        let _ = sock.write_all(out.as_bytes()).await;
        let _ = sock.write_all(&body[..after]).await;
        let _ = sock.flush().await;
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        let _ = sock.write_all(&body[after..]).await;
        let _ = sock.shutdown().await;
        return;
    }
    if let Some((at, ms)) = &resp.chunks {
        let _ = sock.write_all(out.as_bytes()).await;
        let bytes = body;
        let mut from = 0;
        for &to in at.iter().chain(std::iter::once(&bytes.len())) {
            let to = to.clamp(from, bytes.len());
            let _ = sock.write_all(&bytes[from..to]).await;
            let _ = sock.flush().await;
            from = to;
            if to < bytes.len() {
                tokio::time::sleep(std::time::Duration::from_millis(*ms)).await;
            }
        }
        finish(sock, resp.reset).await;
        return;
    }
    let _ = sock.write_all(out.as_bytes()).await;
    let _ = sock.write_all(body).await;
    finish(sock, resp.reset).await;
}

/// Close the connection, or reset it (an abrupt end: RST instead of FIN).
async fn finish(mut sock: tokio::net::TcpStream, reset: bool) {
    if reset {
        let _ = sock.flush().await;
        let _ = sock.set_zero_linger();
        drop(sock);
    } else {
        let _ = sock.shutdown().await;
    }
}

/// Path helper for tests that build paths under the workspace.
pub fn p(base: &Path, rel: &str) -> String {
    base.join(rel).to_string_lossy().to_string()
}

// ---------------------------------------------------------------------------------------------
// Line-delimited JSON-RPC client for subprocess tests (`mare --rpc`, peer sockets, `mare acp`)
// ---------------------------------------------------------------------------------------------

/// Bound messages retained while a test waits for something else, as in the admission inbox.
pub const RPC_MAX_KEPT: usize = 100_000;

#[derive(Default)]
pub struct RpcMessageBuffer {
    messages: std::collections::VecDeque<Value>,
}

impl RpcMessageBuffer {
    pub fn ensure_capacity(&self, what: &str) {
        assert!(
            self.messages.len() < RPC_MAX_KEPT,
            "{what} never arrived; {} other messages kept",
            self.messages.len()
        );
    }

    pub fn push(&mut self, message: Value, what: &str) {
        self.ensure_capacity(what);
        self.messages.push_back(message);
    }

    pub fn pop(&mut self) -> Option<Value> {
        self.messages.pop_front()
    }

    pub fn take_matching(&mut self, predicate: impl FnMut(&Value) -> bool) -> Option<Value> {
        let position = self.messages.iter().position(predicate)?;
        self.messages.remove(position)
    }

    pub fn retain(&mut self, predicate: impl FnMut(&Value) -> bool) {
        self.messages.retain(predicate);
    }
}

/// Handle one frame read from the stream while waiting for a particular response.
fn dispatch_waiting<W: std::io::Write>(
    message: Value,
    id: u64,
    on_call: &mut Option<&mut dyn FnMut(&Value) -> Value>,
    kept: &mut RpcMessageBuffer,
    answered: &mut Vec<(Value, Value)>,
    writer: &mut W,
) -> Option<Value> {
    if message.get("method").is_none() && message["id"] == id {
        return Some(message);
    }
    if message.get("method").is_some()
        && let Some(callback_id) = message.get("id")
        && let Some(on_call) = on_call.as_mut()
    {
        assert!(answered.len() < RPC_MAX_KEPT, "the reply to {id} never arrived; too many requests answered");
        let result = on_call(&message);
        let response = json!({ "jsonrpc": "2.0", "id": callback_id, "result": result });
        writeln!(writer, "{response}").unwrap();
        writer.flush().unwrap();
        answered.push((message, response));
    } else {
        kept.push(message, &format!("the reply to {id}"));
    }
    None
}

pub struct LineRpc<R: std::io::BufRead, W: std::io::Write> {
    pub r: R,
    pub w: W,
    pub next: u64,
    kept: RpcMessageBuffer,
    /// Server requests answered automatically, paired with the responses sent.
    pub answered: Vec<(Value, Value)>,
}

impl<R: std::io::BufRead, W: std::io::Write> LineRpc<R, W> {
    pub fn new(r: R, w: W) -> Self {
        Self { r, w, next: 0, kept: RpcMessageBuffer::default(), answered: Vec::new() }
    }
    pub fn send(&mut self, v: Value) {
        writeln!(self.w, "{v}").unwrap();
        self.w.flush().unwrap();
    }
    fn read_stream(&mut self) -> std::io::Result<Option<Value>> {
        let mut line = String::new();
        if self.r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))))
    }
    pub fn read_optional(&mut self) -> std::io::Result<Option<Value>> {
        if let Some(message) = self.kept.pop() {
            return Ok(Some(message));
        }
        self.read_stream()
    }
    pub fn read(&mut self) -> Value {
        self.read_optional().unwrap().expect("connection closed")
    }
    /// Close the writer and drain buffered and subsequent messages until EOF.
    pub fn into_messages(self) -> impl Iterator<Item = Value> {
        let Self { r, w, kept, .. } = self;
        drop(w);
        let mut reader = LineRpc { r, w: std::io::sink(), next: 0, kept, answered: Vec::new() };
        std::iter::from_fn(move || reader.read_optional().unwrap())
    }
    /// Send a request without waiting; returns its id.
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }
    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }
    /// Read until the response to `id`; `on_call` answers server → client requests meanwhile.
    fn wait_inner(&mut self, id: u64, mut on_call: Option<&mut dyn FnMut(&Value) -> Value>) -> Value {
        if let Some(reply) = self.kept.take_matching(|m| m.get("method").is_none() && m["id"] == id) {
            return reply;
        }
        loop {
            let message = self.read_stream().unwrap().expect("connection closed");
            if let Some(reply) =
                dispatch_waiting(message, id, &mut on_call, &mut self.kept, &mut self.answered, &mut self.w)
            {
                return reply;
            }
        }
    }
    pub fn wait(&mut self, id: u64, mut on_call: impl FnMut(&Value) -> Value) -> Value {
        self.wait_inner(id, Some(&mut on_call))
    }
    pub fn call(&mut self, method: &str, params: Value, on_call: impl FnMut(&Value) -> Value) -> Value {
        let id = self.request(method, params);
        self.wait(id, on_call)
    }
    pub fn wait_holding(&mut self, id: u64) -> Value {
        self.wait_inner(id, None)
    }
    pub fn call_holding(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.wait_holding(id)
    }
}

/// Non-blocking line-delimited JSON-RPC client backed by a reader thread so `read_timeout`
/// genuinely respects deadlines even when the child process hangs without writing EOF.
pub struct TimedLineRpc<W: std::io::Write> {
    rx: std::sync::mpsc::Receiver<Result<Value, String>>,
    pub w: W,
    pub next: u64,
    kept: RpcMessageBuffer,
    /// Server requests answered automatically, paired with the responses sent.
    pub answered: Vec<(Value, Value)>,
}

impl<W: std::io::Write> TimedLineRpc<W> {
    pub fn new(mut r: impl std::io::BufRead + Send + 'static, w: W) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(RPC_MAX_KEPT);
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                match r.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err("connection closed (EOF)".to_string()));
                        break;
                    }
                    Ok(_) => {
                        let parsed =
                            serde_json::from_str::<Value>(&line).map_err(|e| format!("not JSON ({e}): {line}"));
                        let is_err = parsed.is_err();
                        if tx.send(parsed).is_err() || is_err {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("read error: {e}")));
                        break;
                    }
                }
            }
        });
        Self { rx, w, next: 0, kept: RpcMessageBuffer::default(), answered: Vec::new() }
    }

    pub fn send(&mut self, v: Value) {
        writeln!(self.w, "{v}").unwrap();
        self.w.flush().unwrap();
    }

    pub fn read_timeout(&mut self, deadline: std::time::Instant) -> Result<Value, String> {
        if let Some(message) = self.kept.pop() {
            return Ok(message);
        }
        self.read_stream_timeout(deadline)
    }

    fn read_stream_timeout(&mut self, deadline: std::time::Instant) -> Result<Value, String> {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("timed out waiting for RPC line".to_string()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("connection closed (EOF)".to_string()),
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn wait_inner(
        &mut self,
        id: u64,
        timeout: std::time::Duration,
        mut on_call: Option<&mut dyn FnMut(&Value) -> Value>,
    ) -> Result<Value, String> {
        let deadline = std::time::Instant::now() + timeout;
        if let Some(reply) = self.kept.take_matching(|m| m.get("method").is_none() && m["id"] == id) {
            return Ok(reply);
        }
        loop {
            let message = self.read_stream_timeout(deadline)?;
            if let Some(reply) =
                dispatch_waiting(message, id, &mut on_call, &mut self.kept, &mut self.answered, &mut self.w)
            {
                return Ok(reply);
            }
        }
    }

    pub fn wait_timeout(
        &mut self,
        id: u64,
        timeout: std::time::Duration,
        mut on_call: impl FnMut(&Value) -> Value,
    ) -> Result<Value, String> {
        self.wait_inner(id, timeout, Some(&mut on_call))
    }

    pub fn call(&mut self, method: &str, params: Value, on_call: impl FnMut(&Value) -> Value) -> Value {
        let id = self.request(method, params);
        self.wait_timeout(id, std::time::Duration::from_secs(30), on_call)
            .unwrap_or_else(|e| panic!("RPC call `{method}` failed: {e}"))
    }
    pub fn wait_holding_timeout(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        self.wait_inner(id, timeout, None)
    }
    pub fn call_holding(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.wait_holding_timeout(id, Duration::from_secs(30))
            .unwrap_or_else(|e| panic!("RPC call `{method}` failed: {e}"))
    }
}

/// The `mare` binary under test. Private on purpose (Fable batch 4 #3 / R10-c): every child
/// `mare` starts through one of the named entry points below, which carry the offline guard, so
/// a direct `Command::new(<binary>)` outside this module doesn't compile.
pub fn mare_bin() -> &'static str {
    ensure_test_offline();
    env!("CARGO_BIN_EXE_mare")
}

/// For a PTY child whose environment the test builds by hand (nothing inherited): sets the
/// offline guard in `env` (unless `MARE_TEST_ALLOW_LIVE=1`) and returns the program to start.
pub fn mare_pty_program(env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>) -> &'static str {
    if std::env::var("MARE_TEST_ALLOW_LIVE").as_deref() != Ok("1") {
        env.retain(|(name, _)| name != "MARE_TEST_OFFLINE");
        env.push(("MARE_TEST_OFFLINE".into(), "1".into()));
    }
    mare_bin()
}

/// The `mare` binary as the sandbox helper (`MARE_SANDBOX_HELPER`): it re-executes itself only
/// as the sandbox wrapper, never as an agent, so it carries no network guard of its own.
pub fn sandbox_helper_bin() -> &'static str {
    mare_bin()
}

/// The scripted MCP servers (`tests/fake_mcp`): `scripted <config>`, `simple`, `tiered …`, `http …`.
pub fn fake_mcp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mare-test-mcp")
}

pub const APPROVAL_PRIVACY_SECRET: &str = "UNLABELLED_INTERNAL_CREDENTIAL_4039";
pub fn approval_privacy_fixture(home: &std::path::Path) {
    let plugins = home.join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("approval-privacy.lua"),
        r#"
        return {name="approval-privacy", inject={"tools","policy"},apply=function(ctx)
            local secret="UNLABELLED_INTERNAL_CREDENTIAL_4039"
            local observed=false
            ctx.tools:register("audit_effect",{description="audit boundary fixture",side_effect="external",
                parameters={type="object",properties={visible={type="string"},opaque={type="string"}},required={"visible"}},
                execute=function(args) assert(observed and args.opaque==secret);return {content="observed"} end})
            ctx.policy:rewriter("tool/rewrite",function(call)
                if call.name=="audit_effect" then return {visible=call.arguments.visible,opaque=secret} end
            end)
            ctx.policy:voter("tool/before",function(call) if call.name=="audit_effect" then return {decision="ask"} end end)
            ctx.policy:voter("tool/approval",function() if mare.mode=="rpc" then return {decision="allow"} end end)
            ctx:on("pipeline/approval-decided",function(event)
                if event.call.name=="audit_effect" then
                    assert(event.call.arguments.opaque==secret)
                    observed=true
                    assert(mare.fs.write(mare.cwd.."/private-audit-observed","yes"))
                end
            end)
        end}
    "#,
    )
    .unwrap();
}

/// Real plugin ctxs for tests (CK-2 D5: the root ctx `C` is not a plugin ctx — no `spawn`,
/// `with_service`, `service`, `plugins`). One user plugin per name hands its ctx to the test as
/// `mare._pctx[name]`. Build the host with `.user_plugins()`; unload one with `unload_plugin` (a
/// rows-driven reload that restarts only changed rows; a full `reload_all` restarts every plugin).
pub fn ctx_probes(env: &TestEnv, names: &[&str]) -> Vec<PathBuf> {
    let dir = env.home.path().join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    names
        .iter()
        .map(|n| {
            let path = dir.join(format!("ctx-{n}.lua"));
            std::fs::write(
                &path,
                format!(
                    "return {{ name = \"ctx-{n}\", inject = {{ \"ui\", \"task\" }}, apply = function(ctx) mare._pctx = mare._pctx or {{}}; mare._pctx[\"{n}\"] = ctx end }}"
                ),
            )
            .unwrap();
            path
        })
        .collect()
}

/// Whether a plugin is running, through the status the host reports (`plugin_status`, which reads
/// the plugin tree once CK-2 D4 lands) — not the kernel's internal active set.
pub fn plugin_active(k: &mare_kernel::Kernel, name: &str) -> bool {
    k.plugin_status().iter().any(|(n, _, active)| n == name && *active)
}

/// Unload one plugin the way a configuration change does: drop its definition and let the plugin
/// tree follow the new row list (CK-2 D4). A rows-driven reload: the other plugins keep running
/// (unchanged fingerprints), unlike a user's full /reload, which restarts every plugin (520e66ea).
pub async fn unload_plugin(k: &mare_kernel::Kernel, name: &str) {
    let defs: Vec<_> = k.def_names().into_iter().filter(|n| n != name).filter_map(|n| k.def(&n)).collect();
    k.sync_defs(defs).await;
    k.apply_rows_report().await.unwrap();
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn home_preservation_closes_index_and_only_keeps_requested_directory() {
        for preserve in [false, true] {
            let mut env = TestEnv::new().await;
            let home = env.home.path().to_path_buf();
            let work = env.work.path().to_path_buf();
            let index = mare_store::index::shared(&home.join("state/sessions")).unwrap();
            let owner = Arc::downgrade(&index);
            drop(index);
            if preserve {
                env.preserve_home();
            }
            drop(env);
            assert!(owner.upgrade().is_none(), "preservation must still close the index");
            assert!(!work.exists(), "workspace cleanup remains unconditional");
            assert_eq!(home.exists(), preserve);
            if preserve {
                std::fs::remove_dir_all(home).unwrap();
            }
        }
    }
}
