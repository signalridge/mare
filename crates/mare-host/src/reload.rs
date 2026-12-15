//! `/reload config` and the full `/reload`: re-running the configuration, reloading the plugins
//! it changed, and packages / definitions for a full reload.

use std::sync::Arc;

use anyhow::Result;

use crate::Host;
use crate::plugins::defs::wanted_defs;
use crate::plugins::packages::{install_packages, package_hooks};
use crate::plugins::plugin_failures;
use crate::plugins::plugin_failures::PluginFailure;

/// A reload in progress: `reload_active` set, and for a full reload the failures as they were
/// when it started ([`Host::failures`]). Both clear when it drops, on every way out.
struct ReloadActivity<'a>(&'a Host);

impl Drop for ReloadActivity<'_> {
    fn drop(&mut self) {
        self.0.reload_active.set(false);
        self.0.reload_failures.take();
    }
}

fn is_plugin_disabled(cfg: &serde_json::Value, name: &str) -> bool {
    cfg.get(mare_shared::PLUGINS_KEY).and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|v| v.as_bool())
        == Some(false)
}

fn is_plugin_settled_base(name: &str, report: &mare_kernel::ReloadReport, has_failure: bool) -> bool {
    !has_failure && !report.failed_plugins.iter().any(|p| p == name) && !report.restored.iter().any(|r| r == name)
}

struct SettledContext<'a> {
    report: &'a mare_kernel::ReloadReport,
    has_failure: bool,
    has_definition: bool,
    extra_settled: bool,
    disabled_inactive: bool,
}

fn is_plugin_settled(name: &str, ctx: &SettledContext<'_>) -> bool {
    is_plugin_settled_base(name, ctx.report, ctx.has_failure)
        && !ctx.report.kept.iter().any(|k| k == name)
        && (ctx.report.applied.iter().any(|a| a == name)
            || ctx.report.started.iter().any(|s| s == name)
            || ctx.extra_settled
            || !ctx.has_definition
            || ctx.disabled_inactive)
}

impl Host {
    /// `/reload config`: re-run init.lua (+ trusted project config), diff against the current
    /// effective config, reload only plugins whose opts changed and notify changed core options.
    /// Returns `{changed = {...}, reloaded = {...}, warnings = {...}}`.
    pub async fn reload_config(self: &Arc<Self>) -> Result<serde_json::Value> {
        // owned and shared: a slot sync below outlives this call if its caller is cancelled
        let gate = std::rc::Rc::new(self.try_lock_reload_gate()?);
        // the whole reload is one step for the frontends' requests and tool calls (the kernel's
        // reload barrier), held as long as the gate: a slot sync below that outlives this call
        // keeps both
        let hold = std::rc::Rc::new(self.kernel.reload_hold());
        self.reload_active.set(true);
        let _activity = ReloadActivity(self);
        self.reload_epoch.set(self.reload_epoch.get().wrapping_add(1));
        let (old, new, mut changed) = self.reevaluate().await?;
        let km_guard = mare_kernel::KeymapReloadGuard::begin(self.lua());
        let mut reloaded = vec![];
        let mut failures = vec![];
        // `plugins.preset` or a slot's `enabled` changed (or an earlier sync did not finish): the
        // plugin set is resolved again as at startup. The sync runs in a task
        // of its own holding the reload gate, marked pending before its first suspension point:
        // closing the slot of the plugin that runs this reload (`commands`) disposes the caller,
        // not the sync, and a sync cut short is retried by the next `/reload config`.
        let mut started = std::collections::BTreeSet::new();
        let mut slot_replaced_ok = std::collections::BTreeSet::new();
        let mut slot_failed = std::collections::BTreeSet::new();
        if slot_state(&old) != slot_state(&new) || self.slot_sync_pending.get() {
            self.slot_sync_pending.set(true);
            let this = self.clone();
            let held = (gate.clone(), hold.clone());
            let config = new.clone();
            let sync = tokio::task::spawn_local(async move {
                let _held = held;
                let out = this.run_slot_sync(&config).await;
                this.slot_sync_pending.set(false);
                out
            });
            let slot_out = sync.await.map_err(|e| anyhow::anyhow!("slot sync: {e}"))?;
            changed.push("plugins (slots)".into());
            failures.extend(slot_out.notices);
            reloaded.extend(slot_out.started_ok.iter().cloned());
            reloaded.extend(slot_out.replaced_ok.iter().cloned());
            started = slot_out.started_ok;
            slot_replaced_ok = slot_out.replaced_ok;
            slot_failed = slot_out.failed;
        }
        // plugins whose opts changed → reload just those (and their dependents)
        let empty = serde_json::json!({});
        let po = old.get(mare_shared::PLUGINS_KEY).unwrap_or(&empty);
        let pn = new.get(mare_shared::PLUGINS_KEY).unwrap_or(&empty);
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for o in [po, pn] {
            if let Some(m) = o.as_object() {
                names.extend(m.keys().cloned());
            }
        }
        let retry = self.reload_retry.take();
        self.reload_pending.borrow_mut().extend(retry);
        let opt_pending = self.pending_option_reloads.borrow().snapshot_pending();
        self.reload_pending.borrow_mut().extend(opt_pending.iter().cloned());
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
        // just started cleanly on the new config: nothing to reload
        self.reload_pending.borrow_mut().retain(|n| !started.contains(n));
        {
            let mut pending_reloads = self.pending_option_reloads.borrow_mut();
            let pf = self.plugin_failures.borrow();
            for name in &opt_pending {
                let has_def_failure = slot_failed.contains(name) || pf.iter().any(|f| f.plugin == *name);
                if started.contains(name)
                    || slot_replaced_ok.contains(name)
                    || (!definitions.contains(name) && !has_def_failure)
                {
                    pending_reloads.mark_succeeded(name);
                }
            }
        }
        // The whole tree follows the rows once (loader apply_rows): a changed row
        // updates its fiber with the new config, a row turned off is disposed, the rest are left
        // alone. Reloading each name would replace its definition and keep the old config.
        let pending: Vec<String> = self.reload_pending.borrow().iter().cloned().collect();
        if !pending.is_empty() {
            // the changed plugins' definitions are read again first (a broken one keeps its
            // plugin running as it is and is retried by the next config reload)
            let mut failed_prep = std::collections::BTreeSet::new();
            for (n, message) in self.kernel.prepare_changed_defs(&pending).await {
                failed_prep.insert(n.clone());
                self.reload_retry.borrow_mut().insert(n);
                failures.push(message);
            }
            match self.kernel.apply_rows_report().await {
                Ok(report) => {
                    self.reload_pending.borrow_mut().clear();
                    if !report.failures.is_empty() {
                        self.reload_retry.borrow_mut().extend(pending.iter().cloned());
                    }
                    let mut pending_reloads = self.pending_option_reloads.borrow_mut();
                    let pf = self.plugin_failures.borrow();
                    let has_failure = |name: &str| {
                        failed_prep.contains(name) || slot_failed.contains(name) || pf.iter().any(|f| f.plugin == name)
                    };
                    let is_settled = |name: &str| {
                        is_plugin_settled(
                            name,
                            &SettledContext {
                                report: &report,
                                has_failure: has_failure(name),
                                has_definition: definitions.iter().any(|d| d == name),
                                extra_settled: started.contains(name) || slot_replaced_ok.contains(name),
                                disabled_inactive: is_plugin_disabled(&new, name) && !self.kernel.plugin_active(name),
                            },
                        )
                    };
                    for name in &opt_pending {
                        if is_settled(name) {
                            pending_reloads.mark_succeeded(name);
                        } else {
                            self.reload_retry.borrow_mut().insert(name.clone());
                        }
                    }
                    // When a non-option reload (e.g. cancelled `reload_config` retry) already applied a plugin on the
                    // prior attempt, Kernel reports it in `report.kept` while `pending` still tracks it; keep reporting
                    // it as reloaded if settled without error, while `opt_pending` still waits for actual option apply.
                    let settled_pending: Vec<String> = pending
                        .into_iter()
                        .filter(|name| {
                            is_settled(name)
                                || (!opt_pending.contains(name)
                                    && is_plugin_settled_base(name, &report, has_failure(name))
                                    && report.kept.iter().any(|k| k == name))
                        })
                        .collect();
                    reloaded.extend(report.applied.iter().filter(|name| is_settled(name)).cloned());
                    reloaded.extend(report.started.iter().filter(|name| is_settled(name)).cloned());
                    reloaded.extend(settled_pending);
                    failures.extend(report.failures);
                }
                Err(e) => {
                    self.reload_pending.borrow_mut().clear();
                    self.reload_retry.borrow_mut().extend(pending);
                    tracing::warn!("reload config: {e}");
                    failures.push(format!("config reload failed: {e}"));
                }
            }
        }
        reloaded.sort();
        reloaded.dedup();
        for problem in km_guard.finish(false) {
            self.kernel.add_problem(problem.clone());
            failures.push(problem);
        }
        let warnings = self.finish_reevaluate(&new, &changed)?;
        if self.pending_session_trust_revoke.get() {
            self.revoke_session_only_trust_with_gate().await?;
        }
        // plugins left waiting for a service nobody provides (Cordis PENDING), read from the tree
        // once the update is done, whichever path changed it (rows, slots): a dependent whose
        // provider was turned off waits too, though it was not restarted
        let waiting = self.kernel.waiting().await;
        self.sync_web_assets();
        Ok(serde_json::json!({
            "changed": changed, "reloaded": reloaded, "warnings": warnings, "failures": failures, "pending": waiting,
        }))
    }

    /// Full `/reload`: init.lua
    /// runs again, newly declared packages are installed, plugins of added packages start and
    /// those of removed packages are disposed, everything else reloads (a plugin whose new
    /// definition fails keeps its old one), then packages' `config()` runs again. Emits
    /// `reload/completed {added, removed, reloaded, notices}`.
    pub(crate) fn try_lock_reload_gate(&self) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        crate::startup::request_gate::purge_cancelled_leases(self.lua());
        self.reload_gate.clone().try_lock_owned().map_err(|_| {
            let message = if self.reload_active.get() || self.kernel.is_reloading() {
                "reload already in progress; retry afterwards"
            } else {
                "a model request is active; retry afterwards"
            };
            anyhow::Error::new(mare_shared::errors::Coded { code: "busy", message: message.to_owned() })
        })
    }

    pub async fn reload_all(self: &Arc<Self>) -> Result<serde_json::Value> {
        let gate = self.try_lock_reload_gate()?;
        self.reload_all_with_gate(gate).await
    }

    pub(crate) async fn reload_all_with_gate(
        self: &Arc<Self>,
        _reload_guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<serde_json::Value> {
        // the whole reload is one step for the frontends' requests and tool calls (the kernel's
        // reload barrier): they run before it starts or after it ends, never against a tree
        // half reloaded (the old engine applied a reload without yielding)
        let _hold = self.kernel.reload_hold();
        // the restarts make plugins ask for the failures dozens of times (the statusline on every
        // event, llm per missing provider); a half-reloaded tree has no meaningful answer, so they
        // get the failures from before the reload, computed once
        self.reload_failures.replace(Some(self.failures()));
        self.reload_active.set(true);
        let activity = ReloadActivity(self);
        let mut out = self.reload_all_pass().await?;
        // A session switch triggered during this reload (e.g. kernel/reloaded reopening the
        // carried session while session-only trust was active) deferred revocation by setting
        // `pending_session_trust_revoke`; complete revocation inside the same reload barrier.
        if !self.reload_full_incomplete.get() && self.pending_session_trust_revoke.get() {
            out = self.reload_all_pass().await?;
        }
        // live again before the completion event: its listeners (the statusline) read the result
        drop(activity);
        self.kernel.emit_json("reload/completed", out.clone()).await;
        Ok(out)
    }

    async fn reload_all_pass(self: &Arc<Self>) -> Result<serde_json::Value> {
        self.reload_epoch.set(self.reload_epoch.get().wrapping_add(1));
        let revoking_pending = self.pending_session_trust_revoke.get();
        if revoking_pending {
            self.workspace.set_trusted(false);
            let cwd = self.cwd.clone();
            let has_decision = tokio::task::spawn_blocking(move || mare_config::trust::decision(&cwd).is_some())
                .await
                .unwrap_or(false);
            if let Ok(mare) = self.lua().globals().get::<mlua::Table>("mare") {
                let _ = mare.set("trusted", false);
                if let Ok(Some(args)) = mare.get::<Option<mlua::Table>>("args") {
                    let arg_value = if has_decision { "untrusted" } else { "undecided" };
                    let _ = args.set("trust", arg_value);
                    let _ = args.set("trust_pending", false);
                }
            }
        }
        let mut notices: Vec<String> = vec![];
        let mut changed = vec![];
        let pkg_integrity = mare_plugin_manager::IntegrityCache::new();
        let _pkg_integrity_guard = crate::plugins::packages::LuaIntegrityGuard::enter(self.lua(), &pkg_integrity);
        let config = if self.reload.load_init {
            let (_, new, ch) = self.reevaluate().await?;
            changed = ch;
            new
        } else {
            self.kernel.config()
        };
        let km_guard = mare_kernel::KeymapReloadGuard::begin(self.lua());
        self.reload_full_incomplete.set(true);
        let mut incomplete = false;
        let mut package_notices = vec![];
        // Full reload has several suspension points. If it fails or is cancelled, keep the
        // affected definitions eligible for a later config reload even with unchanged options.
        self.reload_pending.borrow_mut().extend(self.kernel.def_names());
        if self.reload.load_init && !self.reload.no_user_plugins {
            // progress in the activity area while new packages install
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
            let (problems, ()) = tokio::join!(
                install_packages(self.lua(), &config, &self.cancel, Some(tx), Some(&pkg_integrity)),
                shown
            );
            package_notices = problems;
            notices.extend(package_notices.iter().cloned());
        }
        let SlotSync { added, removed, replaced, notices: sync_notices, failures: definition_failures } =
            self.sync_definitions(&config, Some(&pkg_integrity)).await;
        let mut failures = definition_failures;
        if self.reload.load_init && !self.reload.no_user_plugins {
            failures.extend(mare_plugin_manager::with_integrity_cache(&pkg_integrity, || {
                plugin_failures::unavailable_packages(&self.kernel, &config, &package_notices)
            }));
        }
        notices.extend(sync_notices);
        let init_problems = if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "init", &config, Some(&pkg_integrity)).await;
            notices.extend(problems.iter().cloned());
            problems
        } else {
            vec![]
        };
        let opt_pending = self.pending_option_reloads.borrow().snapshot_pending();
        let report = self.kernel.reload_report_in_host_transaction(None).await?;
        failures.extend(plugin_failures::package_hook_failures(&self.kernel, &config, "init", &init_problems));
        // finished: plugins that didn't start count like startup failures, the rest
        // kept or re-enabled their previous definition.
        self.reload_pending.borrow_mut().clear();
        if report.failures.is_empty() && report.restored.is_empty() {
            self.reload_retry.borrow_mut().clear();
        } else {
            self.reload_retry.borrow_mut().extend(self.kernel.def_names());
            self.reload_retry.borrow_mut().extend(report.restored.iter().cloned());
        }
        {
            let mut pending_reloads = self.pending_option_reloads.borrow_mut();
            let defs = self.kernel.def_names();
            for name in &opt_pending {
                let settled = is_plugin_settled(
                    name,
                    &SettledContext {
                        report: &report,
                        has_failure: failures.iter().any(|f| f.plugin == *name),
                        has_definition: defs.contains(name),
                        extra_settled: false,
                        disabled_inactive: is_plugin_disabled(&config, name) && !self.kernel.plugin_active(name),
                    },
                );
                if settled {
                    pending_reloads.mark_succeeded(name);
                } else {
                    self.reload_retry.borrow_mut().insert(name.clone());
                }
            }
        }
        let reloaded = report.applied;
        notices.extend(plugin_failures::reload_notices(&self.kernel, &report.failures));
        // waiting for a service nobody provides: shown, not a failure
        notices.extend(report.pending.iter().cloned());
        if self.reload.load_init {
            let problems = package_hooks(&self.kernel, "config", &config, Some(&pkg_integrity)).await;
            failures.extend(plugin_failures::package_hook_failures(&self.kernel, &config, "config", &problems));
            notices.extend(problems);
            notices.extend(self.finish_reevaluate(&config, &changed)?);
        }
        for problem in km_guard.finish(false) {
            self.kernel.add_problem(problem.clone());
            notices.push(problem);
        }
        let blocked = package_notices
            .iter()
            .find(|n| n.starts_with("package installation task failed:"))
            .filter(|_| plugin_failures::package_operation_blocks(&self.kernel, &config))
            .cloned()
            .into_iter()
            .collect::<Vec<_>>();
        let inactive = plugin_failures::start_failures(&self.kernel, &self.kernel.plugin_tree().unwrap_or_default());
        incomplete |= !blocked.is_empty()
            || failures.iter().chain(&inactive).any(|failure| failure.blocks)
            || (revoking_pending && (!report.failures.is_empty() || !report.restored.is_empty()));
        self.reload_full_incomplete.set(incomplete);
        if !incomplete && (revoking_pending || !self.workspace.is_trusted()) {
            self.pending_session_trust_revoke.set(false);
            self.pending_session_trust_full_reload.set(false);
            self.workspace.set_session_only(false);
            self.workspace.update_config(self.kernel.config());
        }
        // a completed full reload replaces what startup couldn't do: its own failures (if any)
        // keep blocking as an incomplete reload
        self.startup_blocked.replace(blocked);
        let previous_failures = self.plugin_failures.replace(failures);
        self.kernel.retain_problems(|problem| !previous_failures.iter().any(|f| f.owns_package_problem(problem)));
        self.reloaded.set(true);
        mare_plugin_manager::with_integrity_cache(&pkg_integrity, || self.sync_web_assets());
        if !incomplete {
            let startup = self.startup_problems.take();
            let retained: Vec<_> = startup
                .iter()
                .filter(|problem| {
                    inactive.iter().any(|f| {
                        problem.strip_prefix(&format!("plugin {} ", f.plugin)).is_some_and(|error| {
                            error == f.error || error.strip_prefix("not started: ") == Some(f.error.as_str())
                        })
                    })
                })
                .cloned()
                .collect();
            self.kernel.retain_problems(|p| !startup.iter().any(|s| s == p) || retained.iter().any(|s| s == p));
            self.startup_problems.replace(retained);
            self.kernel.clear_handler_errors();
        }
        for problem in self.plugin_failures.borrow().iter().filter_map(PluginFailure::package_problem) {
            self.kernel.add_problem(problem);
        }
        for notice in package_notices {
            if !self.plugin_failures.borrow().iter().any(|failure| failure.owns_package_problem(&notice)) {
                if !self.kernel.problems().contains(&notice) {
                    self.kernel.add_problem(notice.clone());
                }
                if !self.startup_problems.borrow().contains(&notice) {
                    self.startup_problems.borrow_mut().push(notice);
                }
            }
        }
        let out = serde_json::json!({
            "added": added,
            "removed": removed,
            "replaced": replaced,
            "reloaded": reloaded,
            "notices": notices,
        });
        Ok(out)
    }
}

/// What [`Host::sync_definitions`] changed.
pub(crate) struct SlotSync {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub replaced: Vec<String>,
    pub notices: Vec<String>,
    pub failures: Vec<PluginFailure>,
}

impl Host {
    /// Resolve the plugin definitions for `config` as startup does (discovery, the same-name
    /// rule, name slots, `plugins.preset`) and make the running set match: removed names are
    /// disposed, added ones are registered (the caller starts them), replaced ones swap their
    /// definition. A definition that no longer reads keeps a running plugin on its old one; a
    /// refusal (same-source twins, the reserved name) never does. Shared by a full `/reload`,
    /// `/reload config` when a slot changed, and a project trusted mid-session.
    pub(crate) async fn sync_definitions(
        self: &Arc<Self>,
        config: &serde_json::Value,
        integrity: Option<&mare_plugin_manager::IntegrityCache>,
    ) -> SlotSync {
        let mut notices = vec![];
        // a definition that no longer loads: a running plugin keeps its definition (and keeps
        // running; WezTerm keeps the last good config), any other is recorded as failed
        let mut definition_failures = vec![];
        let mut kept = vec![];
        let essential = self.kernel.essential_services();
        let mut run_wanted = || {
            wanted_defs(
                &self.kernel,
                config,
                &self.cwd,
                self.workspace.is_trusted(),
                self.reload.no_user_plugins,
                &mut |src, e, slot| {
                    let running = plugin_failures::running_def(&self.kernel, src);
                    // responsible for what the same-name definition it would replace provides: the
                    // running one, or the one read now (a left-out built-in's slot included)
                    let mut same_name = self.kernel.def(&src.name_hint).map(|d| d.services()).unwrap_or_default();
                    same_name.extend(slot.iter().filter(|s| !same_name.contains(s)).cloned().collect::<Vec<_>>());
                    let failure = PluginFailure::plugin(
                        &src.name_hint,
                        "definition",
                        e.clone(),
                        Some(src),
                        &same_name,
                        &essential,
                        plugin_failures::source_package_required(config, src),
                    );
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
            )
        };
        let (mut defs, refusals) = match integrity {
            Some(cache) => mare_plugin_manager::with_integrity_cache(cache, run_wanted),
            None => run_wanted(),
        };
        // a kept definition is still subject to its slot (closed, or left out by the preset)
        defs.extend(kept.into_iter().filter(|d| {
            // a refusal stops only a kept definition from the refused source
            !refusals.iter().any(|r| r.name == d.name && r.source.origin == d.source.origin)
                && mare_plugin::loader::slot_enabled(
                    &d.name,
                    d.source.origin == mare_kernel::Origin::Builtin,
                    &d.tags,
                    config,
                )
        }));
        let (added, removed, replaced, refused) = self.kernel.sync_defs(defs).await;
        let _ = mare_plugin::config_load::sync_plugin_slots(self.kernel.lua(), &self.kernel.effective_declared());
        notices.extend(refused.iter().map(|r| PluginFailure::override_refused(r).notice()));
        definition_failures.extend(refused.iter().map(PluginFailure::override_refused));
        for r in &refusals {
            self.kernel.add_problem(r.message());
            notices.push(PluginFailure::override_refused(r).notice());
            definition_failures.push(PluginFailure::override_refused(r));
        }
        SlotSync { added, removed, replaced, notices, failures: definition_failures }
    }
}

/// What decides the plugin set in a config: `plugins.preset` and every slot's explicit `enabled`.
fn slot_state(config: &serde_json::Value) -> (Option<String>, std::collections::BTreeMap<String, bool>) {
    let plugins = config.get(mare_shared::PLUGINS_KEY).and_then(|p| p.as_object());
    let preset = plugins.and_then(|p| p.get("preset")).and_then(|v| v.as_str()).map(str::to_string);
    let enabled = plugins
        .into_iter()
        .flatten()
        .filter_map(|(name, v)| v.get("enabled").and_then(|e| e.as_bool()).map(|e| (name.clone(), e)))
        .collect();
    (preset, enabled)
}

struct SlotSyncOutcome {
    started_ok: std::collections::BTreeSet<String>,
    replaced_ok: std::collections::BTreeSet<String>,
    failed: std::collections::BTreeSet<String>,
    notices: Vec<String>,
}

impl Host {
    /// The slot sync of a `/reload config` (called with the reload gate held): resolve the set,
    /// reload replaced definitions inside the held lock, start the added ones. Returns structured
    /// start/replace/failure outcome together with notices.
    async fn run_slot_sync(self: &Arc<Self>, config: &serde_json::Value) -> SlotSyncOutcome {
        let sync = self.sync_definitions(config, None).await;
        let mut notices = sync.notices;
        let mut failed: std::collections::BTreeSet<String> = sync.failures.iter().map(|f| f.plugin.clone()).collect();
        let mut replaced_ok = std::collections::BTreeSet::new();
        for n in &sync.replaced {
            match self.kernel.reload_report_in_host_transaction(Some(n)).await {
                Ok(report) => {
                    let clean = report.failures.is_empty()
                        && !report.failed_plugins.iter().any(|p| p == n)
                        && !report.restored.iter().any(|r| r == n)
                        && !report.kept.iter().any(|k| k == n)
                        && (report.applied.iter().any(|a| a == n) || report.started.iter().any(|s| s == n));
                    if clean {
                        replaced_ok.insert(n.clone());
                    } else {
                        failed.insert(n.clone());
                        self.reload_retry.borrow_mut().insert(n.clone());
                    }
                    notices.extend(report.failures);
                }
                Err(e) => {
                    failed.insert(n.clone());
                    self.reload_retry.borrow_mut().insert(n.clone());
                    notices.push(format!("plugin {n} reload failed: {e}"));
                }
            }
        }
        let mut started_ok = std::collections::BTreeSet::new();
        match self.kernel.start_with_tree().await {
            Ok(tree) => {
                for n in &sync.added {
                    let row = tree.iter().find(|row| row.id == *n);
                    let active = !failed.contains(n)
                        && row.is_some_and(|row| !row.disabled && row.state.as_deref() == Some("ACTIVE"));
                    if active {
                        started_ok.insert(n.clone());
                    } else {
                        let already_failed = failed.contains(n);
                        failed.insert(n.clone());
                        self.reload_retry.borrow_mut().insert(n.clone());
                        if !already_failed {
                            let notice = match row {
                                Some(r) if r.state.as_deref() == Some("PENDING") => {
                                    let missing = if r.missing.is_empty() {
                                        "missing service".to_string()
                                    } else {
                                        r.missing.join(", ")
                                    };
                                    format!("plugin {n} pending (waiting for: {missing})")
                                }
                                Some(r) if r.state.as_deref() == Some("FAILED") => {
                                    format!("plugin {n} failed to start")
                                }
                                _ => format!("plugin {n} did not start"),
                            };
                            notices.push(notice);
                        }
                    }
                }
            }
            Err(e) => {
                for n in &sync.added {
                    failed.insert(n.clone());
                    self.reload_retry.borrow_mut().insert(n.clone());
                }
                notices.push(format!("starting plugins: {e}"));
            }
        }
        self.plugin_failures.borrow_mut().extend(sync.failures);
        SlotSyncOutcome { started_ok, replaced_ok, failed, notices }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostOptions;
    use serde_json::json;

    #[tokio::test]
    async fn reload_config_retains_pending_when_added_slot_start_fails() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-slot-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function(_, cfg)
                            if cfg.mode == "boom" then error("slot start boom") end
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = false } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // Simulate unresolved pending reload for `coldplug` while slot is added with `mode = "boom"`.
                host.pending_option_reloads.borrow_mut().record_commit(
                    &["coldplug".to_string()],
                    &[],
                    &[],
                );
                host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'boom' } } }\n",
                )
                .unwrap();
                let report = host.reload_config().await.unwrap();
                let reloaded_list = report["reloaded"].as_array().cloned().unwrap_or_default();
                assert!(
                    !reloaded_list.contains(&json!("coldplug")),
                    "failed added slot start must NOT appear in reloaded: {report:?}"
                );
                assert!(
                    !report["failures"].as_array().map(|a| a.is_empty()).unwrap_or(true),
                    "failed added slot start must surface failure notice: {report:?}"
                );
                let pending_after_fail = host.pending_option_reloads.borrow().snapshot_pending();
                assert!(
                    pending_after_fail.contains("coldplug"),
                    "failed added slot start must NOT clear PendingReloads (report={report:?}, pending={pending_after_fail:?})"
                );

                // Fixing `mode = "ok"` and reloading must now apply `coldplug` cleanly and clear `PendingReloads`.
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'ok' } } }\n",
                )
                .unwrap();
                let ok_report = host.reload_config().await.unwrap();
                assert_eq!(ok_report["failures"], json!([]), "expected clean recovery reload: {ok_report:?}");
                assert!(
                    !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                    "clean reload must clear PendingReloads"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn reload_config_retains_pending_when_row_is_kept() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-kept-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._kept_test_applies = (mare._kept_test_applies or 0) + 1
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let applies_before: i64 = host.lua().load("return mare._kept_test_applies or 0").eval().unwrap();
                host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
                host.pending_option_reloads.borrow_mut().mark_failed("coldplug");
                host.reload_pending.borrow_mut().insert("coldplug".to_string());

                let report = host.reload_config().await.unwrap();
                assert_eq!(report["failures"], json!([]), "{report:?}");
                let applies_after: i64 = host.lua().load("return mare._kept_test_applies or 0").eval().unwrap();
                assert_eq!(applies_after, applies_before, "unchanged row must be kept without re-applying");
                assert!(
                    host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                    "kept row in apply_rows_report must NOT clear PendingReloads"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn reload_all_clears_pending_when_failed_plugin_recovers_into_started() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-all-started-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function(_, cfg)
                            if cfg.mode == "boom" then error("initial start boom") end
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'boom' } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
                host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

                // Recovery puts `coldplug` into `report.started` (`FAILED -> ACTIVE` first apply), NOT `applied`.
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'ok' } } }\n",
                )
                .unwrap();
                let full_report = host.reload_all().await.unwrap();
                assert_eq!(full_report["notices"], json!([]), "{full_report:?}");
                assert!(
                    !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                    "full reload recovering FAILED -> ACTIVE via report.started must clear PendingReloads"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn reload_config_restored_old_definition_excluded_from_reloaded_and_kept_pending() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-restored-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._restored_v1_applies = (mare._restored_v1_applies or 0) + 1
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { mode = 'ok' } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
                host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

                // Replace `coldplug.lua` with a failing new definition so `apply_rows_report()`
                // restores old v1 into `ACTIVE` (Kernel includes it in `report.applied` AND
                // `report.restored`). Public `reloaded` must exclude it and keep it pending.
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            error("new definition v2 apply boom")
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { mode = 'next' } } }\n",
                )
                .unwrap();
                let fail_report = host.reload_config().await.unwrap();
                let reloaded_list = fail_report["reloaded"].as_array().cloned().unwrap_or_default();
                assert!(
                    !fail_report["failures"].as_array().map(|a| a.is_empty()).unwrap_or(true),
                    "expected v2 failure notice: {fail_report:?}"
                );
                assert!(
                    !reloaded_list.contains(&json!("coldplug")),
                    "restored old definition must NOT be advertised in public reloaded: {fail_report:?}"
                );
                assert!(
                    host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                    "restored old definition must retain PendingReloads"
                );

                // Fix `coldplug.lua` cleanly: reload_config now settles and advertises `coldplug` in `reloaded`.
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._restored_v3_applies = (mare._restored_v3_applies or 0) + 1
                        end,
                    }"#,
                )
                .unwrap();
                let ok_report = host.reload_config().await.unwrap();
                assert_eq!(ok_report["failures"], json!([]), "{ok_report:?}");
                assert!(
                    ok_report["reloaded"].as_array().cloned().unwrap_or_default().contains(&json!("coldplug")),
                    "clean v3 recovery must report coldplug in reloaded: {ok_report:?}"
                );
                assert!(
                    !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                    "clean v3 recovery must clear PendingReloads"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn reload_config_pending_kept_plugin_is_publicly_reloaded_when_not_option_pending() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir =
                    TempDir(std::env::temp_dir().join(format!("mare-reload-kept-pending-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/probe2.lua"),
                    r#"return {
                        name = "probe2",
                        config_schema = { n = { type = "integer", default = 1 } },
                        apply = function() end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { probe2 = { n = 1 } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // Simulate a previously cancelled `reload_config()` where `probe2` had already been
                // applied in Kernel (so `apply_rows_report()` now classifies it in `report.kept`),
                // while `host.reload_pending` still holds `"probe2"` and `pending_option_reloads` does not.
                host.reload_pending.borrow_mut().insert("probe2".to_string());
                let report = host.reload_config().await.unwrap();
                assert_eq!(report["failures"], json!([]), "{report:?}");
                assert!(
                    report["reloaded"].as_array().cloned().unwrap_or_default().contains(&json!("probe2")),
                    "cancelled-retry kept plugin not in pending_option_reloads must appear in reloaded: {report:?}"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[test]
    fn settled_predicate_handles_failed_kept_restored_disabled_and_started_cases() {
        let base_report = || mare_kernel::ReloadReport {
            applied: vec![],
            started: vec![],
            failures: vec![],
            failed_plugins: vec![],
            restored: vec![],
            kept: vec![],
            pending: vec![],
        };

        // Failed: failed_plugins or external has_failure prevents settling even if started/applied.
        let mut r_failed = base_report();
        r_failed.failed_plugins.push("p".into());
        r_failed.started.push("p".into());
        assert!(!is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_failed,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: false,
            }
        ));
        assert!(!is_plugin_settled(
            "p",
            &SettledContext {
                report: &base_report(),
                has_failure: true,
                has_definition: false,
                extra_settled: true,
                disabled_inactive: true,
            }
        ));

        // Kept: report.kept prevents settling even when applied, though is_plugin_settled_base stays true.
        let mut r_kept = base_report();
        r_kept.kept.push("p".into());
        r_kept.applied.push("p".into());
        assert!(is_plugin_settled_base("p", &r_kept, false));
        assert!(!is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_kept,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: false,
            }
        ));

        // Restored: blocks both base and settled even if Kernel also put it in applied.
        let mut r_restored = base_report();
        r_restored.restored.push("p".into());
        r_restored.applied.push("p".into());
        assert!(!is_plugin_settled_base("p", &r_restored, false));
        assert!(!is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_restored,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: false,
            }
        ));

        // Disabled: settles when disabled and inactive, does not settle if still active without apply.
        let r_empty = base_report();
        assert!(is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_empty,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: true,
            }
        ));
        assert!(!is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_empty,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: false,
            }
        ));

        // Started: settles when report.started contains the plugin without failures.
        let mut r_started = base_report();
        r_started.started.push("p".into());
        assert!(is_plugin_settled(
            "p",
            &SettledContext {
                report: &r_started,
                has_failure: false,
                has_definition: true,
                extra_settled: false,
                disabled_inactive: false,
            }
        ));

        // Disabled config helper checks plugins.<name>.enabled == false.
        let cfg = serde_json::json!({ "plugins": { "off": { "enabled": false }, "on": { "enabled": true } } });
        assert!(is_plugin_disabled(&cfg, "off"));
        assert!(!is_plugin_disabled(&cfg, "on"));
        assert!(!is_plugin_disabled(&cfg, "missing"));
    }
}
