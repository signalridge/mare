//! Answering the requests that open a new session (`session/new`, `session/fork`): register
//! the host under a fresh id, attach it to the client, and reply with the new `sessionId`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use agent_client_protocol::v1::schema::SessionConfigOption;
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Client, JsonRpcResponse};
use mare_host::{Host, HostManager, SessionError, SessionRuntime};
use mare_shared::wire_projection::WireProjector;
use serde_json::Value as J;
use tokio::sync::oneshot;

use super::turns::{AcpSessionAliases, SessionForwarders, TurnCancels};
use super::wire::{send_reply, send_update};
use super::{AcpErr, channel_closed, finish_acp_session};

pub(super) struct CreatedSession {
    id: String,
    config_options: Vec<SessionConfigOption>,
    commands_update: J,
    projector: Option<WireProjector>,
    ready: oneshot::Sender<()>,
}

pub(super) type NewSessionReply = Result<CreatedSession, AcpErr>;

/// Answer a request that opened a new session (`session/new`, `session/fork`) from a task, so a
/// busy session actor never holds up later messages (other requests, cancels). The
/// `available_commands_update` follows the response at once, so the client already knows the
/// `sessionId` when it receives the command list, before live forwarder updates begin.
pub(super) fn spawn_created_reply<T, F>(
    rrx: oneshot::Receiver<NewSessionReply>,
    responder: Responder<T>,
    conn: ConnectionTo<Client>,
    make_response: F,
) where
    T: serde::Serialize + serde::de::DeserializeOwned + JsonRpcResponse + Send + 'static,
    F: FnOnce(String, Vec<SessionConfigOption>) -> T + Send + 'static,
{
    tokio::spawn(async move {
        let _ = match rrx.await {
            Ok(Ok(created)) => {
                let CreatedSession { id, config_options, commands_update, projector, ready } = created;
                let sent = send_reply(responder, Ok(make_response(id.clone(), config_options)), projector.as_slice());
                if sent.is_ok() {
                    let _ = send_update(&conn, &id, commands_update, projector.as_slice());
                }
                let _ = ready.send(());
                sent
            }
            Ok(Err(e)) => send_reply(responder, Err(e), &[]),
            Err(_) => channel_closed(responder),
        };
    });
}

/// Register a started host as a new session (a fresh id, not a restore of a given one).
pub(super) async fn register_new_host(manager: &HostManager, host: Arc<Host>) -> Result<Rc<SessionRuntime>, AcpErr> {
    let projector = mare_shared::wire_projection::hook(host.lua());
    manager.register_host(host, None, false).await.map_err(|e| {
        let msg = match e {
            SessionError::MissingSessionId => "session service did not return a session id".to_string(),
            e => e.to_string(),
        };
        AcpErr::Internal(msg).with_hook(projector)
    })
}

/// Attach a newly opened session (`session/new` or `session/fork`) to the client and hand it to
/// the reply; the session is closed again when the client stopped waiting for it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reply_created(
    manager: &Rc<HostManager>,
    rt: &SessionRuntime,
    conn: &ConnectionTo<Client>,
    cancels: &TurnCancels,
    forwarders: &SessionForwarders,
    aliases: &RefCell<AcpSessionAliases>,
    compaction_updates: bool,
    reply: oneshot::Sender<NewSessionReply>,
) {
    let (ready_tx, start_after) = oneshot::channel();
    let res = finish_acp_session(manager, rt, conn, cancels, forwarders, Some(start_after), compaction_updates)
        .await
        .map(|(cfg_opts, cmds_update)| CreatedSession {
            id: rt.session_id.clone(),
            config_options: cfg_opts,
            commands_update: cmds_update,
            projector: mare_shared::wire_projection::hook(rt.host.lua()),
            ready: ready_tx,
        });
    if reply.is_closed() || reply.send(res).is_err() {
        let ext_sid = aliases.borrow_mut().remove_by_internal(&rt.session_id);
        forwarders.close(&ext_sid);
        cancels.close(&ext_sid);
        let _ = manager.close_session(&rt.session_id).await;
    }
}
