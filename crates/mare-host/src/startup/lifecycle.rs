//! Building a host in startup order, the reload policy it installs, and shutdown.

use std::sync::Arc;

use anyhow::{Context, Result};
use mlua::{MultiValue, Table};

use crate::config::eval::evaluate_config;
use crate::plugins::defs::wanted_defs;
use crate::plugins::packages::{install_packages, package_hooks};
use crate::plugins::plugin_failures::PluginFailure;
use crate::plugins::{introspect, plugin_failures};
use crate::startup::request_gate;
use crate::ui_wait::UiWaits;
use crate::{Host, HostOptions, InstallStart, ReloadInfo, agent};
use mare_kernel::Kernel;
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::ui::UiShared;

impl Host {
    pub async fn new(opts: HostOptions) -> Result<Arc<Self>> {
        let ui = UiShared::new();
        Self::with_ui(opts, ui).await
    }

    pub async fn new_with_web(opts: HostOptions, web: std::rc::Rc<crate::WebRegistry>) -> Result<Arc<Self>> {
        Self::with_ui_inherited_ready(opts, UiShared::new(), None, None, None, None, None, None, Some(web), true).await
    }

    /// Build a [`Host`] like [`Self::new_with_web`] without emitting `app/ready` yet, so the caller
    /// can attach UI/capability bridges before plugins run startup/resume hooks.
    pub async fn new_with_web_deferred(opts: HostOptions, web: std::rc::Rc<crate::WebRegistry>) -> Result<Arc<Self>> {
        Self::with_ui_inherited_ready(opts, UiShared::new(), None, None, None, None, None, None, Some(web), false).await
    }

    pub(crate) async fn new_with_fork_images_and_web(
        opts: HostOptions,
        fork_images: Option<std::collections::HashMap<String, String>>,
        web: std::rc::Rc<crate::WebRegistry>,
    ) -> Result<Arc<Self>> {
        Self::with_ui_inherited_ready(opts, UiShared::new(), None, None, None, None, None, fork_images, Some(web), true)
            .await
    }

    pub async fn with_ui(opts: HostOptions, ui: Arc<UiShared>) -> Result<Arc<Self>> {
        Self::with_ui_inherited(opts, ui, None, None, None, None, None, None, None).await
    }

    /// For the interactive frontend: signal when package installation would start, then wait for
    /// the frontend to show its initial input frame before beginning any installation network I/O.
    pub async fn with_ui_first_frame(
        opts: HostOptions,
        ui: Arc<UiShared>,
        before_install: tokio::sync::oneshot::Sender<InstallStart>,
    ) -> Result<Arc<Self>> {
        Self::with_ui_inherited(opts, ui, None, Some(before_install), None, None, None, None, None).await
    }

    pub(crate) async fn new_child(
        mut opts: HostOptions,
        ceiling: Option<mare_binding::ossandbox::Policy>,
        carried: mare_shared::carry::Carried,
        scope: crate::agent_tree::Scope,
        net_approver: Option<mare_binding::netauth::NetApprover>,
        child_session_id: String,
    ) -> Result<Arc<Self>> {
        let mut args = opts.args.as_object().cloned().unwrap_or_default();
        args.insert("session_id".into(), serde_json::Value::String(child_session_id));
        opts.args = serde_json::Value::Object(args);
        Self::with_ui_inherited(
            opts,
            UiShared::new(),
            Some(ceiling),
            None,
            Some(carried),
            Some(scope),
            net_approver,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn with_ui_inherited(
        opts: HostOptions,
        ui: Arc<UiShared>,
        ceiling: Option<Option<mare_binding::ossandbox::Policy>>,
        before_install: Option<tokio::sync::oneshot::Sender<InstallStart>>,
        carried: Option<mare_shared::carry::Carried>,
        scope: Option<crate::agent_tree::Scope>,
        net_approver: Option<mare_binding::netauth::NetApprover>,
        fork_images: Option<std::collections::HashMap<String, String>>,
        web: Option<std::rc::Rc<crate::WebRegistry>>,
    ) -> Result<Arc<Self>> {
        Self::with_ui_inherited_ready(
            opts,
            ui,
            ceiling,
            before_install,
            carried,
            scope,
            net_approver,
            fork_images,
            web,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn with_ui_inherited_ready(
        opts: HostOptions,
        ui: Arc<UiShared>,
        ceiling: Option<Option<mare_binding::ossandbox::Policy>>,
        before_install: Option<tokio::sync::oneshot::Sender<InstallStart>>,
        carried: Option<mare_shared::carry::Carried>,
        scope: Option<crate::agent_tree::Scope>,
        net_approver: Option<mare_binding::netauth::NetApprover>,
        fork_images: Option<std::collections::HashMap<String, String>>,
        web: Option<std::rc::Rc<crate::WebRegistry>>,
        emit_ready: bool,
    ) -> Result<Arc<Self>> {
        static NEXT_HOST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let instance_id = NEXT_HOST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let web = web.unwrap_or_else(|| std::rc::Rc::new(crate::WebRegistry::new()));
        let web_session_id = std::rc::Rc::new(std::cell::RefCell::new(None));
        let lua = lua::new_lua()?;
        let env = Env {
            cwd: opts.cwd.clone(),
            mode: opts.mode,
            ui: ui.clone(),
            config: opts.config.clone(),
            args: opts.args.clone(),
        };
        mare_shared::profile::mark("host: before lua install");
        let mare = lua::install(&lua, &env)?;
        // Overlap capability probes with host initialization while retaining their temp/process
        // ownership through the same blocking scope drained by shutdown.
        mare_binding::blocking::spawn(&lua, mare_binding::ossandbox::warm)?;
        if let Some(ceiling) = ceiling {
            mare_binding::ossandbox::set_inherited_ceiling(&lua, ceiling);
        }
        mare_shared::profile::mark("host: lua install");
        // a sub-agent's parameter rules arrive with their functions (child_params.rs): back in
        // `mare.config` before any plugin reads it
        if let Some(carried) = carried.filter(|c| !c.is_empty()) {
            for p in carried.install(&lua)? {
                tracing::warn!("sub-agent: parameter mapping: {p}");
            }
            mare_shared::lua::restore_config_fns(&lua, mare.get::<mlua::Value>("config")?)?;
        }
        lua.set_app_data(match scope {
            Some(scope) => scope,
            None => crate::agent_tree::Scope::root(&opts.config).map_err(anyhow::Error::msg)?,
        });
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
        if let Some(mb) = opts
            .config
            .get("lua_memory_mb")
            .and_then(|v| v.as_u64())
            .or_else(|| std::env::var("MARE_LUA_MEMORY_MB").ok().and_then(|v| v.parse().ok()))
        {
            mare_plugin::set_memory_limit_mb(&lua, mb as usize)?;
        }
        // init.lua runs in the host VM (like Neovim) so closures — keymaps, component overrides,
        // renderers — are live; data calls (setup/plugin/packages/tool.command) fill mare.config.
        mare_shared::profile::mark("rust init + primitives");
        let t_init = std::time::Instant::now();
        // init.lua errors don't stop startup (WezTerm, Neovim): reported, defaults used
        let mut config_errors = vec![];
        // the decision points init.lua's `mare.policy.voter` may vote on, checked as it is called
        // (an error is the evaluation's, rolled back like any other) before the kernel exists
        let contracts_table: mlua::Table =
            lua.load(mare_plugin::service_contracts_lua().as_ref()).set_name("@builtin/service-contracts").eval()?;
        let points = lua.create_table()?;
        for point in mare_kernel::contracts::policy_points_from_lua(&lua, mlua::Value::Table(contracts_table.clone()))?
        {
            points.set(point, true)?;
        }
        mare.set("_policy_points", points)?;
        let config = if opts.load_init {
            evaluate_config(&lua, &mare, &opts.cwd, opts.project_trusted, &opts.config, Some(&mut config_errors))
                .await?
        } else {
            // --clean / --no-plugins still use the option registry for invocation overrides.
            crate::config::eval::apply_clean_cli(&lua, &mare, &opts.config)?
        };
        mare_shared::profile::record("init.lua", t_init.elapsed());
        if let Some(mb) = config.get("lua_memory_mb").and_then(|v| v.as_u64()) {
            mare_plugin::set_memory_limit_mb(&lua, mb as usize)?;
        }
        if let Some(scope) = lua.app_data_ref::<crate::agent_tree::Scope>() {
            scope.configure(&config).map_err(anyhow::Error::msg)?;
        }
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
        if opts.mode == Mode::Child {
            let id = opts.args.get("session_id").and_then(serde_json::Value::as_str).map(str::to_owned);
            mare_binding::peers::session_cell(kernel.lua()).set(id.clone());
            kernel.set_session_identity(id);
        }
        kernel.install_service_contracts(contracts_table)?;
        // SPEC §3.3: a failed plugin blocks requests only when it is essential, required or
        // from a package ([`PluginFailure::new`]); the others are warnings
        let mut failures: Vec<PluginFailure> = vec![];
        for (file, e) in config_errors {
            // Neovim's wording; the whole error stays in the problems (/plugins, doctor)
            kernel.add_problem(format!("Error detected while processing {}: {e}", file.display()));
            failures.push(PluginFailure::config_file(file, e));
        }
        let mut unread = vec![];
        let (defs, refusals) = wanted_defs(
            &kernel,
            &config,
            &opts.cwd,
            opts.project_trusted,
            opts.no_user_plugins,
            &mut |src, e, slot| {
                // never printed here: the frontend shows it once (a TUI's screen must not get
                // stray stderr lines), the log and the problems keep it whole
                tracing::warn!("{e}");
                unread.push((src.clone(), e, slot.to_vec()));
            },
        );
        let essential = kernel.essential_services();
        for (src, e, slot) in unread {
            // a definition that can't be read can't declare `required` or `provide` either: it
            // is responsible for what the same-name definition it would replace provides (a
            // left-out built-in included: it holds that built-in's slot)
            failures.push(PluginFailure::plugin(
                &src.name_hint,
                "definition",
                e.clone(),
                Some(&src),
                &slot,
                &essential,
                false,
            ));
            kernel.add_problem(e);
        }
        // same-source duplicates and the reserved name: refused while reading
        for r in &refusals {
            kernel.add_problem(r.message());
        }
        failures.extend(refusals.iter().map(PluginFailure::override_refused));
        // a same-name definition without `override = true` is refused (the kernel recorded the
        // problem); the earlier one stays, so it only warns
        failures.extend(kernel.set_defs(defs).iter().map(PluginFailure::override_refused));
        let mare: mlua::Table = kernel.lua().globals().get("mare")?;
        mare_plugin::config_load::sync_plugin_slots(kernel.lua(), &kernel.effective_declared())?;
        crate::plugins::introspect::install_early(&kernel, &mare)?;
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
        kernel.register_host_internal(
            "register_fork_prep",
            kernel.lua().create_function(|lua, func: mlua::Function| {
                lua.set_named_registry_value("mare.session_fork_prep", func)?;
                Ok(())
            })?,
        )?;
        let fork_images_slot = std::cell::RefCell::new(fork_images);
        kernel.register_host_internal(
            "take_fork_verified_images",
            kernel.lua().create_function(move |lua, ()| {
                let Some(images) = fork_images_slot.borrow_mut().take() else {
                    return Ok(mlua::Value::Nil);
                };
                let tbl = lua.create_table()?;
                for (k, v) in images {
                    tbl.set(k, v)?;
                }
                Ok(mlua::Value::Table(tbl))
            })?,
        )?;
        let mare: mlua::Table = kernel.lua().globals().get("mare")?;
        crate::web_registry::install_lua(
            kernel.lua(),
            &mare,
            web.clone(),
            instance_id,
            web_session_id.clone(),
            opts.cwd.clone(),
        )?;
        let t_plugins = std::time::Instant::now();
        kernel.start().await.context("starting plugins")?;
        kernel.bind_declaration_problem_targets();
        mare_shared::profile::record("plugins (all)", t_plugins.elapsed());
        for f in failures
            .iter()
            .chain(plugin_failures::start_failures(&kernel, &kernel.plugin_tree().unwrap_or_default()).iter())
        {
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
        let cache = mare_shared::paths::cache_dir().join("luac");
        mare_binding::blocking::spawn(kernel.lua(), move || mare_kernel::loader_prune_if_due_at(&cache))?;
        // Host lives on the single-threaded actor runtime; Arc (not Rc) so frontends can share it
        // the same way across modes. It is intentionally !Send.
        let reload =
            ReloadInfo { load_init: opts.load_init, no_user_plugins: opts.no_user_plugins, cli: opts.config.clone() };
        let workspace = crate::WorkspaceState::new(opts.cwd.clone(), opts.project_trusted, kernel.config())?;
        let waits = std::rc::Rc::new(UiWaits::default());
        let reload_gate = kernel.reload_gate();
        #[allow(clippy::arc_with_non_send_sync)]
        let host = Arc::new(Self {
            kernel,
            ui,
            mode: opts.mode,
            cwd: opts.cwd,
            workspace,
            answerer: crate::AnswererSlot::new(),
            inbound_held: crate::InboundHeld::default(),
            prompt_receipts: crate::SessionPromptReceipts::new(),
            shell: crate::UiShellState::new(),
            instance_id,
            web,
            web_session_id,
            reload,
            reload_gate,
            reload_active: std::cell::Cell::new(false),
            reload_failures: std::cell::RefCell::new(None),
            reload_pending: std::cell::RefCell::new(std::collections::BTreeSet::new()),
            reload_retry: std::cell::RefCell::new(std::collections::BTreeSet::new()),
            reload_epoch: std::cell::Cell::new(0),
            reload_full_incomplete: std::cell::Cell::new(false),
            slot_sync_pending: std::cell::Cell::new(false),
            startup_blocked: std::cell::RefCell::new(blocked),
            plugin_failures: std::cell::RefCell::new(failures),
            reloaded: std::cell::Cell::new(false),
            startup_problems: std::cell::RefCell::new(vec![]),
            session_cancel: std::cell::RefCell::new(cancel.child_token()),
            cancel,
            waits,
        });
        if let Some(reason) = host.blocked_reason() {
            tracing::warn!("{reason}");
            host.kernel.add_problem(reason);
        }
        host.startup_problems.replace(host.kernel.problems());
        host.lua().set_app_data(agent::ParentHost(Arc::downgrade(&host)));
        // the host's readiness vote first: it is the first voter of the host segment, ahead of
        // init.lua's voters (registered in their declaration order, after it, on every reload too)
        host.install_reload_policy()?;
        host.install_config_runtime()?;
        // Network approval is owned per-session; a child agent does not install its own approver
        // and instead receives an explicit delegation from its parent session.
        if opts.mode != Mode::Child {
            host.install_net_approver();
        } else if let Some(approver) = net_approver {
            mare_binding::netauth::set_approver(host.lua(), Some(approver));
        }
        host.install_wait_hook()?;
        host.install_session_cancel_hook()?;
        // the session this host's peer messages are stamped with (`from.session_id`,
        // self-reported), in this VM's own cell (ACP runs one host per session in one process; a
        // child host names its own session): kept current by session/changed, and read once now
        // for the session the plugins started with; a message sent before this point carries none
        host.install_peer_session_hook()?;
        let id = session_info_for_kernel(&host.kernel)
            .ok()
            .flatten()
            .and_then(|info| info.get::<Option<String>>("id").ok().flatten())
            .or_else(|| {
                if opts.mode == Mode::Child {
                    opts.args.get("session_id").and_then(serde_json::Value::as_str).map(str::to_owned)
                } else {
                    None
                }
            });
        mare_binding::peers::session_cell(host.lua()).set(id.clone());
        host.set_web_session_id(id.clone());
        host.kernel.set_session_identity(id);
        host.sync_web_assets();
        host.sync_net_origin();
        host.forward_child_events();
        // The interactive TUI (and deferred RPC session loaders) emit app/ready themselves after
        // UI/capability hooks are ready, so session restore (-c / -r / ui.select / session/loaded)
        // sees live UI connectivity without delaying the input box (SPEC §3.2.1).
        if emit_ready && opts.mode != Mode::Tui {
            host.kernel.emit("app/ready", MultiValue::new()).await;
        }
        Ok(host)
    }

    /// Emit deferred `app/ready` once caller-side UI/capability bridges are installed.
    pub async fn emit_app_ready(&self) {
        self.kernel.emit("app/ready", MultiValue::new()).await;
    }
}

/// Read the active session's `info()` table via the kernel service registry, if loaded.
pub(crate) fn session_info_for_kernel(kernel: &mare_kernel::Kernel) -> mlua::Result<Option<Table>> {
    let Some(svc) = crate::ui_wait::service_table_for_kernel(kernel, "session") else {
        return Ok(None);
    };
    let info: Table = svc.get::<mlua::Function>("info")?.call(svc)?;
    Ok(Some(info))
}

impl Host {
    fn install_reload_policy(self: &Arc<Self>) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        request_gate::install(self, &mare)?;
        introspect::install(self, &mare)?;
        Ok(())
    }

    fn install_session_cancel_hook(self: &Arc<Self>) -> Result<()> {
        let weak = Arc::downgrade(self);
        let cb = self.lua().create_function(move |_, _: MultiValue| {
            if let Some(host) = weak.upgrade() {
                host.rotate_session_cancel();
            }
            Ok(())
        })?;
        // a listener of the host's fiber (CK-3 step 4)
        let (ctx, owner) = (self.kernel.host_ctx()?, self.kernel.host_owner()?);
        self.kernel.host_on(&ctx, owner, "session/changed", cb, mare_kernel::HostOn::default())?;
        Ok(())
    }

    fn install_peer_session_hook(self: &Arc<Self>) -> Result<()> {
        let session = mare_binding::peers::session_cell(self.lua());
        let web_sid = self.web_session_id.clone();
        let cb = self.lua().create_function(move |_, event: Table| {
            let sid: Option<String> = event.get("id")?;
            session.set(sid.clone());
            *web_sid.borrow_mut() = sid;
            Ok(())
        })?;
        // Update the peer identity before init.lua's already-registered session listeners run.
        let (ctx, owner) = (self.kernel.host_ctx()?, self.kernel.host_owner()?);
        self.kernel.host_on(&ctx, owner, "session/changed", cb, mare_kernel::HostOn { prepend: true })?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_report().await;
    }

    /// Run the shutdown sequence (M8-F): cancel the host root token, give the cooperative
    /// stages (agent tree, `app/shutdown`, plugin release, blocking scope) one shared
    /// `shutdown_grace_ms` budget (SPEC §3.6.7) — every stage is still started after the budget
    /// runs out, so an uncooperative stage never skips later cleanup — then run process-tree
    /// termination to completion without truncating it. Unconfirmed tasks or process trees are
    /// logged and reported as `stop_unconfirmed`.
    pub async fn shutdown_report(&self) -> crate::ShutdownReport {
        // Cancel the host root token (and child tokens: session_cancel, package ops) first.
        self.web.remove_host(self.instance_id);
        self.cancel.cancel();
        let scope = self.lua().app_data_ref::<crate::agent_tree::Scope>().map(|s| s.clone());
        let grace = self.shutdown_grace();
        let deadline = tokio::time::Instant::now() + grace;
        let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut unconfirmed_tasks = Vec::new();

        if let Some(scope) = &scope
            && tokio::time::timeout(left(), scope.drain()).await.is_err()
            && scope.active_count() > 0
        {
            unconfirmed_tasks.push("agent_tree");
        }

        if tokio::time::timeout(left(), self.kernel.emit("app/shutdown", MultiValue::new())).await.is_err() {
            unconfirmed_tasks.push("app_shutdown");
        }

        let unreleased = self.kernel.shutdown_until(deadline).await;
        if !unreleased.is_empty() {
            tracing::warn!(plugins = ?unreleased, "stop_unconfirmed: plugin release did not finish within shutdown_grace_ms");
            unconfirmed_tasks.push("kernel_shutdown");
        }

        if tokio::time::timeout(left(), mare_binding::blocking::close_and_wait(self.lua())).await.is_err() {
            if mare_binding::blocking::close(self.lua()) {
                unconfirmed_tasks.push("blocking_scope");
            } else if unconfirmed_tasks.is_empty() {
                unconfirmed_tasks.push("blocking_scope");
            }
        }

        if !unconfirmed_tasks.is_empty() {
            unconfirmed_tasks.push("cooperative_shutdown");
            tracing::warn!(
                grace_ms = grace.as_millis() as u64,
                tasks = ?unconfirmed_tasks,
                "stop_unconfirmed: cooperative shutdown exceeded shutdown_grace_ms"
            );
        }

        // Process-tree termination is never truncated by `shutdown_grace_ms` (SPEC §3.6 / M8-F).
        let unconfirmed_trees = mare_binding::trees::end_all_graceful(self.lua()).await;
        if !unconfirmed_trees.is_empty() {
            tracing::warn!(
                pids = ?unconfirmed_trees,
                "stop_unconfirmed: process trees did not confirm exit"
            );
        }
        mare_plugin::flush_lua_cov(self.lua());
        mare_binding::peers::session_cell(self.lua()).set(None);
        crate::ShutdownReport { unconfirmed_tasks, unconfirmed_trees }
    }
}
