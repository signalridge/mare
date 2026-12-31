//! [`RpcRuntime`]: construction, anchor/fallback host selection, session open/close bookkeeping,
//! base option cloning and UI broadcasts across connections.

use super::*;

impl RpcRuntime {
    pub fn new(
        manager: Rc<HostManager>,
        base_opts: HostOptions,
        anchor_host: Arc<Host>,
        anchor_session_id: Option<String>,
        shutdown_on_drop: bool,
    ) -> Rc<Self> {
        let (event_wake, _) = tokio::sync::watch::channel(0);
        let anchor_cwd = mare_host::session_orchestrator::canonical_dir(&anchor_host.cwd);
        let anchor_startup_trusted = anchor_host.startup_project_trusted();
        let anchor_cli_trust = anchor_host.startup_cli_trust();
        anchor_host.set_orchestrator(manager.orchestrator().clone());
        let rpc = Rc::new(Self {
            manager,
            base_opts: RefCell::new(base_opts),
            anchor_cwd,
            anchor_startup_trusted,
            anchor_cli_trust,
            runtime_defaults: RefCell::new(RuntimeDefaults::default()),
            fallback_host: RefCell::new(Some(anchor_host)),
            anchor_session_id: RefCell::new(anchor_session_id),
            connections: RefCell::new(HashMap::new()),
            approval_relays: RefCell::new(HashMap::new()),
            rpc_replacing_hosts: RefCell::new(HashMap::new()),
            parked_waits: RefCell::new(Vec::new()),
            approval_reconnect_grace: Cell::new(default_approval_reconnect_grace()),
            event_wake,
            shutdown_on_drop,
            attached_host: None,
            peer_cleanup: RefCell::new(None),
            ext_layer_id: Cell::new(None),
            rekey_hook_id: Cell::new(None),
            shell_sink_id: Cell::new(None),
            on_viewers_changed: RefCell::new(None),
        });
        rpc.manager.orchestrator().set_project_cwd(&rpc.base_opts.borrow().cwd);
        rpc.manager.orchestrator().set_ext(Rc::new(session_ext::RpcSessionExt::new(Rc::downgrade(&rpc))));
        Self::attach_rekey_hook(&rpc);
        rpc
    }

    fn attach_rekey_hook(rpc: &Rc<Self>) {
        let weak = Rc::downgrade(rpc);
        let hook_id = rpc.manager.on_session_rekey(move |old_sid, new_sid, new_rt| {
            let Some(rpc) = weak.upgrade() else { return };
            if rpc.anchor_session_id.borrow().as_deref() == Some(old_sid) {
                *rpc.anchor_session_id.borrow_mut() = Some(new_sid.to_owned());
            }
            {
                let mut defaults = rpc.runtime_defaults.borrow_mut();
                if defaults.anchor_session_id.as_deref() == Some(old_sid) {
                    defaults.anchor_session_id = Some(new_sid.to_owned());
                    defaults.anchor_host = Some(Arc::downgrade(&new_rt.host));
                }
                if let Some((sw_sid, sw_host, _)) = defaults.switched_anchor.as_mut()
                    && sw_sid == old_sid
                {
                    *sw_sid = new_sid.to_owned();
                    *sw_host = Arc::downgrade(&new_rt.host);
                }
            }
            rpc.cancel_parked_waits_for_session(old_sid);
            let conns: Vec<Rc<Conn>> = rpc.connections.borrow().values().filter_map(Weak::upgrade).collect();
            for conn in conns {
                conn.rekey_session(old_sid, new_sid, &new_rt.host);
            }
            rpc.wake_events();
        });
        rpc.rekey_hook_id.set(Some(hook_id));
    }

    pub(crate) fn set_peer_cleanup(&self, cleanup: Box<dyn FnOnce()>) {
        if let Some(prev) = self.peer_cleanup.borrow_mut().replace(cleanup) {
            prev();
        }
    }

    pub(crate) fn run_peer_cleanup(&self) {
        if let Some(cleanup) = self.peer_cleanup.borrow_mut().take() {
            cleanup();
        }
    }

    pub(crate) async fn from_host(host: &Arc<Host>) -> Rc<Self> {
        let manager = HostManager::new_single(host);
        let (ev_id, _) = host.kernel.event_log().session_identity();
        let ephemeral = ev_id.is_none()
            || host
                .lua()
                .globals()
                .get::<Table>("mare")
                .and_then(|m| m.get::<Option<Table>>("args"))
                .ok()
                .flatten()
                .and_then(|a| a.get::<Option<bool>>("no_session").ok().flatten())
                .unwrap_or(false);
        let sid =
            if let Ok(rt) = manager.register_host_keeping_capacity(host.clone(), ev_id.as_deref(), ephemeral).await {
                Some(rt.session_id.clone())
            } else {
                ev_id
            };
        let mut args = json!({});
        if ephemeral {
            args["no_session"] = J::Bool(true);
        }
        let anchor_cwd = mare_host::session_orchestrator::canonical_dir(&host.cwd);
        let anchor_startup_trusted = host.startup_project_trusted();
        let anchor_cli_trust = host.startup_cli_trust();
        let anchor_load_init = host.load_init();
        let no_user_plugins = host.no_user_plugins();
        let initial_trusted = mare_host::resolve_workspace_trust(
            &anchor_cwd,
            true,
            anchor_startup_trusted,
            anchor_cli_trust,
            no_user_plugins,
        );
        mare_host::sync_workspace_trust_args(
            &mut args,
            &anchor_cwd,
            true,
            initial_trusted,
            anchor_cli_trust,
            anchor_load_init && !no_user_plugins,
        );
        let base_opts = HostOptions {
            cwd: host.cwd.clone(),
            mode: host.mode,
            config: host.startup_config(),
            load_init: anchor_load_init,
            project_trusted: initial_trusted,
            args,
            no_user_plugins: host.no_user_plugins(),
        };
        let (event_wake, _) = tokio::sync::watch::channel(0);
        let rpc = Rc::new(Self {
            manager,
            base_opts: RefCell::new(base_opts),
            anchor_cwd,
            anchor_startup_trusted,
            anchor_cli_trust,
            runtime_defaults: RefCell::new(RuntimeDefaults::default()),
            fallback_host: RefCell::new(Some(host.clone())),
            anchor_session_id: RefCell::new(sid),
            connections: RefCell::new(HashMap::new()),
            approval_relays: RefCell::new(HashMap::new()),
            rpc_replacing_hosts: RefCell::new(HashMap::new()),
            parked_waits: RefCell::new(Vec::new()),
            approval_reconnect_grace: Cell::new(default_approval_reconnect_grace()),
            event_wake,
            shutdown_on_drop: false,
            attached_host: Some(host.clone()),
            peer_cleanup: RefCell::new(None),
            ext_layer_id: Cell::new(None),
            rekey_hook_id: Cell::new(None),
            shell_sink_id: Cell::new(None),
            on_viewers_changed: RefCell::new(None),
        });
        if host.mode == mare_plugin::Mode::Tui {
            mare_host::install_tui_mirror(host);
            let weak_rpc = Rc::downgrade(&rpc);
            let weak_host = Arc::downgrade(host);
            let sink_id = host.shell.add_broadcast_sink(Box::new(move |msg| {
                let (Some(rpc), Some(host)) = (weak_rpc.upgrade(), weak_host.upgrade()) else { return };
                match msg {
                    mare_host::ShellBroadcast::Notify { session_id, text, level, id } => {
                        rpc.broadcast_ui(
                            &host,
                            methods::UI_NOTIFY,
                            serde_json::to_value(proto::UiNotifyParams { session_id, text, level: Some(level), id })
                                .unwrap_or(J::Null),
                        );
                    }
                    mare_host::ShellBroadcast::SetEditor { session_id, text, keep_draft, prepend, state } => {
                        rpc.broadcast_ui(
                            &host,
                            methods::UI_SET_EDITOR,
                            serde_json::to_value(proto::UiSetEditorParams {
                                session_id: session_id.clone(),
                                text,
                                keep_draft,
                                prepend,
                            })
                            .unwrap_or(J::Null),
                        );
                        rpc.broadcast_editor_state(session_id.as_deref().unwrap_or(""), &host, &state);
                    }
                    mare_host::ShellBroadcast::EditorState(state) => {
                        rpc.broadcast_editor_state(state.session_id.as_deref().unwrap_or(""), &host, &state);
                    }
                    mare_host::ShellBroadcast::EditorHint { session_id, text } => {
                        rpc.broadcast_ui(
                            &host,
                            methods::UI_EDITOR_HINT,
                            serde_json::to_value(proto::UiEditorHintParams { session_id, text }).unwrap_or(J::Null),
                        );
                    }
                    mare_host::ShellBroadcast::EditorConfig(params) => {
                        rpc.broadcast_ui(
                            &host,
                            methods::UI_EDITOR_CONFIG,
                            serde_json::to_value(params).unwrap_or(J::Null),
                        );
                    }
                    mare_host::ShellBroadcast::Widget(params) => {
                        let sid = params.session_id.clone().unwrap_or_default();
                        let comp = format!("widget:{}", params.widget_id);
                        rpc.broadcast_component(
                            &sid,
                            &host,
                            Some(methods::UI_WIDGET),
                            &comp,
                            serde_json::to_value(params).unwrap_or(J::Null),
                        );
                    }
                    mare_host::ShellBroadcast::Status(params) => {
                        let sid = params.session_id.clone().unwrap_or_default();
                        rpc.broadcast_component(
                            &sid,
                            &host,
                            Some(methods::UI_STATUS),
                            mare_shared::ui::STATUS_COMPONENT,
                            serde_json::to_value(params).unwrap_or(J::Null),
                        );
                    }
                    mare_host::ShellBroadcast::Working { session_id, label, detail, background } => {
                        let sid = session_id.unwrap_or_default();
                        rpc.broadcast_takeover(
                            &sid,
                            &host,
                            "working",
                            json!({ "label": label, "detail": detail, "background": background }),
                        );
                    }
                    mare_host::ShellBroadcast::Overlay(params) => {
                        let sid = params.session_id.clone().unwrap_or_default();
                        rpc.broadcast_component(
                            &sid,
                            &host,
                            Some(methods::UI_OVERLAY),
                            "overlay",
                            serde_json::to_value(params).unwrap_or(J::Null),
                        );
                    }
                }
            }));
            rpc.shell_sink_id.set(Some(sink_id));
        }
        rpc.manager.orchestrator().set_project_cwd(&rpc.base_opts.borrow().cwd);
        let layer_id =
            rpc.manager.orchestrator().push_ext(Rc::new(session_ext::RpcSessionExt::new(Rc::downgrade(&rpc))));
        rpc.ext_layer_id.set(Some(layer_id));
        Self::attach_rekey_hook(&rpc);
        rpc
    }

    pub(super) fn active_sessions(&self) -> Vec<Rc<SessionRuntime>> {
        let mut ids = self.manager.active_ids();
        ids.sort();
        ids.into_iter().filter_map(|id| self.manager.session(&id).ok()).collect()
    }

    /// The process's anchor session runtime (used only for non-target anchor metadata, never as an
    /// implicit request target when `session_id` is omitted).
    pub(super) fn anchor_session(&self) -> Result<Rc<SessionRuntime>, proto::RpcError> {
        let sid = self.anchor_session_id.borrow().clone();
        match sid {
            Some(id) => match self.manager.session(&id) {
                Ok(rt) => Ok(rt),
                Err(_) if self.attached_host.is_some() => self
                    .active_sessions()
                    .into_iter()
                    .next()
                    .ok_or_else(|| proto::RpcError::coded("unknown_session", "no session is open in this process")),
                Err(e) => Err(session_error_to_rpc(e)),
            },
            None => Err(proto::RpcError::coded("unknown_session", "no session is open in this process")),
        }
    }

    pub(super) fn refresh_runtime_defaults(&self) -> RuntimeDefaults {
        let mut defaults = self.runtime_defaults.borrow_mut();
        let switched_reloaded = defaults
            .switched_anchor
            .as_ref()
            .is_some_and(|(_, host, epoch)| host.upgrade().is_some_and(|h| h.reload_epoch() != *epoch));
        if switched_reloaded {
            *defaults = RuntimeDefaults::default();
            return defaults.clone();
        }
        if let Some(sid) = defaults.anchor_session_id.as_deref() {
            let host_reloaded = defaults
                .anchor_host
                .as_ref()
                .and_then(SyncWeak::upgrade)
                .is_some_and(|h| defaults.anchor_reload_epoch.is_some_and(|epoch| epoch != h.reload_epoch()));
            if host_reloaded {
                *defaults = RuntimeDefaults::default();
            } else if self.manager.session(sid).is_err() {
                if let Some((sw_sid, sw_host, sw_epoch)) = defaults.switched_anchor.clone()
                    && self.manager.session(&sw_sid).is_ok()
                {
                    defaults.anchor_session_id = Some(sw_sid);
                    defaults.anchor_host = Some(sw_host);
                    defaults.anchor_reload_epoch = Some(sw_epoch);
                    defaults.switched_anchor = None;
                } else {
                    *defaults = RuntimeDefaults::default();
                }
            }
        }
        defaults.clone()
    }

    pub(crate) fn anchor_host(&self) -> Option<Arc<Host>> {
        if let Ok(rt) = self.anchor_session() {
            return Some(rt.host.clone());
        }
        if let Some(rt) = self.active_sessions().into_iter().next() {
            return Some(rt.host.clone());
        }
        self.fallback_host.borrow().clone()
    }

    async fn shutdown_detached_host(&self, host: Option<Arc<Host>>) {
        if let Some(h) = host
            && !self.active_sessions().iter().any(|rt| Arc::ptr_eq(&rt.host, &h))
        {
            h.shutdown().await;
            let queued = services::REQUEST_ACTIVATIONS
                .try_with(|list| list.borrow_mut().push(PendingActivation::TeardownHostLua(h.clone())))
                .is_ok();
            if !queued {
                mare_host::session_orchestrator::teardown_closed_host_lua(&h);
            }
        }
    }

    pub(super) async fn shutdown_fallback_host(&self, skip: Option<&Arc<Host>>) {
        let prev = self.fallback_host.borrow_mut().take();
        if let Some(h) = prev
            && skip.is_none_or(|s| !Arc::ptr_eq(&h, s))
        {
            self.shutdown_detached_host(Some(h)).await;
        }
    }

    async fn create_fallback_host(&self) -> Result<Arc<Host>, proto::RpcError> {
        let opts = self.clone_clean_session_opts(None, Some(true))?;
        let host =
            Host::new_with_web_and_orchestrator(opts, self.manager.web().clone(), self.manager.orchestrator().clone())
                .await
                .map_err(failure)?;
        let prev = self.fallback_host.borrow_mut().replace(host.clone());
        self.shutdown_detached_host(prev).await;
        Ok(host)
    }

    pub(super) async fn ensure_live_anchor_host(&self) -> Result<Arc<Host>, proto::RpcError> {
        if let Some(h) = self.anchor_host()
            && h.kernel.has_service_exports()
        {
            return Ok(h);
        }
        self.create_fallback_host().await
    }

    pub(super) fn conn_by_id(&self, id: mare_host::ConnId) -> Option<Rc<Conn>> {
        self.connections.borrow().get(&id).and_then(Weak::upgrade)
    }

    /// Anchor host pinned to this server's host project (`base_opts.cwd`), so restricted peer
    /// calls (`session.list`, `session.get`, `session.archive`/`unarchive`/`delete`/`snapshot`,
    /// etc.) never execute inside a sibling-project VM just because the owner switched
    /// `anchor_session_id` to another project.
    pub(super) async fn ensure_project_anchor_host(&self) -> Result<Arc<Host>, proto::RpcError> {
        if self.attached_host.is_some() {
            return self.ensure_live_anchor_host().await;
        }
        let project_cwd = mare_host::session_orchestrator::canonical_dir(&self.base_opts.borrow().cwd);
        let in_project = |h: &Arc<Host>| {
            h.kernel.has_service_exports() && mare_host::session_orchestrator::canonical_dir(&h.cwd) == project_cwd
        };
        if let Ok(rt) = self.anchor_session()
            && in_project(&rt.host)
        {
            return Ok(rt.host.clone());
        }
        if let Some(rt) = self.active_sessions().into_iter().find(|rt| in_project(&rt.host)) {
            return Ok(rt.host.clone());
        }
        if let Some(h) = self.fallback_host.borrow().clone()
            && in_project(&h)
        {
            return Ok(h);
        }
        self.create_fallback_host().await
    }

    /// Anchor host visible to `conn`: owners (and attached single-host servers) see the global
    /// anchor host; peers in multi-session servers are confined to the host project (`base_opts.cwd`).
    pub(super) fn anchor_host_for(&self, conn: &Conn) -> Option<Arc<Host>> {
        if conn.is_owner() || self.attached_host.is_some() {
            return self.anchor_host();
        }
        let project_cwd = mare_host::session_orchestrator::canonical_dir(&self.base_opts.borrow().cwd);
        let in_project = |h: &Arc<Host>| {
            h.kernel.has_service_exports() && mare_host::session_orchestrator::canonical_dir(&h.cwd) == project_cwd
        };
        if let Ok(rt) = self.anchor_session()
            && in_project(&rt.host)
        {
            return Some(rt.host.clone());
        }
        if let Some(rt) = self.active_sessions().into_iter().find(|rt| in_project(&rt.host)) {
            return Some(rt.host.clone());
        }
        self.fallback_host.borrow().clone().filter(in_project)
    }

    pub(super) async fn ensure_anchor_host_for(&self, conn: &Conn) -> Result<Arc<Host>, proto::RpcError> {
        if conn.is_owner() || self.attached_host.is_some() {
            self.ensure_live_anchor_host().await
        } else {
            self.ensure_project_anchor_host().await
        }
    }

    /// Anchor session visible to `conn` for `initialize` metadata: owners (and attached single-host
    /// servers) see the process's anchor session directly; peers in multi-session servers only see
    /// a session belonging to the server's host project (`base_opts.cwd`).
    pub(super) fn anchor_session_for(&self, conn: &Conn) -> Result<Rc<SessionRuntime>, proto::RpcError> {
        let rt = self.anchor_session()?;
        // identity: owners see the global anchor session; peers are confined to the host project
        if conn.is_owner() || self.attached_host.is_some() {
            return Ok(rt);
        }
        let project_cwd = mare_host::session_orchestrator::canonical_dir(&self.base_opts.borrow().cwd);
        if mare_host::session_orchestrator::canonical_dir(&rt.host.cwd) == project_cwd {
            return Ok(rt);
        }
        self.active_sessions()
            .into_iter()
            .find(|cand| mare_host::session_orchestrator::canonical_dir(&cand.host.cwd) == project_cwd)
            .ok_or_else(|| proto::RpcError::coded("unknown_session", "no active session in this project"))
    }

    pub(super) fn conn_id_for_ctx(&self, host: &Arc<Host>, ctx_id: u64) -> Option<mare_host::ConnId> {
        let map = self.connections.borrow();
        map.values().filter_map(Weak::upgrade).find_map(|c| {
            let matches_anchor = c
                .anchor_ctx
                .borrow()
                .as_ref()
                .is_some_and(|(h, cid)| *cid == ctx_id && h.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)));
            let matches_session = c
                .session_ctxs
                .borrow()
                .values()
                .any(|(h, cid)| *cid == ctx_id && h.upgrade().is_some_and(|h| Arc::ptr_eq(&h, host)));
            (matches_anchor || matches_session).then_some(c.id)
        })
    }

    pub(super) fn wake_events(&self) {
        self.event_wake.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(crate) fn subscribe_wake(&self) -> tokio::sync::watch::Receiver<u64> {
        self.event_wake.subscribe()
    }

    pub(crate) fn active_peer_host(&self) -> Option<Arc<Host>> {
        self.anchor_session().ok().map(|rt| rt.host.clone()).or_else(|| self.anchor_host())
    }

    pub(crate) fn set_on_viewers_changed(&self, f: Option<ViewersChangedFn>) {
        *self.on_viewers_changed.borrow_mut() = f;
    }

    pub(crate) fn viewer_count(&self) -> usize {
        self.connections
            .borrow()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|c| {
                c.is_viewer()
                    && !c.closed.get()
                    && self.attached_host.as_ref().is_some_and(|h| h.shell.is_attached(c.id))
            })
            .count()
    }

    pub(super) fn notify_viewers_changed(&self) {
        let count = self.viewer_count();
        if let Some(cb) = self.on_viewers_changed.borrow().as_ref() {
            cb(count);
        }
    }

    pub(super) fn broadcast_ui_for(&self, host: &Host, method: &str, component: Option<&str>, params: J) {
        let mut targets = std::collections::BTreeSet::new();
        if let Some(holder) = host.answerer.holder() {
            targets.insert(holder.0);
        }
        for cid in host.shell.attached_conns() {
            targets.insert(cid.0);
        }
        let conns: Vec<Rc<Conn>> = {
            let map = self.connections.borrow();
            targets.into_iter().filter_map(|id| map.get(&mare_host::ConnId(id)).and_then(Weak::upgrade)).collect()
        };
        for c in conns {
            if c.closed.get() {
                continue;
            }
            if let Some(comp) = component
                && host.shell.has_takeover(c.id, comp)
            {
                continue;
            }
            c.notify(method, params.clone());
        }
    }

    pub(super) fn broadcast_ui(&self, host: &Host, method: &str, params: J) {
        self.broadcast_ui_for(host, method, None, params);
    }

    pub(super) fn broadcast_takeover(&self, session_id: &str, host: &Host, component: &str, payload: J) {
        let holders = host.shell.takeover_holders(component);
        if holders.is_empty() {
            return;
        }
        let params = serde_json::to_value(proto::UiComponentUpdateParams {
            session_id: session_id.to_string(),
            component: component.to_string(),
            payload,
        })
        .unwrap_or(J::Null);
        let conns: Vec<Rc<Conn>> = {
            let map = self.connections.borrow();
            holders.into_iter().filter_map(|cid| map.get(&cid).and_then(Weak::upgrade)).collect()
        };
        for c in conns {
            if !c.closed.get() {
                c.notify(methods::UI_COMPONENT_UPDATE, params.clone());
            }
        }
    }

    pub(super) fn broadcast_component(
        &self,
        session_id: &str,
        host: &Host,
        method: Option<&str>,
        component: &str,
        payload: J,
    ) {
        if let Some(m) = method {
            self.broadcast_ui_for(host, m, Some(component), payload.clone());
        }
        self.broadcast_takeover(session_id, host, component, payload);
    }

    pub(super) fn broadcast_editor_state(&self, session_id: &str, host: &Host, state: &proto::UiEditorStateParams) {
        self.broadcast_component(
            session_id,
            host,
            Some(methods::UI_EDITOR_STATE),
            "editor",
            serde_json::to_value(state).unwrap_or(J::Null),
        );
    }

    pub(super) fn clone_base_opts(&self, cwd_override: Option<&str>) -> Result<HostOptions, proto::RpcError> {
        let mut opts = self.base_opts.borrow().clone();
        if let Some(raw) = cwd_override {
            if raw.trim().is_empty() {
                return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "cwd must not be empty"));
            }
            let path = std::path::PathBuf::from(raw);
            let resolved = if path.is_absolute() { path } else { opts.cwd.join(path) };
            let canonical = dunce::canonicalize(&resolved).unwrap_or(resolved);
            if !canonical.is_dir() {
                return Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    format!("cwd directory does not exist: {}", canonical.display()),
                ));
            }
            opts.cwd = canonical;
        }
        let target_norm = mare_shared::paths::normalize_workspace_path(&opts.cwd).ok();
        let anchor_norm = mare_shared::paths::normalize_workspace_path(&self.anchor_cwd).ok();
        let same_ws = target_norm.is_some() && target_norm == anchor_norm;
        opts.project_trusted = mare_host::resolve_workspace_trust(
            &opts.cwd,
            same_ws,
            self.anchor_startup_trusted,
            self.anchor_cli_trust,
            opts.no_user_plugins,
        );
        mare_host::sync_workspace_trust_args(
            &mut opts.args,
            &opts.cwd,
            same_ws,
            opts.project_trusted,
            self.anchor_cli_trust,
            opts.load_init && !opts.no_user_plugins,
        );
        Ok(opts)
    }

    pub(super) fn clone_clean_session_opts(
        &self,
        cwd_override: Option<&str>,
        no_session: Option<bool>,
    ) -> Result<HostOptions, proto::RpcError> {
        let mut opts = self.clone_base_opts(cwd_override)?;
        if !opts.args.is_object() {
            opts.args = json!({});
        }
        if let Some(args) = opts.args.as_object_mut() {
            for key in [
                "session_id",
                "name",
                "session_new",
                "resume",
                "continue",
                "fork_session",
                "fork_before_entry",
                "add_dirs",
                "restore_permission_ceiling",
                "restore_sandbox_ceiling",
            ] {
                args.remove(key);
            }
            if let Some(ns) = no_session {
                args.insert("no_session".into(), J::Bool(ns));
            }
        }
        Ok(opts)
    }

    pub(super) async fn on_session_opened(
        &self,
        rt: &Rc<SessionRuntime>,
        creator: Option<&Rc<Conn>>,
        make_default: bool,
    ) {
        if make_default || self.anchor_session_id.borrow().is_none() || self.anchor_session().is_err() {
            // Runtime defaults follow the anchor: a `/reload config` on the new anchor clears
            // them, as one on the anchor they were written on does.
            self.refresh_runtime_defaults();
            {
                let mut defaults = self.runtime_defaults.borrow_mut();
                if defaults.anchor_session_id.as_deref().is_some_and(|sid| sid != rt.session_id) {
                    defaults.switched_anchor =
                        Some((rt.session_id.clone(), Arc::downgrade(&rt.host), rt.host.reload_epoch()));
                }
            }
            *self.anchor_session_id.borrow_mut() = Some(rt.session_id.clone());
            let prev = self.fallback_host.borrow_mut().replace(rt.host.clone());
            self.shutdown_detached_host(prev).await;
        }
        let mut conns: Vec<Rc<Conn>> = self.connections.borrow().values().filter_map(Weak::upgrade).collect();
        conns.sort_by_key(|c| c.id.0);
        for conn in &conns {
            let is_creator = creator.is_some_and(|c| c.id == conn.id);
            let Ok(_permit) = conn.cap_gate.acquire().await else { continue };
            if !conn.is_ready() || conn.closed.get() {
                continue;
            }
            let Some((live_rt, live_sid)) = live_session_for_host(conn, rt) else {
                break;
            };
            // identity/lease: only the owner connection holds answerer/UI/callback leases across sessions
            if is_creator && conn.is_owner() {
                let caps = conn.caps.borrow().clone();
                let _ = apply_capabilities_on_session(conn, &live_sid, &live_rt.host, &caps).await;
            } else if !is_creator
                && conn.is_owner()
                && conn.caps.borrow().callbacks
                && let Ok(ctx_id) = conn.ensure_session_ctx(&live_sid, &live_rt.host).await
            {
                live_rt.host.kernel.set_callback_channel(ctx_id, Some(services::callback_channel(conn, &live_sid)));
            }
            inject_global_registrations_on(conn, &live_rt).await;
        }
        // Fallback for sessions opened from Lua (`creator = None`), by an owner without
        // UI/approvals/elicitation capabilities, or after an answerer disconnects/detaches: grant
        // the vacant answerer slot to the best eligible connected owner connection.
        self.promote_fallback_answerer(&rt.host, &rt.session_id, None, true).await;
        self.wake_events();
    }

    pub(super) fn on_session_closed(&self, session_id: &str) {
        // settle a reload of the switched anchor before it goes away
        self.refresh_runtime_defaults();
        {
            let mut defaults = self.runtime_defaults.borrow_mut();
            if defaults.switched_anchor.as_ref().is_some_and(|(sid, _, _)| sid == session_id) {
                defaults.switched_anchor = None;
            }
        }
        if self.anchor_session_id.borrow().as_deref() == Some(session_id) {
            *self.anchor_session_id.borrow_mut() = None;
        }
        let active = self.active_sessions();
        if !active.is_empty() {
            let clear_fallback = self.fallback_host.borrow().as_ref().is_some_and(|h| {
                h.kernel.event_log().session_identity().0.as_deref() == Some(session_id)
                    || !active.iter().any(|rt| Arc::ptr_eq(&rt.host, h))
            });
            if clear_fallback {
                *self.fallback_host.borrow_mut() = None;
            }
        }
        self.cancel_parked_waits_for_session(session_id);
        self.release_relays_for_closed_session(session_id);
        let conns: Vec<Rc<Conn>> = self.connections.borrow().values().filter_map(Weak::upgrade).collect();
        for conn in conns {
            conn.on_session_closed(session_id);
        }
        self.wake_events();
    }
}
