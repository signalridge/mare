//! Host: one Lua VM + kernel + primitives + loaded plugins. Frontends (TUI, print, RPC, ACP,
//! child agents) drive a Host through these async methods.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use mlua::{AnyUserData, Function, MultiValue, Table, Value};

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
        let mare = lua::install(&lua, &env)?;
        agent::install(&lua, &mare)?;
        mare.set("trusted", opts.project_trusted)?;
        let _watchdog = mare_kernel::install_watchdog(&lua, std::time::Duration::from_secs(10))?;
        // init.lua runs in the host VM (like Neovim) so closures — keymaps, component overrides,
        // renderers — are live; data calls (setup/plugin/packages/tool.command) fill mare.config.
        let config = if opts.load_init {
            mare.set("config", lua.create_table()?)?;
            lua.load(mare_config::CONFIG_API)
                .set_name("@core/config_api")
                .call::<()>((mare.clone(), mare.get::<Table>("config")?))?;
            mare_plugin::config_load::install_plugin_config_apis(
                &lua,
                &mare,
                &mare.get::<Table>("config")?,
                &opts.cwd,
                opts.project_trusted,
            )?;
            let mut files = vec![mare_config::user_init()];
            if opts.project_trusted {
                files.push(opts.cwd.join(".mare/init.lua"));
            }
            for f in files.iter().filter(|f| f.exists()) {
                let code = std::fs::read_to_string(f)?;
                lua.load(&code)
                    .set_name(format!("@{}", f.display()))
                    .set_environment(mare_shared::lua::isolated_env(&lua)?)
                    .exec_async()
                    .await
                    .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
            }
            let mut cfg =
                mare_config::Config { value: mare_shared::lua::lua_to_json(&lua, mare.get::<Value>("config")?)? };
            if !cfg.value.is_object() {
                cfg.value = serde_json::json!({});
            }
            mare_config::merge_json(&mut cfg.value, opts.config.clone());
            cfg.apply_state_defaults();
            let t = match mare_shared::lua::json_to_lua(&lua, &cfg.value)? {
                Value::Table(t) => t,
                _ => lua.create_table()?,
            };
            mare.set("config", t.clone())?;
            // keep the config API writing into the live table
            lua.load(mare_config::CONFIG_API).set_name("@core/config_api").call::<()>((mare.clone(), t.clone()))?;
            mare_plugin::config_load::install_plugin_config_apis(&lua, &mare, &t, &opts.cwd, opts.project_trusted)?;
            cfg.value
        } else {
            opts.config.clone()
        };
        let kernel = Kernel::new(lua, config.clone())?;
        let sources = loader::discover(&config, &opts.cwd, opts.project_trusted, opts.no_user_plugins);
        let mut defs = Vec::new();
        for s in &sources {
            match kernel.load_def(s) {
                Ok(d) => defs.push(d),
                Err(e) => {
                    tracing::warn!("{e}");
                    eprintln!("mare: {e}");
                }
            }
        }
        // `[plugins.<name>] enabled = false` disables a plugin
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
        kernel.set_defs(defs);
        let root = mare_kernel::root_ctx(&kernel)?;
        kernel.start().await.context("starting plugins")?;
        // Host lives on the single-threaded actor runtime; Arc (not Rc) so frontends can share it
        // the same way across modes. It is intentionally !Send.
        #[allow(clippy::arc_with_non_send_sync)]
        let host = Arc::new(Self { kernel, ui, mode: opts.mode, cwd: opts.cwd, root });
        host.kernel.emit("app/ready", MultiValue::new()).await;
        Ok(host)
    }

    pub fn lua(&self) -> &mlua::Lua {
        self.kernel.lua()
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
        self.kernel.emit("app/shutdown", MultiValue::new()).await;
        self.kernel.shutdown().await;
    }

    pub fn service_table(&self, name: &str) -> Option<Table> {
        match self.kernel.service(name) {
            Some(Value::Table(t)) => Some(t),
            _ => None,
        }
    }
}
