//! `ctx:with_service(name, fn)`: follow a service without depending on it (Cordis `ctx.inject`,
//! `vendor/cordis/src/registry.ts:300-302`, re-run on a provider change by `fiber.ts:617-645`).
//!
//! `fn(svc, scope)` runs now if the service is available, and again whenever another provider
//! entry becomes the current one. Each run gets a fresh child ctx `scope` (the caller's plugin
//! name, rank and config); `svc` is the service proxy bound to it, so whatever `fn` registers
//! through `svc` or `scope` is withdrawn when that provider goes away, before the next run, and
//! when the caller is disposed. The caller is not reloaded with the provider.

use std::future::Future;
use std::pin::Pin;

use mlua::{Function, Value};

use crate::{Ctx, CtxState, Kernel, Watcher};

impl Kernel {
    /// The current provider entry of `name`.
    fn top_entry(&self, name: &str) -> Option<u64> {
        self.st().services.get(name).and_then(|v| v.last()).map(|e| e.seq)
    }

    /// Register a watcher for `ctx` and run it now if the service is available. An error of
    /// this first run is the caller's (the watcher is dropped).
    pub(crate) fn with_service(&self, ctx: u64, name: &str, func: Function) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let id = {
            let mut st = self.st();
            let id = st.next_id;
            st.next_id += 1;
            st.watchers.push(Watcher { id, ctx, name: name.to_string(), func, entry: None, scope: None });
            id
        };
        if let Err(e) = self.watcher_run(id) {
            self.watcher_stop(id);
            return Err(e);
        }
        Ok(id)
    }

    /// Stop a watcher and dispose its scope (`stop()` returned by `ctx:with_service`).
    pub(crate) fn watcher_stop(&self, id: u64) {
        let scope = {
            let mut st = self.st();
            let Some(pos) = st.watchers.iter().position(|w| w.id == id) else { return };
            st.watchers.remove(pos).scope
        };
        if let Some(scope) = scope {
            let k = self.clone();
            tokio::task::spawn_local(async move { k.dispose_ctx(scope).await });
        }
    }

    /// Run watcher `id` for the current provider in a new scope (nothing if the service is
    /// missing). Synchronous: the registrations exist when the provider's `provide` returns.
    fn watcher_run(&self, id: u64) -> mlua::Result<()> {
        let (name, func, scope) = {
            let mut st = self.st();
            let Some(w) = st.watchers.iter().find(|w| w.id == id) else { return Ok(()) };
            let (name, func, caller) = (w.name.clone(), w.func.clone(), w.ctx);
            let Some(entry) = st.services.get(&name).and_then(|v| v.last()).map(|e| e.seq) else { return Ok(()) };
            let Some(c) = st.ctxs.get(&caller).filter(|c| !c.disposed) else { return Ok(()) };
            let state = CtxState {
                plugin: c.plugin.clone(),
                rank: c.rank,
                disposers: vec![],
                tasks: vec![],
                disposed: false,
                config: c.config.clone(),
            };
            let scope = st.next_id;
            st.next_id += 1;
            st.ctxs.insert(scope, state);
            if let Some(w) = st.watchers.iter_mut().find(|w| w.id == id) {
                w.entry = Some(entry);
                w.scope = Some(scope);
            }
            (name, func, scope)
        };
        let ud = self.lua().create_userdata(Ctx { id: scope, kernel: self.weak() })?;
        let svc = self.service_proxy(&name, Value::UserData(ud.clone()))?;
        func.call::<()>((svc, ud))
    }

    /// A later run failed: the plugin's problem, not the provider's. The scope is disposed and
    /// the watcher waits for the next provider change.
    fn watcher_failed(&self, id: u64, err: mlua::Error) {
        let (plugin, name, scope) = {
            let mut st = self.st();
            let Some(w) = st.watchers.iter_mut().find(|w| w.id == id) else { return };
            let (name, caller, scope) = (w.name.clone(), w.ctx, w.scope.take());
            (st.ctxs.get(&caller).map(|c| c.plugin.clone()).unwrap_or_default(), name, scope)
        };
        self.notify_error(&plugin, &format!("with_service {name}"), &err.to_string());
        if let Some(scope) = scope {
            let k = self.clone();
            tokio::task::spawn_local(async move { k.dispose_ctx(scope).await });
        }
    }

    /// After a `provide` of `name`: rerun the watchers whose provider entry is no longer the
    /// current one. A watcher with a live scope (its provider was shadowed) has that scope
    /// disposed first, then reruns — asynchronously, as Cordis unloads before it reloads.
    pub(crate) fn watchers_follow(&self, name: &str) {
        let top = self.top_entry(name);
        let stale: Vec<(u64, Option<u64>)> = {
            let mut st = self.st();
            st.watchers
                .iter_mut()
                .filter(|w| w.name == name && w.entry != top)
                .map(|w| {
                    w.entry = None;
                    (w.id, w.scope.take())
                })
                .collect()
        };
        for (id, scope) in stale {
            match scope {
                None => {
                    if let Err(e) = self.watcher_run(id) {
                        self.watcher_failed(id, e);
                    }
                }
                Some(old) => {
                    let k = self.clone();
                    tokio::task::spawn_local(async move {
                        k.dispose_ctx(old).await;
                        let idle = k.st().watchers.iter().any(|w| w.id == id && w.scope.is_none());
                        if idle && let Err(e) = k.watcher_run(id) {
                            k.watcher_failed(id, e);
                        }
                    });
                }
            }
        }
    }

    /// Disposing ctx `id`, before its own disposers run (Cordis disposes dependents first,
    /// `fiber.ts:712-718`): stop the watchers it owns, and dispose the scopes that follow a
    /// service entry it provides. Those watchers rerun on a fallback provider afterwards
    /// ([`Self::watchers_after_dispose`]).
    pub(crate) async fn watchers_before_dispose(&self, id: u64) {
        let scopes: Vec<u64> = {
            let mut st = self.st();
            let st = &mut *st;
            let mine: Vec<u64> = st.services.values().flatten().filter(|e| e.ctx == id).map(|e| e.seq).collect();
            let mut scopes: Vec<u64> = vec![];
            st.watchers.retain_mut(|w| {
                if w.ctx == id {
                    scopes.extend(w.scope.take());
                    return false;
                }
                // `entry` is kept: no rerun while that entry is still the current one
                if w.entry.is_some_and(|e| mine.contains(&e)) {
                    scopes.extend(w.scope.take());
                }
                true
            });
            scopes
        };
        for scope in scopes {
            // boxed: disposing a scope may dispose the scopes of its own watchers
            let f: Pin<Box<dyn Future<Output = ()>>> = Box::pin(self.dispose_ctx(scope));
            f.await;
        }
    }

    /// After a ctx's services are gone: watchers without a scope whose entry is no longer the
    /// current one run for the provider that is current now (a fallback), if any.
    pub(crate) fn watchers_after_dispose(&self) {
        let pending: Vec<u64> = {
            let st = self.st();
            st.watchers
                .iter()
                .filter(|w| w.scope.is_none())
                .filter(|w| {
                    let top = st.services.get(&w.name).and_then(|v| v.last()).map(|e| e.seq);
                    top.is_some() && top != w.entry
                })
                .map(|w| w.id)
                .collect()
        };
        for id in pending {
            if let Err(e) = self.watcher_run(id) {
                self.watcher_failed(id, e);
            }
        }
    }
}
