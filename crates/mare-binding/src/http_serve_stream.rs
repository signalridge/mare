// exec-ctx: not a tool entry (split from http_serve.rs; gated by exec_ctx::check at http_serve.rs:773)
use super::*;

pub(super) struct PumpIo<R, W> {
    pub(super) reader: R,
    pub(super) writer: W,
}

impl<R: AsyncRead + Unpin, W: Unpin> AsyncRead for PumpIo<R, W> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> AsyncWrite for PumpIo<R, W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

pub(super) async fn wait_handler_abort(
    shutdown: &CancellationToken,
    req_cancel: &CancellationToken,
    upgrade_phase: &AtomicU8,
    ws_drained: &(AtomicBool, tokio::sync::Notify),
    close_grace: std::time::Duration,
) {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        _ = req_cancel.cancelled() => {
            if upgrade_phase.load(Ordering::Acquire) == UPGRADE_SUCCEEDED {
                let _ = tokio::time::timeout(close_grace, async {
                    loop {
                        let mut notified = std::pin::pin!(ws_drained.1.notified());
                        notified.as_mut().enable();
                        if ws_drained.0.load(Ordering::Acquire) {
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => break,
                            _ = notified => {}
                        }
                    }
                })
                .await;
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
        }
    }
}

pub(super) fn collect_headers_vec(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut headers_vec: Vec<(String, String)> = Vec::new();
    for (k, v) in headers {
        let key = k.as_str().to_ascii_lowercase();
        if let Ok(val) = v.to_str() {
            if let Some((_, existing)) = headers_vec.iter_mut().find(|(ek, _)| ek == &key) {
                existing.push_str(", ");
                existing.push_str(val);
            } else {
                headers_vec.push((key, val.to_string()));
            }
        }
    }
    headers_vec
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerGone {
    /// FIN: the peer finished sending. For HTTP this is a half-close, not a disconnect.
    Fin,
    /// RST or another socket error: the peer is gone.
    Reset,
}

/// Resolves once the peer half-closed (FIN, unless `ignore_fin`) or reset the connection, even
/// while unread request bytes are still pending in the socket.
pub(super) async fn peer_gone(
    read_half: &tokio::net::tcp::OwnedReadHalf,
    ignore_fin: bool,
    #[cfg(test)] test_hooks: Option<&ws::ServeTestHooks>,
) -> PeerGone {
    let sock: &TcpStream = read_half.as_ref();
    loop {
        match sock.ready(tokio::io::Interest::READABLE).await {
            Ok(r) if r.is_read_closed() => {
                // A reset records a socket error (SO_ERROR) even while request bytes are still
                // pending; a FIN only yields pending bytes or a clean EOF.
                let mut probe = [0u8; 1];
                if !matches!(sock.take_error(), Ok(None)) || sock.peek(&mut probe).await.is_err() {
                    return PeerGone::Reset;
                }
                if !ignore_fin {
                    return PeerGone::Fin;
                }
                #[cfg(test)]
                if let Some(hooks) = test_hooks {
                    hooks.on_fin_ignored.notify_waiters();
                }
            }
            Ok(_) => {}
            Err(_) => return PeerGone::Reset,
        }
        // Poll again later instead of spinning on cached readiness.
        // sleep-ok: moved verbatim from http_serve.rs; polls peer socket liveness during streaming
        tokio::time::sleep(PEER_PROBE_INTERVAL).await;
    }
}
