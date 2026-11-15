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
    /// Register a watcher for `ctx` and run it now if the service is available. An error of
    /// this first run is the caller's (the watcher is dropped).
    pub(crate) fn with_service(&self, ctx: u64, name: &str, func: Function) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let id = {
            let mut st = self.st();
            let id = st.next_id;
            st.next_id += 1;
            st.watchers.push(Watcher {
                id,
                ctx,
                name: name.to_string(),
                func,
                entry: None,
                scope: None,
                cleaning: None,
                failed: false,
                stopped: false,
            });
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
            let w = &mut st.watchers[pos];
            w.stopped = true;
            let scope = w.scope.take();
            if scope.is_some() {
                w.cleaning = scope;
            } else if w.cleaning.is_none() {
                st.watchers.remove(pos);
            }
            scope
        };
        if let Some(scope) = scope {
            self.watcher_spawn_cleanup(id, scope);
        }
    }

    /// Run watcher `id` for the current provider in a new scope (nothing if the service is
    /// missing). Synchronous when no earlier scope is being disposed.
    fn watcher_run(&self, id: u64) -> mlua::Result<()> {
        let (name, func, scope) = {
            let mut st = self.st();
            let Some(w) = st.watchers.iter().find(|w| w.id == id && !w.stopped && w.cleaning.is_none()) else {
                return Ok(());
            };
            let (name, func, caller) = (w.name.clone(), w.func.clone(), w.ctx);
            let Some(provider) =
                st.services.get(&name).and_then(|v| v.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
            else {
                return Ok(());
            };
            if !st.ctxs.get(&provider.ctx).is_some_and(|c| !c.disposed) {
                return Ok(());
            }
            let entry = provider.seq;
            let Some(c) = st.ctxs.get(&caller).filter(|c| !c.disposed) else { return Ok(()) };
            let state = CtxState {
                plugin: c.plugin.clone(),
                rank: c.rank,
                disposers: vec![],
                tasks: vec![],
                disposed: false,
                cancel: tokio_util::sync::CancellationToken::new(),
                config: c.config.clone(),
                registrations: Default::default(),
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

    /// A later run failed: report it and serialize cleanup of its partial registrations.
    fn watcher_failed(&self, id: u64, err: mlua::Error) {
        let (plugin, name, scope) = {
            let mut st = self.st();
            let Some(w) = st.watchers.iter_mut().find(|w| w.id == id) else { return };
            let (name, caller, scope) = (w.name.clone(), w.ctx, w.scope.take());
            if scope.is_some() {
                w.cleaning = scope;
            }
            w.failed = true;
            (st.ctxs.get(&caller).map(|c| c.plugin.clone()).unwrap_or_default(), name, scope)
        };
        self.notify_error(&plugin, &format!("with_service {name}"), &err.to_string());
        if let Some(scope) = scope {
            self.watcher_spawn_cleanup(id, scope);
        }
    }

    fn watcher_spawn_cleanup(&self, id: u64, scope: u64) {
        let k = self.clone();
        mare_shared::authority::spawn_local(async move {
            k.dispose_ctx(scope).await;
            k.watcher_cleanup_finished(id, scope);
        });
    }

    fn watcher_cleanup_finished(&self, id: u64, scope: u64) {
        let finished = {
            let mut st = self.st();
            if let Some(pos) = st.watchers.iter().position(|w| w.id == id && w.cleaning == Some(scope)) {
                if st.watchers[pos].stopped {
                    st.watchers.remove(pos);
                    false
                } else {
                    let w = &mut st.watchers[pos];
                    w.cleaning = None;
                    if !w.failed {
                        w.entry = None;
                    }
                    w.failed = false;
                    true
                }
            } else {
                false
            }
        };
        if finished {
            self.watcher_follow(id);
        }
    }

    /// Reconcile with the current entry. While cleanup is in flight, changes coalesce; its
    /// completion will reconcile again. The entry remains set to avoid retrying a failed callback.
    fn watcher_follow(&self, id: u64) {
        let scope = {
            let mut st = self.st();
            let Some(w) = st.watchers.iter().find(|w| w.id == id) else { return };
            let top =
                st.services.get(&w.name).and_then(|v| v.iter().rev().find(|entry| !entry.lifetime.is_cancelled()));
            if w.stopped || w.cleaning.is_some() || top.map(|e| e.seq) == w.entry {
                return;
            }
            if top.is_some_and(|e| !st.ctxs.get(&e.ctx).is_some_and(|c| !c.disposed)) {
                return;
            }
            let w = st.watchers.iter_mut().find(|w| w.id == id).unwrap();
            let scope = w.scope.take();
            w.cleaning = scope;
            w.failed = false;
            scope
        };
        if let Some(scope) = scope {
            self.watcher_spawn_cleanup(id, scope);
        } else if let Err(e) = self.watcher_run(id) {
            self.watcher_failed(id, e);
        }
    }

    pub(crate) fn watchers_follow(&self, name: &str) {
        let ids: Vec<u64> = self.st().watchers.iter().filter(|w| w.name == name).map(|w| w.id).collect();
        for id in ids {
            self.watcher_follow(id);
        }
    }

    /// Disposing ctx `id`, before its own disposers run (Cordis disposes dependents first,
    /// `fiber.ts:712-718`): stop the watchers it owns, and dispose the scopes that follow a
    /// service entry it provides. Those watchers rerun on a fallback provider afterwards
    /// ([`Self::watchers_after_dispose`]).
    pub(crate) async fn watchers_before_dispose(&self, id: u64) {
        let mine: Vec<u64> =
            self.st().services.values().flatten().filter(|entry| entry.ctx == id).map(|entry| entry.seq).collect();
        self.watchers_before_withdraw(Some(id), &mine).await;
    }

    pub(crate) async fn watchers_before_service(&self, registration: u64) {
        self.watchers_before_withdraw(None, &[registration]).await;
    }

    async fn watchers_before_withdraw(&self, owner: Option<u64>, mine: &[u64]) {
        let scopes: Vec<(u64, u64)> = {
            let mut st = self.st();
            let mut scopes = vec![];
            st.watchers.retain_mut(|w| {
                if owner == Some(w.ctx) {
                    scopes.extend(w.scope.take().into_iter().chain(w.cleaning.take()).map(|scope| (w.id, scope)));
                    return false;
                }
                if w.entry.is_some_and(|e| mine.contains(&e)) {
                    if let Some(scope) = w.scope.take() {
                        w.cleaning = Some(scope);
                        w.failed = false;
                    }
                    scopes.extend(w.cleaning.map(|scope| (w.id, scope)));
                }
                true
            });
            scopes
        };
        for (watcher, scope) in scopes {
            // boxed: disposing a scope may dispose the scopes of its own watchers
            let f: Pin<Box<dyn Future<Output = ()>>> = Box::pin(self.dispose_ctx(scope));
            f.await;
            self.watcher_cleanup_finished(watcher, scope);
        }
    }

    /// After a ctx's services are gone: watchers without a scope whose entry is no longer the
    /// current one run for the provider that is current now (a fallback), if any.
    pub(crate) fn watchers_after_dispose(&self) {
        let ids: Vec<u64> = self.st().watchers.iter().map(|w| w.id).collect();
        for id in ids {
            self.watcher_follow(id);
        }
    }
}
