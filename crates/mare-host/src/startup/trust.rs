//! The trust overlay's answer and loading the project's configuration and plugins once it is
//! trusted (SPEC §3.3 part four).

use std::sync::Arc;

use anyhow::Result;
use mlua::{MultiValue, Table, Value};

use crate::Host;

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
                self.workspace.save_trust(false)?;
                self.workspace.set_trusted(false);
                mare.set("trusted", false)?;
                if let Some(a) = &args {
                    a.set("trust", "untrusted")?;
                }
                self.workspace.sync_siblings(false).await?;
            }
            TrustChoice::Trust => {
                self.workspace.save_trust(true)?;
                // --no-plugins / --clean: nothing project-level loads this session
                if !self.reload.no_user_plugins {
                    self.load_trusted_project().await?;
                }
                self.workspace.sync_siblings(!self.reload.no_user_plugins).await?;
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
        self.workspace.set_trusted(true);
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
        // the project's plugins join through the same resolution as startup (the same-name
        // rule, name slots, `plugins.preset`, the reserved name), with the config that now
        // includes the project layer
        let config = self.kernel.config();
        let sync = self.sync_definitions(&config).await;
        self.plugin_failures.borrow_mut().extend(sync.failures);
        for name in sync.replaced {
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
            let resources: serde_json::Map<String, serde_json::Value> = self
                .workspace
                .summarize_resources()
                .into_iter()
                .map(|(k, n)| (k.to_string(), serde_json::json!(n)))
                .collect();
            let ev = serde_json::json!({
                "cwd": self.cwd.to_string_lossy(),
                "resources": resources,
                "saved": self.workspace.trust_decision(),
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
                self.workspace.sync_siblings(self.workspace.is_trusted()).await?;
                return Ok(false);
            }
        }
        match (undecided, default) {
            (true, mare_config::trust::DefaultTrust::Trust) => {
                self.apply_trust(true, "default").await?;
                self.workspace.sync_siblings(self.workspace.is_trusted()).await?;
            }
            (true, mare_config::trust::DefaultTrust::Distrust) => {
                self.apply_trust(false, "default").await?;
                self.workspace.sync_siblings(self.workspace.is_trusted()).await?;
            }
            (true, mare_config::trust::DefaultTrust::Ask) => return Ok(true),
            (false, _) => {}
        }
        Ok(false)
    }

    /// A decision by a plugin, the default, or workspace registry (`BD12`) applied to this host.
    pub(crate) async fn apply_trust(self: &Arc<Self>, trusted: bool, source: &str) -> Result<()> {
        let lua = self.lua().clone();
        let mare: Table = lua.globals().get("mare")?;
        let was = self.workspace.is_trusted();
        let effective = if trusted {
            if !self.reload.no_user_plugins {
                if !was {
                    self.load_trusted_project().await?;
                } else {
                    self.workspace.set_trusted(true);
                    mare.set("trusted", true)?;
                }
                true
            } else {
                self.workspace.set_trusted(false);
                mare.set("trusted", false)?;
                false
            }
        } else {
            if was || mare.get::<Option<bool>>("trusted")?.unwrap_or(false) {
                self.workspace.set_trusted(false);
                mare.set("trusted", false)?;
                // Wait for any active turn/request lease to finish or abort before reloading so
                // trust revocation cannot fail halfway with an active config/reload gate.
                if self.reload_gate.try_lock().is_err() {
                    let _ = tokio::time::timeout(self.shutdown_grace(), self.abort()).await;
                    let gate = self.reload_gate.lock().await;
                    drop(gate);
                }
                self.reload_all().await?;
            } else {
                self.workspace.set_trusted(false);
                mare.set("trusted", false)?;
            }
            false
        };
        if let Some(a) = mare.get::<Option<Table>>("args")? {
            a.set("trust", if effective { "trusted" } else { "untrusted" })?;
            a.set("trust_pending", false)?;
        }
        self.workspace.update_config(self.kernel.config());
        self.kernel
            .emit_json("trust/changed", serde_json::json!({ "trusted": effective, "saved": false, "source": source }))
            .await;
        Ok(())
    }
}
