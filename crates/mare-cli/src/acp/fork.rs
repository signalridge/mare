//! ACP `session/fork`: open a new session that starts from the history of an existing one,
//! leaving the source unchanged. A source active in this server forks through the session
//! manager (which drains and flushes it first); a saved, inactive one forks from its file, the
//! same way `--fork-session` does on the command line.

use std::path::PathBuf;
use std::rc::Rc;

use agent_client_protocol::v1::schema::McpServer;
use mare_host::{HostManager, HostOptions, SessionError, SessionRuntime};
use serde_json::Value as J;

use super::helpers::{find_session, resolve_cwd, same_directory, translate_mcp_servers};
use super::{
    AcpErr, apply_additional_directories, check_started_host, register_new_host, require_ready, session_host_options,
    session_lookup_error, start_host,
};

pub(super) struct ForkRequest {
    /// The source session id as the client knows it.
    pub(super) session_id: String,
    /// The manager's id for the source (differs from `session_id` after an in-place rekey).
    pub(super) source: String,
    pub(super) cwd: PathBuf,
    pub(super) additional_directories: Vec<PathBuf>,
    pub(super) mcp_servers: Vec<McpServer>,
}

/// Open the fork described by `req` and register it as a new session.
pub(super) async fn open(
    manager: &Rc<HostManager>,
    base: &HostOptions,
    strict_config: bool,
    req: ForkRequest,
) -> Result<Rc<SessionRuntime>, AcpErr> {
    let cwd = resolve_cwd(&req.cwd, &base.cwd).map_err(AcpErr::InvalidParams)?;
    let dirs = mare_binding::workspace::validate_additional_dirs(&cwd, &req.additional_directories)
        .map_err(AcpErr::InvalidParams)?;
    let mcp = translate_mcp_servers(&req.mcp_servers, &cwd).map_err(AcpErr::InvalidParams)?;
    let cwd_mismatch = || AcpErr::InvalidParams(format!("session cwd does not match: {}", cwd.display()));
    let rt = match manager.session(&req.source) {
        Ok(source) => {
            if !same_directory(&source.host.cwd, &cwd) {
                return Err(cwd_mismatch());
            }
            // asked of the source: forking writes the new session's file before its host is checked
            require_ready(&source.host).await?;
            let opts = session_host_options(base, cwd.clone(), mcp, None);
            let rt = manager.fork_session(&req.source, opts).await.map_err(|e| AcpErr::Internal(e.to_string()))?;
            if let Err(err) = check_started_host(&rt.host, strict_config, Some(&req.session_id)).await {
                let _ = manager.close_session(&rt.session_id).await;
                return Err(err);
            }
            rt
        }
        Err(SessionError::NotLoaded(_)) => {
            let lookup = req.session_id.clone();
            let Ok(Some(persisted)) = tokio::task::spawn_blocking(move || find_session(&lookup)).await else {
                let message = format!("session is not forkable: {}", req.session_id);
                return Err(AcpErr::SessionNotFound { session_id: req.session_id, message });
            };
            if !same_directory(&persisted.cwd, &cwd) {
                return Err(cwd_mismatch());
            }
            let mut fork_base = base.clone();
            if let Some(args) = fork_base.args.as_object_mut() {
                args.insert("fork_session".into(), J::Bool(true));
            }
            let path = persisted.path.to_string_lossy().into_owned();
            let host = start_host(
                &fork_base,
                cwd.clone(),
                mcp,
                Some((req.session_id.as_str(), path.as_str())),
                strict_config,
                manager.orchestrator().clone(),
            )
            .await?;
            register_new_host(manager, host).await?
        }
        Err(e) => return Err(session_lookup_error(e, &req.session_id)),
    };
    if let Err(err) = apply_additional_directories(&rt.host, &dirs).await {
        let _ = manager.close_session(&rt.session_id).await;
        return Err(err);
    }
    Ok(rt)
}
