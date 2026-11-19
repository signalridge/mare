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
pub mod rpc;
pub mod scripted;
mod scripted_render;

mod git;
mod line_rpc;
mod mock_server;
mod plugins;
mod process;

pub use git::*;
pub use line_rpc::*;
pub use mock_server::*;
pub use plugins::*;
pub use process::*;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::{Value, json};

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

/// Known C2 permission-mode gaps for unmigrated directory/stamp writers (shrinks to empty as M5
/// follow-ups privatize `create_dir_all` / SQLite / `.pruned` creation).
pub const C2_KNOWN_MODE_GAPS: &[(mare_shared::artifact::Root, &str, &str)] = &[
    (
        mare_shared::artifact::Root::State,
        "sessions",
        "mare-store/src/index/mod.rs:170 creates sessions dir via std::fs::create_dir_all (umask)",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/index.sqlite",
        "rusqlite Connection::open creates sqlite file at umask 0644 instead of 0600",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/index.sqlite-wal",
        "SQLite creates WAL sidecar at umask 0644 instead of 0600",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/index.sqlite.lock",
        "mare-store/src/index/mod.rs:172 opens index lock without private::open (umask 0644)",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/index.sqlite-shm",
        "SQLite creates SHM sidecar at umask 0644 instead of 0600",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/*/*.jsonl.snapshots",
        "mare-binding/src/snapshot.rs creates snapshots dir via std::fs::create_dir_all (umask 0755)",
    ),
    (
        mare_shared::artifact::Root::State,
        "sessions/*/*.jsonl.snapshots/blobs",
        "mare-binding/src/snapshot.rs creates blobs dir via std::fs::create_dir_all (umask 0755)",
    ),
    (
        mare_shared::artifact::Root::State,
        "models-cache",
        "fs/write.rs creates parent dir of models-cache via create_dir_all (umask)",
    ),
    (mare_shared::artifact::Root::Cache, "luac", "bytecode.rs:43 uses std::fs::create_dir_all (umask)"),
    (
        mare_shared::artifact::Root::Cache,
        "luac/.pruned",
        "bytecode.rs:147 uses std::fs::write for .pruned stamp (umask)",
    ),
];

/// C2 scenario closure helper: assert every file under `home/{state,cache}` matches a registered
/// artifact row and expected mode bits.
pub fn assert_registered(home: &Path) {
    mare_host::artifacts::assert_registered(home, C2_KNOWN_MODE_GAPS).unwrap_or_else(|e| panic!("{e}"));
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
