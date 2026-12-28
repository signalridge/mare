//! ACP `session/delete`: permanently remove a saved session listed by `session/list`, with its
//! child agent sessions, and drop its index row so no picker lists it again. A session active
//! in this server is refused (close it first), as `mare session delete` refuses the open session.
//!
//! When another session is open, the delete goes through that host's `session` service, the
//! same path `mare session delete` takes (index tombstone, `session/deleted`). With no host
//! open, the store primitive it wraps deletes the files and the same tombstone drops the row.

use std::path::PathBuf;
use std::rc::Rc;

use mare_host::{HostManager, SessionError};
use serde_json::Value as J;
use tokio::sync::oneshot;

use super::AcpErr;
use super::helpers::find_session;
use crate::rpc::call_service;

/// Check and delete the saved session `session_id` (`internal_sid`: the manager's id for it),
/// answering on `reply` from a local task so the actor never waits on file removal.
pub(super) fn spawn(
    manager: &Rc<HostManager>,
    internal_sid: &str,
    session_id: String,
    reply: oneshot::Sender<Result<(), AcpErr>>,
) {
    if manager.is_shutting_down() {
        let _ = reply.send(Err(AcpErr::Internal(SessionError::ShuttingDown.to_string())));
        return;
    }
    match manager.session(internal_sid) {
        Ok(entry) => {
            let message = SessionError::AlreadyLoaded(session_id.clone()).to_string();
            let error = AcpErr::SessionBusy { session_id, reason: "already_loaded", message };
            let _ = reply.send(Err(error.with_projector(&entry.host)));
            return;
        }
        Err(SessionError::NotLoaded(_)) => {}
        Err(e @ SessionError::Closing(_)) => {
            let _ = reply.send(Err(AcpErr::InvalidParams(e.to_string())));
            return;
        }
        Err(e) => {
            let _ = reply.send(Err(AcpErr::Internal(e.to_string())));
            return;
        }
    }
    let live = manager.active_ids().into_iter().find_map(|id| manager.session(&id).ok()).map(|rt| rt.host.clone());
    tokio::task::spawn_local(async move {
        let lookup = session_id.clone();
        let Ok(Some(persisted)) = tokio::task::spawn_blocking(move || find_session(&lookup)).await else {
            let message = format!("unknown session `{session_id}`");
            let _ = reply.send(Err(AcpErr::SessionNotFound { session_id, message }));
            return;
        };
        let res = match live {
            Some(host) => {
                let path = J::String(persisted.path.to_string_lossy().into_owned());
                match call_service(&host, "session", "delete", vec![path]).await {
                    Ok(_) => Ok(()),
                    Err(err) => Err(service_error(err, session_id).with_projector(&host)),
                }
            }
            None => match tokio::task::spawn_blocking(move || delete_files(persisted.path)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(store_error(&err, session_id)),
                Err(e) => Err(AcpErr::Internal(format!("session delete worker failed: {e}"))),
            },
        };
        let _ = reply.send(res);
    });
}

/// What `session.delete` does without a host: the store delete (a file already gone is fine),
/// then the index tombstone (`index_append` with `deleted = true`), whose failure is only logged.
fn delete_files(path: PathBuf) -> anyhow::Result<()> {
    if let Err(err) = mare_store::delete_session(&path)
        && !format!("{err:#}").contains(mare_store::NOT_FOUND)
    {
        return Err(err);
    }
    let removed = mare_store::index::shared(&mare_shared::paths::sessions_dir())
        .and_then(|ix| ix.lock().unwrap_or_else(|e| e.into_inner()).remove(None, Some(&path)));
    if let Err(e) = removed {
        tracing::warn!("session index row not removed: {e:#}");
    }
    Ok(())
}

/// A session (or one of its children) held by a writer: open in this process or another one.
fn busy(session_id: String, message: String) -> AcpErr {
    let reason = if message.contains(mare_store::OPEN_HERE) { "already_loaded" } else { "locked" };
    AcpErr::SessionBusy { session_id, reason, message }
}

fn store_error(err: &anyhow::Error, session_id: String) -> AcpErr {
    let message = format!("{err:#}");
    if message.contains(mare_store::LOCKED) || message.contains(mare_store::OPEN_HERE) {
        busy(session_id, message)
    } else {
        AcpErr::Internal(message)
    }
}

fn service_error(err: anyhow::Error, session_id: String) -> AcpErr {
    let Some(mare_kernel::ServiceCallError::Coded(ev)) = err.downcast_ref::<mare_kernel::ServiceCallError>() else {
        return AcpErr::Internal(err.to_string());
    };
    let message = ev.message.clone();
    match ev.code.as_str() {
        "busy" => busy(session_id, message),
        "session.active_session" => AcpErr::SessionBusy { session_id, reason: "already_loaded", message },
        "unknown_session" => AcpErr::SessionNotFound { session_id, message },
        _ => AcpErr::Internal(message),
    }
}
