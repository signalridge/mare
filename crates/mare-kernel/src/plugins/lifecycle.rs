//! Starting, applying, disposing and shutting down plugins; each plugin's merged config.

use mlua::{Function, Table, Value};

use crate::{Ctx, CtxState, Kernel, PluginDef};

impl Kernel {
    /// Apply all definitions in dependency order. Failures are recorded, never fatal.
    pub async fn start(&self) -> anyhow::Result<()> {
        if Self::cordis_tree() {
            return self.start_cordis().await;
        }
        let defs = self.st().defs.clone();
        let (order, failed) = Self::resolve_partial(&defs);
        for (i, e) in failed {
            let msg = format!("plugin {} not started: {e}", defs[i].name);
            tracing::warn!("{msg}");
            self.st().problems.push(msg);
        }
        for i in order {
            let d = defs[i].clone();
            if let Err(e) = self.apply(&d).await {
                let msg = format!("plugin {} failed: {e}", d.name);
                tracing::warn!("{msg}");
                self.st().problems.push(msg);
            }
        }
        Ok(())
    }

    /// Batch-10 CK-2: run the plugin tree on cordis (boot.lua) instead of this module. Opt-in
    /// (`MARE_CORDIS_TREE=1`, exactly) until the transition layer carries every built-in; then it is the
    /// only path and this module shrinks to `plugin_config` and `shutdown` (mare-fix).
    pub fn cordis_tree() -> bool {
        // only "1" turns it on: unset, empty or anything else keeps the old path
        std::env::var_os("MARE_CORDIS_TREE").is_some_and(|v| v == "1")
    }

    /// Start the plugin tree through boot.lua (`booted.start`): one cordis fiber per enabled row.
    async fn start_cordis(&self) -> anyhow::Result<()> {
        self.enable_kernel_libs();
        let booted = self.cordis_boot().map_err(|e| anyhow::anyhow!("cordis boot failed: {e}"))?;
        let start: Function = booted.get("start")?;
        let report: Table = mare_shared::lua::call_async(self.lua(), &start, ()).await?;
        let failures: Vec<String> = report.get::<Option<Vec<String>>>("failures")?.unwrap_or_default();
        for msg in failures {
            tracing::warn!("{msg}");
            self.st().problems.push(msg);
        }
        Ok(())
    }

    pub(crate) fn plugin_config(&self, d: &PluginDef) -> mlua::Result<Table> {
        let merged = self.plugin_config_json(d)?;
        match mare_shared::lua::config_to_lua(self.lua(), &merged)? {
            Value::Table(t) => Ok(t),
            _ => self.lua().create_table(),
        }
    }

    /// The plugin's defaults with the user's options on top, as JSON (what [`Self::plugin_config`]
    /// converts; rows.rs compares it to keep an unchanged config the same table, CK-2).
    pub(crate) fn plugin_config_json(&self, d: &PluginDef) -> mlua::Result<serde_json::Value> {
        let lua = self.lua();
        // an invalid option declared `on_invalid = "fail"` keeps the plugin from starting rather
        // than falling back to its default (a restrictive policy never silently becomes `ask`)
        let failed: Option<String> = lua
            .globals()
            .get::<Option<Table>>("mare")?
            .and_then(|m| m.get::<Option<Table>>("_plugin_failed").ok().flatten())
            .and_then(|f| f.get::<Option<String>>(d.name.as_str()).ok().flatten());
        if let Some(why) = failed {
            return Err(mlua::Error::runtime(format!("invalid configuration: {why}")));
        }
        // the declaration's defaults (`config_schema`, SPEC 5.8.2 第 2 条)
        let defaults: Value = match d.table.get::<Value>("config_schema")? {
            Value::Table(schema) => Value::Table(mare_shared::config_schema::defaults(lua, &schema)?),
            _ => Value::Nil,
        };
        let user = self.config().get("plugins").and_then(|p| p.get(&d.name)).cloned();
        let mut merged = match &defaults {
            Value::Table(_) => mare_shared::lua::config_to_json(lua, defaults.clone())?,
            _ => serde_json::Value::Object(Default::default()),
        };
        // option by option, the same rule a runtime write uses ([`effective_option`])
        if let (Some(serde_json::Value::Object(user)), Some(out)) = (user, merged.as_object_mut()) {
            for (k, committed) in user {
                if let Some(v) = effective_option(out.remove(&k), Some(committed)) {
                    out.insert(k, v);
                }
            }
        }
        Ok(merged)
    }

    pub async fn apply(&self, d: &PluginDef) -> anyhow::Result<()> {
        if self.st().active.contains_key(&d.name) {
            return Ok(());
        }
        for s in &d.inject {
            if !self.service_available(s) {
                anyhow::bail!("required service `{s}` is not available");
            }
        }
        let cfg = self.plugin_config(d)?;
        self.st().cfgs.insert(d.name.clone(), cfg.clone());
        let id = {
            let mut st = self.st();
            let id = st.next_id;
            st.next_id += 1;
            let index = st.defs.iter().position(|x| x.name == d.name).unwrap_or(usize::MAX);
            st.provided.remove(&d.name);
            st.ctxs.insert(
                id,
                CtxState {
                    rank: (d.source.origin as u8, index),
                    plugin: d.name.clone(),
                    disposers: vec![],
                    tasks: vec![],
                    disposed: false,
                    cancel: tokio_util::sync::CancellationToken::new(),
                    config: Some(cfg.clone()),
                    registrations: Default::default(),
                },
            );
            st.active.insert(d.name.clone(), id);
            st.order.push(d.name.clone());
            id
        };
        self.add_module_dir(d);
        let ctx = self.lua().create_userdata(Ctx { id, kernel: self.weak() })?;
        let apply: Option<Function> = d.table.get("apply")?;
        let t0 = std::time::Instant::now();
        let res = match apply {
            Some(apply) => mare_shared::lua::call_async::<()>(self.lua(), &apply, (ctx, cfg)).await,
            None => Ok(()),
        };
        let took = t0.elapsed();
        mare_shared::profile::record(&format!("plugin {} ({})", d.name, d.source.origin.as_str()), took);
        if took > std::time::Duration::from_millis(5) {
            tracing::warn!("plugin {} took {:.1}ms to load (budget 5ms)", d.name, took.as_secs_f64() * 1000.0);
        }
        if let Err(e) = res {
            self.dispose_ctx(id).await;
            return Err(anyhow::anyhow!("{e}"));
        }
        Ok(())
    }

    /// The `cfg` table the running plugin `name` received (see [`State`]'s `cfgs`).
    pub fn plugin_cfg(&self, name: &str) -> Option<Table> {
        if !self.is_active(name) {
            return None;
        }
        self.st().cfgs.get(name).cloned()
    }

    pub async fn dispose_plugin(&self, name: &str) {
        let id = self.st().active.get(name).copied();
        if let Some(id) = id {
            self.dispose_ctx(id).await;
        }
    }

    pub async fn dispose_ctx(&self, id: u64) {
        // A reload caller can be cancelled while a Lua disposal hook yields. Run cleanup in a
        // detached local task and let a retry join it instead of treating a half-disposed context
        // as active or ready. The reload failure marker remains set until the retry completes.
        let mut done = {
            let mut disposals = self.0.disposals.lock().unwrap();
            if let Some(done) = disposals.get(&id) {
                done.clone()
            } else {
                let (send, recv) = tokio::sync::watch::channel(false);
                disposals.insert(id, recv.clone());
                let kernel = self.clone();
                mare_shared::authority::spawn_local(async move {
                    struct Finished {
                        kernel: Kernel,
                        id: u64,
                        send: tokio::sync::watch::Sender<bool>,
                    }
                    impl Drop for Finished {
                        fn drop(&mut self) {
                            self.send.send_replace(true);
                            self.kernel.0.disposals.lock().unwrap().remove(&self.id);
                        }
                    }
                    let _finished = Finished { kernel: kernel.clone(), id, send };
                    kernel.dispose_ctx_inner(id).await;
                });
                recv
            }
        };
        let _ = done.wait_for(|finished| *finished).await;
    }

    async fn dispose_ctx_inner(&self, id: u64) {
        let (disposers, registrations, tasks, plugin) = {
            let mut st = self.st();
            let Some(c) = st.ctxs.get_mut(&id) else { return };
            if c.disposed {
                return;
            }
            c.disposed = true;
            c.cancel.cancel();
            let d = std::mem::take(&mut c.disposers);
            let r: Vec<_> = std::mem::take(&mut c.registrations).into_values().collect();
            let t = std::mem::take(&mut c.tasks);
            (d, r, t, c.plugin.clone())
        };
        for entry in self.st().services.values().flatten().filter(|entry| entry.ctx == id) {
            entry.lifetime.cancel();
        }
        self.watchers_before_dispose(id).await;
        // registrations held for JSON callers go with their owner, before its own hooks; ones that
        // failed earlier get another attempt
        self.release_all(&plugin, registrations).await;
        self.retry_releases().await;
        for f in disposers.into_iter().rev() {
            if let Err(e) = f.call_async::<()>(()).await {
                self.notify_error(&plugin, "dispose hook", &e.to_string());
            }
        }
        for t in tasks {
            t.abort();
        }
        let mut st = self.st();
        let mut removed_listener = false;
        for v in st.listeners.values_mut() {
            let before = v.len();
            v.retain(|l| l.ctx != id);
            if v.len() != before {
                removed_listener = true;
            }
        }
        for v in st.services.values_mut() {
            v.retain(|s| s.ctx != id);
        }
        st.event_metadata.retain(|_, metadata| {
            metadata.local_owners.remove(&id);
            !metadata.local_owners.is_empty() || metadata.policy != crate::PolicyMetadata::default()
        });
        st.ctxs.remove(&id);
        let unload = st.active.get(&plugin) == Some(&id);
        drop(st);
        if removed_listener {
            self.bump_policy_epoch();
        }
        if unload {
            self.unload_modules(&plugin);
        }
        let mut st = self.st();
        if st.active.get(&plugin) == Some(&id) {
            st.active.remove(&plugin);
            st.order.retain(|n| n != &plugin);
        }
        drop(st);
        self.watchers_after_dispose();
    }

    /// Dispose everything in reverse activation order and stop the Lua watchdog task.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_until(tokio::time::Instant::now() + std::time::Duration::from_secs(86_400 * 365)).await;
    }

    /// [`Kernel::shutdown`] bounded by `deadline`: every release is started (a disposal runs in
    /// its own task, so starting it is not waiting for it) and waited for until the deadline; one
    /// that does not finish in time never keeps the ones after it from starting. Returns what
    /// did not confirm: plugin names, then "release retries" / "watchdog".
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> Vec<String> {
        let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut unconfirmed = Vec::new();
        // on the cordis tree: close it for good (cordis-lua X2 root:close()), every fiber unloading
        // — session writers, jobs and the rest release here — and its asynchronous cleanup awaited
        // until the deadline; past it, the plugins whose
        // fibers have not unloaded are reported (booted.unsettled()) and their cleanup goes on
        // without us waiting
        if Self::cordis_tree() && tokio::time::timeout(left(), self.close_cordis_tree()).await.is_err() {
            unconfirmed.extend(self.cordis_unsettled());
        }
        let order = self.st().order.clone();
        for name in order.iter().rev() {
            if tokio::time::timeout(left(), self.dispose_plugin(name)).await.is_err() {
                unconfirmed.push(name.clone());
            }
        }
        if tokio::time::timeout(left(), self.retry_releases()).await.is_err() {
            unconfirmed.push("release retries".into());
        }
        if tokio::time::timeout(left(), crate::lua_env::watchdog::stop_watchdog(self.lua())).await.is_err() {
            unconfirmed.push("watchdog".into());
        }
        unconfirmed
    }

    /// `root:close()` on the booted tree, awaited; a tree that never booted has nothing to close.
    async fn close_cordis_tree(&self) {
        let Ok(booted) = self.cordis_boot() else { return };
        let close: mlua::Result<Function> = self
            .lua()
            .load("local booted = ... return function() booted.close():await() end")
            .set_name("=kernel shutdown")
            .call(booted);
        let result = match close {
            Ok(close) => mare_shared::lua::call_async::<()>(self.lua(), &close, ()).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!("closing the plugin tree failed: {e}");
        }
    }

    /// The plugins whose fibers have not finished unloading since the tree began closing
    /// (`booted.unsettled()`, plugin row names, host plugins included); empty off the tree.
    fn cordis_unsettled(&self) -> Vec<String> {
        let Ok(booted) = self.cordis_boot() else { return vec![] };
        match booted.get::<Function>("unsettled").and_then(|f| f.call::<Vec<String>>(())) {
            Ok(names) => names,
            Err(e) => {
                tracing::warn!("listing the plugins still unloading failed: {e}");
                vec!["plugin tree".into()]
            }
        }
    }

    pub fn is_active(&self, name: &str) -> bool {
        self.st().active.contains_key(name)
    }

    /// The value plugin `name` runs with for option `key` when its committed value is `committed`
    /// (`None`: absent): its declared default with the committed value merged in, exactly as at
    /// startup (SPEC 5.8.2 第 6 条: after a runtime write the running `cfg[key]` equals what a
    /// restart would compute). `None` when neither exists.
    pub fn plugin_option_effective(
        &self,
        name: &str,
        key: &str,
        committed: Option<serde_json::Value>,
    ) -> mlua::Result<Option<serde_json::Value>> {
        let lua = self.lua();
        let default = match self.def(name).map(|d| d.table.get::<Value>("config_schema")).transpose()? {
            Some(Value::Table(schema)) => {
                let defaults = mare_shared::config_schema::defaults(lua, &schema)?;
                match defaults.get::<Value>(key)? {
                    Value::Nil => None,
                    v => Some(mare_shared::lua::config_to_json(lua, v)?),
                }
            }
            _ => None,
        };
        Ok(effective_option(default, committed))
    }
}

/// One option's effective value: the committed value merged into the declared default (objects by
/// key, recursively; anything else, lists included, replaces); either alone when the other is
/// absent.
pub fn effective_option(
    default: Option<serde_json::Value>,
    committed: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    match (default, committed) {
        (Some(mut d), Some(c)) => {
            merge_json(&mut d, c);
            Some(d)
        }
        (d, c) => c.or(d),
    }
}

fn merge_json(base: &mut serde_json::Value, other: serde_json::Value) {
    match (base, other) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) if bv.is_object() && v.is_object() => merge_json(bv, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}
