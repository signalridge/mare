//! WebSocket JSON-RPC transport bridge.
//!
//! Enforces one JSON-RPC object per text frame, rejects binary frames with close code `1003`,
//! runs periodic server ping/pong liveness checks, closes with `1013` (best-effort) on slow-consumer
//! overload, closes with `4001` when the host token rotates, and disconnects without terminating
//! the host process (`owns_process_lifecycle = false`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use mare_binding::http_serve::host_transport::{AuthState, subscribe_token_rotation};
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;

use crate::rpc::serve::{ChannelMessageReader, Line, MAX_LINE};
use crate::rpc::{OUT_QUEUE, OutLine};

const WS_CLOSE_OVERLOADED: u16 = 1013;
const WS_CLOSE_AUTH_REVOKED: u16 = 4001;
// Non-standard errors share JSON-RPC `-32000`, told apart by `data.code` (mare-protocol schema).
const WS_RPC_OVERLOADED_CODE: i64 = mare_protocol::codes::SERVER_ERROR;
pub(crate) const OVERLOAD_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const WS_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(400);
const WS_SHUTDOWN_FIN_RESERVE: Duration = Duration::from_millis(50);
pub(crate) const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_PING_INTERVAL: Duration = Duration::from_millis(50);
const IDLE_PONG_SENTINEL: Duration = Duration::from_secs(86400);

#[derive(Clone)]
pub(super) struct WsTransportOptions {
    pub ws_config: WebSocketConfig,
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
}

async fn send_close_best_effort<S>(
    ws: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    code: CloseCode,
    reason: &'static str,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let frame = CloseFrame { code, reason: reason.into() };
    let res = tokio::time::timeout(OVERLOAD_CLOSE_TIMEOUT, async {
        let send_res = ws.send(Message::Close(Some(frame))).await;
        let flush_res = ws.flush().await;
        send_res.and(flush_res)
    })
    .await;
    match res {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::debug!(close_code = u16::from(code), error = %e, "ws close frame not delivered");
            false
        }
        Err(_) => {
            tracing::debug!(close_code = u16::from(code), "ws close frame send timed out");
            false
        }
    }
}

async fn drain_peer_close<S>(stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>, timeout: Duration)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if timeout.is_zero() {
        return;
    }
    // Keep the socket open briefly after sending a server Close frame so any in-flight client
    // Pong/Close frames complete the RFC 6455 close handshake instead of hitting TCP RST
    // (WSAECONNABORTED / 10053 on Windows) before the client reads our Close frame.
    let _ = tokio::time::timeout(timeout, async {
        while let Some(Ok(msg)) = stream.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

async fn shutdown_ws_stream<S>(
    sink: futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    mut stream: futures_util::stream::SplitStream<WebSocketStream<S>>,
    drain_close: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + WS_SHUTDOWN_TIMEOUT;
    if drain_close {
        let drain_budget =
            deadline.saturating_duration_since(tokio::time::Instant::now()).saturating_sub(WS_SHUTDOWN_FIN_RESERVE);
        drain_peer_close(&mut stream, drain_budget).await;
    }
    if let Ok(mut ws) = sink.reunite(stream) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now()).max(WS_SHUTDOWN_FIN_RESERVE);
        // Gracefully half-close TCP write direction so buffered Close frames reach Windows clients
        // ahead of FIN instead of risking a socket-drop RST.
        let _ = tokio::time::timeout(remaining, ws.get_mut().shutdown()).await;
    }
}

fn is_token_revoked(auth: &AuthState, initial_token: Option<&str>) -> bool {
    initial_token.is_some_and(|expected| auth.current_token().as_deref() != Some(expected))
}

#[derive(serde::Deserialize)]
struct OverloadRequestProbe {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    method: Option<serde_json::Value>,
}

fn overload_reply_for_full_inbound(line: Line) -> Option<String> {
    let Line::Text(raw) = line else {
        tracing::warn!(target: "mare::web_audit", "ws inbound queue full; dropping oversized frame");
        return None;
    };
    let Ok(probe) = serde_json::from_str::<OverloadRequestProbe>(&raw) else {
        tracing::warn!(target: "mare::web_audit", "ws inbound queue full; dropping invalid JSON frame");
        return None;
    };
    let Some(id_val) = probe.id else {
        tracing::warn!(target: "mare::web_audit", "ws inbound queue full; dropping notification frame");
        return None;
    };
    if !probe.method.as_ref().is_some_and(serde_json::Value::is_string) {
        tracing::warn!(target: "mare::web_audit", "ws inbound queue full; dropping non-request frame");
        return None;
    }
    let Ok(req_id) = serde_json::from_value::<mare_protocol::RequestId>(id_val) else {
        tracing::warn!(target: "mare::web_audit", "ws inbound queue full; dropping frame with invalid request id");
        return None;
    };
    serde_json::to_string(&serde_json::json!({
        "jsonrpc": mare_protocol::JSONRPC,
        "id": req_id,
        "error": {
            "code": WS_RPC_OVERLOADED_CODE,
            "message": "Server overloaded; retry later.",
            "data": { "code": "overloaded" },
        },
    }))
    .ok()
}

enum WsSendOutcome {
    Sent,
    Shutdown(bool),
    TimedOut,
    Failed,
}

async fn ws_send_bounded<S>(
    ws: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: Message,
    shutdown: &CancellationToken,
) -> WsSendOutcome
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        _ = shutdown.cancelled() => {
            let sent = send_close_best_effort(ws, CloseCode::Normal, "server shutting down").await;
            WsSendOutcome::Shutdown(sent)
        }
        res = tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(msg)) => match res {
            Ok(Ok(())) => WsSendOutcome::Sent,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "ws write failed");
                WsSendOutcome::Failed
            }
            Err(_) => {
                tracing::warn!(target: "mare::web_audit", "ws outbound send timed out; closing slow peer");
                WsSendOutcome::TimedOut
            }
        }
    }
}

async fn ws_send_or_close<S>(
    ws: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    msg: Message,
    shutdown: &CancellationToken,
    inbound_tx: &mpsc::Sender<Line>,
) -> Option<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match ws_send_bounded(ws, msg, shutdown).await {
        WsSendOutcome::Sent => None,
        WsSendOutcome::TimedOut => {
            let sent = send_close_best_effort(ws, CloseCode::Again, "overloaded").await;
            let _ = inbound_tx.try_send(Line::Eof);
            Some(sent)
        }
        WsSendOutcome::Shutdown(sent) => Some(sent),
        WsSendOutcome::Failed => Some(false),
    }
}

async fn close_after_token_rotation<S>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    close_code_hint: &AtomicU16,
    inbound_tx: &mpsc::Sender<Line>,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tracing::info!(target: "mare::web_audit", reason = "token_rotated", "closing ws after token rotation");
    close_code_hint.store(WS_CLOSE_AUTH_REVOKED, Ordering::Release);
    let sent = send_close_best_effort(sink, CloseCode::Library(WS_CLOSE_AUTH_REVOKED), "token rotated").await;
    let _ = inbound_tx.try_send(Line::Eof);
    sent
}

struct WsPumpArgs<S> {
    ws_stream: WebSocketStream<S>,
    inbound_tx: mpsc::Sender<Line>,
    out_rx: mpsc::Receiver<OutLine>,
    close_code_hint: Arc<AtomicU16>,
    shutdown: CancellationToken,
    auth: Arc<AuthState>,
    initial_token: Option<String>,
    ping_interval: Duration,
    pong_timeout: Duration,
}

fn spawn_ws_pump<S>(args: WsPumpArgs<S>) -> tokio::task::JoinHandle<std::io::Result<()>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let WsPumpArgs {
        ws_stream,
        inbound_tx,
        mut out_rx,
        close_code_hint,
        shutdown,
        auth,
        initial_token,
        ping_interval,
        pong_timeout,
    } = args;
    tokio::spawn(async move {
        let (mut sink, mut stream) = ws_stream.split();
        let mut token_rot = subscribe_token_rotation();
        if is_token_revoked(&auth, initial_token.as_deref()) {
            let drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
            shutdown_ws_stream(sink, stream, drain_close).await;
            return Ok(());
        }
        let mut ping_tick = tokio::time::interval(ping_interval.max(MIN_PING_INTERVAL));
        ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_tick.tick().await;
        let mut waiting_pong = false;
        let mut drain_close = false;
        let pong_deadline = tokio::time::sleep(IDLE_PONG_SENTINEL);
        tokio::pin!(pong_deadline);

        loop {
            if close_code_hint.load(Ordering::Acquire) == WS_CLOSE_OVERLOADED {
                drain_close = send_close_best_effort(&mut sink, CloseCode::Again, "overloaded").await;
                break;
            }
            tokio::select! {
                _ = shutdown.cancelled() => {
                    drain_close = send_close_best_effort(&mut sink, CloseCode::Normal, "server shutting down").await;
                    break;
                }
                Ok(()) = token_rot.changed(), if initial_token.is_some() => {
                    if is_token_revoked(&auth, initial_token.as_deref()) {
                        drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                        break;
                    }
                }
                maybe_out = out_rx.recv() => match maybe_out {
                    Some(line) => {
                        if is_token_revoked(&auth, initial_token.as_deref()) {
                            drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                            break;
                        }
                        if close_code_hint.load(Ordering::Acquire) == WS_CLOSE_OVERLOADED {
                            drain_close = send_close_best_effort(&mut sink, CloseCode::Again, "overloaded").await;
                            break;
                        }
                        let text = line.text.trim_end_matches('\n').to_string();
                        if let Some(sent) = ws_send_or_close(&mut sink, Message::Text(text.into()), &shutdown, &inbound_tx).await {
                            drain_close = sent;
                            break;
                        }
                    }
                    None => {
                        let code = match close_code_hint.load(Ordering::Acquire) {
                            WS_CLOSE_OVERLOADED => {
                                drain_close = send_close_best_effort(&mut sink, CloseCode::Again, "overloaded").await;
                                break;
                            }
                            WS_CLOSE_AUTH_REVOKED => CloseCode::Library(WS_CLOSE_AUTH_REVOKED),
                            _ => CloseCode::Normal,
                        };
                        drain_close = send_close_best_effort(&mut sink, code, "connection closed").await;
                        break;
                    }
                },
                maybe_in = stream.next() => match maybe_in {
                    Some(Ok(Message::Text(txt))) => {
                        if is_token_revoked(&auth, initial_token.as_deref()) {
                            drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                            break;
                        }
                        let line = if txt.len() > MAX_LINE { Line::TooLong } else { Line::Text(txt.to_string()) };
                        match inbound_tx.try_send(line) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(line)) => {
                                if let Some(reply_json) = overload_reply_for_full_inbound(line)
                                    && let Some(sent) =
                                        ws_send_or_close(&mut sink, Message::Text(reply_json.into()), &shutdown, &inbound_tx).await
                                {
                                    drain_close = sent;
                                    break;
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        drain_close = send_close_best_effort(&mut sink, CloseCode::Unsupported, "binary frames not supported").await;
                        let _ = inbound_tx.try_send(Line::Eof);
                        break;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if is_token_revoked(&auth, initial_token.as_deref()) {
                            drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                            break;
                        }
                        if let Some(sent) = ws_send_or_close(&mut sink, Message::Pong(payload), &shutdown, &inbound_tx).await {
                            drain_close = sent;
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        if is_token_revoked(&auth, initial_token.as_deref()) {
                            drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                            break;
                        }
                        waiting_pong = false;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        let _ = inbound_tx.try_send(Line::Eof);
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(WsError::Capacity(cap))) => {
                        tracing::debug!(error = %cap, "ws inbound message exceeded configured capacity");
                        drain_close = send_close_best_effort(&mut sink, CloseCode::Size, "message too large").await;
                        let _ = inbound_tx.try_send(Line::Eof);
                        break;
                    }
                    Some(Err(WsError::Utf8(msg))) => {
                        tracing::debug!(error = %msg, "ws inbound frame contained invalid UTF-8");
                        drain_close = send_close_best_effort(&mut sink, CloseCode::Invalid, "invalid UTF-8").await;
                        let _ = inbound_tx.try_send(Line::Eof);
                        break;
                    }
                    Some(Err(WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => {
                        tracing::debug!("ws peer closed connection without closing handshake");
                        let _ = inbound_tx.try_send(Line::Eof);
                        break;
                    }
                    Some(Err(WsError::Protocol(proto))) => {
                        tracing::debug!(error = %proto, "ws protocol error");
                        drain_close = send_close_best_effort(&mut sink, CloseCode::Protocol, "protocol error").await;
                        let _ = inbound_tx.try_send(Line::Error(std::io::Error::other(proto.to_string())));
                        break;
                    }
                    Some(Err(e)) => {
                        let _ = inbound_tx.try_send(Line::Error(std::io::Error::other(e.to_string())));
                        break;
                    }
                },
                _ = ping_tick.tick() => {
                    if close_code_hint.load(Ordering::Acquire) == WS_CLOSE_OVERLOADED {
                        drain_close = send_close_best_effort(&mut sink, CloseCode::Again, "overloaded").await;
                        break;
                    }
                    if is_token_revoked(&auth, initial_token.as_deref()) {
                        drain_close = close_after_token_rotation(&mut sink, &close_code_hint, &inbound_tx).await;
                        break;
                    }
                    if !waiting_pong {
                        if let Some(sent) = ws_send_or_close(&mut sink, Message::Ping(Vec::new().into()), &shutdown, &inbound_tx).await {
                            drain_close = sent;
                            break;
                        }
                        waiting_pong = true;
                        pong_deadline.as_mut().reset(tokio::time::Instant::now() + pong_timeout);
                    }
                }
                () = &mut pong_deadline, if waiting_pong => {
                    tracing::warn!(target: "mare::web_audit", "ws keepalive pong timed out; disconnecting");
                    drain_close = send_close_best_effort(&mut sink, CloseCode::Policy, "ping timeout").await;
                    let _ = inbound_tx.try_send(Line::Eof);
                    break;
                }
            }
        }
        shutdown_ws_stream(sink, stream, drain_close).await;
        Ok(())
    })
}

pub(super) fn channel_reader(inbound_rx: mpsc::Receiver<Line>) -> ChannelMessageReader {
    ChannelMessageReader::new(inbound_rx)
}

/// Upgrade an authenticated HTTP request into a live WebSocket transport pump on the worker
/// pool, then hand the RPC stream over to the `LocalSet` dispatcher.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_ws_rpc(
    owner_tx: mpsc::Sender<super::LocalWebCmd>,
    on_upgrade: hyper::upgrade::OnUpgrade,
    opts: WsTransportOptions,
    peer_addr: SocketAddr,
    origin: Option<String>,
    auth: Arc<AuthState>,
    initial_token: Option<String>,
    shutdown: CancellationToken,
    permit: Arc<OwnedSemaphorePermit>,
) {
    tokio::spawn(async move {
        let upgraded = tokio::select! {
            _ = shutdown.cancelled() => return,
            res = on_upgrade => match res {
                Ok(u) => u,
                Err(e) => {
                    tracing::debug!(remote = %peer_addr, error = %e, "ws upgrade failed");
                    return;
                }
            }
        };
        let mut ws_stream =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(opts.ws_config)).await;
        if is_token_revoked(&auth, initial_token.as_deref()) {
            let _ = ws_stream
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Library(WS_CLOSE_AUTH_REVOKED),
                    reason: "host token rotated".into(),
                })))
                .await;
            let _ = ws_stream.close(None).await;
            return;
        }
        let (inbound_tx, inbound_rx) = mpsc::channel::<Line>(64);
        let (out_tx, out_rx) = mpsc::channel::<OutLine>(OUT_QUEUE);
        let close_code_hint = Arc::new(AtomicU16::new(1000));
        let writer = spawn_ws_pump(WsPumpArgs {
            ws_stream,
            inbound_tx,
            out_rx,
            close_code_hint: close_code_hint.clone(),
            shutdown: shutdown.clone(),
            auth,
            initial_token,
            ping_interval: opts.ping_interval,
            pong_timeout: opts.pong_timeout,
        });
        tracing::info!(
            target: "mare::web_audit",
            remote = %peer_addr,
            ?origin,
            "ws rpc session opened"
        );
        let cmd = super::LocalWebCmd::ServeWs {
            inbound_rx,
            out_tx,
            writer,
            close_code_hint,
            shutdown: shutdown.clone(),
            permit,
        };
        tokio::select! {
            _ = shutdown.cancelled() => {}
            res = owner_tx.send(cmd) => {
                if res.is_err() {
                    tracing::debug!(remote = %peer_addr, "ws rpc local dispatcher closed before handoff");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use mare_binding::http_serve::host_transport::TokenSource;

    use super::*;

    #[tokio::test]
    async fn ws_pump_inbound_saturation_does_not_starve_ping_pong_shutdown_or_token_rotation() {
        async fn setup_saturated_pump(
            auth: Arc<AuthState>,
            initial_token: Option<String>,
        ) -> (
            WebSocketStream<tokio::io::DuplexStream>,
            mpsc::Receiver<Line>,
            mpsc::Sender<OutLine>,
            CancellationToken,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ) {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
            let mut client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<Line>(64);
            let (out_tx, out_rx) = mpsc::channel::<OutLine>(16);
            let shutdown = CancellationToken::new();
            let pump = spawn_ws_pump(WsPumpArgs {
                ws_stream: server_ws,
                inbound_tx,
                out_rx,
                close_code_hint: Arc::new(AtomicU16::new(1000)),
                shutdown: shutdown.clone(),
                auth,
                initial_token,
                ping_interval: Duration::from_millis(60),
                pong_timeout: Duration::from_millis(250),
            });

            // Saturate the 64-slot bounded inbound channel without draining `inbound_rx`.
            for i in 0..64 {
                client_ws
                    .send(Message::Text(
                        format!(r#"{{"jsonrpc":"2.0","id":{i},"method":"status.get","params":{{}}}}"#).into(),
                    ))
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            (client_ws, inbound_rx, out_tx, shutdown, pump)
        }

        // 1) Ping/pong and shutdown must not starve while inbound_rx is saturated.
        let auth1 = Arc::new(AuthState::new(TokenSource::Static("tok-a-0123456789abcdef".into())).unwrap());
        let (mut client_ws, mut inbound_rx, _out_tx, shutdown, pump) = setup_saturated_pump(auth1, None).await;

        let saw_server_ping = match tokio::time::timeout(Duration::from_millis(500), client_ws.next()).await {
            Ok(Some(Ok(Message::Ping(p)))) => {
                client_ws.send(Message::Pong(p)).await.unwrap();
                true
            }
            Ok(Some(Ok(other))) => panic!("unexpected frame while checking ping: {other:?}"),
            Ok(Some(Err(e))) => panic!("ws error while checking ping: {e}"),
            Ok(None) => panic!("ws closed unexpectedly while checking ping"),
            Err(_) => false,
        };
        assert!(saw_server_ping, "server ping starved during inbound saturation");

        shutdown.cancel();
        let close_code = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match client_ws.next().await {
                    Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                    Some(Ok(Message::Ping(p))) => {
                        let _ = client_ws.send(Message::Pong(p)).await;
                    }
                    other => panic!("expected Close(1000) on shutdown, got {other:?}"),
                }
            }
        })
        .await
        .expect("shutdown close starved during inbound saturation");
        assert_eq!(close_code, Some(1000));
        let _ = tokio::time::timeout(Duration::from_secs(1), pump).await.unwrap();
        drop(inbound_rx.try_recv());

        // 2) Token rotation must also fire immediately (Close 4001) while inbound_rx is saturated.
        let home = tempfile::tempdir().unwrap();
        let tok_path = home.path().join("host-token");
        let tok1 = mare_binding::http_serve::rotate_host_token_at(&tok_path).unwrap();
        let auth2 = Arc::new(AuthState::new(TokenSource::RuntimeFile { path: tok_path.clone() }).unwrap());
        let (mut client_ws2, _inbound_rx2, _out_tx2, _shutdown2, pump2) = setup_saturated_pump(auth2, Some(tok1)).await;

        let _tok2 = mare_binding::http_serve::rotate_host_token_at(&tok_path).unwrap();
        let rot_code = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match client_ws2.next().await {
                    Some(Ok(Message::Close(cf))) => break cf.map(|c| u16::from(c.code)),
                    Some(Ok(Message::Ping(p))) => {
                        let _ = client_ws2.send(Message::Pong(p)).await;
                    }
                    other => panic!("expected Close(4001) on token rotation, got {other:?}"),
                }
            }
        })
        .await
        .expect("token rotation close starved during inbound saturation");
        assert_eq!(rot_code, Some(4001));
        let _ = tokio::time::timeout(Duration::from_secs(1), pump2).await.unwrap();

        // 3) Overflowing requests while inbound_rx is saturated receive per-request JSON-RPC -32000
        // without closing the WS connection; notifications/invalid JSON are dropped; queued frames drain.
        let auth3 = Arc::new(AuthState::new(TokenSource::Static("tok-b-0123456789abcdef".into())).unwrap());
        let (mut client_ws3, mut inbound_rx3, out_tx3, shutdown3, pump3) = setup_saturated_pump(auth3, None).await;
        client_ws3
            .send(Message::Text(r#"{"jsonrpc":"2.0","id":65,"method":"status.get","params":{}}"#.into()))
            .await
            .unwrap();
        client_ws3
            .send(Message::Text(r#"{"jsonrpc":"2.0","id":"req-66","method":"status.get","params":{}}"#.into()))
            .await
            .unwrap();
        client_ws3
            .send(Message::Text(r#"{"jsonrpc":"2.0","method":"callback.update","params":{}}"#.into()))
            .await
            .unwrap();
        client_ws3.send(Message::Text("{not-json".into())).await.unwrap();

        async fn recv_text(ws: &mut WebSocketStream<tokio::io::DuplexStream>) -> serde_json::Value {
            tokio::time::timeout(Duration::from_millis(500), async {
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Text(t))) => break serde_json::from_str(&t).unwrap(),
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        other => panic!("expected JSON-RPC text frame while overloaded, got {other:?}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for WS text frame")
        }

        let err1 = recv_text(&mut client_ws3).await;
        assert_eq!(err1["id"], 65, "{err1}");
        assert_eq!(err1["error"]["code"], -32000, "{err1}");
        assert_eq!(err1["error"]["data"]["code"], "overloaded", "{err1}");
        assert_eq!(err1["error"]["message"], "Server overloaded; retry later.", "{err1}");

        let err2 = recv_text(&mut client_ws3).await;
        assert_eq!(err2["id"], "req-66", "{err2}");
        assert_eq!(err2["error"]["code"], -32000, "{err2}");
        assert_eq!(err2["error"]["data"]["code"], "overloaded", "{err2}");
        assert_eq!(err2["error"]["message"], "Server overloaded; retry later.", "{err2}");

        // Keepalive ping/pong still works over the preserved WS connection.
        client_ws3.send(Message::Ping(b"keepalive".to_vec().into())).await.unwrap();
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match client_ws3.next().await {
                    Some(Ok(Message::Pong(p))) if p.as_ref() == b"keepalive" => break,
                    Some(Ok(Message::Ping(p))) => {
                        let _ = client_ws3.send(Message::Pong(p)).await;
                    }
                    other => panic!("expected Pong while overloaded, got {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for Pong on preserved WS connection");
        let _ = &out_tx3;

        // Drain all 64 earlier queued requests and verify a fresh 67th request is accepted.
        for expected_id in 0..64 {
            match inbound_rx3.try_recv() {
                Ok(Line::Text(txt)) => {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
                    assert_eq!(v["id"], expected_id);
                }
                Ok(_) => panic!("expected Line::Text for queued request {expected_id}"),
                Err(e) => panic!("expected queued request {expected_id}, got {e}"),
            }
        }
        assert!(inbound_rx3.try_recv().is_err(), "expected exactly 64 queued requests");

        client_ws3
            .send(Message::Text(r#"{"jsonrpc":"2.0","id":67,"method":"status.get","params":{}}"#.into()))
            .await
            .unwrap();
        let accepted = tokio::time::timeout(Duration::from_millis(500), inbound_rx3.recv())
            .await
            .expect("67th request after drain timed out")
            .expect("inbound channel closed");
        match accepted {
            Line::Text(txt) => {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
                assert_eq!(v["id"], 67, "{v}");
            }
            _ => panic!("expected Line::Text for 67th request"),
        }

        shutdown3.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), pump3).await.unwrap();
    }
}
