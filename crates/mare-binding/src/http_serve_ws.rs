//! Server-side WebSocket connection for `mare.http.serve`.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use mlua::{Table, UserData, UserDataMethods};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::sync::CancellationToken;

use super::{ActiveTasks, WS_QUEUE_CAPACITY, opt_token, rt_err};

/// Classify an inbound WebSocket stream item.
///
/// Returns `None` when the read loop should terminate, `Some(None)` when the
/// item was a control/noop frame, or `Some(Some(msg))` for a data frame.
fn classify_ws_item(
    item: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    pong_tx: &mpsc::Sender<Message>,
    in_tx: &mpsc::Sender<Result<Message, String>>,
) -> Option<Option<Message>> {
    match item {
        Some(Ok(Message::Ping(p))) => {
            let _ = pong_tx.try_send(Message::Pong(p));
            Some(None)
        }
        Some(Ok(Message::Pong(_) | Message::Frame(_))) => Some(None),
        Some(Ok(msg @ Message::Close(_))) => {
            let _ = in_tx.try_send(Ok(msg));
            None
        }
        Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => Some(Some(msg)),
        Some(Err(e)) => {
            let _ = in_tx.try_send(Err(e.to_string()));
            None
        }
        None => None,
    }
}

/// Server-side WebSocket connection with bounded inbound/outbound queues for backpressure.
pub struct ServerWs {
    out_tx: Arc<AsyncMutex<Option<mpsc::Sender<Message>>>>,
    in_rx: Arc<AsyncMutex<mpsc::Receiver<Result<Message, String>>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
}

impl ServerWs {
    pub(super) fn from_stream<S>(
        ws: WebSocketStream<S>,
        cancel: CancellationToken,
        tasks: &ActiveTasks,
        conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static,
    {
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::channel::<Message>(WS_QUEUE_CAPACITY);
        let (in_tx, in_rx) = mpsc::channel::<Result<Message, String>>(WS_QUEUE_CAPACITY);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_w = closed.clone();
        let closed_r = closed.clone();
        let cancel_w = cancel.clone();
        let cancel_r = cancel.clone();
        let pong_tx = out_tx.clone();
        let conn_permit_w = conn_permit.clone();

        let w_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit_w;
            let mut close_cleanly = false;
            loop {
                let msg = tokio::select! {
                    _ = cancel_w.cancelled() => break,
                    m = out_rx.recv() => match m {
                        Some(m) => m,
                        None => {
                            close_cleanly = true;
                            break;
                        }
                    }
                };
                let is_close = matches!(msg, Message::Close(_));
                let send_ok = tokio::select! {
                    _ = cancel_w.cancelled() => false,
                    res = sink.send(msg) => res.is_ok(),
                };
                if !send_ok {
                    break;
                }
                if is_close {
                    close_cleanly = true;
                    break;
                }
            }
            closed_w.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_w.cancel();
            if close_cleanly {
                let _ = tokio::time::timeout(Duration::from_millis(100), sink.close()).await;
            }
        });
        tasks.push(w_handle);

        let r_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit;
            let mut pending: Option<Message> = None;
            loop {
                if let Some(msg) = pending.take() {
                    // Explicit backpressure: stop pulling from `stream.next()` while `in_tx`
                    // is full so slow consumption pauses reading instead of dropping the connection.
                    tokio::select! {
                        biased;
                        _ = cancel_r.cancelled() => break,
                        res = in_tx.reserve() => match res {
                            Ok(permit) => permit.send(Ok(msg)),
                            Err(_) => break,
                        },
                    }
                    continue;
                }
                let item = tokio::select! {
                    _ = cancel_r.cancelled() => break,
                    it = stream.next() => it,
                };
                match classify_ws_item(item, &pong_tx, &in_tx) {
                    None => break,
                    Some(None) => {}
                    Some(Some(msg)) => match in_tx.try_send(Ok(msg)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(Ok(m))) => pending = Some(m),
                        Err(_) => break,
                    },
                }
            }
            closed_r.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_r.cancel();
        });
        tasks.push(r_handle);

        Self {
            out_tx: Arc::new(AsyncMutex::new(Some(out_tx))),
            in_rx: Arc::new(AsyncMutex::new(in_rx)),
            closed,
            cancel,
        }
    }
}

impl UserData for ServerWs {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_async_method("send", |lua, this, (data, opts): (mlua::LuaString, Option<Table>)| async move {
            let binary = opts.as_ref().and_then(|o| o.get::<Option<bool>>("binary").ok().flatten()).unwrap_or(false);
            let msg = if binary {
                Message::Binary(Bytes::copy_from_slice(&data.as_bytes()))
            } else {
                let text = data.to_str().map_err(|_| rt_err("websocket text must be valid UTF-8"))?;
                Message::Text(text.to_owned().into())
            };
            let tx = {
                let g = this.out_tx.lock().await;
                g.clone()
            };
            let Some(tx) = tx else {
                return Err(rt_err("transport: websocket is closed"));
            };
            let _ = lua;
            tx.send(msg).await.map_err(|_| rt_err("transport: websocket is closed"))?;
            Ok(())
        });

        m.add_async_method("recv", |lua, this, opts: Option<Table>| async move {
            let idle = opts
                .as_ref()
                .and_then(|o| o.get::<Option<u64>>("idle_ms").ok().flatten())
                .map(Duration::from_millis);
            let tok: Option<CancellationToken> = opt_token(&opts);
            let mut rx = this.in_rx.lock().await;
            let item = tokio::select! {
                m = rx.recv() => m,
                _ = this.cancel.cancelled() => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok((None::<mlua::LuaString>, Some("closed".to_string()), None::<bool>));
                }
                _ = async { match &tok { Some(t) => t.cancelled().await, None => std::future::pending().await } } => {
                    return Err(rt_err("aborted"));
                }
                _ = async { match idle { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                    return Err(rt_err("transport: idle timeout waiting for websocket"));
                }
            };
            match item {
                Some(Ok(Message::Text(t))) => {
                    let s = lua.create_string(t.as_bytes())?;
                    Ok((Some(s), None, Some(false)))
                }
                Some(Ok(Message::Binary(b))) => {
                    let s = lua.create_string(&b)?;
                    Ok((Some(s), None, Some(true)))
                }
                Some(Ok(Message::Close(frame))) => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    let why = frame
                        .map(|f| format!("closed ({}: {})", u16::from(f.code), f.reason))
                        .unwrap_or_else(|| "closed".to_string());
                    Ok((None, Some(why), None))
                }
                Some(Ok(_)) => Ok((None, Some("closed".to_string()), None)),
                Some(Err(e)) => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(rt_err(format!("transport: websocket: {e}")))
                }
                None => {
                    this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok((None, Some("closed".to_string()), None))
                }
            }
        });

        m.add_async_method("close", |_, this, opts: Option<Table>| async move {
            this.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            let tx = this.out_tx.lock().await.take();
            if let Some(tx) = tx {
                let code = opts.as_ref().and_then(|o| o.get::<Option<u16>>("code").ok().flatten()).unwrap_or(1000);
                let reason =
                    opts.as_ref().and_then(|o| o.get::<Option<String>>("reason").ok().flatten()).unwrap_or_default();
                let frame = CloseFrame { code: CloseCode::from(code), reason: reason.into() };
                let _ = tx.send(Message::Close(Some(frame))).await;
            }
            Ok(())
        });

        m.add_method("is_closed", |_, this, ()| Ok(this.closed.load(std::sync::atomic::Ordering::SeqCst)));
    }
}
