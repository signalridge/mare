//! Host: one Lua VM + kernel + primitives + loaded plugins. Frontends (TUI, print, RPC, ACP,
//! child agents) drive a Host through these async methods.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use mlua::{AnyUserData, Function, MultiValue, ObjectLike, Table, Value};

use mare_kernel::Kernel;
use mare_plugin::loader;
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::ui::UiShared;

pub mod agent;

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
    /// cancelled on shutdown: package operations (git) started by the host stop with it
    cancel: tokio_util::sync::CancellationToken,
    /// open `mare.ui.select/input/confirm` waits, so a sub-agent's approval dialog never replaces
    /// a dialog that is already open (the TUI shows one modal at a time)
    waits: std::rc::Rc<UiWaits>,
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

#[derive(Clone)]
struct ReloadInfo {
    load_init: bool,
    /// changes when the user trusts the project mid-session ([`Host::answer_trust`])
    project_trusted: std::cell::Cell<bool>,
    no_user_plugins: bool,
    cli: serde_json::Value,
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
        mare_shared::profile::mark("host: lua install");
        agent::install(&lua, &mare)?;
        mare.set("trusted", opts.project_trusted)?;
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
        let config = if opts.load_init {
            evaluate_config(&lua, &mare, &opts.cwd, opts.project_trusted, &opts.config).await?
        } else {
            opts.config.clone()
        };
        mare_shared::profile::record("init.lua", t_init.elapsed());
        // packages (SPEC §3.3): extras.json renames, missing packages installed before plugins
        // load (lazy.nvim install.missing; offline → skipped with a notice), load problems
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut pkg_notices: Vec<String> = vec![];
        if opts.load_init && !opts.no_user_plugins {
            pkg_notices = install_packages(&config, &cancel).await;
            mare_shared::profile::mark("packages");
        }
        let kernel = Kernel::new(lua, config.clone())?;
        let defs = wanted_defs(&kernel, &config, &opts.cwd, opts.project_trusted, opts.no_user_plugins, &mut |e| {
            tracing::warn!("{e}");
            eprintln!("mare: {e}");
        });
        kernel.set_defs(defs);
        let root = mare_kernel::root_ctx(&kernel)?;
        // packages' `init(pkg)` (lazy.nvim `init`): before their plugins load
        if opts.load_init {
            for p in package_hooks(&kernel, "init", &config).await {
                kernel.add_problem(p);
            }
        }
        let t_plugins = std::time::Instant::now();
        kernel.start().await.context("starting plugins")?;
        mare_shared::profile::record("plugins (all)", t_plugins.elapsed());
        for n in pkg_notices {
            kernel.add_problem(n);
        }
        // packages' `config = function(pkg, opts)` (lazy.nvim `config`): after their plugins load,
        // only for packages that are installed and loaded
        if opts.load_init {
            for p in package_hooks(&kernel, "config", &config).await {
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
        #[allow(clippy::arc_with_non_send_sync)]
        let host = Arc::new(Self { kernel, ui, mode: opts.mode, cwd: opts.cwd, root, reload, cancel, waits });
        host.lua().set_app_data(agent::ParentHost(Arc::downgrade(&host)));
        host.install_config_runtime()?;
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
            function mare.config_sources() return rawget(mare, "_sources") or {} end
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
            let (choice, key): (Option<String>, Option<String>) =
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
                _ => serde_json::json!({ "decision": "deny", "reason": "declined by the user" }),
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
        let mut reloaded = vec![];
        for n in names {
            if po.get(&n) != pn.get(&n) && self.kernel.def_names().contains(&n) {
                changed.push(format!("plugins.{n}"));
                match self.kernel.reload(Some(&n)).await {
                    Ok(v) => reloaded.extend(v),
                    Err(e) => tracing::warn!("reload {n}: {e}"),
                }
            }
        }
        reloaded.sort();
        reloaded.dedup();
        let warnings = self.finish_reevaluate(&new, &changed)?;
        Ok(serde_json::json!({ "changed": changed, "reloaded": reloaded, "warnings": warnings }))
    }

    /// Full `/reload` (SPEC §3.2, §3.3 "`/reload` 也处理新增和删除的包", §3.6 part five): init.lua
    /// runs again, newly declared packages are installed, plugins of added packages start and
    /// those of removed packages are disposed, everything else reloads (a plugin whose new
    /// definition fails keeps its old one), then packages' `config()` runs again. Emits
    /// `reload/done {added, removed, reloaded, notices}`.
    pub async fn reload_all(self: &Arc<Self>) -> Result<serde_json::Value> {
        let mut notices: Vec<String> = vec![];
        let mut changed = vec![];
        let config = if self.reload.load_init {
            let (_, new, ch) = self.reevaluate().await?;
            changed = ch;
            new
        } else {
            self.kernel.config()
        };
        if self.reload.load_init && !self.reload.no_user_plugins {
            notices.extend(install_packages(&config, &self.cancel).await);
        }
        let defs = wanted_defs(
            &self.kernel,
            &config,
            &self.cwd,
            self.reload.project_trusted.get(),
            self.reload.no_user_plugins,
            &mut |e| notices.push(e),
        );
        let (added, removed, replaced) = self.kernel.sync_defs(defs).await;
        if self.reload.load_init {
            notices.extend(package_hooks(&self.kernel, "init", &config).await);
        }
        let reloaded = self.kernel.reload(None).await?;
        if self.reload.load_init {
            notices.extend(package_hooks(&self.kernel, "config", &config).await);
            notices.extend(self.finish_reevaluate(&config, &changed)?);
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
        // drop mare.on subscriptions from the previous run; init.lua re-adds them
        if let Ok(Value::Table(unsubs)) = mare.get::<Value>("_on_unsub") {
            for f in unsubs.sequence_values::<Function>().flatten() {
                let _ = f.call::<()>(());
            }
        }
        // init.lua runs as the user/project layer again; install_config_runtime re-arms these
        for k in ["_on_now", "_layer_runtime", "_option_changed"] {
            mare.set(k, Value::Nil)?;
        }
        mare.set("_warnings", lua.create_table()?)?;
        let new = evaluate_config(&lua, &mare, &self.cwd, self.reload.project_trusted.get(), &self.reload.cli).await?;
        self.kernel.set_config(new.clone());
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

    /// After [`Self::reevaluate`]: re-arm the runtime config API and report changed core options
    /// (they take effect immediately: theme next frame, prompt sections next request). Returns
    /// the config warnings.
    fn finish_reevaluate(self: &Arc<Self>, new: &serde_json::Value, changed: &[String]) -> Result<Vec<String>> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        self.install_config_runtime()?;
        if let Ok(f) = mare.get::<Function>("_option_changed") {
            for k in changed {
                if !k.starts_with("plugins.") {
                    let v = mare_shared::lua::json_to_lua(&lua, new.get(k).unwrap_or(&serde_json::Value::Null))?;
                    let _ = f.call::<()>((k.clone(), v));
                }
            }
        }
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
                if self.reload.no_user_plugins {
                    // --no-plugins / --clean: nothing project-level loads this session
                } else {
                    self.reload.project_trusted.set(true);
                    mare.set("trusted", true)?;
                    if let Some(a) = &args {
                        a.set("trust", "trusted")?;
                    }
                    if self.reload.load_init
                        && let Err(e) = self.reload_config().await
                    {
                        self.kernel.add_problem(format!("project config: {e:#}"));
                    }
                    let srcs = loader::dir_sources(
                        &self.cwd.join(".mare").join("plugins"),
                        mare_kernel::Origin::Project,
                        None,
                    );
                    let mut defs = vec![];
                    for src in &srcs {
                        match self.kernel.load_def(src) {
                            Ok(d) => defs.push(d),
                            Err(e) => self.kernel.add_problem(format!("{e}")),
                        }
                    }
                    for name in self.kernel.merge_defs(defs) {
                        if let Err(e) = self.kernel.reload(Some(&name)).await {
                            self.kernel.add_problem(format!("{e}"));
                        }
                    }
                    self.kernel.start().await?;
                    if self.kernel.def_names().iter().any(|n| n == "context")
                        && let Err(e) = self.kernel.reload(Some("context")).await
                    {
                        self.kernel.add_problem(format!("{e}"));
                    }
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
/// dialog, titled with the sub-agent and its task. Returns (choice | nil, key).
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
    local items = { "Allow once", "Allow for this session" }
    local choices = { "allow", "allow_session" }
    if verdict and verdict.amendment then
        items[#items + 1] = "Allow and remember: " .. tostring(verdict.amendment.description or "this rule")
        choices[#choices + 1] = "allow_amend"
    end
    items[#items + 1] = "Deny"
    choices[#choices + 1] = "deny"
    items[#items + 1] = "Deny and stop the sub-agent's turn"
    choices[#choices + 1] = "abort"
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
        keys = { { key = "ctrl+c", label = "deny and stop" } },
    })
    return i and choices[i] or nil, key
end
"#;

/// Evaluate the configuration in the host VM with the six layers of SPEC §9.1, low → high:
/// option defaults < state.json < user init.lua < project .mare/init.lua < env `MARE_<OPTION>`
/// < CLI (`--model`, `--set k=v`, …). Records each key's source in `mare._sources` for `/config`.
async fn run_init_files(lua: &mlua::Lua, mare: &Table, files: &[(std::path::PathBuf, &str)]) -> Result<()> {
    for (f, layer) in files.iter().filter(|(f, _)| f.exists()) {
        mare.set("_layer", *layer)?;
        let code = std::fs::read_to_string(f)?;
        lua.load(&code)
            .set_name(format!("@{}", f.display()))
            .set_environment(mare_shared::lua::isolated_env(lua)?)
            .exec_async()
            .await
            .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
    }
    Ok(())
}

async fn evaluate_config(
    lua: &mlua::Lua,
    mare: &Table,
    cwd: &std::path::Path,
    project_trusted: bool,
    cli: &serde_json::Value,
) -> Result<serde_json::Value> {
    mare_shared::lua::begin_config_eval(lua)?;
    let c = lua.create_table()?;
    mare.set("config", c.clone())?;
    mare.set("_sources", lua.create_table()?)?;
    lua.load(mare_config::CONFIG_API).set_name("@core/config_api").call::<()>((mare.clone(), c.clone()))?;
    mare_plugin::config_load::install_plugin_config_apis(lua, mare, &c, cwd, project_trusted)?;
    let mut files = vec![(mare_config::user_init(), "user")];
    if project_trusted {
        files.push((cwd.join(".mare/init.lua"), "project"));
    }
    // keymaps bound by the previous evaluation are dropped so /reload config doesn't stack them
    if let Ok(Value::Table(prev)) = mare.get::<Value>("_config_keymaps")
        && let Ok(Value::Table(km)) = mare.get::<Value>("keymap")
        && let Ok(remove) = km.get::<Function>("remove")
    {
        for h in prev.sequence_values::<Value>().flatten() {
            let _ = remove.call::<()>(h);
        }
    }
    mare.set("_config_keymaps", lua.create_table()?)?;
    mare.set("_in_config", true)?;
    let r = run_init_files(lua, mare, &files).await;
    mare.set("_in_config", false)?;
    r?;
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
/// installed (offline → skipped with a notice), load problems. git runs on the blocking pool
/// and stops when `cancel` is cancelled (shutdown) or this future is dropped.
async fn install_packages(config: &serde_json::Value, cancel: &tokio_util::sync::CancellationToken) -> Vec<String> {
    let c2 = config.clone();
    let token = cancel.child_token();
    let _guard = token.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        mare_pkg::with_cancel(&token, || {
            let mut n = mare_pkg::migrate_extras_for(&c2);
            n.extend(mare_pkg::install_missing(&c2, &mut |name| tracing::info!("installed package {name}")));
            n.extend(mare_pkg::problems(&c2));
            n
        })
    })
    .await
    .unwrap_or_default()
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
    on_error: &mut dyn FnMut(String),
) -> Vec<mare_kernel::PluginDef> {
    let mut defs = Vec::new();
    for s in &loader::discover(config, cwd, trusted, no_user) {
        match kernel.load_def(s) {
            Ok(d) => defs.push(d),
            Err(e) => on_error(e.to_string()),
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
