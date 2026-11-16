//! Hot reload: the reload transaction, its gate / generation / barrier, and syncing the
//! definition set.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mlua::{MultiValue, Value};

use crate::plugins::overrides;
use crate::{Kernel, OverrideRefusal, PluginDef};

/// Outcome of a reload, including failures recovered by restoring an old definition.
pub struct ReloadReport {
    pub applied: Vec<String>,
    pub failures: Vec<String>,
}

impl Kernel {
    /// Make the definition set match `defs` (a full `/reload` after packages changed, SPEC §3.3
    /// "`/reload` 也处理新增和删除的包"): plugins no longer defined are disposed and dropped,
    /// new ones are added (the caller starts them), and a name now coming from another source
    /// (a package plugin removed, so the builtin is back) gets that definition. Returns
    /// (added, removed, replaced, refused); the refusals ([`OverrideRefusal`]) are also recorded
    /// as problems.
    pub async fn sync_defs(
        &self,
        defs: Vec<PluginDef>,
    ) -> (Vec<String>, Vec<String>, Vec<String>, Vec<OverrideRefusal>) {
        let mut wanted: Vec<PluginDef> = Vec::new();
        let (_, refused) = overrides::merge(&mut wanted, defs);
        self.st().problems.extend(refused.iter().map(OverrideRefusal::message));
        let current = self.st().defs.clone();
        let removed: Vec<String> =
            current.iter().filter(|c| !wanted.iter().any(|w| w.name == c.name)).map(|c| c.name.clone()).collect();
        let order = self.st().order.clone();
        for n in order.iter().rev().filter(|n| removed.contains(n)) {
            self.dispose_plugin(n).await;
        }
        let mut added = vec![];
        let mut replaced = vec![];
        {
            let mut st = self.st();
            st.defs.retain(|d| !removed.contains(&d.name));
            for w in wanted {
                match st.defs.iter().position(|d| d.name == w.name) {
                    Some(pos) => {
                        let same =
                            st.defs[pos].source.path == w.source.path && st.defs[pos].source.origin == w.source.origin;
                        if !same {
                            replaced.push(w.name.clone());
                            st.defs[pos] = w;
                        }
                    }
                    None => {
                        added.push(w.name.clone());
                        st.defs.push(w);
                    }
                }
            }
        }
        self.sync_plugin_flags();
        (added, removed, replaced, refused)
    }

    /// Reload one plugin (and its dependents) or everything. Re-reads sources from disk.
    /// Resolves once no reload is in progress (tool calls arriving during a reload run after it).
    pub async fn reload_barrier(&self) {
        let mut rx = self.0.reloading.subscribe();
        let _ = rx.wait_for(|n| *n == 0).await;
    }

    /// Hot reload (SPEC §3.6 part 5), in two steps:
    /// 1. **prepare** — load and validate every target's new definition while the old ones keep
    ///    running. If a requested plugin's new definition fails (load error, missing provider,
    ///    dependency cycle), nothing is changed and the error is returned; in a full reload a
    ///    plugin whose new definition fails simply keeps running on its old one.
    /// 2. **switch** — dispose the targets (cancelling their tasks and tool calls) in reverse
    ///    activation order, apply the new definitions in dependency order; a plugin whose new
    ///    `apply` fails gets its old definition re-applied as a fresh instance, best effort (its
    ///    runtime state and external side effects are not restored). One failure doesn't stop
    ///    the rest. Tool calls arriving meanwhile wait ([`Self::reload_barrier`]).
    pub async fn reload(&self, name: Option<&str>) -> anyhow::Result<Vec<String>> {
        Ok(self.reload_report(name).await?.applied)
    }

    /// Reload while also returning failures which were recovered on a best-effort basis.
    pub async fn reload_report(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        let _gate = self
            .0
            .reload_gate
            .try_lock()
            .map_err(|_| anyhow::anyhow!("reload or model request already in progress; retry afterwards"))?;
        self.reload_report_in_host_transaction(name).await
    }

    /// The host owns `reload_gate` across its wider configuration transaction.
    pub fn reload_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.0.reload_gate.clone()
    }

    pub fn reload_generation(&self) -> u64 {
        self.0.reload_generation.load(Ordering::Relaxed)
    }

    /// Targets of a reload that is running or was interrupted (its future dropped mid-way, so
    /// old and new state may be mixed); recovery requires another reload. A reload that ran to
    /// the end clears its target whatever failed: a plugin it couldn't start is simply not
    /// active, and the host decides whether that blocks requests (SPEC §3.3, §3.6 part five).
    pub fn reload_incomplete(&self) -> Vec<String> {
        self.0.reload_incomplete.lock().unwrap().iter().cloned().collect()
    }

    /// Caller must hold `reload_gate`; used to include plugin reload in the host transaction.
    pub async fn reload_report_in_host_transaction(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        if let Some(n) = name
            && !self.st().defs.iter().any(|d| d.name == n)
        {
            anyhow::bail!("unknown plugin `{n}`");
        }
        let target = name.unwrap_or("<all>").to_string();
        self.0.reload_incomplete.lock().unwrap().insert(target.clone());
        self.0.reload_generation.fetch_add(1, Ordering::Relaxed);
        self.0.reloading.send_modify(|n| *n += 1);
        struct Done<'a>(&'a tokio::sync::watch::Sender<u32>);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.send_modify(|n| *n = n.saturating_sub(1));
            }
        }
        let _done = Done(&self.0.reloading);
        let result = self.reload_inner(name).await;
        {
            let mut incomplete = self.0.reload_incomplete.lock().unwrap();
            if name.is_none() {
                incomplete.clear();
            } else {
                incomplete.remove(&target);
            }
        }
        result
    }

    async fn reload_inner(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        let mut failures = Vec::new();
        let mut targets: Vec<String> = match name {
            None => self.st().defs.iter().map(|d| d.name.clone()).collect(),
            Some(n) => {
                if !self.st().defs.iter().any(|d| d.name == n) {
                    anyhow::bail!("unknown plugin `{n}`");
                }
                let mut v = vec![n.to_string()];
                v.extend(self.dependents(n));
                v
            }
        };
        // 1. prepare: new definitions are loaded and validated before anything is disposed
        let defs = self.st().defs.clone();
        let old_defs: HashMap<String, PluginDef> = defs.iter().map(|d| (d.name.clone(), d.clone())).collect();
        let mut new_defs: Vec<PluginDef> = Vec::with_capacity(defs.len());
        let mut kept: Vec<String> = vec![];
        for d in &defs {
            if !targets.contains(&d.name) {
                new_defs.push(d.clone());
                continue;
            }
            match self.load_def(&d.source).and_then(|nd| {
                if nd.name != d.name {
                    anyhow::bail!("plugin {} renamed itself to `{}` on reload", d.name, nd.name);
                }
                if let Value::Function(_) | Value::Nil = nd.table.get::<Value>("apply")? {
                    Ok(nd)
                } else {
                    anyhow::bail!("plugin {}: `apply` must be a function", d.name)
                }
            }) {
                Ok(nd) => new_defs.push(nd),
                Err(e) => {
                    if name == Some(d.name.as_str()) {
                        // the requested plugin can't be prepared: leave everything as it is
                        anyhow::bail!("reload of {} aborted, nothing changed: {e}", d.name);
                    }
                    let message = format!("{e} (keeping the running definition)");
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    kept.push(d.name.clone());
                    new_defs.push(d.clone());
                }
            }
        }
        let (mut order, mut failed) = Self::resolve_partial(&new_defs);
        if let Some(n) = name
            && let Some((_, e)) = failed.iter().find(|(i, _)| new_defs[*i].name == n)
        {
            anyhow::bail!("reload of {n} aborted, nothing changed: {e}");
        }
        if name.is_none() && !failed.is_empty() {
            // a full reload never drops a plugin whose new definition can't be resolved: it goes
            // back to its old definition (SPEC §3.6 part five, items 1 and 4)
            let mut swapped = false;
            for (i, e) in &failed {
                let n = new_defs[*i].name.clone();
                if let Some(old) = old_defs.get(&n)
                    && old.table.to_pointer() != new_defs[*i].table.to_pointer()
                {
                    let message = format!("plugin {n}: new definition can't start ({e}); keeping the running one");
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    new_defs[*i] = old.clone();
                    kept.push(n);
                    swapped = true;
                }
            }
            if swapped {
                (order, failed) = Self::resolve_partial(&new_defs);
            }
            // still unresolvable (with the old definition too): whatever runs keeps running
            let active = self.st().active.clone();
            for (i, _) in &failed {
                if active.contains_key(&new_defs[*i].name) {
                    kept.push(new_defs[*i].name.clone());
                }
            }
        }
        // plugins whose new definition failed to prepare keep running untouched
        targets.retain(|t| !kept.contains(t));
        for (i, e) in &failed {
            let message = format!("plugin {} not started: {e}", new_defs[*i].name);
            self.st().problems.push(message.clone());
            failures.push(message);
        }

        // CK-2: the cordis tree switches itself (boot.lua `booted.reload`)
        if Self::cordis_tree() {
            self.st().defs = new_defs.clone();
            self.sync_plugin_flags();
            let booted = self.cordis_boot().map_err(|e| anyhow::anyhow!("cordis boot failed: {e}"))?;
            let reload: mlua::Function = booted.get("reload")?;
            let targets: Vec<String> = targets.clone();
            let report: mlua::Table = mare_shared::lua::call_async(self.lua(), &reload, (name, targets)).await?;
            let applied = report.get::<Option<Vec<String>>>("applied")?.unwrap_or_default();
            // plugins whose new definition failed and that run on their previous one again
            for n in report.get::<Option<Vec<String>>>("restored")?.unwrap_or_default() {
                if let Some(old) = old_defs.get(&n)
                    && let Some(slot) = self.st().defs.iter_mut().find(|x| x.name == n)
                {
                    *slot = old.clone();
                }
                self.st().problems.push(format!("plugin {n} re-enabled on its previous definition"));
            }
            // plugins whose new definition cannot start and that keep running on the previous one
            for n in report.get::<Option<Vec<String>>>("kept")?.unwrap_or_default() {
                if let Some(old) = old_defs.get(&n)
                    && let Some(slot) = self.st().defs.iter_mut().find(|x| x.name == n)
                {
                    *slot = old.clone();
                }
            }
            for msg in report.get::<Option<Vec<String>>>("failures")?.unwrap_or_default() {
                self.st().problems.push(msg.clone());
                failures.push(msg);
            }
            return Ok(ReloadReport { applied, failures });
        }

        // 2. switch: dispose the targets, then apply the prepared definitions in order
        let active_order = self.st().order.clone();
        for n in active_order.iter().rev() {
            if targets.contains(n) {
                self.dispose_plugin(n).await;
            }
        }
        self.st().defs = new_defs.clone();
        self.sync_plugin_flags();
        let mut applied = vec![];
        for i in order {
            let d = &new_defs[i];
            if !targets.contains(&d.name) {
                continue;
            }
            match self.apply(d).await {
                Ok(()) => applied.push(d.name.clone()),
                Err(e) => {
                    let message = format!("plugin {} failed: {e}", d.name);
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    // best effort: the old definition as a fresh instance (no state restored)
                    if let Some(old) = old_defs.get(&d.name)
                        && old.table.to_pointer() != d.table.to_pointer()
                    {
                        self.dispose_plugin(&d.name).await;
                        match self.apply(old).await {
                            Ok(()) => {
                                if let Some(slot) = self.st().defs.iter_mut().find(|x| x.name == d.name) {
                                    *slot = old.clone();
                                }
                                self.st()
                                    .problems
                                    .push(format!("plugin {} re-enabled on its previous definition", d.name));
                                applied.push(d.name.clone());
                            }
                            Err(e) => {
                                let message = format!("plugin {} could not be re-enabled: {e}", d.name);
                                self.st().problems.push(message.clone());
                                failures.push(message);
                            }
                        }
                    }
                }
            }
        }
        self.sync_plugin_flags();
        self.emit("kernel/reloaded", MultiValue::new()).await;
        Ok(ReloadReport { applied, failures })
    }
}
