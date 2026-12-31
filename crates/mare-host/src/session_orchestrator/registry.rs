//! Orchestrator construction and queries: extension layers, project scope, op receipts, rekey hooks
//! and the live/closing/loading session tables.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use serde_json::Value as J;
use tokio_util::sync::CancellationToken;

use super::caller::{
    LayeredOrchestratorExt, NoopOrchestratorExt, OrchestratorCaller, OrchestratorError, OrchestratorExt,
};
use super::host_methods::host_session_id;
use super::lifecycle::canonical_dir;
use super::receipts::{InFlightReceiptGuard, ReceiptKey, ReceiptSlot, SessionOpReceipts, reserve_in_flight};
use super::runtime::{LoadTracker, SessionError, SessionRuntime};
use super::{Capacity, SESSION_OP_RECEIPT_CAPACITY, SessionOrchestrator};
use crate::{Host, WebRegistry, WorkspaceRegistry};

impl SessionOrchestrator {
    fn new_inner(
        self_weak: Weak<Self>,
        capacity: Capacity,
        project_cwd: Option<PathBuf>,
        web: Rc<WebRegistry>,
    ) -> Self {
        Self {
            self_weak,
            capacity,
            sessions: RefCell::new(HashMap::new()),
            closing: RefCell::new(HashMap::new()),
            loading: RefCell::new(HashSet::new()),
            reserved: RefCell::new(HashMap::new()),
            shutting_down: Cell::new(false),
            shutdown_cancel: CancellationToken::new(),
            in_flight_shutdown: RefCell::new(None),
            load_tracker: Rc::new(LoadTracker::default()),
            workspaces: WorkspaceRegistry::new(),
            web,
            next_handle_id: Cell::new(1),
            rekey_hooks: RefCell::new(Vec::new()),
            project_cwd: RefCell::new(project_cwd),
            op_receipts: RefCell::new(SessionOpReceipts::new(SESSION_OP_RECEIPT_CAPACITY)),
            in_flight_receipts: RefCell::new(HashMap::new()),
            ext: RefCell::new(Rc::new(NoopOrchestratorExt)),
            ext_layers: RefCell::new(Vec::new()),
        }
    }

    fn alloc_handle_id(&self) -> u64 {
        let id = self.next_handle_id.get();
        self.next_handle_id.set(id.wrapping_add(1).max(1));
        id
    }

    /// Create a [`Capacity::Multi`] session orchestrator.
    pub fn new_multi() -> Rc<Self> {
        Rc::new_cyclic(|weak| Self::new_inner(weak.clone(), Capacity::Multi, None, Rc::new(WebRegistry::new())))
    }

    /// Create a [`Capacity::Single`] session orchestrator bound weakly to `host`.
    pub fn new_single(host: &Arc<Host>) -> Rc<Self> {
        let cwd = canonical_dir(&host.cwd);
        Rc::new_cyclic(|weak| {
            Self::new_inner(weak.clone(), Capacity::Single(Arc::downgrade(host)), Some(cwd), host.web.clone())
        })
    }

    /// Whether this orchestrator runs in multi-runtime mode.
    pub fn is_multi(&self) -> bool {
        matches!(self.capacity, Capacity::Multi)
    }

    /// Current capacity (`Single` or `Multi`).
    pub fn capacity(&self) -> &Capacity {
        &self.capacity
    }

    /// Attach the base transport/frontend [`OrchestratorExt`] implementation.
    pub fn set_ext(&self, ext: Rc<dyn OrchestratorExt>) {
        *self.ext.borrow_mut() = ext;
    }

    /// Push a removable [`OrchestratorExt`] layer above the base extension (for attached
    /// connections sharing a single-host orchestrator). Returns a handle for [`Self::remove_ext`].
    pub fn push_ext(&self, ext: Rc<dyn OrchestratorExt>) -> u64 {
        let id = self.alloc_handle_id();
        self.ext_layers.borrow_mut().push((id, ext));
        id
    }

    /// Remove a previously pushed [`OrchestratorExt`] layer by handle id.
    pub fn remove_ext(&self, id: u64) {
        self.ext_layers.borrow_mut().retain(|(hid, _)| *hid != id);
    }

    /// Number of currently attached removable [`OrchestratorExt`] layers.
    #[cfg(any(test, feature = "test-support"))]
    pub fn ext_layer_count(&self) -> usize {
        self.ext_layers.borrow().len()
    }

    /// Current [`OrchestratorExt`] implementation.
    pub fn ext(&self) -> Rc<dyn OrchestratorExt> {
        let layers = self.ext_layers.borrow();
        if layers.is_empty() {
            return Rc::clone(&self.ext.borrow());
        }
        Rc::new(LayeredOrchestratorExt {
            layers: layers.iter().rev().map(|(_, ext)| Rc::clone(ext)).collect(),
            base: Rc::clone(&self.ext.borrow()),
        })
    }

    /// Set the canonical project root used by [`Self::check_project_scope`].
    pub fn set_project_cwd(&self, cwd: &Path) {
        *self.project_cwd.borrow_mut() = Some(canonical_dir(cwd));
    }

    /// Canonical project root used for project-scope confinement checks.
    pub fn project_cwd(&self) -> Option<PathBuf> {
        self.project_cwd.borrow().clone()
    }

    /// Single source of truth for project-scope resource confinement checks.
    ///
    /// Unrestricted callers pass; restricted callers may only target sessions/directories whose
    /// canonical path equals the orchestrator's project root.
    pub fn check_project_scope(
        &self,
        caller: &OrchestratorCaller,
        _op: &str,
        fallback_project_cwd: &Path,
        target_cwd: Option<&Path>,
        err: impl FnOnce() -> OrchestratorError,
    ) -> Result<(), OrchestratorError> {
        if caller.unrestricted {
            return Ok(());
        }
        let project_cwd = self.project_cwd().unwrap_or_else(|| canonical_dir(fallback_project_cwd));
        if target_cwd.is_some_and(|dir| canonical_dir(dir) == project_cwd) { Ok(()) } else { Err(err()) }
    }

    /// Look up a `request_id` receipt for `(caller_scope, op, req_id)`, verifying parameter fingerprint.
    pub fn lookup_receipt(
        &self,
        caller_scope: &str,
        op: &str,
        req_id: Option<&str>,
        fp: &J,
    ) -> Result<Option<(String, J)>, OrchestratorError> {
        let Some(rid) = req_id else {
            return Ok(None);
        };
        let Some((prev_fp, prev_sid, prev_snap)) = self.op_receipts.borrow_mut().get(caller_scope, op, rid) else {
            return Ok(None);
        };
        if &prev_fp != fp {
            return Err(OrchestratorError::request_id_conflict("request_id was reused with different parameters"));
        }
        Ok(Some((prev_sid, prev_snap)))
    }

    /// Record a `request_id` receipt in the bounded LRU cache.
    pub fn store_receipt(&self, caller_scope: &str, op: &str, req_id: Option<String>, fp: J, sid: &str, snap: &J) {
        if let Some(rid) = req_id {
            self.op_receipts.borrow_mut().put(
                caller_scope.to_owned(),
                op.to_owned(),
                rid,
                fp,
                sid.to_owned(),
                snap.clone(),
            );
        }
    }

    /// Remove all cached `request_id` receipts associated with `session_id` (e.g. on `session/deleted`).
    pub fn remove_receipts_for_session(&self, session_id: &str) {
        self.op_receipts.borrow_mut().remove_session(session_id);
    }

    /// Current number of cached operation receipts (bounded at [`SESSION_OP_RECEIPT_CAPACITY`]).
    #[cfg(any(test, feature = "test-support"))]
    pub fn receipts_len(&self) -> usize {
        self.op_receipts.borrow().len()
    }

    pub(super) async fn replay_receipt(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        op: &str,
        req_id: Option<&str>,
        fp: &J,
        subscribe: Option<bool>,
    ) -> Result<Option<J>, OrchestratorError> {
        let Some((prev_sid, prev_snap)) = self.lookup_receipt(&caller.receipt_scope, op, req_id, fp)? else {
            return Ok(None);
        };
        let snap_epoch = prev_snap.get("session_epoch").and_then(J::as_str);
        match &self.capacity {
            Capacity::Multi => {
                if let Ok(rt) = self.session(&prev_sid)
                    && snap_epoch == Some(rt.host.kernel.event_log().session_identity().1.as_str())
                {
                    self.ext().opened(caller, &rt, true, subscribe).await;
                    return Ok(Some(prev_snap));
                }
            }
            Capacity::Single(weak_host) => {
                if let Some(host) = weak_host.upgrade()
                    && let (Some(live_sid), live_epoch) = host.kernel.event_log().session_identity()
                    && live_sid == prev_sid
                    && snap_epoch == Some(live_epoch.as_str())
                {
                    self.notify_single_opened(caller, &host, subscribe).await;
                    return Ok(Some(prev_snap));
                }
            }
        }
        self.remove_receipts_for_session(&prev_sid);
        Ok(None)
    }

    pub(super) async fn acquire_receipt_slot(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        op: &str,
        req_id: Option<&str>,
        fp: &J,
        subscribe: Option<bool>,
    ) -> Result<ReceiptSlot, OrchestratorError> {
        loop {
            if let Some(prev_snap) = self.replay_receipt(caller, op, req_id, fp, subscribe).await? {
                return Ok(ReceiptSlot::Replayed(prev_snap));
            }
            let Some(rid) = req_id else {
                return Ok(ReceiptSlot::Reserved(None));
            };
            let key: ReceiptKey = (caller.receipt_scope.clone(), op.to_owned(), rid.to_owned());
            let mut rx =
                match reserve_in_flight(&mut self.in_flight_receipts.borrow_mut(), Rc::downgrade(self), key, fp)? {
                    Ok(guard) => return Ok(ReceiptSlot::Reserved(Some(guard))),
                    Err(rx) => rx,
                };
            let outcome = loop {
                if let Some(res) = rx.borrow_and_update().clone() {
                    break Some(res);
                }
                if rx.changed().await.is_err() {
                    break None;
                }
            };
            match outcome {
                Some(Ok(_)) | None => continue,
                Some(Err(err)) => return Err(err),
            }
        }
    }

    pub(super) fn finish_receipt(
        &self,
        caller: &OrchestratorCaller,
        op: &str,
        req_id: Option<String>,
        fp: J,
        mut guard: Option<InFlightReceiptGuard>,
        res: Result<(String, J), OrchestratorError>,
    ) -> Result<J, OrchestratorError> {
        match res {
            Ok((sid, snap)) => {
                if !sid.is_empty() {
                    self.store_receipt(&caller.receipt_scope, op, req_id, fp, &sid, &snap);
                }
                if let Some(ref mut g) = guard {
                    g.finish(Ok((sid, snap.clone())));
                }
                Ok(snap)
            }
            Err(err) => {
                if let Some(ref mut g) = guard {
                    g.finish(Err(err.clone()));
                }
                Err(err)
            }
        }
    }

    /// Register a callback invoked synchronously whenever an active [`Host`] transitions in-place
    /// (`session/changed`) to a new `session_id`. Returns a handle for [`Self::remove_session_rekey`].
    pub fn on_session_rekey(&self, hook: impl Fn(&str, &str, &Rc<SessionRuntime>) + 'static) -> u64 {
        let id = self.alloc_handle_id();
        self.rekey_hooks.borrow_mut().push((id, Box::new(hook)));
        id
    }

    /// Remove a previously registered session rekey callback by handle id.
    pub fn remove_session_rekey(&self, id: u64) {
        self.rekey_hooks.borrow_mut().retain(|(hid, _)| *hid != id);
    }

    /// Number of currently registered session rekey callbacks.
    pub fn rekey_hook_count(&self) -> usize {
        self.rekey_hooks.borrow().len()
    }

    /// Host-wide HTTP/WebSocket route and asset registry.
    pub fn web(&self) -> &Rc<WebRegistry> {
        &self.web
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.get()
    }

    /// Registry indexing loaded sessions by canonical [`WorkspaceId`](crate::WorkspaceId).
    pub fn workspaces(&self) -> &WorkspaceRegistry {
        &self.workspaces
    }

    /// Look up an active session runtime, returning [`SessionError::NotLoaded`] or
    /// [`SessionError::Closing`] when absent.
    pub fn session(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        if let Some(rt) = self.sessions.borrow().get(session_id) {
            return Ok(Rc::clone(rt));
        }
        if self.closing.borrow().contains_key(session_id) {
            return Err(SessionError::Closing(session_id.to_string()));
        }
        Err(SessionError::NotLoaded(session_id.to_string()))
    }

    pub(super) async fn find_runtime(&self, session_id: &str) -> Result<Rc<SessionRuntime>, SessionError> {
        match self.session(session_id) {
            Ok(rt) => Ok(rt),
            Err(SessionError::NotLoaded(_)) => {
                let active: Vec<Rc<SessionRuntime>> = self.sessions.borrow().values().cloned().collect();
                for cand in active {
                    if host_session_id(&cand.host).await.as_deref() == Some(session_id) {
                        return Ok(cand);
                    }
                }
                Err(SessionError::NotLoaded(session_id.to_owned()))
            }
            Err(e) => Err(e),
        }
    }

    pub fn is_closing(&self, session_id: &str) -> bool {
        self.closing.borrow().contains_key(session_id)
    }

    #[cfg(test)]
    pub(crate) fn closing_len(&self) -> usize {
        self.closing.borrow().len()
    }

    pub fn is_loading(&self, session_id: &str) -> bool {
        self.loading.borrow().contains(session_id)
    }

    pub fn len(&self) -> usize {
        self.sessions.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.borrow().is_empty()
    }

    pub fn active_ids(&self) -> Vec<String> {
        self.sessions.borrow().keys().cloned().collect()
    }

    pub fn for_each_session(&self, mut f: impl FnMut(&Rc<SessionRuntime>)) {
        for rt in self.sessions.borrow().values() {
            f(rt);
        }
    }

    pub fn active_and_closing_ids(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.sessions.borrow().keys().cloned().collect();
        ids.extend(self.closing.borrow().keys().cloned());
        ids
    }

    /// Wait until any in-flight unload for `session_id` finishes.
    pub async fn wait_closing(&self, session_id: &str) {
        let mut rx = match self.closing.borrow().get(session_id) {
            Some(entry) => entry.done.subscribe(),
            None => return,
        };
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() || !self.closing.borrow().contains_key(session_id) {
                break;
            }
        }
    }

    pub(super) fn ensure_session_available(
        &self,
        sid: &str,
        loading_reserved_for: Option<&str>,
    ) -> Result<(), SessionError> {
        if self.shutting_down.get() {
            return Err(SessionError::ShuttingDown);
        }
        if self.sessions.borrow().contains_key(sid) {
            return Err(SessionError::AlreadyLoaded(sid.to_string()));
        }
        if self.closing.borrow().contains_key(sid) {
            return Err(SessionError::Closing(sid.to_string()));
        }
        if loading_reserved_for != Some(sid) && self.loading.borrow().contains(sid) {
            return Err(SessionError::Loading(sid.to_string()));
        }
        if self.reserved.borrow().contains_key(sid) {
            return Err(SessionError::AlreadyLoaded(sid.to_string()));
        }
        Ok(())
    }
}
