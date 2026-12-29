//! Keeping an ACP client in step with a live session: config option and slash-command changes, and
//! the session context the event translation needs.

use std::path::PathBuf;
use std::sync::Arc;

use mare_host::Host;
use serde_json::{Value as J, json};

use crate::rpc::call_service;

use super::config::config_options;
use super::helpers::{
    TranslateOpts, available_commands, available_commands_update, has_truncated_image, hydrate_tool_result_update,
    to_update_with,
};
use super::turns::ConfigWatcher;

/// Host-backed watcher for live session `configOptions` (`llm/model-changed`,
/// `llm/providers-changed`), executable slash commands (`reload/completed`, `turn/started`,
/// `turn/completed`), session path/capability context, and hydration of wire-truncated
/// tool-result image payloads (`agent.messages`).
pub(super) struct ConfigSync {
    host: std::sync::Weak<Host>,
    rx: Option<tokio::sync::watch::Receiver<u64>>,
    last_config: J,
    last_commands: J,
    cwd: PathBuf,
    compaction_updates: bool,
}

impl ConfigSync {
    pub(super) fn install(host: &Arc<Host>, compaction_updates: bool) -> Self {
        let rx = (|| -> mlua::Result<tokio::sync::watch::Receiver<u64>> {
            let ctx = host.kernel.host_ctx()?;
            let owner = host.kernel.host_owner()?;
            let (tx, rx) = tokio::sync::watch::channel(0u64);
            for event in [
                "llm/model-changed",
                "llm/providers-changed",
                "reload/completed",
                "turn/started",
                "turn/completed",
                "commands/changed",
            ] {
                let tx_ev = tx.clone();
                let cb = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |_, _: mlua::MultiValue| {
                    tx_ev.send_modify(|n| *n = n.wrapping_add(1));
                    Ok(())
                })?;
                let _ = host.kernel.host_on(&ctx, owner, event, cb, mare_kernel::HostOn::default())?;
            }
            Ok(rx)
        })()
        .map_err(|e| tracing::warn!("installing ACP session sync watcher failed: {e}"))
        .ok();
        Self {
            host: Arc::downgrade(host),
            rx,
            last_config: J::Null,
            last_commands: J::Null,
            cwd: host.cwd().to_path_buf(),
            compaction_updates,
        }
    }

    pub(super) fn set_baseline(&mut self, initial_config: J, initial_commands: J) {
        self.last_config = initial_config;
        self.last_commands = initial_commands;
    }
}

impl ConfigWatcher for ConfigSync {
    fn is_active(&self) -> bool {
        self.rx.is_some()
    }

    async fn changed(&mut self) -> bool {
        match self.rx.as_mut() {
            Some(rx) => rx.changed().await.is_ok(),
            None => std::future::pending().await,
        }
    }

    async fn flush(&mut self, force: bool) -> Vec<J> {
        let rx_changed = self.rx.as_ref().and_then(|rx| rx.has_changed().ok()).unwrap_or(false);
        if rx_changed && let Some(rx) = self.rx.as_mut() {
            rx.mark_unchanged();
        }
        if !force && !rx_changed {
            return Vec::new();
        }
        let Some(host) = self.host.upgrade() else {
            return Vec::new();
        };
        let mut updates = Vec::new();
        let opts = config_options(&host).await;
        if let Ok(opts_json) = serde_json::to_value(&opts)
            && opts_json != self.last_config
        {
            self.last_config = opts_json;
            updates.push(json!({
                "sessionUpdate": "config_option_update",
                "configOptions": opts,
            }));
        }
        let cmds = available_commands(&host).await;
        if let Ok(cmds_json) = serde_json::to_value(&cmds)
            && cmds_json != self.last_commands
        {
            self.last_commands = cmds_json;
            updates.push(available_commands_update(&cmds));
        }
        updates
    }

    async fn translate_event(&mut self, name: &str, payload: &J) -> Option<J> {
        let mut opts =
            TranslateOpts { cwd: Some(&self.cwd), compaction_updates: self.compaction_updates, context_window: None };
        if name == "item/completed"
            && payload.pointer("/item/message/content").is_some_and(has_truncated_image)
            && let Some(host) = self.host.upgrade()
        {
            return hydrate_tool_result_update(&host, payload, opts.cwd).await;
        }
        if name == "usage/changed"
            && payload.get("context_window").and_then(J::as_u64).filter(|&s| s > 0).is_none()
            && let Some(host) = self.host.upgrade()
        {
            opts.context_window = call_service(&host, "llm", "current", vec![])
                .await
                .ok()
                .and_then(|m| m.get("context_window").and_then(J::as_u64))
                .filter(|&s| s > 0);
        }
        to_update_with(name, payload, opts)
    }
}
