//! The trust overlay's answer and loading the project's configuration and plugins once it is
//! trusted (SPEC §3.3 part four).

use std::sync::Arc;

use anyhow::Result;
use mlua::{MultiValue, Table, Value};

use crate::Host;
use crate::plugins::plugin_failures::PluginFailure;
use mare_plugin::loader;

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
        let (replaced, refused) = self.kernel.merge_defs(defs);
        self.plugin_failures.borrow_mut().extend(refused.iter().map(PluginFailure::override_refused));
        for name in replaced {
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
        // the system prompt now includes the project's files: reload whichever plugins are
        // responsible for the `context` service (by service, not by plugin name: a replacement
        // under another name is reloaded too)
        let context: Vec<String> = self
            .kernel
            .def_names()
            .into_iter()
            .filter(|n| self.kernel.def(n).is_some_and(|d| d.services().iter().any(|s| s == "context")))
            .collect();
        for name in context {
            if let Err(e) = self.kernel.reload(Some(&name)).await {
                self.kernel.add_problem(format!("{e}"));
            }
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
}
