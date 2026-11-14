//! Outbound clients share native semantics; resources are owned by this connection's ctx.
use super::*;
use mare_binding::peer_client::{ClientError, PeerClient, Target, WaitOptions};

fn invalid(message: String) -> (i64, String) {
    (codes::INVALID_PARAMS, message)
}

fn options(timeout: Option<proto::PeerTimeout>) -> std::result::Result<WaitOptions, ClientError> {
    let timeout = match timeout {
        None => Some(Duration::from_secs(5)),
        Some(proto::PeerTimeout::Disabled(false)) => None,
        Some(proto::PeerTimeout::Milliseconds(ms)) if ms <= 3_600_000 => Some(Duration::from_millis(ms)),
        _ => return Err(ClientError::new("invalid_params", "timeoutMs must be 0..3600000 or false")),
    };
    Ok(WaitOptions { timeout, cancel: request_cancel() })
}

fn get(conn: &Conn, handle: &str) -> std::result::Result<PeerClient, ClientError> {
    conn.peer_clients.borrow_mut().retain(|_, client| !client.is_closed());
    conn.peer_clients
        .borrow()
        .get(handle)
        .cloned()
        .ok_or_else(|| ClientError::new("invalid_handle", "No peer client belongs to this connection with that handle"))
}
fn authorize(conn: &Conn, client: &PeerClient) -> std::result::Result<(), ClientError> {
    mare_binding::exec_ctx::check(conn.host.lua(), "network", &format!("unix:{}", client.path()))
        .map_err(|e| ClientError::new("permission_denied", e.to_string()))
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> std::result::Result<J, (i64, String)> {
    let result: std::result::Result<J, ClientError> = match method {
        methods::PEER_CLIENT_LIST => {
            let _: proto::EmptyParams = params_req(params).map_err(invalid)?;
            match mare_binding::exec_ctx::refuse_deny_read(conn.host.lua(), "peer.client_list") {
                Ok(()) => Ok(J::Array(mare_binding::peers::list())),
                Err(error) => Err(ClientError::new("permission_denied", error.to_string())),
            }
        }
        methods::PEER_CLIENT_CONNECT => {
            let params: proto::PeerConnectParams = params_req(params).map_err(invalid)?;
            connect(conn, params).await
        }
        methods::PEER_CLIENT_SEND => {
            let p: proto::PeerSendParams = params_req(params).map_err(invalid)?;
            match get(conn, &p.handle) {
                Ok(client) => match authorize(conn, &client).and_then(|_| options(p.timeout_ms)) {
                    Ok(opts) => client.send(p.text, p.notify_when_idle, p.queue_only, opts).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        }
        methods::PEER_CLIENT_WAIT_MESSAGE => {
            let p: proto::PeerWaitMessageParams = params_req(params).map_err(invalid)?;
            match get(conn, &p.handle) {
                Ok(client) => match authorize(conn, &client).and_then(|_| options(p.timeout_ms)) {
                    Ok(opts) => client.wait_message(&p.id, opts).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        }
        methods::PEER_CLIENT_WAIT_IDLE => {
            let p: proto::PeerWaitIdleParams = params_req(params).map_err(invalid)?;
            match get(conn, &p.handle) {
                Ok(client) => match authorize(conn, &client).and_then(|_| options(p.timeout_ms)) {
                    Ok(opts) => client.wait_idle(p.current_or_next, opts).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        }
        _ => {
            let p: proto::PeerHandleParams = params_req(params).map_err(invalid)?;
            match get(conn, &p.handle) {
                Ok(client) if method == methods::PEER_CLIENT_CLOSE => {
                    client.close().await;
                    conn.peer_clients.borrow_mut().remove(&p.handle);
                    Ok(json!({"closed":true}))
                }
                Ok(client) if method == methods::PEER_CLIENT_INFO => Ok(client.info.clone()),
                Ok(client) => match authorize(conn, &client).and_then(|_| options(p.timeout_ms)) {
                    Ok(opts) if method == methods::PEER_CLIENT_STATUS => client.status(opts).await,
                    Ok(_) => Ok(client.info.clone()),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        }
    };
    Ok(match result {
        Ok(value) => json!({"value":value}),
        Err(error) => json!({"error":error}),
    })
}

async fn connect(conn: &Rc<Conn>, params: proto::PeerConnectParams) -> std::result::Result<J, ClientError> {
    conn.peer_clients.borrow_mut().retain(|_, client| !client.is_closed());
    if conn.peer_clients.borrow().len() >= 128 {
        return Err(ClientError::new("capacity", "Connection peer-client limit reached"));
    }
    mare_binding::exec_ctx::refuse_deny_read(conn.host.lua(), "peer.client_connect")
        .map_err(|e| ClientError::new("permission_denied", e.to_string()))?;
    let target: Target = serde_json::from_value(serde_json::to_value(params.target).unwrap())
        .map_err(|e| ClientError::new("invalid_params", e.to_string()))?;
    let (target, path) = PeerClient::pin_target(&target)?;
    mare_binding::exec_ctx::check(conn.host.lua(), "network", &format!("unix:{path}"))
        .map_err(|e| ClientError::new("permission_denied", e.to_string()))?;
    let identity = session_identity(conn).await;
    let mut client = PeerClient::connect(target, path, options(params.timeout_ms)?).await?;
    let current = session_identity(conn).await;
    if current != identity {
        client.close().await;
        return Err(ClientError::new("stale", "Session changed while connecting"));
    }
    client.source_session_id = current.and_then(|(id, _)| id.as_str().map(str::to_string));
    if conn.peer_clients.borrow().len() >= 128 {
        client.close().await;
        return Err(ClientError::new("capacity", "Connection peer-client limit reached"));
    }
    if let Err(error) = mare_binding::peer_client::bind_owner(conn.host.lua(), &conn.ctx, &client) {
        client.close().await;
        return Err(ClientError::new("closed", error.to_string()));
    }
    let handle = uuid::Uuid::new_v4().to_string();
    let result = json!({"handle":handle,"info":client.info});
    conn.peer_clients.borrow_mut().insert(handle, client);
    Ok(result)
}

async fn session_identity(conn: &Conn) -> Option<(J, J)> {
    call_service(&conn.host, "session", "info", vec![])
        .await
        .ok()
        .map(|info| (info["id"].clone(), info["generation"].clone()))
}
