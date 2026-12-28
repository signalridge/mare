//! Registering hosts as session runtimes, rekeying them on session switch, and the
//! [`crate::RuntimeSet`] reservation contract.

use std::rc::{Rc, Weak};
use std::sync::Arc;

use super::SessionOrchestrator;
use super::host_methods::{agent_busy, host_session_id, host_session_info_field};
use super::runtime::{
    LoadingGuard, SessionError, SessionRuntime, abort_and_shutdown, detach_runtime_host, teardown_closed_host_lua,
};
use crate::{Host, HostOptions, WorkspaceId};

impl SessionOrchestrator {
    /// Register an already-started `Host` into this orchestrator, binding its orchestrator slot to
    /// `self` when `self` is in [`Capacity::Multi`](super::Capacity::Multi) mode.
    pub async fn register_host(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.register_host_inner(host, expected_session_id, ephemeral, None, self.is_multi()).await
    }

    /// Register an already-started `Host` while explicitly preserving its existing orchestrator
    /// capacity (used by attached single-host RPC `RpcRuntime::from_host`).
    pub async fn register_host_keeping_capacity(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        self.register_host_inner(host, expected_session_id, ephemeral, None, false).await
    }

    pub(super) async fn register_host_inner(
        &self,
        host: Arc<Host>,
        expected_session_id: Option<&str>,
        ephemeral: bool,
        loading_guard: Option<&mut LoadingGuard>,
        bind_orchestrator: bool,
    ) -> Result<Rc<SessionRuntime>, SessionError> {
        if self.shutting_down.get() {
            host.shutdown().await;
            teardown_closed_host_lua(&host);
            return Err(SessionError::ShuttingDown);
        }
        if expected_session_id.is_some()
            && let Some(err) = host_session_info_field(&host, "resume_error").await
        {
            let code = host_session_info_field(&host, "resume_error_code").await;
            host.shutdown().await;
            teardown_closed_host_lua(&host);
            return Err(SessionError::ResumeFailed { code, message: err });
        }
        let actual = host_session_id(&host).await;
        let session_id = match (expected_session_id, actual) {
            (Some(expected), Some(actual_id)) if actual_id != expected => {
                host.shutdown().await;
                teardown_closed_host_lua(&host);
                return Err(SessionError::SessionIdMismatch {
                    expected: expected.to_string(),
                    actual: Some(actual_id),
                });
            }
            (Some(expected), None) => {
                host.shutdown().await;
                teardown_closed_host_lua(&host);
                return Err(SessionError::SessionIdMismatch { expected: expected.to_string(), actual: None });
            }
            (_, Some(id)) => id,
            (None, None) if ephemeral => {
                let id = uuid::Uuid::new_v4().to_string();
                let _ = host.apply_session_identity(Some(id.clone()), false);
                id
            }
            (None, None) => {
                host.shutdown().await;
                teardown_closed_host_lua(&host);
                return Err(SessionError::MissingSessionId);
            }
        };

        if !bind_orchestrator
            && let Some(existing) = self.sessions.borrow().get(&session_id).filter(|rt| Arc::ptr_eq(&rt.host, &host))
        {
            return Ok(Rc::clone(existing));
        }

        let reserved = loading_guard.as_ref().and_then(|g| g.sid.as_deref());
        if let Err(err) = self.ensure_session_available(&session_id, reserved) {
            let _ = abort_and_shutdown(&host).await;
            return Err(err);
        }

        let runtime = Rc::new(SessionRuntime::new(session_id.clone(), ephemeral, host));
        if let Some(expected_trust) = self.workspaces.attach(&session_id, &runtime.host) {
            let lua_trusted = runtime
                .host
                .lua()
                .globals()
                .get::<mlua::Table>("mare")
                .and_then(|t| t.get::<Option<bool>>("trusted"))
                .ok()
                .flatten();
            let needs_sync =
                runtime.host.workspace.is_trusted() != expected_trust || lua_trusted != Some(expected_trust);
            if needs_sync
                && let Err(err) =
                    runtime.host.apply_trust(expected_trust, mare_shared::WORKSPACE_TRUST_SOURCE, false).await
            {
                self.workspaces.detach(&runtime.workspace, &session_id);
                let host = detach_runtime_host(runtime);
                let _ = abort_and_shutdown(&host).await;
                return Err(SessionError::HostFailed(err));
            }
        }
        if self.shutting_down.get() {
            self.workspaces.detach(&runtime.workspace, &session_id);
            let host = detach_runtime_host(runtime);
            let _ = abort_and_shutdown(&host).await;
            return Err(SessionError::ShuttingDown);
        }
        if let Some(guard) = loading_guard {
            guard.disarm();
        }
        if bind_orchestrator && let Some(orch) = self.self_weak.upgrade() {
            runtime.host.set_orchestrator(orch);
        }
        self.sessions.borrow_mut().insert(session_id, Rc::clone(&runtime));
        if self.self_weak.strong_count() > 0 {
            let weak_set: Weak<dyn crate::RuntimeSet> = self.self_weak.clone();
            runtime.host.attach_runtime_set(weak_set);
        }
        Ok(runtime)
    }

    fn rekey_host_session(&self, host: &Arc<Host>, new_sid: &str) -> Result<(), SessionError> {
        let rekeyed = {
            let mut sessions = self.sessions.borrow_mut();
            let Some(old_sid) = sessions.iter().find_map(|(sid, rt)| Arc::ptr_eq(&rt.host, host).then(|| sid.clone()))
            else {
                self.reserved.borrow_mut().retain(|sid, owner| !(sid == new_sid && *owner == host.instance_id));
                return Ok(());
            };
            if old_sid == new_sid {
                self.reserved.borrow_mut().retain(|sid, owner| !(sid == new_sid && *owner == host.instance_id));
                return Ok(());
            }
            if sessions.contains_key(new_sid)
                || self.closing.borrow().contains_key(new_sid)
                || self.loading.borrow().contains(new_sid)
                || self.reserved.borrow().get(new_sid).is_some_and(|owner| *owner != host.instance_id)
            {
                return Err(SessionError::AlreadyLoaded(new_sid.to_owned()));
            }
            let Some(old_rt) = sessions.remove(&old_sid) else { return Ok(()) };
            let (_, new_epoch) = host.kernel.event_log().session_identity();
            let new_rt = Rc::new(old_rt.with_rekeyed_identity(new_sid.to_owned(), new_epoch));
            sessions.insert(new_sid.to_owned(), Rc::clone(&new_rt));
            self.reserved.borrow_mut().retain(|sid, owner| !(sid == new_sid && *owner == host.instance_id));
            self.workspaces.detach(&old_rt.workspace, &old_sid);
            let _ = self.workspaces.attach(new_sid, &new_rt.host);
            Some((old_sid, new_rt))
        };
        if let Some((old_sid, new_rt)) = rekeyed {
            new_rt.host.shell.reset_for_session_switch();
            self.remove_receipts_for_session(&old_sid);
            let hooks = self.rekey_hooks.borrow();
            for (_, hook) in hooks.iter() {
                hook(&old_sid, new_sid, &new_rt);
            }
        }
        Ok(())
    }

    pub(super) fn prepare_opts(&self, mut opts: HostOptions) -> HostOptions {
        let Ok(ws_id) = WorkspaceId::local(&opts.cwd) else {
            opts.project_trusted = false;
            if let Some(obj) = opts.args.as_object_mut() {
                obj.insert("trust".into(), serde_json::Value::String("untrusted".into()));
            }
            return opts;
        };
        if let Some(trusted) = self.workspaces.trusted_override(&ws_id) {
            opts.project_trusted = trusted;
            if let Some(obj) = opts.args.as_object_mut() {
                obj.insert(
                    "trust".into(),
                    serde_json::Value::String(if trusted { "trusted" } else { "untrusted" }.to_string()),
                );
            }
        }
        opts
    }
}

impl crate::RuntimeSet for SessionOrchestrator {
    fn reserve(&self, host: &Arc<Host>, session_id: &str) -> Result<(), SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        if let Some(rt) = self.sessions.borrow().get(session_id)
            && !Arc::ptr_eq(&rt.host, host)
        {
            return Err(SessionError::AlreadyLoaded(session_id.to_owned()));
        }
        if self.closing.borrow().contains_key(session_id) {
            return Err(SessionError::Closing(session_id.to_owned()));
        }
        if self.loading.borrow().contains(session_id) {
            return Err(SessionError::Loading(session_id.to_owned()));
        }
        let stale_owner = {
            let reserved = self.reserved.borrow();
            reserved.get(session_id).copied().filter(|&owner| owner != host.instance_id)
        };
        if let Some(owner) = stale_owner {
            let owner_host =
                self.sessions.borrow().values().find(|rt| rt.host.instance_id == owner).map(|rt| Arc::clone(&rt.host));
            if let Some(owner_host) = owner_host {
                owner_host.identity.purge_cancelled_switch();
            }
        }
        let mut reserved = self.reserved.borrow_mut();
        if let Some(&owner) = reserved.get(session_id)
            && owner != host.instance_id
        {
            return Err(SessionError::AlreadyLoaded(session_id.to_owned()));
        }
        reserved.insert(session_id.to_owned(), host.instance_id);
        Ok(())
    }

    fn rekey(&self, host: &Arc<Host>, new_sid: &str) -> Result<(), SessionError> {
        self.rekey_host_session(host, new_sid)
    }

    fn release(&self, host: &Arc<Host>, session_id: &str) {
        let mut reserved = self.reserved.borrow_mut();
        if reserved.get(session_id) == Some(&host.instance_id) {
            reserved.remove(session_id);
        }
    }

    fn list(&self, local_session_id: Option<&str>) -> Vec<crate::LoadedSessionEntry> {
        // the probe calls into each runtime's Lua: never hold the registry borrow across it
        let runtimes: Vec<(String, Arc<Host>)> =
            self.sessions.borrow().values().map(|rt| (rt.session_id.clone(), Arc::clone(&rt.host))).collect();
        let mut out: Vec<crate::LoadedSessionEntry> = runtimes
            .into_iter()
            .map(|(session_id, host)| crate::LoadedSessionEntry {
                busy: (local_session_id != Some(session_id.as_str())).then(|| agent_busy(&host)).flatten(),
                session_epoch: Some(host.kernel.event_log().session_identity().1),
                session_id,
            })
            .collect();
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }
}
