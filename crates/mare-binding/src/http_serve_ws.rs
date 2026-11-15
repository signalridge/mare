//! Server-side WebSocket connection for `mare.http.serve`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use mlua::{Table, UserData, UserDataMethods};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::sync::CancellationToken;

use super::{ActiveTasks, WS_QUEUE_CAPACITY, opt_token, rt_err};

#[derive(Clone)]
enum InboundTerminal {
    Close(Option<CloseFrame>),
    Error(String),
    Closed,
}

struct InboundState {
    queue: VecDeque<Message>,
    terminal: Option<InboundTerminal>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct WsTestHooks {
    pub(super) on_inbound_full: Notify,
    pub(super) on_inbound_terminal: Notify,
    pub(super) on_outbound_blocked: Notify,
}

#[cfg(test)]
static WS_TEST_HOOKS: std::sync::OnceLock<WsTestHooks> = std::sync::OnceLock::new();

#[cfg(test)]
pub(super) fn ws_test_hooks() -> &'static WsTestHooks {
    WS_TEST_HOOKS.get_or_init(WsTestHooks::default)
}

async fn push_inbound_data(
    inbound: &AsyncMutex<InboundState>,
    in_notify: &Notify,
    pong_tx: &mpsc::Sender<Message>,
    msg: Message,
) -> bool {
    let mut st = inbound.lock().await;
    if st.queue.len() < WS_QUEUE_CAPACITY {
        st.queue.push_back(msg);
        #[cfg(test)]
        if st.queue.len() == WS_QUEUE_CAPACITY {
            ws_test_hooks().on_inbound_full.notify_waiters();
        }
        in_notify.notify_one();
        return true;
    }
    st.terminal.get_or_insert_with(|| InboundTerminal::Error("inbound queue overflow".to_string()));
    in_notify.notify_waiters();
    #[cfg(test)]
    ws_test_hooks().on_inbound_terminal.notify_waiters();
    let _ = pong_tx.try_send(Message::Close(Some(CloseFrame {
        code: CloseCode::Policy,
        reason: "inbound queue overflow".into(),
    })));
    false
}

async fn set_inbound_terminal(inbound: &AsyncMutex<InboundState>, in_notify: &Notify, term: InboundTerminal) {
    let mut st = inbound.lock().await;
    st.terminal.get_or_insert(term);
    in_notify.notify_waiters();
    #[cfg(test)]
    ws_test_hooks().on_inbound_terminal.notify_waiters();
}

/// Server-side WebSocket connection with bounded inbound/outbound queues for backpressure.
pub struct ServerWs {
    out_tx: Arc<AsyncMutex<Option<mpsc::Sender<Message>>>>,
    inbound: Arc<AsyncMutex<InboundState>>,
    in_notify: Arc<Notify>,
    recv_lock: Arc<AsyncMutex<()>>,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
    drained: Arc<(AtomicBool, Notify)>,
}

impl ServerWs {
    pub(super) fn from_stream<S>(
        ws: WebSocketStream<S>,
        cancel: CancellationToken,
        tasks: &ActiveTasks,
        conn_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
        drained: Arc<(AtomicBool, Notify)>,
    ) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static,
    {
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::channel::<Message>(WS_QUEUE_CAPACITY);
        let inbound = Arc::new(AsyncMutex::new(InboundState {
            queue: VecDeque::with_capacity(WS_QUEUE_CAPACITY),
            terminal: None,
        }));
        let in_notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let peer_closed_cleanly = Arc::new(AtomicBool::new(false));

        let closed_w = closed.clone();
        let cancel_w = cancel.clone();
        let peer_closed_w = peer_closed_cleanly.clone();
        let conn_permit_w = conn_permit.clone();

        let w_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit_w;
            let mut close_cleanly = false;
            loop {
                let msg = tokio::select! {
                    _ = cancel_w.cancelled() => {
                        if peer_closed_w.load(Ordering::Acquire) {
                            close_cleanly = true;
                        }
                        break;
                    }
                    m = out_rx.recv() => match m {
                        Some(m) => m,
                        None => {
                            close_cleanly = true;
                            break;
                        }
                    }
                };
                let is_close = matches!(msg, Message::Close(_));
                #[cfg(test)]
                if out_rx.is_empty() && out_rx.capacity() == 0 {
                    ws_test_hooks().on_outbound_blocked.notify_waiters();
                }
                let send_ok = tokio::select! {
                    _ = cancel_w.cancelled() => {
                        if peer_closed_w.load(Ordering::Acquire) {
                            close_cleanly = true;
                        }
                        false
                    }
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
            closed_w.store(true, Ordering::SeqCst);
            cancel_w.cancel();
            if close_cleanly {
                let _ = tokio::time::timeout(Duration::from_millis(100), sink.close()).await;
            }
        });
        tasks.push(w_handle);

        let closed_r = closed.clone();
        let cancel_r = cancel.clone();
        let inbound_r = inbound.clone();
        let in_notify_r = in_notify.clone();
        let pong_tx = out_tx.clone();
        let drained_r = drained.clone();

        let r_handle = tokio::task::spawn_local(async move {
            let _conn_permit = conn_permit;
            loop {
                let item = tokio::select! {
                    _ = cancel_r.cancelled() => break,
                    it = stream.next() => it,
                };
                match item {
                    Some(Ok(Message::Ping(p))) => {
                        let _ = pong_tx.try_send(Message::Pong(p));
                    }
                    Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        set_inbound_terminal(&inbound_r, &in_notify_r, InboundTerminal::Close(frame)).await;
                        peer_closed_cleanly.store(true, Ordering::Release);
                        break;
                    }
                    Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                        if !push_inbound_data(&inbound_r, &in_notify_r, &pong_tx, msg).await {
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        set_inbound_terminal(&inbound_r, &in_notify_r, InboundTerminal::Error(e.to_string())).await;
                        break;
                    }
                    None => {
                        set_inbound_terminal(&inbound_r, &in_notify_r, InboundTerminal::Closed).await;
                        break;
                    }
                }
            }
            {
                let st = inbound_r.lock().await;
                if st.queue.is_empty() && st.terminal.is_none() {
                    drained_r.0.store(true, Ordering::Release);
                    drained_r.1.notify_waiters();
                }
            }
            closed_r.store(true, Ordering::SeqCst);
            cancel_r.cancel();
        });
        tasks.push(r_handle);

        Self {
            out_tx: Arc::new(AsyncMutex::new(Some(out_tx))),
            inbound,
            in_notify,
            recv_lock: Arc::new(AsyncMutex::new(())),
            closed,
            cancel,
            drained,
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
            #[cfg(test)]
            if tx.capacity() == 0 {
                ws_test_hooks().on_outbound_blocked.notify_waiters();
            }
            tx.send(msg).await.map_err(|_| rt_err("transport: websocket is closed"))?;
            Ok(())
        });

        m.add_async_method("recv", |lua, this, opts: Option<Table>| async move {
            let idle = opts
                .as_ref()
                .and_then(|o| o.get::<Option<u64>>("idle_ms").ok().flatten())
                .map(Duration::from_millis);
            let tok: Option<CancellationToken> = opt_token(&opts);
            let _guard = this.recv_lock.lock().await;
            loop {
                let mut notified = std::pin::pin!(this.in_notify.notified());
                notified.as_mut().enable();
                {
                    let mut st = this.inbound.lock().await;
                    if let Some(msg) = st.queue.pop_front() {
                        return match msg {
                            Message::Text(t) => Ok((Some(lua.create_string(t.as_bytes())?), None, Some(false))),
                            Message::Binary(b) => Ok((Some(lua.create_string(&b)?), None, Some(true))),
                            _ => Ok((None, Some("closed".to_string()), None)),
                        };
                    }
                    if let Some(term) = st.terminal.take() {
                        this.closed.store(true, Ordering::SeqCst);
                        if st.queue.is_empty() {
                            this.drained.0.store(true, Ordering::Release);
                            this.drained.1.notify_waiters();
                        }
                        return match term {
                            InboundTerminal::Close(frame) => {
                                let why = frame
                                    .map(|f| format!("closed ({}: {})", u16::from(f.code), f.reason))
                                    .unwrap_or_else(|| "closed".to_string());
                                Ok((None, Some(why), None))
                            }
                            InboundTerminal::Error(e) => Err(rt_err(format!("transport: websocket: {e}"))),
                            InboundTerminal::Closed => Ok((None, Some("closed".to_string()), None)),
                        };
                    }
                    if this.closed.load(Ordering::SeqCst) || this.cancel.is_cancelled() {
                        this.closed.store(true, Ordering::SeqCst);
                        this.drained.0.store(true, Ordering::Release);
                        this.drained.1.notify_waiters();
                        return Ok((None, Some("closed".to_string()), None));
                    }
                }
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = this.cancel.cancelled() => {}
                    _ = async { match &tok { Some(t) => t.cancelled().await, None => std::future::pending().await } } => {
                        return Err(rt_err("aborted"));
                    }
                    _ = async { match idle { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                        return Err(rt_err("transport: idle timeout waiting for websocket"));
                    }
                }
            }
        });

        m.add_async_method("close", |_, this, opts: Option<Table>| async move {
            this.closed.store(true, Ordering::SeqCst);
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

        m.add_method("is_closed", |_, this, ()| Ok(this.closed.load(Ordering::SeqCst)));
    }
}
