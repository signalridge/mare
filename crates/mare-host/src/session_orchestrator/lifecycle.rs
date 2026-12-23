//! The receipt-tracked `session.create` / `load` / `fork` / `close` lifecycle methods and their
//! switch-argument, header-cwd and Single-mode close-selector helpers.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::{Value as J, json};

use super::SessionOrchestrator;
use super::caller::{OrchestratorCaller, OrchestratorError};
use super::host_methods::{
    authorize_switch_settings, host_call_service_json, host_session_id, host_session_info_field, is_lua_session_busy,
    opt_str, parse_request_id, parse_subscribe, resolve_single_close_target,
};
use super::receipts::ReceiptSlot;
use super::runtime::SessionError;
use crate::Host;
use crate::frontend::SESSION_SERVICE;

async fn read_header_async(path: PathBuf) -> Option<J> {
    tokio::task::spawn_blocking(move || mare_store::read_header(&path)).await.ok().flatten()
}

fn insert_restore_ceiling(map: &mut serde_json::Map<String, J>, restore_ceiling: Option<(Option<String>, Option<J>)>) {
    if let Some((perm_ceiling, sb_ceiling)) = restore_ceiling {
        if let Some(preset) = perm_ceiling {
            map.insert("restore_permission_ceiling".into(), J::String(preset));
        }
        if let Some(sb) = sb_ceiling {
            map.insert("restore_sandbox_ceiling".into(), sb);
        }
    }
}

fn new_session_switch_args(
    cwd: Option<&str>,
    name: Option<&str>,
    restore_ceiling: Option<(Option<String>, Option<J>)>,
) -> J {
    let mut sw = serde_json::Map::new();
    sw.insert("kind".into(), J::String("new".into()));
    if let Some(c) = cwd {
        sw.insert("cwd".into(), J::String(c.to_owned()));
    }
    if let Some(n) = name {
        sw.insert("name".into(), J::String(n.to_owned()));
    }
    insert_restore_ceiling(&mut sw, restore_ceiling);
    J::Object(sw)
}

fn resolve_header_cwd(header: Option<&J>) -> Result<Option<PathBuf>, OrchestratorError> {
    let Some(raw) = header.and_then(|v| v.get("cwd")).and_then(J::as_str) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(OrchestratorError::invalid_arguments("session directory is invalid"));
    }
    let canon = canonical_dir(path);
    if !canon.is_dir() {
        return Err(OrchestratorError::invalid_arguments("session directory no longer exists"));
    }
    Ok(Some(canon))
}

/// Outcome of resolving a `session.close` selector in [`Capacity::Single`](super::Capacity::Single) mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleCloseMatch {
    /// Selector matches the active session (exact id, path, unique resolved id, or ≥4-char prefix).
    CloseActive,
    /// Selector resolved to another persisted session that is not currently active (no-op in Single mode).
    NoopUnloaded,
}

/// Canonicalize a directory or file path best-effort for project-scope and path equality checks.
pub fn canonical_dir(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Match a `session.close` selector against the active session in [`Capacity::Single`](super::Capacity::Single) mode,
/// preserving exact id, path, ≥4-char prefix, and ambiguity semantics from `session/lifecycle.lua`.
pub fn match_single_close_selector(
    selector: &str,
    active_id: Option<&str>,
    active_path: Option<&str>,
    resolved_target: Result<Option<&str>, (&str, String)>,
) -> Result<SingleCloseMatch, OrchestratorError> {
    if selector.is_empty() {
        return Err(OrchestratorError::invalid_arguments("session_id must be a non-empty string"));
    }
    let exact_active = active_id == Some(selector)
        || active_path
            .is_some_and(|p| selector == p || canonical_dir(Path::new(selector)) == canonical_dir(Path::new(p)));
    if exact_active {
        return Ok(SingleCloseMatch::CloseActive);
    }
    let prefix_active = active_id.is_some_and(|id| selector.len() >= 4 && id.starts_with(selector));
    match resolved_target {
        Err(("invalid_arguments", msg)) => Err(OrchestratorError::invalid_arguments(msg)),
        Err((code, msg)) => {
            if prefix_active {
                Ok(SingleCloseMatch::CloseActive)
            } else {
                Err(OrchestratorError::coded(code, msg))
            }
        }
        Ok(None) => {
            if prefix_active {
                Ok(SingleCloseMatch::CloseActive)
            } else {
                Err(OrchestratorError::unknown_session(format!("no session matches `{selector}`")))
            }
        }
        Ok(Some(target_id)) => {
            if active_id == Some(target_id) {
                Ok(SingleCloseMatch::CloseActive)
            } else if prefix_active {
                Err(OrchestratorError::invalid_arguments(format!("session id `{selector}` is ambiguous")))
            } else {
                Ok(SingleCloseMatch::NoopUnloaded)
            }
        }
    }
}

impl SessionOrchestrator {
    fn validate_lifecycle_args(anchor: &Host, method: &str, arguments: &J) -> Result<(), OrchestratorError> {
        if let Some(spec) = anchor.kernel.service_method(SESSION_SERVICE, method) {
            let mut shaped = arguments.clone();
            mare_shared::schema::shape_empty(&mut shaped, &spec.wire_params());
            let schema = mare_shared::schema::Schema::compile_contract(spec.wire_params())
                .map_err(OrchestratorError::internal)?;
            schema.validate(&shaped).map_err(OrchestratorError::invalid_arguments)?;
        }
        Ok(())
    }

    /// Orchestrated `session.create` (multi-runtime creates a new `SessionRuntime`; single-runtime
    /// delegates to the host's provider once `session.switch` is wired).
    pub async fn create(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        arguments: &J,
    ) -> Result<J, OrchestratorError> {
        let obj =
            arguments.as_object().ok_or_else(|| OrchestratorError::invalid_arguments("arguments must be an object"))?;
        let req_id = parse_request_id(obj)?;
        let subscribe = parse_subscribe(obj)?;
        Self::validate_lifecycle_args(anchor, "create", arguments)?;

        let cwd = opt_str(obj, "cwd")?;
        let name = opt_str(obj, "name")?;
        if name.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(OrchestratorError::invalid_arguments("name must not be empty"));
        }
        let fp = json!({ "cwd": cwd, "name": name });
        let receipt_guard = match self.acquire_receipt_slot(caller, "create", req_id.as_deref(), &fp, subscribe).await?
        {
            ReceiptSlot::Replayed(prev_snap) => return Ok(prev_snap),
            ReceiptSlot::Reserved(guard) => guard,
        };
        let res = self.create_reserved(caller, anchor, cwd, name, subscribe).await;
        self.finish_receipt(caller, "create", req_id, fp, receipt_guard, res)
    }

    async fn create_reserved(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        cwd: Option<String>,
        name: Option<String>,
        subscribe: Option<bool>,
    ) -> Result<(String, J), OrchestratorError> {
        let project_cwd = self.project_cwd().unwrap_or_else(|| canonical_dir(&anchor.cwd));
        let anchor_canon = canonical_dir(&anchor.cwd);
        let target_canon = if let Some(ref raw_cwd) = cwd {
            if raw_cwd.trim().is_empty() {
                return Err(OrchestratorError::invalid_arguments("cwd must not be empty"));
            }
            let path = PathBuf::from(raw_cwd);
            let resolved = if path.is_absolute() { path } else { project_cwd.join(path) };
            self.check_project_scope(caller, "session.create", &anchor.cwd, Some(&resolved), || {
                OrchestratorError::denied("restricted callers cannot create sessions outside the current project")
            })?;
            canonical_dir(&resolved)
        } else {
            project_cwd.clone()
        };
        let mut ceiling_host = Arc::clone(anchor);
        if !caller.unrestricted {
            let loaded_host = self
                .sessions
                .borrow()
                .values()
                .filter(|rt| canonical_dir(&rt.host.cwd) == target_canon)
                .min_by(|a, b| a.session_id.cmp(&b.session_id))
                .map(|rt| Arc::clone(&rt.host));
            if target_canon != anchor_canon
                && let Some(host) = loaded_host
            {
                ceiling_host = host;
            }
        }
        let restore_ceiling =
            (!caller.unrestricted).then(|| crate::agent::inheritance::host_permission_ceiling(&ceiling_host));
        if !self.is_multi() {
            if let Some(ref raw_cwd) = cwd {
                let path = PathBuf::from(raw_cwd);
                let resolved = if path.is_absolute() { path } else { anchor.cwd.join(path) };
                if canonical_dir(&resolved) != anchor_canon {
                    return Err(OrchestratorError::coded(
                        "unsupported",
                        "cannot change cwd in single-session mode; start a multi-session runtime or open a host in the target directory",
                    ));
                }
            }
            if anchor.bound_session_calls() > 0 {
                return Err(OrchestratorError::coded(
                    "busy",
                    "cannot switch sessions while a call bound to this session is running; retry",
                ));
            }
            let sw = new_session_switch_args(cwd.as_deref(), name.as_deref(), restore_ceiling);
            let snap = host_call_service_json(anchor, SESSION_SERVICE, "switch", vec![sw]).await?;
            mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
            self.notify_single_opened(caller, anchor, subscribe).await;
            let new_sid = snap
                .get("session_id")
                .and_then(J::as_str)
                .map(str::to_owned)
                .or_else(|| anchor.kernel.event_log().session_identity().0)
                .unwrap_or_default();
            return Ok((new_sid, snap));
        }

        let ext = self.ext();
        let mut opts = ext.clean_opts(cwd.as_deref(), None)?;
        if let Some(args) = opts.args.as_object_mut() {
            if let Some(ref n) = name {
                args.insert("name".into(), J::String(n.clone()));
            }
            insert_restore_ceiling(args, restore_ceiling);
        }
        mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
        let rt = self.create_session(opts).await.map_err(OrchestratorError::from_session_error)?;
        ext.apply_defaults(&rt).await;
        let snap_pre = match host_call_service_json(
            &rt.host,
            SESSION_SERVICE,
            "get",
            vec![J::String(rt.session_id.clone())],
        )
        .await
        {
            Ok(snap) => snap,
            Err(err) => {
                let _ = self.close_session(&rt.session_id).await;
                ext.closed(&rt.session_id);
                return Err(err);
            }
        };
        if !rt.host.kernel.event_log().has_event_in_current_epoch("session/changed") {
            let mut payload = json!({ "session_id": rt.session_id, "reason": "new" });
            if let Some(path) = snap_pre.get("path").and_then(J::as_str)
                && let Some(map) = payload.as_object_mut()
            {
                map.insert("path".into(), J::String(path.to_owned()));
            }
            let _ = rt.host.kernel.event_log().admit_json("session/changed", payload).await;
        }
        ext.opened(caller, &rt, true, subscribe).await;
        Ok((rt.session_id.clone(), snap_pre))
    }

    /// Orchestrated `session.load`.
    pub async fn load(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        arguments: &J,
    ) -> Result<J, OrchestratorError> {
        let obj =
            arguments.as_object().ok_or_else(|| OrchestratorError::invalid_arguments("arguments must be an object"))?;
        let _req_id = parse_request_id(obj)?;
        let subscribe = parse_subscribe(obj)?;
        Self::validate_lifecycle_args(anchor, "load", arguments)?;

        let sid = opt_str(obj, "session_id")?;
        let path_arg = opt_str(obj, "path")?;
        let (selector, by_path) = match (sid, path_arg) {
            (Some(s), None) => (s, false),
            (None, Some(p)) => {
                if !caller.allow_path {
                    return Err(OrchestratorError::invalid_arguments(
                        "only the primary connection may load a session by path",
                    ));
                }
                (p, true)
            }
            (Some(_), Some(_)) => {
                return Err(OrchestratorError::invalid_arguments("pass either `session_id` or `path`, not both"));
            }
            (None, None) => {
                return Err(OrchestratorError::invalid_arguments("`session_id` or `path` is required"));
            }
        };
        let restore_ceiling =
            (!caller.unrestricted).then(|| crate::agent::inheritance::host_permission_ceiling(anchor));
        if !self.is_multi() {
            if anchor.bound_session_calls() > 0 {
                return Err(OrchestratorError::coded(
                    "busy",
                    "cannot switch sessions while a call bound to this session is running; retry",
                ));
            }
            let ext = self.ext();
            let mut sw = serde_json::Map::new();
            sw.insert("kind".into(), J::String("load".into()));
            if by_path {
                let header = read_header_async(PathBuf::from(&selector)).await;
                let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
                self.check_project_scope(caller, "session.load", &anchor.cwd, header_cwd, || {
                    OrchestratorError::invalid_arguments(format!("no session matches `{selector}`"))
                })?;
                sw.insert("path".into(), J::String(selector));
            } else if !caller.allow_path || !caller.unrestricted {
                let resolved_path = ext.resolve_selector(anchor, caller, &selector, false).await?;
                let header = read_header_async(PathBuf::from(&resolved_path)).await;
                let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
                self.check_project_scope(caller, "session.load", &anchor.cwd, header_cwd, || {
                    OrchestratorError::invalid_arguments(format!("no session matches `{selector}`"))
                })?;
                sw.insert("path".into(), J::String(resolved_path));
            } else {
                sw.insert("session_id".into(), J::String(selector));
            }
            insert_restore_ceiling(&mut sw, restore_ceiling);
            authorize_switch_settings(anchor, caller)?;
            let snap = host_call_service_json(anchor, SESSION_SERVICE, "switch", vec![J::Object(sw)]).await?;
            mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
            self.notify_single_opened(caller, anchor, subscribe).await;
            return Ok(snap);
        }

        let ext = self.ext();
        if !by_path && let Ok(rt) = self.session(&selector) {
            self.check_project_scope(caller, "session.load", &anchor.cwd, Some(&rt.host.cwd), || {
                OrchestratorError::invalid_arguments(format!("no session matches `{selector}`"))
            })?;
            let snap = host_call_service_json(&rt.host, SESSION_SERVICE, "get", vec![J::String(rt.session_id.clone())])
                .await?;
            ext.opened(caller, &rt, false, subscribe).await;
            return Ok(snap);
        }
        let resolved_path = ext.resolve_selector(anchor, caller, &selector, false).await?;
        let header = read_header_async(PathBuf::from(&resolved_path)).await;
        let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
        self.check_project_scope(caller, "session.load", &anchor.cwd, header_cwd, || {
            OrchestratorError::invalid_arguments(format!("no session matches `{selector}`"))
        })?;
        let header_sid = header.as_ref().and_then(|v| v.get("session_id")).and_then(J::as_str).map(str::to_owned);
        if let Some(ref existing_id) = header_sid
            && let Ok(rt) = self.session(existing_id)
        {
            self.check_project_scope(caller, "session.load", &anchor.cwd, Some(&rt.host.cwd), || {
                OrchestratorError::invalid_arguments(format!("no session matches `{selector}`"))
            })?;
            let snap = host_call_service_json(&rt.host, SESSION_SERVICE, "get", vec![J::String(rt.session_id.clone())])
                .await?;
            ext.opened(caller, &rt, false, subscribe).await;
            return Ok(snap);
        }

        let load_cwd = resolve_header_cwd(header.as_ref())?;
        let mut opts = ext.clean_opts(load_cwd.as_deref().and_then(Path::to_str), Some(false))?;
        if let Some(args) = opts.args.as_object_mut() {
            args.insert("resume".into(), J::String(resolved_path));
            insert_restore_ceiling(args, restore_ceiling);
        }
        let pre_sid = header_sid.clone();
        type PreparedLoadHost = Rc<RefCell<Option<(String, Arc<Host>)>>>;
        let prepared: PreparedLoadHost = Rc::new(RefCell::new(None));
        mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
        let load_res = self
            .load_session_with_before_ready(header_sid.as_deref(), opts, {
                let ext = Rc::clone(&ext);
                let caller = caller.clone();
                let prepared = Rc::clone(&prepared);
                move |host| async move {
                    let sid =
                        pre_sid.clone().or_else(|| host.kernel.event_log().session_identity().0).unwrap_or_default();
                    if !sid.is_empty() {
                        *prepared.borrow_mut() = Some((sid, Arc::clone(&host)));
                    }
                    ext.before_ready(&caller, pre_sid, host).await;
                }
            })
            .await;
        let rt = match load_res {
            Ok(rt) => rt,
            Err(err) => {
                if let Some((sid, failed_host)) = prepared.borrow_mut().take() {
                    ext.rollback_before_ready(caller, &sid, &failed_host);
                }
                return Err(OrchestratorError::from_session_error(err));
            }
        };
        if let Some(err) = host_session_info_field(&rt.host, "resume_error").await {
            let err_code = host_session_info_field(&rt.host, "resume_error_code").await;
            let _ = self.close_session(&rt.session_id).await;
            if let Some((sid, failed_host)) = prepared.borrow_mut().take() {
                ext.rollback_before_ready(caller, &sid, &failed_host);
            }
            ext.closed(&rt.session_id);
            let code = match err_code.as_deref() {
                Some("cancelled") => "cancelled",
                _ => "invalid_arguments",
            };
            return Err(OrchestratorError::coded(code, err));
        }
        let snap = match host_call_service_json(
            &rt.host,
            SESSION_SERVICE,
            "get",
            vec![J::String(rt.session_id.clone())],
        )
        .await
        {
            Ok(snap) => snap,
            Err(err) => {
                let _ = self.close_session(&rt.session_id).await;
                if let Some((sid, failed_host)) = prepared.borrow_mut().take() {
                    ext.rollback_before_ready(caller, &sid, &failed_host);
                }
                ext.closed(&rt.session_id);
                return Err(err);
            }
        };
        ext.opened(caller, &rt, false, subscribe).await;
        Ok(snap)
    }

    /// Orchestrated `session.fork`.
    pub async fn fork(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        arguments: &J,
    ) -> Result<J, OrchestratorError> {
        let obj =
            arguments.as_object().ok_or_else(|| OrchestratorError::invalid_arguments("arguments must be an object"))?;
        let req_id = parse_request_id(obj)?;
        let subscribe = parse_subscribe(obj)?;
        Self::validate_lifecycle_args(anchor, "fork", arguments)?;

        let sid = opt_str(obj, "session_id")?
            .ok_or_else(|| OrchestratorError::invalid_arguments("session_id is required"))?;
        let expected_epoch = opt_str(obj, "expected_epoch")?;
        if let Some(ref exp) = expected_epoch
            && exp.trim().is_empty()
        {
            return Err(OrchestratorError::invalid_arguments("expected_epoch must not be empty"));
        }
        let before_item_id = opt_str(obj, "before_item_id")?;
        let name = opt_str(obj, "name")?;
        let fp = json!({
            "session_id": sid,
            "expected_epoch": expected_epoch,
            "before_item_id": before_item_id,
            "name": name,
        });
        let receipt_guard = match self.acquire_receipt_slot(caller, "fork", req_id.as_deref(), &fp, subscribe).await? {
            ReceiptSlot::Replayed(prev_snap) => return Ok(prev_snap),
            ReceiptSlot::Reserved(guard) => guard,
        };
        let res = self.fork_reserved(caller, anchor, sid, expected_epoch, before_item_id, name, subscribe).await;
        self.finish_receipt(caller, "fork", req_id, fp, receipt_guard, res)
    }

    #[allow(clippy::too_many_arguments)]
    async fn fork_reserved(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        sid: String,
        expected_epoch: Option<String>,
        before_item_id: Option<String>,
        name: Option<String>,
        subscribe: Option<bool>,
    ) -> Result<(String, J), OrchestratorError> {
        let restore_ceiling =
            (!caller.unrestricted).then(|| crate::agent::inheritance::host_permission_ceiling(anchor));
        if !self.is_multi() {
            if anchor.bound_session_calls() > 0 {
                return Err(OrchestratorError::coded(
                    "busy",
                    "cannot switch sessions while a call bound to this session is running; retry",
                ));
            }
            let (active_id, active_epoch) = anchor.kernel.event_log().session_identity();
            if let Some(ref exp) = expected_epoch
                && (active_id.as_deref() != Some(sid.as_str()) || active_epoch != *exp)
            {
                return Err(OrchestratorError::stale_session("the session changed since expected_epoch was obtained"));
            }
            if (!caller.allow_path || !caller.unrestricted) && active_id.as_deref() != Some(sid.as_str()) {
                let resolved_path = self.ext().resolve_selector(anchor, caller, &sid, false).await?;
                let header = read_header_async(PathBuf::from(&resolved_path)).await;
                let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
                self.check_project_scope(caller, "session.fork", &anchor.cwd, header_cwd, || {
                    OrchestratorError::unknown_session(format!("no session matches `{sid}`"))
                })?;
            }
            let mut sw = serde_json::Map::new();
            sw.insert("kind".into(), J::String("fork".into()));
            sw.insert("session_id".into(), J::String(sid));
            if let Some(ref entry) = before_item_id {
                sw.insert("before_item_id".into(), J::String(entry.clone()));
            }
            if let Some(ref n) = name {
                sw.insert("name".into(), J::String(n.clone()));
            }
            insert_restore_ceiling(&mut sw, restore_ceiling);
            authorize_switch_settings(anchor, caller)?;
            let snap = host_call_service_json(anchor, SESSION_SERVICE, "switch", vec![J::Object(sw)]).await?;
            mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
            self.notify_single_opened(caller, anchor, subscribe).await;
            let new_sid = snap
                .get("session_id")
                .and_then(J::as_str)
                .map(str::to_owned)
                .or_else(|| anchor.kernel.event_log().session_identity().0)
                .unwrap_or_default();
            return Ok((new_sid, snap));
        }

        let source_rt = match self.find_runtime(&sid).await {
            Ok(rt) => {
                self.check_project_scope(caller, "session.fork", &anchor.cwd, Some(&rt.host.cwd), || {
                    OrchestratorError::unknown_session(format!("no session matches `{sid}`"))
                })?;
                Some(rt)
            }
            Err(_) => None,
        };
        if let Some(ref exp) = expected_epoch {
            let Some(ref rt) = source_rt else {
                return Err(OrchestratorError::stale_session("the session changed since expected_epoch was obtained"));
            };
            let (_, cur_epoch) = rt.host.kernel.event_log().session_identity();
            if cur_epoch != *exp {
                return Err(OrchestratorError::stale_session("the session changed since expected_epoch was obtained"));
            }
        }
        let ext = self.ext();
        let (fork_cwd, resolved_unloaded_path) = match &source_rt {
            Some(rt) => {
                let canon = canonical_dir(&rt.host.cwd);
                if !canon.is_dir() {
                    return Err(OrchestratorError::invalid_arguments("session directory no longer exists"));
                }
                (Some(canon), None)
            }
            None => {
                let resolved_path = ext.resolve_selector(anchor, caller, &sid, false).await?;
                let header = read_header_async(PathBuf::from(&resolved_path)).await;
                let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
                self.check_project_scope(caller, "session.fork", &anchor.cwd, header_cwd, || {
                    OrchestratorError::unknown_session(format!("no session matches `{sid}`"))
                })?;
                (resolve_header_cwd(header.as_ref())?, Some(resolved_path))
            }
        };
        let mut opts = ext.clean_opts(fork_cwd.as_deref().and_then(Path::to_str), Some(false))?;
        if let Some(args) = opts.args.as_object_mut() {
            args.insert("fork_session".into(), J::Bool(true));
            if let Some(ref entry) = before_item_id {
                args.insert("fork_before_entry".into(), J::String(entry.clone()));
            }
            if let Some(ref n) = name {
                args.insert("name".into(), J::String(n.clone()));
            }
            insert_restore_ceiling(args, restore_ceiling);
        }
        let rt = match source_rt {
            Some(source_rt) => {
                mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
                self.fork_session(&source_rt.session_id, opts).await.map_err(OrchestratorError::from_session_error)?
            }
            None => {
                if let Some(resolved_path) = resolved_unloaded_path
                    && let Some(args) = opts.args.as_object_mut()
                {
                    args.insert("resume".into(), J::String(resolved_path));
                }
                mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
                self.create_session(opts).await.map_err(OrchestratorError::from_session_error)?
            }
        };
        if let Some(err) = host_session_info_field(&rt.host, "resume_error").await {
            let err_code = host_session_info_field(&rt.host, "resume_error_code").await;
            let _ = self.close_session(&rt.session_id).await;
            ext.closed(&rt.session_id);
            let code = match err_code.as_deref() {
                Some("session.unknown_item") => "session.unknown_item",
                _ => "invalid_arguments",
            };
            return Err(OrchestratorError::coded(code, err));
        }
        let snap = match host_call_service_json(
            &rt.host,
            SESSION_SERVICE,
            "get",
            vec![J::String(rt.session_id.clone())],
        )
        .await
        {
            Ok(snap) => snap,
            Err(err) => {
                let _ = self.close_session(&rt.session_id).await;
                ext.closed(&rt.session_id);
                return Err(err);
            }
        };
        ext.opened(caller, &rt, true, subscribe).await;
        Ok((rt.session_id.clone(), snap))
    }

    /// Orchestrated `session.close`.
    pub async fn close(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        arguments: &J,
    ) -> Result<J, OrchestratorError> {
        let obj =
            arguments.as_object().ok_or_else(|| OrchestratorError::invalid_arguments("arguments must be an object"))?;
        Self::validate_lifecycle_args(anchor, "close", arguments)?;

        let sid = opt_str(obj, "session_id")?
            .ok_or_else(|| OrchestratorError::invalid_arguments("session_id is required"))?;
        if sid.trim().is_empty() {
            return Err(OrchestratorError::invalid_arguments("session_id must not be empty"));
        }
        let expected_epoch = opt_str(obj, "expected_epoch")?;
        if let Some(ref exp) = expected_epoch
            && exp.trim().is_empty()
        {
            return Err(OrchestratorError::invalid_arguments("expected_epoch must not be empty"));
        }
        let if_unused = match obj.get("if_unused") {
            None | Some(J::Null) => false,
            Some(J::Bool(b)) => *b,
            Some(_) => return Err(OrchestratorError::invalid_arguments("if_unused must be a boolean")),
        };
        if !self.is_multi() {
            if !if_unused && anchor.bound_session_calls() > 0 {
                return Err(OrchestratorError::coded(
                    "busy",
                    "cannot switch sessions while a call bound to this session is running; retry",
                ));
            }
            let active_id = host_session_id(anchor).await;
            let active_path = host_session_info_field(anchor, "path").await;
            let exact_active = active_id.as_deref() == Some(sid.as_str())
                || active_path
                    .as_deref()
                    .is_some_and(|p| sid == p || canonical_dir(Path::new(&sid)) == canonical_dir(Path::new(p)));
            let resolved_owned: Result<Option<String>, (&str, String)> =
                if exact_active { Ok(active_id.clone()) } else { resolve_single_close_target(anchor, &sid).await };
            let resolved_ref: Result<Option<&str>, (&str, String)> = match &resolved_owned {
                Ok(opt) => Ok(opt.as_deref()),
                Err((code, msg)) => Err((*code, msg.clone())),
            };
            match match_single_close_selector(&sid, active_id.as_deref(), active_path.as_deref(), resolved_ref)? {
                SingleCloseMatch::NoopUnloaded => {
                    if expected_epoch.is_some() {
                        return Err(OrchestratorError::stale_session(
                            "the session changed since expected_epoch was obtained",
                        ));
                    }
                    return Ok(if if_unused { json!({ "closed": false }) } else { json!({}) });
                }
                SingleCloseMatch::CloseActive => {
                    if let Some(ref exp) = expected_epoch {
                        let (_, cur_epoch) = anchor.kernel.event_log().session_identity();
                        if cur_epoch != *exp {
                            return Err(OrchestratorError::stale_session(
                                "the session changed since expected_epoch was obtained",
                            ));
                        }
                    }
                    if if_unused {
                        let in_use =
                            active_id.as_deref().is_some_and(|aid| self.is_session_in_use(caller, aid, anchor))
                                || anchor.bound_session_calls() > 0;
                        if in_use {
                            return Ok(json!({ "closed": false, "reason": "in_use" }));
                        }
                    } else if anchor.bound_session_calls() > 0 {
                        return Err(OrchestratorError::coded(
                            "busy",
                            "cannot switch sessions while a call bound to this session is running; retry",
                        ));
                    }
                    let restore_ceiling =
                        (!caller.unrestricted).then(|| crate::agent::inheritance::host_permission_ceiling(anchor));
                    let sw = new_session_switch_args(None, None, restore_ceiling);
                    let _ = host_call_service_json(anchor, SESSION_SERVICE, "switch", vec![sw]).await?;
                    if let Some(ref aid) = active_id {
                        self.remove_receipts_for_session(aid);
                    }
                    mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
                    self.notify_single_opened(caller, anchor, None).await;
                    return Ok(if if_unused { json!({ "closed": true }) } else { json!({}) });
                }
            }
        }
        if let Some(ref exp) = expected_epoch {
            match self.find_runtime(&sid).await {
                Ok(rt) => {
                    let (_, cur_epoch) = rt.host.kernel.event_log().session_identity();
                    if cur_epoch != *exp {
                        return Err(OrchestratorError::stale_session(
                            "the session changed since expected_epoch was obtained",
                        ));
                    }
                }
                Err(SessionError::NotLoaded(_)) => {
                    return Err(OrchestratorError::stale_session(
                        "the session changed since expected_epoch was obtained",
                    ));
                }
                Err(err) => return Err(OrchestratorError::from_session_error(err)),
            }
        }
        let mut target_sid = sid.clone();
        if if_unused {
            match self.find_runtime(&sid).await {
                Ok(rt) => {
                    target_sid = rt.session_id.clone();
                    if let Some(ref exp) = expected_epoch {
                        let (_, cur_epoch) = rt.host.kernel.event_log().session_identity();
                        if cur_epoch != *exp {
                            return Err(OrchestratorError::stale_session(
                                "the session changed since expected_epoch was obtained",
                            ));
                        }
                    }
                    if self.is_session_in_use(caller, &target_sid, &rt.host) {
                        return Ok(json!({ "closed": false, "reason": "in_use" }));
                    }
                }
                Err(SessionError::Closing(_)) => {
                    return Ok(json!({ "closed": false, "reason": "in_use" }));
                }
                Err(SessionError::NotLoaded(_)) => {
                    return self.close_unloaded_check(caller, anchor, &sid, expected_epoch.as_deref(), true).await;
                }
                Err(err) => return Err(OrchestratorError::from_session_error(err)),
            }
        }
        let on_anchor_host = self.session(&target_sid).is_ok_and(|rt| Arc::ptr_eq(&rt.host, anchor));
        let closing_self = !mare_kernel::is_direct_host_export_call(anchor.kernel.id()) && on_anchor_host;
        mare_kernel::mark_host_service_call_committed(anchor.kernel.id());
        let close_result = if closing_self {
            // Avoid self-deadlock or mid-shutdown cancellation when Lua inside this session (either
            // in-process or inside a plugin's own export handler) calls `session:close(self)`:
            // detach the session now and shut down the host asynchronously after returning.
            self.begin_close(&target_sid, false, |_| {})
        } else {
            match self.close_session_inner(&target_sid, on_anchor_host).await {
                Ok(_) => Ok(()),
                Err(SessionError::Closing(_)) => {
                    self.wait_closing(&target_sid).await;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        };
        if let Err(err) = close_result {
            if matches!(err, SessionError::NotLoaded(_)) {
                return self
                    .close_unloaded_check(caller, anchor, &target_sid, expected_epoch.as_deref(), if_unused)
                    .await;
            }
            return Err(OrchestratorError::from_session_error(err));
        }
        self.remove_receipts_for_session(&target_sid);
        self.ext().closed(&target_sid);
        Ok(if if_unused { json!({ "closed": true }) } else { json!({}) })
    }

    async fn close_unloaded_check(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        sid: &str,
        expected_epoch: Option<&str>,
        if_unused: bool,
    ) -> Result<J, OrchestratorError> {
        if expected_epoch.is_some() {
            return Err(OrchestratorError::stale_session("the session changed since expected_epoch was obtained"));
        }
        let ext = self.ext();
        let resolved_path = match ext.resolve_selector(anchor, caller, sid, true).await {
            Ok(path) => path,
            Err(_) => return Err(OrchestratorError::unknown_session(format!("unknown session: {sid}"))),
        };
        let header = read_header_async(PathBuf::from(&resolved_path)).await;
        let header_sid = header.as_ref().and_then(|v| v.get("session_id")).and_then(J::as_str);
        if header_sid != Some(sid) {
            return Err(OrchestratorError::unknown_session(format!("unknown session: {sid}")));
        }
        let header_cwd = header.as_ref().and_then(|v| v.get("cwd")).and_then(J::as_str).map(Path::new);
        self.check_project_scope(caller, "session.close", &anchor.cwd, header_cwd, || {
            OrchestratorError::unknown_session(format!("unknown session: {sid}"))
        })?;
        Ok(if if_unused { json!({ "closed": false }) } else { json!({}) })
    }

    fn is_session_in_use(&self, caller: &OrchestratorCaller, session_id: &str, host: &Arc<Host>) -> bool {
        if self.ext().session_in_use_by_other_conn(caller, session_id, host) {
            return true;
        }
        if host.bound_session_calls() > 0 || host.is_session_switching_or_provider(false) {
            return true;
        }
        if host.inbound_held.count() > 0 {
            return true;
        }
        if host.shell.is_external_editor_running() || host.shell.is_working() {
            return true;
        }
        if host.lua().app_data_ref::<crate::agent_tree::Scope>().is_some_and(|s| s.active_count() > 0) {
            return true;
        }
        is_lua_session_busy(host)
    }

    pub(super) async fn notify_single_opened(
        self: &Rc<Self>,
        caller: &OrchestratorCaller,
        anchor: &Arc<Host>,
        subscribe: Option<bool>,
    ) {
        if let (Some(new_sid), _) = anchor.kernel.event_log().session_identity()
            && let Ok(rt) = self.session(&new_sid)
        {
            self.ext().opened(caller, &rt, true, subscribe).await;
        }
    }
}
