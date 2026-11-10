//! Host: one Lua VM + kernel + primitives + loaded plugins. Frontends (TUI, print, RPC, ACP,
//! child agents) drive a Host through these async methods.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use mlua::{AnyUserData, Function, MetaMethod, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value};

use mare_kernel::Kernel;
use mare_plugin::loader;
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::ui::UiShared;

pub mod agent;

/// What the interactive frontend gets when startup is about to install packages
/// ([`Host::with_ui_first_frame`]): answer `shown` once its input frame is on screen; `progress`
/// then carries the installation's progress lines for the activity area (SPEC §3.3) and closes
/// when installation is over.
pub struct InstallStart {
    pub shown: tokio::sync::oneshot::Sender<()>,
    pub progress: tokio::sync::mpsc::UnboundedReceiver<String>,
}

pub struct HostOptions {
    pub cwd: PathBuf,
    pub mode: Mode,
    /// Base/override config. With `load_init`, init.lua runs first and this is merged on top
    /// (CLI flags win); otherwise it is the whole config (child agents, tests).
    pub config: serde_json::Value,
    /// Run `~/.config/mare/init.lua` (+ the trusted project's `.mare/init.lua`) in this VM.
    pub load_init: bool,
    pub project_trusted: bool,
    pub args: serde_json::Value,
    pub no_user_plugins: bool,
}

pub struct Host {
    pub kernel: Kernel,
    pub ui: Arc<UiShared>,
    pub mode: Mode,
    pub cwd: PathBuf,
    root: AnyUserData,
    /// what built the config, for `/reload config`
    reload: ReloadInfo,
    /// Only one config/full reload may mutate the live Lua state at a time.
    reload_gate: Arc<tokio::sync::Mutex<()>>,
    reload_active: std::cell::Cell<bool>,
    /// Plugins whose last config-driven reload failed or was cancelled must be retried.
    reload_pending: std::cell::RefCell<std::collections::BTreeSet<String>>,
    reload_epoch: std::cell::Cell<u64>,
    /// A full reload can also fail before/after plugin activation (packages and hooks).
    reload_full_incomplete: std::cell::Cell<bool>,
    /// Startup could not provide everything the first request needs (unavailable packages,
    /// failed plugins or package hooks, SPEC §3.3): requests are refused with this reason until
    /// a full /reload completes (whose own failures then block as `reload_full_incomplete`).
    startup_blocked: std::cell::RefCell<Option<String>>,
    /// Plugins whose definition or start failed at startup (SPEC §3.3), blocking or not; a
    /// completed full /reload clears them. `mare._plugin_failures()` hands them to Lua (the llm
    /// plugin refuses requests for a model whose provider plugin is among them).
    plugin_failures: std::cell::RefCell<Vec<PluginFailure>>,
    /// the problems startup reported: a successful full /reload drops them (and the counted
    /// handler errors) — what still fails is reported again by that reload
    startup_problems: std::cell::RefCell<Vec<String>>,
    /// cancelled on shutdown: package operations (git) started by the host stop with it
    cancel: tokio_util::sync::CancellationToken,
    /// open `mare.ui.select/input/confirm` waits, so a sub-agent's approval dialog never replaces
    /// a dialog that is already open (the TUI shows one modal at a time)
    waits: std::rc::Rc<UiWaits>,
}

/// SPEC §3.3: the built-in plugins whose loss would silently drop safety or function — the
/// agent loop, model access, tool execution, the permission and sandbox policy, the session
/// store. A failure of one of them, or of any plugin providing one of their services (a
/// replacement), blocks every request; so does a failure of a plugin declaring `required = true`
/// or one belonging to an enabled package. Any other failure only warns, except that the llm
/// plugin refuses requests for the selected model while its provider plugin is failed.
pub const ESSENTIAL_PLUGINS: &[&str] = &["agent", "llm", "tools", "permissions", "session"];

/// What fixes a startup failure: the escape hatch (`nvim --clean`, `wezterm --skip-config`).
const STARTUP_FIX_HINT: &str = "fix it and /reload (or start clean: mare --clean)";

/// A plugin whose definition or start failed at startup, or a config file (init.lua) that
/// failed: each is isolated (lazy.nvim `Util.try`), shown once as one short line naming the
/// plugin, the phase and the place ([`Self::summary`]), and kept with its full error and
/// traceback (`/plugins`, `mare doctor`, the log) until a full /reload completes.
#[derive(Clone, Debug)]
struct PluginFailure {
    /// the plugin's name, or the config file's name (`init.lua`, `.mare/init.lua`)
    plugin: String,
    /// "definition", "setup", "start" (a dependency is missing) or "config" (a config file)
    phase: &'static str,
    /// the whole error, traceback included
    error: String,
    /// the plugin's source (file or directory) or the config file
    path: Option<PathBuf>,
    /// blocks every request (see [`ESSENTIAL_PLUGINS`]); otherwise a warning
    blocks: bool,
}

impl PluginFailure {
    fn plugin(
        plugin: &str,
        phase: &'static str,
        error: String,
        src: Option<&mare_kernel::PluginSource>,
        provide: &[String],
        required: bool,
    ) -> Self {
        let blocks = ESSENTIAL_PLUGINS.contains(&plugin)
            || provide.iter().any(|s| ESSENTIAL_PLUGINS.contains(&s.as_str()))
            || src.is_some_and(|s| s.origin == mare_kernel::Origin::Package)
            || required;
        let path = src.and_then(|s| s.path.clone());
        Self { plugin: plugin.to_string(), phase, error, path, blocks }
    }

    /// A config file that failed (WezTerm / Neovim): startup goes on with the built-in defaults
    /// plus what ran before the error; never blocks requests by itself.
    fn config_file(path: PathBuf, error: String) -> Self {
        let user = mare_config::user_init();
        let plugin = if path == user { "init.lua".to_string() } else { ".mare/init.lua".to_string() };
        Self { plugin, phase: "config", error, path: Some(path), blocks: false }
    }

    /// One line: what failed, in which phase and where, and the error without its traceback —
    /// "plugin `ap` setup failed (~/.config/mare/plugins/ap.lua:1): apply exploded".
    fn summary(&self) -> String {
        let (src, line, msg) = error_location(&self.error);
        // the place: the plugin's own file when the error is in it (Lua shortens chunk names
        // to "...tail"), else whatever source the error names
        let own = self
            .path
            .as_ref()
            .filter(|p| src.is_none_or(|s| p.to_string_lossy().ends_with(s.trim_start_matches("..."))));
        let place = match (own, src, line) {
            (Some(p), _, Some(l)) => Some(format!("{}:{l}", short_path(&file_of(p)))),
            (Some(p), _, None) => Some(short_path(&file_of(p))),
            (None, Some(s), Some(l)) => Some(format!("{s}:{l}")),
            _ => None,
        };
        let place = place.map(|p| format!(" ({p})")).unwrap_or_default();
        match self.phase {
            "config" => format!("{} failed{place}: {msg}", self.plugin),
            "start" => format!("plugin `{}` not started: {msg}", self.plugin),
            phase => format!("plugin `{}` {phase} failed{place}: {msg}", self.plugin),
        }
    }

    /// The notice shown once (TUI, plain mode, headless stderr): the summary, what it means for
    /// requests, and how to fix it.
    fn notice(&self) -> String {
        let consequence = if self.blocks {
            "requests are blocked"
        } else if self.phase == "config" {
            "started with the built-in defaults plus what ran before the error"
        } else {
            "requests continue without it"
        };
        format!("{} — {consequence}; {STARTUP_FIX_HINT}", self.summary())
    }
}

/// A plugin source's file (a directory plugin's `init.lua`).
fn file_of(p: &std::path::Path) -> PathBuf {
    if p.is_dir() { p.join("init.lua") } else { p.to_path_buf() }
}

/// A path for messages: under the home directory as `~/…`, else relative to the config
/// directory, else as it is.
fn short_path(p: &std::path::Path) -> String {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    let shown = mare_shared::style::display_path(&p.to_string_lossy(), &home, 0);
    if shown.starts_with('~') {
        return shown;
    }
    let user = mare_config::user_init();
    match user.parent().and_then(|dir| p.strip_prefix(dir).ok()) {
        Some(rel) => rel.to_string_lossy().into_owned(),
        None => shown,
    }
}

/// The first line of an error, taken apart: the source and line it names (`…/ap.lua:1: …`, if
/// any) and the message without mlua's and the loader's prefixes.
fn error_location(error: &str) -> (Option<&str>, Option<u32>, &str) {
    let mut msg = error.lines().next().unwrap_or("").trim();
    // the loader's "loading plugin <name> (<file>): …"
    if let Some(rest) = msg.strip_prefix("loading plugin ")
        && let Some(at) = rest.find("): ")
    {
        msg = &rest[at + 3..];
    }
    loop {
        let before = msg;
        for prefix in ["failed: ", "runtime error: ", "syntax error: "] {
            msg = msg.strip_prefix(prefix).unwrap_or(msg);
        }
        if before == msg {
            break;
        }
    }
    // "<source>:<line>: <message>"
    let mut from = 0;
    while let Some(i) = msg[from..].find(':').map(|i| i + from) {
        let digits: String = msg[i + 1..].chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() && msg[i + 1 + digits.len()..].starts_with(": ") {
            let line = digits.parse().ok();
            return (Some(&msg[..i]), line, &msg[i + 1 + digits.len() + 2..]);
        }
        from = i + 1;
    }
    (None, None, msg)
}

#[derive(Default)]
struct UiWaits {
    open: std::cell::Cell<usize>,
    /// waits started so far: a dialog that ended without an answer while another one started
    /// was replaced, not answered
    started: std::cell::Cell<u64>,
    idle: tokio::sync::Notify,
}

impl UiWaits {
    async fn until_idle(&self) {
        loop {
            let n = self.idle.notified();
            if self.open.get() == 0 {
                return;
            }
            n.await;
        }
    }
}

struct RequestLease(Option<tokio::sync::OwnedMutexGuard<()>>);

impl UserData for RequestLease {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("release", |_, this, ()| {
            this.0.take();
            Ok(())
        });
        methods.add_meta_method_mut(MetaMethod::Close, |_, this, _: Value| {
            this.0.take();
            Ok(())
        });
    }
}

struct ReloadActivity<'a>(&'a std::cell::Cell<bool>);

impl Drop for ReloadActivity<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[derive(Clone)]
struct ReloadInfo {
    load_init: bool,
    /// changes when the user trusts the project mid-session ([`Host::answer_trust`])
    project_trusted: std::cell::Cell<bool>,
    no_user_plugins: bool,
    cli: serde_json::Value,
}

/// Restore the previous managed configuration when evaluation errors or its future is dropped.
/// This covers registrations managed here, not arbitrary effects performed by executable Lua.
struct ConfigEvalRollback {
    lua: mlua::Lua,
    mare: Table,
    saved: Vec<(&'static str, Value)>,
    previous_keymaps: Value,
    restore_keymaps: Function,
    keymap_snapshot: Value,
    old_keymaps_removed: bool,
    previous_components: Value,
    undo: Table,
    functions_snapshot: Table,
    committed: bool,
}

impl Drop for ConfigEvalRollback {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let report = |step: &str, result: mlua::Result<()>| {
            if let Err(error) = result {
                tracing::error!("config reload rollback ({step}): {error}");
            }
        };
        report(
            "keymaps",
            (|| {
                let current: Value = self.mare.get("_config_keymaps")?;
                if current != self.previous_keymaps {
                    let saved = if self.old_keymaps_removed { self.keymap_snapshot.clone() } else { Value::Nil };
                    self.restore_keymaps.call::<()>((saved, current))?;
                }
                Ok(())
            })(),
        );
        report(
            "components",
            (|| {
                if let Value::Table(components) = self.mare.get::<Value>("_config_components")?
                    && Value::Table(components.clone()) != self.previous_components
                {
                    for remove in components.sequence_values::<Function>() {
                        remove?.call::<()>(())?;
                    }
                }
                Ok(())
            })(),
        );
        for index in (1..=self.undo.raw_len()).rev() {
            report(
                "plugin config API",
                (|| {
                    let entry: Table = self.undo.raw_get(index)?;
                    let target: Table = entry.get("target")?;
                    target.set(entry.get::<Value>("key")?, entry.get::<Value>("old")?)
                })(),
            );
        }
        for (key, value) in &self.saved {
            report(key, self.mare.raw_set(*key, value.clone()));
        }
        report(
            "function registry",
            mare_shared::lua::restore_config_fn_registry(&self.lua, self.functions_snapshot.clone()),
        );
    }
}

/// The answer to the trust overlay (SPEC §3.3 part four, after Codex
/// `onboarding/trust_directory.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustChoice {
    /// "Trust and load": saved, the project's protected resources load now
    Trust,
    /// "Don't trust": saved, nothing loads
    DontTrust,
    /// "Not now" (or Esc): nothing saved, nothing loads, asked again next time
    NotNow,
}

impl Host {
    pub async fn new(opts: HostOptions) -> Result<Arc<Self>> {
        let ui = UiShared::new();
        Self::with_ui(opts, ui).await
    }

    pub async fn with_ui(opts: HostOptions, ui: Arc<UiShared>) -> Result<Arc<Self>> {
        Self::with_ui_inherited(opts, ui, None, None).await
    }

    /// For the interactive frontend: signal when package installation would start, then wait for
    /// the frontend to show its initial input frame before beginning any installation network I/O.
    pub async fn with_ui_first_frame(
        opts: HostOptions,
        ui: Arc<UiShared>,
        before_install: tokio::sync::oneshot::Sender<InstallStart>,
    ) -> Result<Arc<Self>> {
        Self::with_ui_inherited(opts, ui, None, Some(before_install)).await
    }

    async fn new_child(opts: HostOptions, ceiling: Option<mare_binding::ossandbox::Policy>) -> Result<Arc<Self>> {
        Self::with_ui_inherited(opts, UiShared::new(), Some(ceiling), None).await
    }

    async fn with_ui_inherited(
        opts: HostOptions,
        ui: Arc<UiShared>,
        ceiling: Option<Option<mare_binding::ossandbox::Policy>>,
        before_install: Option<tokio::sync::oneshot::Sender<InstallStart>>,
    ) -> Result<Arc<Self>> {
        let lua = lua::new_lua()?;
        let env = Env {
            cwd: opts.cwd.clone(),
            mode: opts.mode,
            ui: ui.clone(),
            config: opts.config.clone(),
            args: opts.args.clone(),
        };
        let _ = ui.hooks.set(mare_tui::hooks());
        mare_shared::profile::mark("host: before lua install");
        let mare = lua::install(&lua, &env)?;
        if let Some(ceiling) = ceiling {
            mare_binding::ossandbox::set_inherited_ceiling(&lua, ceiling);
        }
        mare_shared::profile::mark("host: lua install");
        agent::install(&lua, &mare)?;
        mare.set("trusted", opts.project_trusted)?;
        // --no-user-plugins: built-in plugins only; packages' skills, prompts, themes and types
        // stay out too (`mare.pkg.dirs` returns nothing)
        mare.set("no_user_plugins", opts.no_user_plugins)?;
        // per-callback limit for Lua that never yields (SPEC §3.6): `watchdog_ms` (default 10s)
        let watchdog_ms = opts
            .config
            .get("watchdog_ms")
            .and_then(|v| v.as_u64())
            .or_else(|| std::env::var("MARE_WATCHDOG_MS").ok().and_then(|v| v.parse().ok()))
            .unwrap_or(10_000);
        let _watchdog = mare_kernel::install_watchdog(&lua, std::time::Duration::from_millis(watchdog_ms))?;
        // init.lua runs in the host VM (like Neovim) so closures — keymaps, component overrides,
        // renderers — are live; data calls (setup/plugin/packages/tool.command) fill mare.config.
        mare_shared::profile::mark("rust init + primitives");
        let t_init = std::time::Instant::now();
        // init.lua errors don't stop startup (WezTerm, Neovim): reported, defaults used
        let mut config_errors = vec![];
        let config = if opts.load_init {
            evaluate_config(&lua, &mare, &opts.cwd, opts.project_trusted, &opts.config, Some(&mut config_errors))
                .await?
        } else {
            opts.config.clone()
        };
        mare_shared::profile::record("init.lua", t_init.elapsed());
        // packages (SPEC §3.3): extras.json renames, missing packages installed before plugins
        // load; enabled packages that cannot load prevent an incomplete first request.
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut pkg_notices: Vec<String> = vec![];
        let interactive_startup = before_install.is_some();
        // SPEC §3.3: what the first request needs and couldn't get (unavailable packages, package
        // hooks, essential / required / package plugins whose definition or start failed) is
        // reported and blocks requests until a full /reload succeeds; the host still starts so
        // /pkg and /reload can repair it (offline with a newly declared package, mare must not
        // refuse to start). Checked the same way whether or not any package is declared. Other
        // plugin failures only warn ([`PluginFailure`]).
        let mut blocked: Vec<String> = vec![];
        if opts.load_init && !opts.no_user_plugins {
            let mut progress = None;
            if interactive_startup && mare_pkg::needs_install(&config) {
                let (shown, wait) = tokio::sync::oneshot::channel();
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                if let Some(notify) = before_install {
                    notify
                        .send(InstallStart { shown, progress: rx })
                        .map_err(|_| anyhow::anyhow!("startup UI closed before package installation"))?;
                    wait.await.map_err(|_| anyhow::anyhow!("startup UI closed before first frame"))?;
                    progress = Some(tx);
                }
            }
            pkg_notices = install_packages(&config, &cancel, progress).await.0;
            let unavailable = mare_pkg::unavailable(&config);
            if !unavailable.is_empty() {
                let details =
                    if pkg_notices.is_empty() { String::new() } else { format!(" ({})", pkg_notices.join("; ")) };
                blocked.push(format!(
                    "required packages unavailable: {}{details} — run /pkg to install them, then /reload",
                    unavailable.join(", ")
                ));
            }
            mare_shared::profile::mark("packages");
        }
        let kernel = Kernel::new(lua, config.clone())?;
        // SPEC §3.3: a failed plugin blocks requests only when it is essential, required or
        // from a package ([`PluginFailure::new`]); the others are warnings
        let mut failures: Vec<PluginFailure> = vec![];
        for (file, e) in config_errors {
            // Neovim's wording; the whole error stays in the problems (/plugins, doctor)
            kernel.add_problem(format!("Error detected while processing {}: {e}", file.display()));
            failures.push(PluginFailure::config_file(file, e));
        }
        let mut definition_errors = vec![];
        let mut problems_seen = vec![];
        let defs =
            wanted_defs(&kernel, &config, &opts.cwd, opts.project_trusted, opts.no_user_plugins, &mut |src, e| {
                // never printed here: the frontend shows it once (a TUI's screen must not get
                // stray stderr lines), the log and the problems keep it whole
                tracing::warn!("{e}");
                // a definition that can't be read can't declare `required` either
                let failure = PluginFailure::plugin(&src.name_hint, "definition", e.clone(), Some(src), &[], false);
                if failure.blocks {
                    definition_errors.push(failure.summary());
                }
                failures.push(failure);
                problems_seen.push(e);
            });
        for e in problems_seen {
            kernel.add_problem(e);
        }
        if !definition_errors.is_empty() {
            blocked.push(format!("plugin definitions failed: {}", definition_errors.join("; ")));
        }
        kernel.set_defs(defs);
        let root = mare_kernel::root_ctx(&kernel)?;
        // packages' `init(pkg)` (lazy.nvim `init`): before their plugins load
        if opts.load_init {
            let problems = package_hooks(&kernel, "init", &config).await;
            if !problems.is_empty() {
                blocked.push(format!("package initialization failed: {}", problems.join("; ")));
            }
            for p in problems {
                kernel.add_problem(p);
            }
        }
        let t_plugins = std::time::Instant::now();
        kernel.start().await.context("starting plugins")?;
        mare_shared::profile::record("plugins (all)", t_plugins.elapsed());
        let problems = kernel.problems();
        let mut failed_names = vec![];
        let mut failed_errors = vec![];
        for (name, _, _) in kernel.plugin_status().into_iter().filter(|(_, _, active)| !active) {
            let prefix = format!("plugin {name} ");
            let errors: Vec<&str> = problems.iter().filter_map(|p| p.strip_prefix(&prefix)).collect();
            let error = if errors.is_empty() { "failed: unknown error".to_string() } else { errors.join("; ") };
            // "plugin <name> not started: …" (a missing dependency) or "… failed: …" (`apply`)
            let (phase, error) = match error.strip_prefix("not started: ") {
                Some(rest) => ("start", rest.to_string()),
                None => ("setup", error),
            };
            let failure = match kernel.def(&name) {
                Some(d) => {
                    let required = matches!(d.table.get::<Value>("required"), Ok(Value::Boolean(true)));
                    PluginFailure::plugin(&name, phase, error, Some(&d.source), &d.provide, required)
                }
                None => PluginFailure::plugin(&name, phase, error, None, &[], false),
            };
            if failure.blocks {
                failed_names.push(name.clone());
                failed_errors.push(failure.summary());
            }
            failures.push(failure);
        }
        if !failed_names.is_empty() {
            blocked.push(format!(
                "plugins failed to start: {} ({})",
                failed_names.join(", "),
                failed_errors.join("; ")
            ));
        }
        for f in failures.iter().filter(|f| !f.blocks) {
            tracing::warn!("{}", f.notice());
        }
        for n in pkg_notices {
            kernel.add_problem(n);
        }
        // packages' `config = function(pkg, opts)` (lazy.nvim `config`): after their plugins load,
        // only for packages that are installed and loaded
        if opts.load_init {
            let problems = package_hooks(&kernel, "config", &config).await;
            if !problems.is_empty() {
                blocked.push(format!("package configuration failed: {}", problems.join("; ")));
            }
            for p in problems {
                kernel.add_problem(p);
            }
        }
        // the bytecode cache drops entries that can't be used again (at most daily, off-thread)
        tokio::task::spawn_blocking(mare_kernel::loader_prune_if_due);
        // Host lives on the single-threaded actor runtime; Arc (not Rc) so frontends can share it
        // the same way across modes. It is intentionally !Send.
        let reload = ReloadInfo {
            load_init: opts.load_init,
            project_trusted: std::cell::Cell::new(opts.project_trusted),
            no_user_plugins: opts.no_user_plugins,
            cli: opts.config.clone(),
        };
        let waits = std::rc::Rc::new(UiWaits::default());
        let reload_gate = kernel.reload_gate();
        #[allow(clippy::arc_with_non_send_sync)]
        let host = Arc::new(Self {
            kernel,
            ui,
            mode: opts.mode,
            cwd: opts.cwd,
            root,
            reload,
            reload_gate,
            reload_active: std::cell::Cell::new(false),
            reload_pending: std::cell::RefCell::new(std::collections::BTreeSet::new()),
            reload_epoch: std::cell::Cell::new(0),
            reload_full_incomplete: std::cell::Cell::new(false),
            startup_blocked: std::cell::RefCell::new(
                (!blocked.is_empty())
                    .then(|| format!("startup is incomplete: {}; {STARTUP_FIX_HINT}", blocked.join("; "))),
            ),
            plugin_failures: std::cell::RefCell::new(failures),
            startup_problems: std::cell::RefCell::new(vec![]),
            cancel,
            waits,
        });
        if let Some(reason) = host.startup_blocked.borrow().clone() {
            tracing::warn!("{reason}");
            host.kernel.add_problem(reason);
        }
        host.startup_problems.replace(host.kernel.problems());
        host.lua().set_app_data(agent::ParentHost(Arc::downgrade(&host)));
        host.install_config_runtime()?;
        host.install_reload_policy()?;
        // the network proxy's approver is process-wide: a child agent must not take it over (its
        // host goes away with it, and every later network approval of the parent would be
        // refused); a child's network requests are answered by the parent session
        if opts.mode != Mode::Child {
            host.install_net_approver();
        }
        host.install_wait_hook()?;
        host.forward_child_events();
        // The interactive TUI emits app/ready itself *after* its first frame, so session restore
        // (-c / -r) and other app/ready work never delay the input box (SPEC §3.2.1).
        if opts.mode != Mode::Tui {
            host.kernel.emit("app/ready", MultiValue::new()).await;
        }
        Ok(host)
    }

    pub fn lua(&self) -> &mlua::Lua {
        self.kernel.lua()
    }

    /// Startup's plugin failures that don't block requests (SPEC §3.3), one warning each, until
    /// a full /reload completes; headless and RPC print them to stderr once.
    pub fn plugin_warnings(&self) -> Vec<String> {
        self.plugin_failures.borrow().iter().filter(|f| !f.blocks).map(PluginFailure::notice).collect()
    }

    /// What the frontend shows once at startup, each with its level: one short line per failed
    /// plugin or config file (the reason requests are blocked, if they are), then the other
    /// problems. Tracebacks stay in `/plugins`, `mare doctor` and the log.
    pub fn startup_notices(&self) -> Vec<(String, &'static str)> {
        let failures = self.plugin_failures.borrow();
        let blocked = self.startup_blocked.borrow().clone();
        let mut out: Vec<(String, &'static str)> =
            failures.iter().filter(|f| !f.blocks).map(|f| (f.notice(), "warning")).collect();
        if let Some(b) = &blocked {
            out.push((b.clone(), "error"));
        }
        for p in self.kernel.problems() {
            let covered = blocked.as_ref().is_some_and(|b| b == &p || b.contains(p.as_str()))
                || failures.iter().any(|f| p.starts_with(&format!("plugin {} ", f.plugin)) || p.ends_with(&f.error));
            if !covered {
                out.push((p, "warning"));
            }
        }
        out
    }

    /// `mare.ui.select/input/confirm` (whoever implements them) report "waiting for the user" as
    /// the public events `ui/wait-start` / `ui/wait-end` with `{kind, title}` — integrations such
    /// as herdr's pane state build on them.
    fn install_wait_hook(&self) -> Result<()> {
        let lua = self.lua();
        let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
        let k = self.kernel.clone();
        let waits = self.waits.clone();
        let hook = lua.create_async_function(move |_, (phase, info): (String, Value)| {
            let k = k.clone();
            if phase == "start" {
                waits.open.set(waits.open.get() + 1);
                waits.started.set(waits.started.get() + 1);
            } else if phase == "end" {
                waits.open.set(waits.open.get().saturating_sub(1));
                if waits.open.get() == 0 {
                    waits.idle.notify_waiters();
                }
            }
            async move {
                k.emit(&format!("ui/wait-{phase}"), MultiValue::from_vec(vec![info])).await;
                Ok(())
            }
        })?;
        ui.raw_set("_wait_hook", hook)?;
        Ok(())
    }

    /// The built-in agent and tools consult these policies before model or tool execution.
    /// A failed or incomplete config-driven plugin reload must not silently use mixed state.
    fn reload_reason(&self) -> Option<String> {
        if let Some(reason) = self.startup_blocked.borrow().clone() {
            Some(reason)
        } else if self.reload_active.get() {
            Some("configuration reload is in progress; retry afterwards".to_string())
        } else if self.reload_full_incomplete.get() {
            Some("full reload is incomplete; fix its errors and retry /reload".to_string())
        } else {
            let pending = self.reload_pending.borrow();
            if !pending.is_empty() {
                Some(format!(
                    "plugin reload is incomplete ({}); fix it and retry /reload config",
                    pending.iter().cloned().collect::<Vec<_>>().join(", ")
                ))
            } else {
                let incomplete = self.kernel.reload_incomplete();
                (!incomplete.is_empty()).then(|| {
                    format!("plugin reload is incomplete ({}); fix it and retry /reload", incomplete.join(", "))
                })
            }
        }
    }

    fn install_reload_policy(self: &Arc<Self>) -> Result<()> {
        let lua = self.lua().clone();
        let weak = Arc::downgrade(self);
        let version = lua.create_function(move |_, ()| {
            let Some(host) = weak.upgrade() else { return Ok("closed".to_string()) };
            let busy = host.reload_active.get();
            Ok(format!(
                "{}:{}:{busy}:{}:{:?}:{:?}",
                host.reload_epoch.get(),
                host.kernel.reload_generation(),
                host.reload_full_incomplete.get(),
                host.reload_pending.borrow(),
                host.kernel.reload_incomplete()
            ))
        })?;
        let mare: Table = lua.globals().get("mare")?;
        mare.set("_reload_version", version)?;
        // `mare._plugin_failures()` -> {{plugin, error, blocks}}: startup's failed plugins until a
        // full /reload completes (the llm plugin's provider check, /status, the status line)
        let weak = Arc::downgrade(self);
        mare.set(
            "_plugin_failures",
            lua.create_function(move |lua, ()| {
                let out = lua.create_table()?;
                if let Some(host) = weak.upgrade() {
                    for f in host.plugin_failures.borrow().iter() {
                        let t = lua.create_table()?;
                        t.set("plugin", f.plugin.as_str())?;
                        t.set("error", f.error.as_str())?;
                        t.set("summary", f.summary())?;
                        t.set("phase", f.phase)?;
                        t.set("blocks", f.blocks)?;
                        t.set("kind", if f.phase == "config" { "config" } else { "plugin" })?;
                        out.push(t)?;
                    }
                }
                Ok(out)
            })?,
        )?;
        let weak = Arc::downgrade(self);
        mare.set(
            "_request_lease",
            lua.create_function(move |lua, ()| {
                let Some(host) = weak.upgrade() else {
                    return Ok((None, Some("host is shutting down".to_string())));
                };
                if let Some(reason) = host.reload_reason() {
                    return Ok((None, Some(reason)));
                }
                match host.reload_gate.clone().try_lock_owned() {
                    Ok(guard) => Ok((Some(lua.create_userdata(RequestLease(Some(guard)))?), None)),
                    Err(_) => Ok((None, Some("another request is in progress; retry afterwards".to_string()))),
                }
            })?,
        )?;
        let weak = Arc::downgrade(self);
        let vote = lua.create_function(move |lua, _: MultiValue| {
            let Some(host) = weak.upgrade() else {
                return Err(mlua::Error::runtime("host is shutting down"));
            };
            let reason = host.reload_reason();
            if let Some(reason) = reason {
                let result = lua.create_table()?;
                result.set("decision", "deny")?;
                result.set("reason", reason)?;
                Ok(Value::Table(result))
            } else {
                Ok(Value::Nil)
            }
        })?;
        let on: Function = self.root.get("on")?;
        let opts = lua.create_table()?;
        opts.set("priority", i64::MAX)?;
        for event in ["request/ready", "tool/before"] {
            let _: Function = on.call((self.root.clone(), event, vote.clone(), opts.clone()))?;
        }
        Ok(())
    }

    /// After startup: register `mare.on` subscriptions from init.lua on the root ctx, make
    /// `mare.o.x = v` emit `option/changed`, and expose `mare.reload_config` / `config_sources` / `config_warnings` (SPEC §9.1).
    fn install_config_runtime(self: &Arc<Self>) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        mare.set("_layer", "runtime")?;
        mare.set("_layer_runtime", "runtime")?;
        let root = self.root.clone();
        let on_now = lua.create_function(move |_, (event, f): (String, Function)| {
            let on: Function = root.get("on")?;
            on.call::<Function>((root.clone(), event, f))
        })?;
        mare.set("_on_now", on_now.clone())?;
        let unsubs = lua.create_table()?;
        if let Ok(Value::Table(pending)) = mare.get::<Value>("_pending_on") {
            for e in pending.sequence_values::<Table>() {
                let e = e?;
                let off: Function = on_now.call((e.get::<String>(1)?, e.get::<Function>(2)?))?;
                unsubs.push(off)?;
            }
            mare.set("_pending_on", lua.create_table()?)?;
        }
        mare.set("_on_unsub", unsubs)?;
        let k = self.kernel.clone();
        mare.set(
            "_option_changed",
            lua.create_function(move |lua, (name, value): (String, Value)| {
                // keep the kernel's config copy current so plugins (re)started later see the
                // runtime value, not the one init.lua produced
                let mut cfg = k.config();
                if let Some(o) = cfg.as_object_mut() {
                    o.insert(name.clone(), mare_shared::lua::lua_to_json(lua, value.clone())?);
                    k.set_config(cfg);
                }
                let payload = lua.create_table()?;
                payload.set("name", name)?;
                payload.set("value", value)?;
                let k = k.clone();
                tokio::task::spawn_local(async move {
                    k.emit("option/changed", MultiValue::from_vec(vec![Value::Table(payload)])).await;
                });
                Ok(())
            })?,
        )?;
        let weak = Arc::downgrade(self);
        // public config introspection used by /config and /reload config (SPEC §3.5.1: builtins
        // only use public API, so a replacement commands plugin can do the same)
        lua.load(
            r#"local mare = ...
            function mare.config_sources()
              if mare._config_old_sources and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
                return mare._config_old_sources
              end
              return mare._sources or {}
            end
            function mare.config_warnings() return rawget(mare, "_warnings") or {} end"#,
        )
        .set_name("=config_introspection")
        .call::<()>(mare.clone())?;
        let weak_all = Arc::downgrade(self);
        mare.set(
            "reload",
            lua.create_async_function(move |lua, ()| {
                let weak = weak_all.clone();
                async move {
                    let Some(h) = weak.upgrade() else { return Ok(Value::Nil) };
                    // detached: the reload disposes the plugin that asked for it (and its task)
                    let job = tokio::task::spawn_local(async move { h.reload_all().await });
                    let r = job.await.map_err(|e| mlua::Error::runtime(e.to_string()))?;
                    let r = r.map_err(|e| mlua::Error::runtime(format!("{e:#}")))?;
                    mare_shared::lua::json_to_lua(&lua, &r)
                }
            })?,
        )?;
        mare.set(
            "reload_config",
            lua.create_async_function(move |lua, ()| {
                let weak = weak.clone();
                async move {
                    let Some(h) = weak.upgrade() else { return Ok(Value::Nil) };
                    let r = h.reload_config().await.map_err(|e| mlua::Error::runtime(e.to_string()))?;
                    mare_shared::lua::json_to_lua(&lua, &r)
                }
            })?,
        )?;
        Ok(())
    }

    /// Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow
    /// list becomes a `net/approval` policy vote (fail-closed; nobody listening = refused).
    /// `allow_session` / `allow_amend` are cached per session and host:port (Codex
    /// `HostApprovalKey`); every outcome is reported as `net/approval-result`.
    /// Child-agent lifecycle (mare.agent.spawn) → `agent/child-start {id, label}` /
    /// `agent/child-end {id, ok}` on this host's kernel.
    fn forward_child_events(self: &Arc<Self>) {
        let rx =
            self.lua().app_data_ref::<agent::ChildEventsRx>().and_then(|r| r.0.lock().ok().and_then(|mut g| g.take()));
        let Some(mut rx) = rx else { return };
        // child approvals: answered one at a time, in arrival order (queued, never dropped)
        let (atx, mut arx) = tokio::sync::mpsc::unbounded_channel::<agent::ChildApproval>();
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            while let Some(a) = arx.recv().await {
                match weak.upgrade() {
                    Some(h) => h.answer_child_approval(a).await,
                    None => {
                        let _ = a.reply.send(child_unavailable("the parent session ended"));
                    }
                }
            }
        });
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            while let Some(ev) = rx.recv().await {
                let Some(h) = weak.upgrade() else { break };
                match ev {
                    agent::ChildEvent::Start { id, label } => {
                        h.kernel.emit_json("agent/child-start", serde_json::json!({ "id": id, "label": label })).await
                    }
                    agent::ChildEvent::End { id, ok } => {
                        h.kernel.emit_json("agent/child-end", serde_json::json!({ "id": id, "ok": ok })).await
                    }
                    agent::ChildEvent::Approval(a) => {
                        if let Err(e) = atx.send(*a) {
                            let _ = e.0.reply.send(child_unavailable("the parent session ended"));
                        }
                    }
                }
            }
        });
    }

    /// A sub-agent's approval request (SPEC §5.9 part six), answered with the parent's own rules:
    /// its `tool/approval` listeners (RPC host, plugins) vote; without any, the interactive UI
    /// asks the user (the dialog names the sub-agent and its task); otherwise (headless) it is
    /// `unavailable`, i.e. denied. The call and info carry `origin`
    /// (`{agent_id, id, label?, task?, run_id?, phase?}`); `agent/child-approval` announces the
    /// request and the parent's `tool/approval-result` reports the outcome (with `call.origin`),
    /// so `/permission log`, status integrations and headless exit codes see it like the
    /// parent's own approvals. Ported from Claude Code (sub-agent prompts in the main session,
    /// labelled with the agent) and Kimi CLI (`subagents/runner.py`: the root approval runtime
    /// answers a subagent's requests, tagged with its source).
    async fn answer_child_approval(self: &Arc<Self>, a: agent::ChildApproval) {
        let agent::ChildApproval { origin, mut call, mut info, verdict, reply } = a;
        if reply.is_closed() {
            return; // the child stopped (cancelled) while queued
        }
        for v in [&mut call, &mut info] {
            if !v.is_object() {
                *v = serde_json::json!({});
            }
            v["origin"] = origin.clone();
        }
        let args = call.get("arguments").cloned().unwrap_or_default();
        let s = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        self.kernel
            .emit_json(
                "agent/child-approval",
                serde_json::json!({
                    "origin": origin,
                    "tool": call.get("name"),
                    "command": s(&args, "command"),
                    "path": s(&args, "path"),
                    "reason": verdict.get("reason"),
                }),
            )
            .await;
        let (vote, source) = match self.decide_child_approval(&call, &info, &verdict).await {
            Ok(v) => v,
            Err(e) => (
                serde_json::json!({ "decision": "deny", "reason": format!("sub-agent approval failed: {e}") }),
                "error",
            ),
        };
        let decision = match (s(&vote, "decision").as_deref(), vote.get("unavailable"), vote.get("abort")) {
            (Some("allow"), _, _) => s(&vote, "grant").unwrap_or_else(|| "allow".into()),
            (_, Some(serde_json::Value::Bool(true)), _) => "unavailable".into(),
            (_, _, Some(serde_json::Value::Bool(true))) => "abort".into(),
            _ => "deny".into(),
        };
        self.kernel
            .emit_json(
                "tool/approval-result",
                serde_json::json!({
                    "call": call,
                    "info": info,
                    "decision": decision,
                    "amendment": vote.get("amendment"),
                    "source": source,
                    "reason": vote.get("reason"),
                    "origin": origin,
                }),
            )
            .await;
        let _ = reply.send(vote);
    }

    /// -> (policy vote for the child, who answered: "policy" | "user" | "none")
    async fn decide_child_approval(
        self: &Arc<Self>,
        call: &serde_json::Value,
        info: &serde_json::Value,
        verdict: &serde_json::Value,
    ) -> mlua::Result<(serde_json::Value, &'static str)> {
        let lua = self.lua();
        let j = |v: &serde_json::Value| mare_shared::lua::json_to_lua(lua, v);
        if self.kernel.listener_count("tool/approval") > 0 {
            let v = self
                .kernel
                .policy("tool/approval", MultiValue::from_vec(vec![j(call)?, j(info)?, j(verdict)?]))
                .await?;
            let mut out = serde_json::json!({ "decision": v.get::<String>("decision")? });
            if out["decision"] == "ask" {
                // nobody decided: not an approval
                out = serde_json::json!({ "decision": "deny", "reason": "nobody approved the request" });
            }
            for k in ["grant", "reason"] {
                if let Some(x) = v.get::<Option<String>>(k)? {
                    out[k] = x.into();
                }
            }
            for k in ["abort", "unavailable"] {
                if v.get::<Option<bool>>(k)?.unwrap_or(false) {
                    out[k] = true.into();
                }
            }
            if out["decision"] == "allow"
                && let Value::Table(a) = v.get::<Value>("amendment")?
            {
                out["amendment"] = mare_shared::lua::lua_to_json(lua, Value::Table(a))?;
            }
            return Ok((out, "policy"));
        }
        let connected: bool = lua.load("return mare.ui.connected()").set_name("=child_approval").eval()?;
        if !connected {
            // SPEC §3.2: nobody can answer → `unavailable` (a recorded deny), same as the parent
            return Ok((child_unavailable("approval required but nobody can answer (headless)"), "none"));
        }
        let dialog: Function = lua.load(CHILD_APPROVAL_DIALOG).set_name("=child_approval").eval()?;
        // one dialog at a time: wait for open dialogs to close; if ours is replaced by another
        // one (it ends without an answer while another started), ask again afterwards
        for _ in 0..10 {
            self.waits.until_idle().await;
            let before = self.waits.started.get();
            // (choice, key, the reason typed after an explicit deny)
            let (choice, key, why): (Option<String>, Option<String>, Option<String>) =
                dialog.call_async((j(call)?, j(info)?, j(verdict)?)).await?;
            let replaced = choice.is_none() && self.waits.started.get() > before + 1;
            if replaced {
                continue;
            }
            let d = if key.as_deref() == Some("ctrl+c") {
                "abort".to_string()
            } else {
                choice.unwrap_or_else(|| "deny".into())
            };
            let vote = match d.as_str() {
                "allow" | "allow_session" | "allow_amend" => {
                    let mut v = serde_json::json!({ "decision": "allow", "grant": d });
                    if d == "allow_amend"
                        && let Some(a) = verdict.get("amendment").filter(|a| a.is_object())
                    {
                        v["amendment"] = a.clone();
                    }
                    v
                }
                "abort" => serde_json::json!({ "decision": "deny", "abort": true, "reason": "declined by the user" }),
                _ => {
                    let reason = match why {
                        Some(w) => format!("declined by the user: {w}"),
                        None => "declined by the user".to_string(),
                    };
                    serde_json::json!({ "decision": "deny", "reason": reason })
                }
            };
            return Ok((vote, "user"));
        }
        Ok((serde_json::json!({ "decision": "deny", "reason": "the approval dialog kept being replaced" }), "user"))
    }

    fn install_net_approver(self: &Arc<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<mare_binding::netproxy::NetAsk>();
        mare_binding::netproxy::set_approver(Some(tx));
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            let mut cache: std::collections::HashSet<(String, String, u16)> = Default::default();
            while let Some(ask) = rx.recv().await {
                let Some(h) = weak.upgrade() else {
                    let _ = ask.reply.send(false);
                    continue;
                };
                let sid = h
                    .call_service("session", "info", MultiValue::new())
                    .await
                    .ok()
                    .and_then(|mv| mv.into_iter().next())
                    .and_then(|v| match v {
                        Value::Table(t) => t.get::<Option<String>>("id").ok().flatten(),
                        _ => None,
                    })
                    .unwrap_or_default();
                let key = (sid, ask.host.clone(), ask.port);
                if cache.contains(&key) {
                    let _ = ask.reply.send(true);
                    continue;
                }
                let (allowed, decision) = match h.ask_net(&ask.host, ask.port).await {
                    Ok((d, grant)) => {
                        let ok = d == "allow";
                        if ok && (grant == "allow_session" || grant == "allow_amend") {
                            cache.insert(key);
                        }
                        (ok, if ok { grant } else { d })
                    }
                    Err(_) => (false, "deny".to_string()),
                };
                h.kernel
                    .emit_json(
                        "net/approval-result",
                        serde_json::json!({ "host": ask.host, "port": ask.port, "decision": decision }),
                    )
                    .await;
                let _ = ask.reply.send(allowed);
            }
        });
    }

    async fn ask_net(&self, host: &str, port: u16) -> mlua::Result<(String, String)> {
        // nobody listening: nobody approved it (an empty policy would otherwise mean allow)
        if self.kernel.listener_count("net/approval") == 0 {
            // nobody can answer (SPEC §3.2): refused, reported as `unavailable`
            return Ok(("unavailable".into(), String::new()));
        }
        let lua = self.lua();
        let req = lua.create_table()?;
        req.set("host", host)?;
        req.set("port", port)?;
        let v = self.kernel.policy("net/approval", MultiValue::from_vec(vec![Value::Table(req)])).await?;
        let mut d: String = v.get("decision")?;
        if v.get::<Option<bool>>("unavailable")?.unwrap_or(false) {
            d = "unavailable".into();
        }
        Ok((d, v.get::<Option<String>>("grant")?.unwrap_or_else(|| "allow".into())))
    }

    /// `/reload config`: re-run init.lua (+ trusted project config), diff against the current
    /// effective config, reload only plugins whose opts changed and notify changed core options.
    /// Returns `{changed = {...}, reloaded = {...}, warnings = {...}}`.
    pub async fn reload_config(self: &Arc<Self>) -> Result<serde_json::Value> {
        let _reload_guard = self.reload_gate.try_lock().map_err(|_| {
            anyhow::anyhow!("reload already in progress or a model request is active; retry afterwards")
        })?;
        self.reload_active.set(true);
        let _activity = ReloadActivity(&self.reload_active);
        self.reload_epoch.set(self.reload_epoch.get().wrapping_add(1));
        let (old, new, mut changed) = self.reevaluate().await?;
        // plugins whose opts changed → reload just those (and their dependents)
        let empty = serde_json::json!({});
        let po = old.get("plugins").unwrap_or(&empty);
        let pn = new.get("plugins").unwrap_or(&empty);
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for o in [po, pn] {
            if let Some(m) = o.as_object() {
                names.extend(m.keys().cloned());
            }
        }
        names.extend(self.reload_pending.borrow().iter().cloned());
        let definitions = self.kernel.def_names();
        self.reload_pending.borrow_mut().retain(|name| definitions.contains(name));
        for n in &names {
            if po.get(n) != pn.get(n) && definitions.contains(n) {
                changed.push(format!("plugins.{n}"));
                // Mark every changed plugin before the first await so cancellation cannot lose
                // work later in the list after the new config has already been committed.
                self.reload_pending.borrow_mut().insert(n.clone());
            }
        }
        let mut reloaded = vec![];
        let mut failures = vec![];
        for n in names {
            if self.reload_pending.borrow().contains(&n) && definitions.contains(&n) {
                match self.kernel.reload_report_in_host_transaction(Some(&n)).await {
                    Ok(report) => {
                        reloaded.extend(report.applied);
                        if report.failures.is_empty() {
                            self.reload_pending.borrow_mut().remove(&n);
                        } else {
                            failures.extend(report.failures);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("reload {n}: {e}");
                        failures.push(format!("plugin {n} reload failed: {e}"));
                    }
                }
            }
        }
        reloaded.sort();
        reloaded.dedup();
        let warnings = self.finish_reevaluate(&new, &changed)?;
        Ok(serde_json::json!({ "changed": changed, "reloaded": reloaded, "warnings": warnings, "failures": failures }))
    }

    /// Full `/reload` (SPEC §3.2, §3.3 "`/reload` 也处理新增和删除的包", §3.6 part five): init.lua
    /// runs again, newly declared packages are installed, plugins of added packages start and
    /// those of removed packages are disposed, everything else reloads (a plugin whose new
    /// definition fails keeps its old one), then packages' `config()` runs again. Emits
    /// `reload/done {added, removed, reloaded, notices}`.
    pub async fn reload_all(self: &Arc<Self>) -> Result<serde_json::Value> {
        let _reload_guard = self.reload_gate.try_lock().map_err(|_| {
            anyhow::anyhow!("reload already in progress or a model request is active; retry afterwards")
        })?;
        self.reload_active.set(true);
        let _activity = ReloadActivity(&self.reload_active);
        self.reload_epoch.set(self.reload_epoch.get().wrapping_add(1));
        let mut notices: Vec<String> = vec![];
        let mut changed = vec![];
        let config = if self.reload.load_init {
            let (_, new, ch) = self.reevaluate().await?;
            changed = ch;
            new
        } else {
            self.kernel.config()
        };
        self.reload_full_incomplete.set(true);
        let mut incomplete = false;
        // Full reload has several suspension points. If it fails or is cancelled, keep the
        // affected definitions eligible for a later config reload even with unchanged options.
        self.reload_pending.borrow_mut().extend(self.kernel.def_names());
        if self.reload.load_init && !self.reload.no_user_plugins {
            // progress in the activity area while new packages install (SPEC §3.3)
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let ui = self.ui.clone();
            let shown = async move {
                let mut any = false;
                while let Some(line) = rx.recv().await {
                    any = true;
                    ui.send(mare_shared::ui::UiCmd::Working { label: Some(line), detail: None });
                }
                if any {
                    ui.send(mare_shared::ui::UiCmd::Working { label: None, detail: None });
                }
            };
            let ((package_notices, package_failed), ()) =
                tokio::join!(install_packages(&config, &self.cancel, Some(tx)), shown);
            incomplete |= package_failed;
            notices.extend(package_notices);
        }
        let defs = wanted_defs(
            &self.kernel,
            &config,
            &self.cwd,
            self.reload.project_trusted.get(),
            self.reload.no_user_plugins,
            &mut |_, e| {
                incomplete = true;
                notices.push(e)
            },
        );
        let (added, removed, replaced) = self.kernel.sync_defs(defs).await;
        if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "init", &config).await;
            incomplete |= !problems.is_empty();
            notices.extend(problems);
        }
        let report = self.kernel.reload_report_in_host_transaction(None).await?;
        let reloaded = report.applied;
        if report.failures.is_empty() {
            self.reload_pending.borrow_mut().clear();
        } else {
            incomplete = true;
            notices.extend(report.failures);
        }
        if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "config", &config).await;
            incomplete |= !problems.is_empty();
            notices.extend(problems);
            notices.extend(self.finish_reevaluate(&config, &changed)?);
        }
        self.reload_full_incomplete.set(incomplete);
        // a completed full reload replaces what startup couldn't do: its own failures (if any)
        // keep blocking as an incomplete reload
        self.startup_blocked.replace(None);
        self.plugin_failures.borrow_mut().clear();
        if !incomplete {
            let startup = self.startup_problems.take();
            self.kernel.retain_problems(|p| !startup.iter().any(|s| s == p));
            self.kernel.clear_handler_errors();
        }
        let out = serde_json::json!({
            "added": added,
            "removed": removed,
            "replaced": replaced,
            "reloaded": reloaded,
            "notices": notices,
        });
        self.kernel.emit_json("reload/done", out.clone()).await;
        Ok(out)
    }

    /// Run init.lua (+ the trusted project's) again: returns (old config, new config, changed
    /// core option names). Plugins are not touched.
    async fn reevaluate(self: &Arc<Self>) -> Result<(serde_json::Value, serde_json::Value, Vec<String>)> {
        if !self.reload.load_init {
            anyhow::bail!("config reload is unavailable (started without user config)");
        }
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        let old = self.kernel.config();
        // Keep table identities and raw entries, including cycles and function values. Lua code
        // can retain a direct reference to the committed config across a yielding evaluation;
        // abort the replacement if such a reference was mutated instead of losing that update.
        let unchanged: Function = lua
            .load(r#"local root, options = ...
              local records = {}
              local pending = { root, options }
              while #pending > 0 do
                local t = table.remove(pending)
                if type(t) == 'table' and not records[t] then
                  local entries = {}
                  records[t] = { entries = entries, mt = getmetatable(t) }
                  for k, v in next, t do
                    entries[k] = v
                    if type(k) == 'table' then pending[#pending+1] = k end
                    if type(v) == 'table' then pending[#pending+1] = v end
                  end
                end
              end
              return function()
                for t, snapshot in pairs(records) do
                  if not rawequal(getmetatable(t), snapshot.mt) then return false end
                  local seen = 0
                  for k, v in next, t do
                    local old = snapshot.entries[k]
                    if not rawequal(v, old) and not (type(v) == 'number' and type(old) == 'number' and v ~= v and old ~= old) then return false end
                    seen = seen + 1
                  end
                  local count = 0
                  for _ in next, snapshot.entries do count = count + 1 end
                  if seen ~= count then return false end
                end
                return true
              end"#)
            .set_name("@core/config_conflict_snapshot")
            .call((mare.get::<Value>("config")?, mare.get::<Value>("options")?))?;
        // Preserve the live config API and subscriptions until the replacement has evaluated.
        // Plugin config APIs may install functions in nested namespaces; their assignments are
        // recorded separately so a failed evaluation can restore those namespaces too.
        let fields = [
            "config",
            "_sources",
            "_warnings",
            "_layer",
            "_on_now",
            "_layer_runtime",
            "_option_changed",
            "_pending_on",
            "_on_unsub",
            "_config_keymaps",
            "_config_components",
            "_in_config",
            "_config_coroutine",
            "_plugin_defaults",
            "_closest",
            "_warn",
            "_merge",
            "_deepcopy",
            "setup",
            "plugin",
            "packages",
            "_finalize_packages",
            "o",
            "builtins",
            "on",
            "config_sensitive",
            "config_sensitive_paths",
            "_config_api_undo",
            "_config_stage",
            "_config_previous_keymaps",
            "_config_old_sources",
            "_config_current_view",
        ];
        let saved: Vec<(&str, Value)> =
            fields.iter().map(|key| Ok((*key, mare.raw_get::<Value>(*key)?))).collect::<mlua::Result<_>>()?;
        let previous_keymaps: Value = mare.get("_config_keymaps")?;
        let keymap: Table = mare.get("keymap")?;
        let snapshot: Function = keymap.get("_config_snapshot")?;
        let keymap_snapshot: Value = snapshot.call(previous_keymaps.clone())?;
        let functions_snapshot = mare_shared::lua::snapshot_config_fns(&lua)?;
        let old_unsubs: Value = mare.get("_on_unsub")?;
        let old_components: Value = mare.get("_config_components")?;
        let undo = lua.create_table()?;
        let mut rollback = ConfigEvalRollback {
            lua: lua.clone(),
            mare: mare.clone(),
            saved,
            previous_keymaps,
            restore_keymaps: keymap.get("_config_restore")?,
            keymap_snapshot,
            old_keymaps_removed: false,
            previous_components: old_components.clone(),
            undo: undo.clone(),
            functions_snapshot,
            committed: false,
        };
        for k in ["_layer_runtime", "_option_changed"] {
            mare.set(k, Value::Nil)?;
        }
        mare.set("_warnings", lua.create_table()?)?;
        mare.set("_pending_on", lua.create_table()?)?;
        mare.set("_plugin_defaults", lua.create_table()?)?;
        mare.set("_config_api_undo", undo)?;
        mare.set("_config_old_sources", mare.get::<Value>("_sources")?)?;
        mare.set("_config_stage", lua.create_table()?)?;
        mare.set("_config_previous_keymaps", rollback.previous_keymaps.clone())?;
        let new =
            evaluate_config(&lua, &mare, &self.cwd, self.reload.project_trusted.get(), &self.reload.cli, None).await?;
        if !unchanged.call::<bool>(())? {
            anyhow::bail!("config changed during reload; retry after concurrent updates finish");
        }
        mare.set("_config_old_sources", Value::Nil)?;
        mare.set("_config_api_undo", Value::Nil)?;
        let stage: Table = mare.get("_config_stage")?;
        for entry in stage.sequence_values::<Table>() {
            let entry = entry?;
            if let Some(validate) = entry.get::<Option<Function>>("validate")? {
                validate.call::<()>(())?;
            }
        }
        rollback.old_keymaps_removed = true;
        if let Value::Table(previous) = &rollback.previous_keymaps {
            let remove: Function = keymap.get("remove")?;
            for handle in previous.sequence_values::<Value>() {
                remove.call::<()>(handle?)?;
            }
        }
        mare.set("_config_stage", Value::Nil)?;
        for entry in stage.sequence_values::<Table>() {
            entry?.get::<Function>("commit")?.call::<()>(())?;
        }
        mare.set("_config_previous_keymaps", Value::Nil)?;
        if let Some(view) = mare.get::<Option<Table>>("_config_current_view")? {
            let update: Function = lua
                .load(
                    r#"return function(mare, view)
              local views = rawget(mare, '_config_views')
              if not views then views = setmetatable({}, { __mode = 'k' }); rawset(mare, '_config_views', views) end
              views[view] = true
              for v in pairs(views) do rawset(v, 'config', mare.config) end
            end"#,
                )
                .eval()?;
            update.call::<()>((mare.clone(), view))?;
            mare.set("_config_current_view", Value::Nil)?;
        }
        // There are no suspension points between committing and removing the old registrations.
        rollback.committed = true;
        if let Value::Table(components) = old_components {
            for remove in components.sequence_values::<Function>().flatten() {
                let _ = remove.call::<()>(());
            }
        }
        if let Value::Table(unsubs) = old_unsubs {
            for f in unsubs.sequence_values::<Function>().flatten() {
                let _ = f.call::<()>(());
            }
        }
        self.kernel.set_config(new.clone());
        // Publish config subscriptions in the same non-yielding commit as the other managed
        // registrations; plugin reloads below may suspend for an arbitrary amount of time.
        self.install_config_runtime()?;
        let mut changed = vec![];
        let keys: std::collections::BTreeSet<&String> = old
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
            .chain(new.as_object().into_iter().flat_map(|o| o.keys()))
            .collect();
        for k in keys {
            if k != "plugins" && old.get(k) != new.get(k) {
                changed.push(k.clone());
            }
        }
        Ok((old, new, changed))
    }

    /// After [`Self::reevaluate`], report changed core options (theme next frame, prompt
    /// sections next request) and return the config warnings.
    fn finish_reevaluate(self: &Arc<Self>, new: &serde_json::Value, changed: &[String]) -> Result<Vec<String>> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        if let Ok(f) = mare.get::<Function>("_option_changed") {
            for k in changed {
                if !k.starts_with("plugins.") {
                    let v = mare_shared::lua::json_to_lua(&lua, new.get(k).unwrap_or(&serde_json::Value::Null))?;
                    let _ = f.call::<()>((k.clone(), v));
                }
            }
        }
        mare_shared::lua::retire_config_fns(&lua)?;
        Ok(mare.get::<Option<Vec<String>>>("_warnings")?.unwrap_or_default())
    }

    /// Apply the answer to the trust overlay. `Trust` saves the decision and loads the project's
    /// protected resources into the running session: init.lua again with the project's
    /// `.mare/init.lua` (plugins whose options changed reload), `.mare/plugins` (added, or
    /// replacing a same-named plugin), and the context plugin again (project skills, prompt
    /// templates, SYSTEM.md / APPEND_SYSTEM.md). The permission preset keeps the untrusted start
    /// for this session (SPEC §5.9). Emits `trust/changed {trusted, saved}`.
    pub async fn answer_trust(self: &Arc<Self>, choice: TrustChoice) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        let args: Option<Table> = mare.get("args")?;
        match choice {
            TrustChoice::NotNow => {}
            TrustChoice::DontTrust => {
                mare_config::trust::set(&self.cwd, false)?;
                if let Some(a) = &args {
                    a.set("trust", "untrusted")?;
                }
            }
            TrustChoice::Trust => {
                mare_config::trust::set(&self.cwd, true)?;
                // --no-plugins / --clean: nothing project-level loads this session
                if !self.reload.no_user_plugins {
                    self.load_trusted_project().await?;
                }
            }
        }
        let trusted = choice == TrustChoice::Trust && !self.reload.no_user_plugins;
        self.kernel
            .emit_json(
                "trust/changed",
                serde_json::json!({ "trusted": trusted, "saved": choice != TrustChoice::NotNow }),
            )
            .await;
        Ok(())
    }

    /// Load a newly trusted project's protected resources into the running session (see
    /// [`Host::answer_trust`]).
    async fn load_trusted_project(self: &Arc<Self>) -> Result<()> {
        let mare: Table = self.lua().globals().get("mare")?;
        self.reload.project_trusted.set(true);
        mare.set("trusted", true)?;
        if let Some(a) = mare.get::<Option<Table>>("args")? {
            a.set("trust", "trusted")?;
        }
        if self.reload.load_init
            && let Err(e) = self.reload_config().await
        {
            self.kernel.add_problem(format!("project config: {e:#}"));
            return Err(e.context("loading trusted project configuration"));
        }
        let srcs = loader::dir_sources(&self.cwd.join(".mare").join("plugins"), mare_kernel::Origin::Project, None);
        let mut defs = vec![];
        for src in &srcs {
            match self.kernel.load_def(src) {
                Ok(d) => defs.push(d),
                Err(e) => {
                    self.kernel.add_problem(format!("{e}"));
                    return Err(e.context("loading trusted project plugin"));
                }
            }
        }
        for name in self.kernel.merge_defs(defs) {
            if let Err(e) = self.kernel.reload(Some(&name)).await {
                self.kernel.add_problem(format!("{e}"));
                return Err(e.context("reloading trusted project plugin"));
            }
        }
        self.kernel.start().await?;
        let failed: Vec<_> = self
            .kernel
            .plugin_status()
            .into_iter()
            .filter(|(_, origin, active)| origin == "project" && !active)
            .map(|(name, _, _)| name)
            .collect();
        if !failed.is_empty() {
            anyhow::bail!("trusted project plugins failed to start: {}", failed.join(", "));
        }
        if self.kernel.def_names().iter().any(|n| n == "context")
            && let Err(e) = self.kernel.reload(Some("context")).await
        {
            self.kernel.add_problem(format!("{e}"));
        }
        Ok(())
    }

    /// Finish the trust decision once the user-level plugins run (SPEC §3.3 part four, pi
    /// `coding-agent/docs/security.md` order: command line → plugins → nearest saved decision →
    /// global default). Unless `--approve` / `--no-approve` decided:
    ///
    /// 1. `trust/resolve` (waterfall `{cwd, resources, saved, default, decision = nil}`): the first
    ///    listener that sets `decision` to true / false owns the decision. It is applied for this
    ///    session and not saved: a project it trusts loads now, one it distrusts while a saved
    ///    decision or the default had loaded it is reloaded without its resources.
    /// 2. otherwise a folder still undecided follows `trust_default` as configured (init.lua
    ///    included): "trust" loads it now, "distrust" keeps it untrusted without asking.
    ///
    /// Returns true when nothing decided and the default is to ask: the TUI shows the trust
    /// overlay, headless says the resources were skipped. Emits `trust/changed {trusted, saved =
    /// false, source = "plugin"|"default"}` when it decides.
    pub async fn settle_trust(self: &Arc<Self>) -> Result<bool> {
        let mare: Table = self.lua().globals().get("mare")?;
        let args: Option<Table> = mare.get("args")?;
        let arg_str = |k: &str| args.as_ref().and_then(|a| a.get::<Option<String>>(k).ok().flatten());
        let pending = args.as_ref().and_then(|a| a.get::<Option<bool>>("trust_pending").ok().flatten()) == Some(true);
        // older callers pass only `trust_pending`
        let source = arg_str("trust_source").unwrap_or_else(|| (if pending { "pending" } else { "" }).to_string());
        let undecided = matches!(source.as_str(), "pending" | "undecided");
        if self.reload.no_user_plugins || !(undecided || matches!(source.as_str(), "saved" | "default")) {
            return Ok(pending);
        }
        let config = self.kernel.config();
        let default = config
            .get("trust_default")
            .and_then(|v| v.as_str())
            .and_then(mare_config::trust::DefaultTrust::parse)
            .unwrap_or_default();
        if self.kernel.listener_count("trust/resolve") > 0 {
            let resources: serde_json::Map<String, serde_json::Value> = mare_config::trust::summarize(&self.cwd)
                .into_iter()
                .map(|(k, n)| (k.to_string(), serde_json::json!(n)))
                .collect();
            let ev = serde_json::json!({
                "cwd": self.cwd.to_string_lossy(),
                "resources": resources,
                "saved": mare_config::trust::decision(&self.cwd),
                "default": default.name(),
            });
            let lua = self.lua();
            let v = mare_shared::lua::json_to_lua(lua, &ev)?;
            let out = self.kernel.waterfall("trust/resolve", v, MultiValue::new()).await;
            let decided = match out {
                Value::Table(t) => t.get::<Option<bool>>("decision").ok().flatten(),
                _ => None,
            };
            if let Some(trusted) = decided {
                self.apply_trust(trusted, "plugin").await?;
                return Ok(false);
            }
        }
        match (undecided, default) {
            (true, mare_config::trust::DefaultTrust::Trust) => self.apply_trust(true, "default").await?,
            (true, mare_config::trust::DefaultTrust::Distrust) => self.apply_trust(false, "default").await?,
            (true, mare_config::trust::DefaultTrust::Ask) => return Ok(true),
            (false, _) => {}
        }
        Ok(false)
    }

    /// A decision by a plugin or the default for this session only (nothing saved).
    async fn apply_trust(self: &Arc<Self>, trusted: bool, source: &str) -> Result<()> {
        let mare: Table = self.lua().globals().get("mare")?;
        let was = self.reload.project_trusted.get();
        if trusted && !was {
            self.load_trusted_project().await?;
        } else if !trusted && was {
            // loaded already (a saved decision or the default): reload without the project
            self.reload.project_trusted.set(false);
            mare.set("trusted", false)?;
            self.reload_all().await?;
        }
        if let Some(a) = mare.get::<Option<Table>>("args")? {
            a.set("trust", if trusted { "trusted" } else { "untrusted" })?;
            a.set("trust_pending", false)?;
        }
        self.kernel
            .emit_json("trust/changed", serde_json::json!({ "trusted": trusted, "saved": false, "source": source }))
            .await;
        Ok(())
    }

    /// Call `service:method(...)` with the root ctx as caller.
    pub async fn call_service(&self, service: &str, method: &str, args: MultiValue) -> Result<MultiValue> {
        let proxy = self.kernel.service_proxy(service, Value::UserData(self.root.clone()))?;
        let Value::Table(t) = proxy else {
            anyhow::bail!("service `{service}` is not available");
        };
        let f: Function = t.get(method).with_context(|| format!("{service}:{method}"))?;
        let mut a = MultiValue::new();
        a.push_back(Value::Table(t));
        a.extend(args);
        Ok(f.call_async::<MultiValue>(a).await?)
    }

    fn json(&self, v: &serde_json::Value) -> Result<Value> {
        Ok(mare_shared::lua::json_to_lua(self.lua(), v)?)
    }

    // Frontend contract (dsh-style): the host does not know which plugin runs the agent loop.
    // It speaks `frontend/*` events — prompt / steer / follow-up / abort / busy / state — and
    // whichever plugin implements the contract (the builtin `agent`) answers them.

    async fn frontend(&self, event: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
        if self.kernel.listener_count(event) == 0 {
            anyhow::bail!("no plugin implements `{event}` (is the agent plugin disabled?)");
        }
        let v = self.json(&payload)?;
        let r = self.kernel.bail(event, MultiValue::from_vec(vec![v])).await;
        Ok(mare_shared::lua::lua_to_json(self.lua(), r)?)
    }

    /// Run one prompt to completion. Returns `{text, messages, usage, error?}` as JSON.
    pub async fn prompt(&self, text: &str, opts: serde_json::Value) -> Result<serde_json::Value> {
        self.frontend("frontend/prompt", serde_json::json!({ "text": text, "opts": opts })).await
    }

    /// Continue an interrupted turn from the existing context (no new user message).
    pub async fn continue_turn(&self) -> Result<serde_json::Value> {
        self.frontend("frontend/continue", serde_json::json!({})).await
    }

    pub async fn steer(&self, text: &str) -> Result<()> {
        self.frontend("frontend/steer", serde_json::json!({ "text": text })).await.map(|_| ())
    }

    pub async fn follow_up(&self, text: &str) -> Result<()> {
        self.frontend("frontend/follow-up", serde_json::json!({ "text": text })).await.map(|_| ())
    }

    pub async fn abort(&self) -> Result<()> {
        self.frontend("frontend/abort", serde_json::json!({})).await.map(|_| ())
    }

    pub async fn is_busy(&self) -> bool {
        matches!(self.frontend("frontend/busy", serde_json::json!({})).await, Ok(serde_json::Value::Bool(true)))
    }

    /// User input from an interactive frontend (commands, steer, prompt...). Handled by plugins.
    pub async fn submit(&self, text: &str) {
        self.submit_with(text, vec![]).await
    }

    /// Submit with image attachments (`{type="image", data, mime}` blocks).
    pub async fn submit_with(&self, text: &str, images: Vec<serde_json::Value>) {
        let t = match self.lua().create_table() {
            Ok(t) => t,
            Err(_) => return,
        };
        let _ = t.set("text", text);
        if !images.is_empty()
            && let Ok(v) = mare_shared::lua::json_to_lua(self.lua(), &serde_json::Value::Array(images))
        {
            let _ = t.set("images", v);
        }
        self.kernel.emit("input/submit", MultiValue::from_vec(vec![Value::Table(t)])).await;
    }

    pub async fn emit_json(&self, event: &str, payload: serde_json::Value) {
        self.kernel.emit_json(event, payload).await
    }

    pub async fn bail_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        self.kernel.bail_json(event, payload).await
    }

    /// Snapshot of agent state for RPC `get_state`.
    pub async fn state(&self) -> serde_json::Value {
        self.frontend("frontend/state", serde_json::json!({}))
            .await
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }))
    }

    pub async fn shutdown(&self) {
        // package operations (git) the host started stop now (SPEC §3.3: cancellable)
        self.cancel.cancel();
        self.kernel.emit("app/shutdown", MultiValue::new()).await;
        self.kernel.shutdown().await;
    }

    /// Working directory of this host.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    pub fn service_table(&self, name: &str) -> Option<Table> {
        match self.kernel.service(name) {
            Some(Value::Table(t)) => Some(t),
            _ => None,
        }
    }
}

/// The vote a child gets when nobody can answer (SPEC §3.2: a recorded deny).
fn child_unavailable(reason: &str) -> serde_json::Value {
    serde_json::json!({ "decision": "deny", "unavailable": true, "reason": reason })
}

/// The parent's dialog for a sub-agent's approval: the same choices as the tools service's own
/// dialog, titled with the sub-agent and its task. Returns (choice | nil, key, reason | nil): an
/// explicit Deny asks why, and the reason reaches the child's tool result.
const CHILD_APPROVAL_DIALOG: &str = r#"
return function(call, info, verdict)
    local o = call.origin or {}
    local who = tostring(o.label or o.agent_id or "sub-agent")
    if o.task then
        who = who .. " · " .. tostring(o.task)
    end
    local a = call.arguments or {}
    local what = a.command or a.path
    what = what and (": " .. tostring(what)) or ""
    if #what > 120 then
        what = what:sub(1, 119) .. "…"
    end
    local items = { "Allow once (y)", "Allow for this session (a)" }
    local choices = { "allow", "allow_session" }
    local keys = {
        { key = "ctrl+c", label = "deny and stop" },
        { key = "y", label = "allow once" },
        { key = "a", label = "this session" },
    }
    local by_key = { y = "allow", a = "allow_session", n = "deny" }
    if verdict and verdict.amendment then
        items[#items + 1] = "Allow and remember (A): " .. tostring(verdict.amendment.description or "this rule")
        choices[#choices + 1] = "allow_amend"
        keys[#keys + 1] = { key = "A", label = "remember" }
        by_key.A = "allow_amend"
    end
    keys[#keys + 1] = { key = "n", label = "deny" }
    items[#items + 1] = "Deny, and tell the sub-agent why (n)"
    choices[#choices + 1] = "deny"
    items[#items + 1] = "Deny and stop the sub-agent's turn (ctrl+c)"
    choices[#choices + 1] = "abort"
    -- an explicit Deny (not Esc, not Ctrl+C) asks why, as the main approval box does: the child's
    -- model reads it in the tool result; Enter on an empty line or Esc skips it
    local function why()
        local w = mare.ui.input({
            title = "Tell the sub-agent why (optional — Enter to skip)",
            placeholder = "e.g. use the staging database instead",
        })
        w = type(w) == "string" and mare.text.sanitize(w):match("^%s*(.-)%s*$") or ""
        return w ~= "" and w or nil
    end
    local i, _, key = mare.ui.select({
        wait_kind = "approval",
        origin = o,
        title = ("[%s] Allow %s%s%s?%s"):format(
            who,
            tostring(call.name),
            what,
            (info and info.unconfined) and " (runs outside the local sandbox)" or "",
            (verdict and verdict.reason) and ("  " .. tostring(verdict.reason)) or ""
        ),
        items = items,
        keys = keys,
    })
    local choice
    if key and by_key[key] then
        choice, key = by_key[key], nil
    else
        choice = i and choices[i] or nil
    end
    if choice == "deny" and key ~= "ctrl+c" then
        return choice, key, why()
    end
    return choice, key, nil
end
"#;

/// Evaluate the configuration in the host VM with the six layers of SPEC §9.1, low → high:
/// option defaults < state.json < user init.lua < project .mare/init.lua < env `MARE_<OPTION>`
/// < CLI (`--model`, `--set k=v`, …). Records each key's source in `mare._sources` for `/config`.
async fn evaluate_config(
    lua: &mlua::Lua,
    mare: &Table,
    cwd: &std::path::Path,
    project_trusted: bool,
    cli: &serde_json::Value,
    errors: Option<&mut Vec<(PathBuf, String)>>,
) -> Result<serde_json::Value> {
    mare_shared::lua::begin_config_eval(lua)?;
    let old_options: Value = mare.get("o")?;
    let old_config: Value = mare.get("config")?;
    let c = lua.create_table()?;
    mare.set("config", c.clone())?;
    mare.set("_sources", lua.create_table()?)?;
    lua.load(mare_config::CONFIG_API).set_name("@core/config_api").call::<()>((mare.clone(), c.clone()))?;
    let new_options: Value = mare.get("o")?;
    let mut options_proxy = None;
    if !mare.get::<Value>("_config_stage")?.is_nil() && !old_options.is_nil() {
        // Config executes in a Lua coroutine and may yield. Until commit, runtime reads must
        // continue through the old option proxy while the config coroutine sees its own values.
        let proxy: Table = lua
            .load(
                r#"local mare, old, new = ...
                local function current()
                  if mare._in_config and mare._config_coroutine == coroutine.running() then return new end
                  return old
                end
                local wrapped = setmetatable({}, {__mode = 'k'})
                local function readonly(value)
                  if type(value) ~= 'table' then return value end
                  if wrapped[value] then return wrapped[value] end
                  local proxy = {}
                  wrapped[value] = proxy
                  return setmetatable(proxy, {
                    __index = function(_, k) return readonly(value[k]) end,
                    __newindex = function() error('option update unavailable during config reload; retry afterwards', 2) end,
                    __len = function() return #value end,
                    __pairs = function()
                      local iter, state, key = pairs(value)
                      return function()
                        local k, v = iter(state, key)
                        key = k
                        if k ~= nil then return k, readonly(v) end
                      end
                    end,
                  })
                end
                return setmetatable({}, {
                  __index = function(_, k)
                    local options = current()
                    local value = options[k]
                    if options == old then return readonly(value) end
                    return value
                  end,
                  __newindex = function(_, k, v)
                    local options = current()
                    if options == old then error('option update unavailable during config reload; retry afterwards', 2) end
                    options[k] = v
                  end,
                  __pairs = function()
                    local options = current()
                    if options ~= old then return pairs(options) end
                    return pairs(readonly(options))
                  end,
                })"#,
            )
            .set_name("@core/config_options_stage")
            .call((mare.clone(), old_options, new_options.clone()))?;
        mare.set("o", proxy.clone())?;
        options_proxy = Some(proxy);
    }
    let config_view: Option<Table> = if !mare.get::<Value>("_config_stage")?.is_nil() {
        Some(
            lua.load(
                r#"local mare, config = ...
          return setmetatable({ config = config, __mare_config_view = true }, {
            __index = mare,
            __newindex = function(_, k, v) mare[k] = v end,
          })"#,
            )
            .call((mare.clone(), c.clone()))?,
        )
    } else {
        None
    };
    let t_plugin_config = std::time::Instant::now();
    mare_plugin::config_load::install_plugin_config_apis(lua, mare, &c, cwd, project_trusted, config_view.as_ref())?;
    mare_shared::profile::record("config: plugin APIs", t_plugin_config.elapsed());
    if config_view.is_some() {
        // Leave the real table in place for concurrently running plugins, including rawget.
        mare.set("config", old_config)?;
    }
    let mut files = vec![(mare_config::user_init(), "user")];
    if project_trusted {
        files.push((cwd.join(".mare/init.lua"), "project"));
    }
    // keymaps bound by the previous evaluation are dropped so /reload config doesn't stack them
    if mare.get::<Value>("_config_stage")?.is_nil()
        && let Ok(Value::Table(prev)) = mare.get::<Value>("_config_keymaps")
        && let Ok(Value::Table(km)) = mare.get::<Value>("keymap")
        && let Ok(remove) = km.get::<Function>("remove")
    {
        for h in prev.sequence_values::<Value>().flatten() {
            let _ = remove.call::<()>(h);
        }
    }
    mare.set("_config_keymaps", lua.create_table()?)?;
    mare.set("_config_components", lua.create_table()?)?;
    mare.set("_in_config", true)?;
    let t_init_files = std::time::Instant::now();
    let r = mare_plugin::config_load::run_init_files(lua, mare, cwd, &files, config_view.as_ref(), errors).await;
    mare_shared::profile::record("config: init files", t_init_files.elapsed());
    mare.set("_in_config", false)?;
    r?;
    if let Some(view) = config_view {
        mare.set("config", view.get::<Value>("config")?)?;
        mare.set("_config_current_view", view)?;
    }
    if options_proxy.is_some_and(|proxy| mare.get::<Value>("o").ok() == Some(Value::Table(proxy))) {
        mare.set("o", new_options)?;
    }
    // the package declarations of every config file, merged (SPEC §3.3 合并规则)
    mare_plugin::config_load::finalize_packages(mare)?;
    let mut cfg = mare_config::Config {
        value: mare_shared::lua::config_to_json(lua, mare.get::<Value>("config")?)?,
        warnings: vec![],
    };
    if !cfg.value.is_object() {
        cfg.value = serde_json::json!({});
    }
    let sources: Table = mare.get("_sources")?;
    let src = |key: &str, layer: &str| -> mlua::Result<()> {
        let t = lua.create_table()?;
        t.set("layer", layer)?;
        sources.set(key, t)
    };
    for k in cfg.apply_state_defaults() {
        src(&k, "state")?;
    }
    for (k, v) in mare_config::env_overrides() {
        cfg.set_dotted(&k, v);
        src(&k, &format!("env MARE_{}", k.to_uppercase()))?;
    }
    if let Some(obj) = cli.as_object() {
        for k in obj.keys() {
            src(k, "cli")?;
        }
    }
    mare_config::merge_json(&mut cfg.value, cli.clone());
    // refill the table the config API closures write into (no second evaluation of plugin defs)
    let keys: Vec<Value> = c.pairs::<Value, Value>().filter_map(|kv| kv.ok().map(|(k, _)| k)).collect();
    for k in keys {
        c.raw_set(k, Value::Nil)?;
    }
    if let Value::Table(t) = mare_shared::lua::config_to_lua(lua, &cfg.value)? {
        for kv in t.pairs::<Value, Value>() {
            let (k, v) = kv?;
            c.raw_set(k, v)?;
        }
    }
    Ok(cfg.value)
}

/// Packages before plugins load (SPEC §3.3 part three): extras.json renames, missing packages
/// installed (their progress lines go to `progress`, for the activity area; finished installs
/// only to the log), the packages' `types/` mirrored for LuaLS; return problems to the caller.
/// git runs on the blocking pool and stops when `cancel` is cancelled (shutdown) or this future
/// is dropped.
async fn install_packages(
    config: &serde_json::Value,
    cancel: &tokio_util::sync::CancellationToken,
    progress: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> (Vec<String>, bool) {
    let c2 = config.clone();
    let token = cancel.child_token();
    let _guard = token.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        mare_pkg::with_cancel(&token, || {
            let mut n = mare_pkg::migrate_extras_for(&c2);
            let install = mare_pkg::install_missing_with_progress(
                &c2,
                &mut |name| tracing::info!("installed package {name}"),
                &mut |line| {
                    if let Some(p) = &progress {
                        let _ = p.send(line);
                    }
                },
            );
            drop(progress);
            if let Err(e) = mare_pkg::refresh_types(&c2) {
                tracing::warn!("package types not mirrored: {e:#}");
            }
            let problems = mare_pkg::problems(&c2);
            let failed = !install.is_empty() || !problems.is_empty();
            n.extend(install);
            n.extend(problems);
            (n, failed)
        })
    })
    .await
    .unwrap_or_else(|error| (vec![format!("package installation task failed: {error}")], true))
}

/// The plugin definitions this config asks for: every discovered source, minus plugins turned
/// off (`mare.plugin(name, { enabled = false })`) and builtins left out by `mare.builtins`
/// (SPEC §3.5.1). Load errors go to `on_error`.
fn wanted_defs(
    kernel: &Kernel,
    config: &serde_json::Value,
    cwd: &std::path::Path,
    trusted: bool,
    no_user: bool,
    on_error: &mut dyn FnMut(&mare_kernel::PluginSource, String),
) -> Vec<mare_kernel::PluginDef> {
    let mut defs = Vec::new();
    for s in &loader::discover(config, cwd, trusted, no_user) {
        match kernel.load_def(s) {
            Ok(d) => defs.push(d),
            Err(e) => on_error(s, e.to_string()),
        }
    }
    let disabled: Vec<String> = config
        .get("plugins")
        .and_then(|p| p.as_object())
        .map(|t| {
            t.iter()
                .filter(|(_, v)| v.get("enabled").and_then(|e| e.as_bool()) == Some(false))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    defs.retain(|d| !disabled.contains(&d.name));
    defs.retain(|d| d.source.origin != mare_kernel::Origin::Builtin || loader::builtin_enabled(&d.name, config));
    defs
}

/// Run packages' `init(pkg)` (before their plugins load) or `config(pkg, opts)` (after) —
/// lazy.nvim `init` / `config` — for packages that are installed and loadable only (one that
/// failed to install or is blocked by its manifest runs neither). `config = true` means "the
/// default": the package's opts already reach its plugins. Returns the failures.
async fn package_hooks(kernel: &Kernel, which: &str, config: &serde_json::Value) -> Vec<String> {
    let loaded: Vec<(String, String)> = {
        let c = config.clone();
        tokio::task::spawn_blocking(move || {
            mare_pkg::installed(&c).into_iter().map(|p| (p.name, p.dir.to_string_lossy().into_owned())).collect()
        })
        .await
        .unwrap_or_default()
    };
    if loaded.is_empty() {
        return vec![];
    }
    let lua = kernel.lua();
    let run = || -> mlua::Result<mlua::Function> {
        lua.load(
            r#"
local which, loaded = ...
local problems = {}
for _, p in ipairs((mare.config and mare.config.packages) or {}) do
  local f = p[which]
  local dir = loaded[p.name]
  if type(f) == "function" and p.enabled ~= false and dir then
    local info = { name = p.name, display = p.display, dir = dir, subdir = p.subdir }
    local ok, err
    if which == "init" then ok, err = pcall(f, info) else ok, err = pcall(f, info, p.opts or {}) end
    if not ok then
      problems[#problems + 1] = ("package %s: %s failed: %s"):format(tostring(p.name), which, tostring(err))
    end
  end
end
return problems
"#,
        )
        .set_name("@core/package-hooks")
        .into_function()
    };
    let Ok(f) = run() else { return vec![] };
    let Ok(map) = lua.create_table() else { return vec![] };
    for (n, d) in loaded {
        let _ = map.set(n, d);
    }
    f.call_async::<Vec<String>>((which.to_string(), map))
        .await
        .unwrap_or_else(|e| vec![format!("package {which}: {e}")])
}
