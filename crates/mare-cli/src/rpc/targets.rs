//! Request target resolution: session identity, session/workspace/contract target hosts, and
//! registration scope validation.

use super::*;

/// Active session identity `(id, session_epoch)` from `EventLog` + `session.info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionIdentity {
    pub id: String,
    pub session_epoch: String,
}

impl SessionIdentity {
    pub(super) async fn current(host: &Host) -> Option<Self> {
        let (ev_id, ev_epoch) = host.kernel.event_log().session_identity();
        let info = host.session_info_json().await.ok();
        let info_id = info.as_ref().and_then(|v| v.get("session_id")).and_then(J::as_str).filter(|s| !s.is_empty());
        let id = info_id.map(str::to_string).or(ev_id)?;
        let session_epoch = info
            .as_ref()
            .and_then(|v| v.get("session_epoch"))
            .and_then(J::as_str)
            .map(str::to_string)
            .unwrap_or(ev_epoch);
        Some(Self { id, session_epoch })
    }

    pub(super) async fn current_for_runtime(rt: &SessionRuntime) -> Self {
        Self::current(&rt.host).await.unwrap_or_else(|| {
            let (_, ev_epoch) = rt.host.kernel.event_log().session_identity();
            Self { id: rt.session_id.clone(), session_epoch: ev_epoch }
        })
    }

    pub(super) fn expected_session(&self) -> Option<J> {
        Some(json!({ "session_id": self.id, "session_epoch": self.session_epoch }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ResolvedRegistrationScope {
    All,
    Session(String),
}

pub(super) fn session_error_to_rpc(err: SessionError) -> proto::RpcError {
    match err {
        SessionError::NotLoaded(sid) | SessionError::Closing(sid) => {
            proto::RpcError::coded("unknown_session", format!("session `{sid}` is not open in this process"))
        }
        SessionError::ShuttingDown | SessionError::ConfigWorkerClosed => {
            proto::RpcError::coded("unavailable", "host is shutting down")
        }
        SessionError::Unavailable(msg) => proto::RpcError::coded("unavailable", msg),
        SessionError::AlreadyLoaded(sid) | SessionError::Loading(sid) => {
            proto::RpcError::coded("busy", format!("session `{sid}` is already loaded"))
        }
        SessionError::ResumeFailed { code, message } => {
            let code = match code.as_deref() {
                Some("cancelled") => "cancelled",
                Some("session.unknown_item") => "session.unknown_item",
                _ => "invalid_arguments",
            };
            proto::RpcError::coded(code, message)
        }
        SessionError::WorkspaceMismatch { .. }
        | SessionError::SessionIdMismatch { .. }
        | SessionError::MissingSessionId => proto::RpcError::coded("invalid_arguments", err.to_string()),
        SessionError::HostFailed(e) => failure(e),
    }
}

fn protocol_method_uses_session_id(method: &str) -> bool {
    matches!(
        method,
        methods::OPTIONS_GET
            | methods::OPTIONS_SET
            | methods::EVENTS_SUBSCRIBE
            | methods::SERVICES_LIST
            | methods::SERVICES_REGISTER
            | methods::UI_ATTACH
            | methods::UI_DETACH
            | methods::UI_CLOSE_OVERLAY
    )
}

pub(super) fn spec_accepts_session_id(spec: &mare_kernel::contracts::MethodSpec) -> bool {
    spec.scope == mare_kernel::contracts::Scope::Session
        || (spec.scope == mare_kernel::contracts::Scope::Host
            && spec
                .params
                .get("properties")
                .and_then(J::as_object)
                .is_some_and(|props| props.contains_key("session_id")))
}

pub(super) struct ContractTarget {
    pub(super) named_rt: Option<Rc<SessionRuntime>>,
    pub(super) workspace_rt: Option<Rc<SessionRuntime>>,
    pub(super) spec: Option<mare_kernel::contracts::MethodSpec>,
}

pub(super) fn resolve_contract_target(
    conn: &Conn,
    anchor: &Host,
    service: &str,
    method: &str,
    obj: Option<&serde_json::Map<String, J>>,
) -> ContractTarget {
    let named_rt = obj
        .and_then(|o| o.get("session_id"))
        .and_then(J::as_str)
        .filter(|s| !s.trim().is_empty())
        .and_then(|sid| conn.rpc.manager.session(sid).ok());
    let spec = named_rt
        .as_ref()
        .and_then(|rt| rt.host.kernel.service_method(service, method))
        .filter(spec_accepts_session_id)
        .or_else(|| anchor.kernel.service_method(service, method));
    let workspace_rt = if spec.as_ref().is_some_and(|spec| spec.scope == mare_kernel::contracts::Scope::Workspace) {
        obj.and_then(|o| o.get("cwd")).and_then(J::as_str).and_then(|cwd| resolve_workspace_host(conn, cwd).ok())
    } else {
        None
    };
    ContractTarget { named_rt, workspace_rt, spec }
}

fn enforce_peer_project_scope(conn: &Conn, action: &str, rt: &SessionRuntime) -> Result<(), proto::RpcError> {
    if conn.is_owner() || conn.rpc.attached_host.is_some() {
        return Ok(());
    }
    let caller = session_ext::caller_for_conn(conn, &rt.host);
    let fallback_cwd = conn.rpc.base_opts.borrow().cwd.clone();
    conn.rpc
        .manager
        .orchestrator()
        .check_project_scope(&caller, action, &fallback_cwd, Some(&rt.host.cwd), || {
            mare_host::OrchestratorError::unknown_session(format!("unknown session: {}", rt.session_id))
        })
        .map_err(session_ext::orchestrator_error_to_rpc)
}

pub(super) fn request_target_host(conn: &Conn, method: &str, params: &Option<J>) -> Arc<Host> {
    let anchor = conn.rpc.anchor_host_for(conn).unwrap_or_else(|| conn.host.clone());
    let Some(obj) = params.as_ref().and_then(J::as_object) else { return anchor };
    if access::has_method(method) {
        if method == methods::BASELINE_READ {
            return obj
                .get("baseline_id")
                .and_then(J::as_str)
                .and_then(|id| conn.baseline_host(id))
                .map(|(h, _)| h)
                .unwrap_or(anchor);
        }
        if protocol_method_uses_session_id(method)
            && let Some(rt) = obj
                .get("session_id")
                .and_then(J::as_str)
                .filter(|s| !s.trim().is_empty())
                .and_then(|sid| conn.rpc.manager.session(sid).ok())
                .filter(|rt| enforce_peer_project_scope(conn, method, rt).is_ok())
        {
            return rt.host.clone();
        }
        return anchor;
    }
    let Some((service, operation)) = method.split_once('.') else { return anchor };
    let ContractTarget { named_rt, workspace_rt, spec, .. } =
        resolve_contract_target(conn, &anchor, service, operation, Some(obj));
    if let Some(spec) = spec {
        if spec.scope == mare_kernel::contracts::Scope::Workspace {
            if let Some(rt) = workspace_rt {
                return rt.host.clone();
            }
            return anchor;
        }
        if spec_accepts_session_id(&spec)
            && let Some(rt) = named_rt
        {
            return rt.host.clone();
        }
    }
    anchor
}

pub(super) async fn find_session_runtime(conn: &Conn, sid: &str) -> Result<Rc<SessionRuntime>, proto::RpcError> {
    let rt = match conn.rpc.manager.session(sid) {
        Ok(rt) => rt,
        Err(SessionError::NotLoaded(_)) => {
            let mut found = None;
            for cand in conn.rpc.active_sessions() {
                if let Some(id) = SessionIdentity::current(&cand.host).await
                    && id.id == sid
                {
                    found = Some(cand);
                    break;
                }
            }
            found.ok_or_else(|| session_error_to_rpc(SessionError::NotLoaded(sid.to_owned())))?
        }
        Err(e) => return Err(session_error_to_rpc(e)),
    };
    enforce_peer_project_scope(conn, "session.target", &rt)?;
    Ok(rt)
}

pub(super) async fn resolve_session_target(
    conn: &Conn,
    session_id: &str,
    expected_epoch: Option<&str>,
) -> Result<(Rc<SessionRuntime>, SessionIdentity), proto::RpcError> {
    if session_id.trim().is_empty() {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "session_id must not be empty"));
    }
    if let Some(epoch) = expected_epoch
        && epoch.trim().is_empty()
    {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "expected_epoch must not be empty"));
    }
    let rt = find_session_runtime(conn, session_id).await?;
    let identity = SessionIdentity::current_for_runtime(&rt).await;
    if let Some(epoch) = expected_epoch
        && identity.session_epoch != epoch
    {
        return Err(proto::RpcError::coded("stale_session", "the session changed since expected_epoch was obtained"));
    }
    Ok((rt, identity))
}

pub(super) fn error_pair(e: proto::RpcError) -> (&'static str, String) {
    let code = match e.error_code() {
        Some("unknown_session") => "unknown_session",
        Some("stale_session") => "stale_session",
        Some("denied") => "denied",
        Some("unavailable") => "unavailable",
        Some("busy") => "busy",
        _ => "invalid_arguments",
    };
    (code, e.message().to_owned())
}

pub(super) fn resolve_workspace_host(conn: &Conn, cwd: &str) -> Result<Rc<SessionRuntime>, proto::RpcError> {
    if cwd.trim().is_empty() {
        return Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "cwd must not be empty"));
    }
    let req = dunce::canonicalize(std::path::Path::new(cwd)).unwrap_or_else(|_| std::path::PathBuf::from(cwd));
    let mut sessions = conn.rpc.active_sessions();
    // Prefer anchor session if its workspace matches so single-workspace calls stay deterministic.
    if let Ok(anchor_rt) = conn.rpc.anchor_session()
        && let Some(pos) = sessions.iter().position(|r| r.session_id == anchor_rt.session_id)
    {
        sessions.swap(0, pos);
    }
    for rt in sessions {
        let host_cwd = mare_host::session_orchestrator::canonical_dir(&rt.host.cwd);
        let host_root = rt.host.workspace_root();
        if req == host_cwd || req == host_root {
            enforce_peer_project_scope(conn, "workspace.target", &rt)?;
            return Ok(rt);
        }
    }
    Err(proto::RpcError::coded("unknown_session", format!("workspace `{cwd}` is not open in this process")))
}

pub(super) async fn validate_registration_scope(
    conn: &Conn,
    scope: Option<proto::RegistrationScopeKind>,
    session_id: Option<&str>,
    require_explicit_scope: bool,
) -> Result<ResolvedRegistrationScope, proto::RpcError> {
    match scope {
        Some(proto::RegistrationScopeKind::All) => {
            let anchor = conn.rpc.anchor_host().unwrap_or_else(|| conn.host.clone());
            access::authorize(conn, &anchor, access::Op::GlobalScope).into_error("scope `all`")?;
            if session_id.is_some() {
                return Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_id cannot be set when scope is `all`",
                ));
            }
            Ok(ResolvedRegistrationScope::All)
        }
        Some(proto::RegistrationScopeKind::Session) => {
            let sid = session_id.ok_or_else(|| {
                proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_id is required when scope is `session`",
                )
            })?;
            let (rt, _) = resolve_session_target(conn, sid, None).await?;
            Ok(ResolvedRegistrationScope::Session(rt.session_id.clone()))
        }
        None => {
            if let Some(sid) = session_id {
                let (rt, _) = resolve_session_target(conn, sid, None).await?;
                Ok(ResolvedRegistrationScope::Session(rt.session_id.clone()))
            } else if !conn.is_owner() {
                // identity: peers cannot default to global scope or implicit anchor sessions
                Err(proto::RpcError::core(proto::ErrorCode::InvalidArguments, "session_id is required"))
            } else if require_explicit_scope {
                Err(proto::RpcError::core(
                    proto::ErrorCode::InvalidArguments,
                    "session_id is required (or pass scope = \"all\")",
                ))
            } else {
                Ok(ResolvedRegistrationScope::All)
            }
        }
    }
}

pub(super) fn resolve_registration_targets(
    conn: &Conn,
    scope: &ResolvedRegistrationScope,
) -> Result<Vec<Rc<SessionRuntime>>, proto::RpcError> {
    match scope {
        ResolvedRegistrationScope::All => Ok(conn.rpc.active_sessions()),
        ResolvedRegistrationScope::Session(sid) => {
            Ok(vec![conn.rpc.manager.session(sid).map_err(session_error_to_rpc)?])
        }
    }
}
