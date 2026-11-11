//! `/reload config` and the full `/reload`: re-running the configuration, reloading the plugins
//! it changed, and packages / definitions for a full reload.

use std::sync::Arc;

use anyhow::Result;

use crate::Host;
use crate::plugins::defs::wanted_defs;
use crate::plugins::packages::{install_packages, package_hooks};
use crate::plugins::plugin_failures;
use crate::plugins::plugin_failures::PluginFailure;

struct ReloadActivity<'a>(&'a std::cell::Cell<bool>);

impl Drop for ReloadActivity<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Host {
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
        let retry = self.reload_retry.take();
        self.reload_pending.borrow_mut().extend(retry);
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
                    // finished, failed or not: what didn't start counts like a startup failure
                    // (SPEC §3.3: blocks only when essential, required or from a package); a
                    // plugin whose new definition failed keeps running on the old one
                    Ok(report) => {
                        self.reload_pending.borrow_mut().remove(&n);
                        if !report.failures.is_empty() {
                            self.reload_retry.borrow_mut().insert(n.clone());
                        }
                        reloaded.extend(report.applied);
                        failures.extend(report.failures);
                    }
                    Err(e) => {
                        self.reload_pending.borrow_mut().remove(&n);
                        self.reload_retry.borrow_mut().insert(n.clone());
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
                    ui.send(mare_shared::ui::UiCmd::Working { label: Some(line), detail: None, background: false });
                }
                if any {
                    ui.send(mare_shared::ui::UiCmd::Working { label: None, detail: None, background: false });
                }
            };
            let ((package_notices, package_failed), ()) =
                tokio::join!(install_packages(&config, &self.cancel, Some(tx)), shown);
            incomplete |= package_failed;
            notices.extend(package_notices);
        }
        // a definition that no longer loads: a running plugin keeps its definition (and keeps
        // running; WezTerm keeps the last good config), any other is recorded as failed
        let mut definition_failures = vec![];
        let mut kept = vec![];
        let mut defs = wanted_defs(
            &self.kernel,
            &config,
            &self.cwd,
            self.reload.project_trusted.get(),
            self.reload.no_user_plugins,
            &mut |src, e, slot| {
                let running = plugin_failures::running_def(&self.kernel, src);
                // responsible for what the same-name definition it would replace provides: the
                // running one, or the one read now (a left-out built-in's slot included)
                let mut same_name = self.kernel.def(&src.name_hint).map(|d| d.services()).unwrap_or_default();
                same_name.extend(slot.iter().filter(|s| !same_name.contains(s)).cloned().collect::<Vec<_>>());
                let failure =
                    PluginFailure::plugin(&src.name_hint, "definition", e.clone(), Some(src), &same_name, false);
                match running {
                    // the kernel's reload reports it ("keeping the running definition")
                    Some(d) => kept.push(d),
                    None => {
                        self.kernel.add_problem(e);
                        notices.push(failure.notice());
                        definition_failures.push(failure);
                    }
                }
            },
        );
        defs.extend(kept);
        let (added, removed, replaced, refused) = self.kernel.sync_defs(defs).await;
        notices.extend(refused.iter().map(|r| PluginFailure::override_refused(r).notice()));
        definition_failures.extend(refused.iter().map(PluginFailure::override_refused));
        if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "init", &config).await;
            incomplete |= !problems.is_empty();
            notices.extend(problems);
        }
        let report = self.kernel.reload_report_in_host_transaction(None).await?;
        let reloaded = report.applied;
        // finished: plugins that didn't start count like startup failures (SPEC §3.3), the rest
        // kept or re-enabled their previous definition; only package failures block everything
        self.reload_pending.borrow_mut().clear();
        if report.failures.is_empty() {
            self.reload_retry.borrow_mut().clear();
        } else {
            self.reload_retry.borrow_mut().extend(self.kernel.def_names());
        }
        notices.extend(plugin_failures::reload_notices(&self.kernel, &report.failures));
        if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "config", &config).await;
            incomplete |= !problems.is_empty();
            notices.extend(problems);
            notices.extend(self.finish_reevaluate(&config, &changed)?);
        }
        self.reload_full_incomplete.set(incomplete);
        // a completed full reload replaces what startup couldn't do: its own failures (if any)
        // keep blocking as an incomplete reload
        self.startup_blocked.replace(vec![]);
        self.plugin_failures.replace(definition_failures);
        self.reloaded.set(true);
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
}
