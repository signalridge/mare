use super::*;
use mare_shared::lua::reg;

pub(super) type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;
struct GuardedStream {
    inner: ByteStream,
    _guard: Option<ShimGuard>,
}

impl Stream for GuardedStream {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// The decoder plus the SSE last event ID buffer.
pub(super) struct SseStream {
    blocks: sse::Blocks<ByteStream>,
    last_id: String,
}

/// Error prefixes the `llm` classifier keys on: `transport:` = any failure
/// sending or reading (retryable, fresh connection); `malformed_response:` = a stream that can't
/// be parsed (typed protocols don't retry); `aborted` = the caller cancelled (never wrapped).
pub(super) const TRANSPORT: &str = "transport: ";
const MALFORMED: &str = "malformed_response: ";

fn read_error(e: reqwest::Error) -> mlua::Error {
    let safe = mare_shared::redact::redact_str(&e.to_string());
    if e.is_timeout() {
        rt_err(format!("{TRANSPORT}request timed out: {safe}"))
    } else {
        rt_err(format!("{TRANSPORT}{safe}"))
    }
}

/// SSE input must be UTF-8. The SSE decoder (crate::sse) only validates a line once it is
/// complete, so bytes that can never become valid (a sequence the decoder rejects, or a pending
/// remainder longer than any UTF-8 sequence) are caught here as they arrive, comments included:
/// stop the stream and flag a `malformed_response` instead.
pub(super) fn utf8_guarded(s: ByteStream, bad: std::sync::Arc<std::sync::atomic::AtomicBool>) -> ByteStream {
    let mut pending: Vec<u8> = Vec::new();
    Box::pin(s.scan((), move |_, item| {
        let out = match item {
            Ok(b) => {
                pending.extend_from_slice(&b);
                match std::str::from_utf8(&pending) {
                    Ok(_) => {
                        pending.clear();
                        Some(Ok(b))
                    }
                    Err(e) if e.error_len().is_some() || pending.len() - e.valid_up_to() > 4 => {
                        bad.store(true, std::sync::atomic::Ordering::SeqCst);
                        None
                    }
                    Err(e) => {
                        pending.drain(..e.valid_up_to());
                        Some(Ok(b))
                    }
                }
            }
            Err(e) => Some(Err(e)),
        };
        std::future::ready(out)
    }))
}

/// The SSE decoding pipeline over a raw body: the UTF-8 guard, then mare's decoder. Comment
/// lines (heartbeats) stamp the idle watchdog too, although their bytes already did.
fn sse_pipeline(
    body: ByteStream,
    caps: SseCaps,
    bad: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last: std::sync::Arc<std::sync::Mutex<std::time::Instant>>,
) -> SseStream {
    let on_comment = Box::new(move |_: &[u8]| {
        if let Ok(mut l) = last.lock() {
            *l = std::time::Instant::now();
        }
    });
    SseStream { blocks: sse::Blocks::new(utf8_guarded(body, bad), caps, on_comment), last_id: String::new() }
}

/// Wrap a body stream so every chunk (heartbeat comments included) stamps `last`.
fn stamped(s: ByteStream, last: std::sync::Arc<std::sync::Mutex<std::time::Instant>>) -> ByteStream {
    Box::pin(s.inspect(move |_| {
        if let Ok(mut l) = last.lock() {
            *l = std::time::Instant::now();
        }
    }))
}

#[derive(Clone, Copy)]
enum WatchTimeout {
    Idle(Duration),
    FirstEvent(Duration),
    Overall,
}

fn format_timeout(d: Duration) -> String {
    if d.as_secs() > 0 { format!("{}s", d.as_secs()) } else { format!("{}ms", d.as_millis()) }
}

/// `next()` on a stream under the cancel/close token, overall request deadline, idle watchdog, and
/// optional first-event deadline: wakes on cancel/`close()`, when any deadline passes, or when the
/// idle period since the last *byte* (not the last parsed event) has passed.
async fn next_watched<S: Stream + Unpin>(
    this: &Response,
    s: &mut S,
    first_event: Option<(tokio::time::Instant, Duration)>,
    progress_cap: Option<Duration>,
) -> mlua::Result<Option<S::Item>> {
    if this.close_token.is_cancelled() {
        return Err(rt_err("aborted"));
    }
    if this.idle.is_none() && this.deadline.is_none() && first_event.is_none() && progress_cap.is_none() {
        return tokio::select! {
            biased;
            _ = this.close_token.cancelled() => Err(rt_err("aborted")),
            v = s.next() => Ok(v),
        };
    }
    let mut next = s.next();
    loop {
        if this.close_token.is_cancelled() {
            return Err(rt_err("aborted"));
        }
        let now = tokio::time::Instant::now();
        let mut earliest: Option<(tokio::time::Instant, WatchTimeout)> = None;
        let mut consider = |at: tokio::time::Instant, kind: WatchTimeout| {
            if earliest.is_none_or(|(cur, _)| at < cur) {
                earliest = Some((at, kind));
            }
        };
        if let Some(idle) = this.idle {
            let idle_at =
                this.last_activity.lock().map(|last| tokio::time::Instant::from_std(*last)).unwrap_or(now) + idle;
            consider(idle_at, WatchTimeout::Idle(idle));
        }
        if let Some(cap) = progress_cap {
            let cap_at =
                this.last_progress.lock().map(|last| tokio::time::Instant::from_std(*last)).unwrap_or(now) + cap;
            consider(cap_at, WatchTimeout::Idle(cap));
        }
        if let Some((at, dur)) = first_event {
            consider(at, WatchTimeout::FirstEvent(dur));
        }
        if let Some(deadline) = this.deadline {
            consider(deadline, WatchTimeout::Overall);
        }
        let (next_deadline, kind) = earliest.expect("at least one deadline checked above");
        if next_deadline <= now {
            return match kind {
                WatchTimeout::Idle(idle) => Err(rt_err(format!("{TRANSPORT}stream idle for {}", format_timeout(idle)))),
                WatchTimeout::FirstEvent(dur) => Err(rt_err(format!(
                    "{TRANSPORT}stream timed out waiting for first event ({})",
                    format_timeout(dur)
                ))),
                WatchTimeout::Overall => Err(rt_err(format!("{TRANSPORT}request timed out"))),
            };
        }
        let wait = tokio::time::sleep_until(next_deadline);
        tokio::select! {
            biased;
            _ = this.close_token.cancelled() => return Err(rt_err("aborted")),
            v = &mut next => return Ok(v),
            _ = wait => {}
        }
    }
}

/// Read up to `max_bytes` from the remaining body under the cancel token and idle watchdog.
/// When `max_bytes` is exceeded, stops at that chunk, keeps only the `max_bytes` prefix, marks
/// `truncated = true`, and drops the underlying body stream immediately without draining further.
async fn read_bounded(this: &Response, max_bytes: Option<usize>) -> mlua::Result<(Vec<u8>, bool)> {
    let mut g = this.body.lock().await;
    let mut out = Vec::new();
    let mut truncated = false;
    if let Some(mut s) = g.take() {
        while let Some(c) = next_watched(this, &mut s, None, None).await? {
            let b = c.map_err(read_error)?;
            if let Some(max) = max_bytes {
                let remaining = max.saturating_sub(out.len());
                if b.len() > remaining {
                    out.extend_from_slice(&b[..remaining]);
                    truncated = true;
                    break;
                }
            }
            out.extend_from_slice(&b);
        }
    }
    Ok((out, truncated))
}

/// The whole remaining body, under the cancel token and the idle watchdog.
async fn read_all(this: &Response) -> mlua::Result<Vec<u8>> {
    Ok(read_bounded(this, None).await?.0)
}

fn parse_text_max_bytes(opts: Option<Table>) -> mlua::Result<Option<usize>> {
    let Some(opts) = opts else {
        return Ok(None);
    };
    let val: Value = opts.get("max_bytes")?;
    match val {
        Value::Nil => Ok(None),
        Value::Integer(n) => {
            usize::try_from(n).map(Some).map_err(|_| rt_err("Response:text max_bytes must be a non-negative integer"))
        }
        _ => Err(rt_err("Response:text max_bytes must be a non-negative integer")),
    }
}

fn headers_table(lua: &Lua, h: &[(String, String)]) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (k, v) in h {
        let key = k.to_ascii_lowercase();
        if let Some(prev) = t.get::<Option<String>>(key.as_str())? {
            // Set-Cookie values can contain commas in Expires attributes (RFC 9110 §5.3).
            let sep = if key == "set-cookie" { "\n" } else { ", " };
            t.set(key.as_str(), format!("{prev}{sep}{v}"))?;
        } else {
            t.set(key.as_str(), v.as_str())?;
        }
    }
    Ok(t)
}

impl UserData for Response {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("status", |_, this| Ok(this.status));
        f.add_field_method_get("url", |_, this| Ok(this.url.clone()));
        f.add_field_method_get("ok", |_, this| Ok((200..300).contains(&this.status)));
        f.add_field_method_get("headers", |lua, this| headers_table(lua, &this.headers));
    }
    fn register(m: &mut UserDataRegistry<Self>) {
        Self::add_fields(m);
        // read() -> next body chunk | nil
        reg::async_method(m, "mare.Response", "read", |lua, this, ()| async move {
            let mut g = this.body.lock().await;
            let Some(s) = g.as_mut() else { return Ok(Value::Nil) };
            match next_watched(&this, s, None, None).await {
                Ok(Some(Ok(b))) => Ok(Value::String(lua.create_string(&b)?)),
                Ok(Some(Err(e))) => {
                    g.take();
                    Err(read_error(e))
                }
                Ok(None) => {
                    g.take();
                    Ok(Value::Nil)
                }
                Err(e) => {
                    g.take();
                    Err(e)
                }
            }
        });
        // text(opts?) -> whole remaining body (or bounded `(prefix, truncated)` when `max_bytes` is set).
        // Uses the same idle watchdog and `transport:` prefix as read(), so a reset or a stalled
        // error body (llm.http_error reads it) is retryable, not a hang.
        reg::async_method(m, "mare.Response", "text", |lua, this, opts: Option<Table>| async move {
            let max_bytes = parse_text_max_bytes(opts)?;
            let (out, truncated) = read_bounded(&this, max_bytes).await?;
            let text = Value::String(lua.create_string(&out)?);
            if max_bytes.is_some() {
                Ok(mlua::MultiValue::from_vec(vec![text, Value::Boolean(truncated)]))
            } else {
                Ok(mlua::MultiValue::from_vec(vec![text]))
            }
        });
        reg::async_method(m, "mare.Response", "json", |lua, this, ()| async move {
            let out = read_all(&this).await?;
            let v: serde_json::Value = serde_json::from_slice(&out).map_err(|e| {
                rt_err(format!("{MALFORMED}invalid JSON body: {}", mare_shared::redact::redact_str(&e.to_string())))
            })?;
            json_to_lua(&lua, &v)
        });
        // next_event() -> {event, data, id} | nil  (SSE)
        reg::async_method(m, "mare.Response", "next_event", |lua, this, ()| async move {
            let mut sg = this.sse.lock().await;
            if sg.is_none() {
                let body = this.body.lock().await.take();
                if let Some(b) = body {
                    *sg = Some(sse_pipeline(b, this.caps, this.bad_utf8.clone(), this.last_activity.clone()));
                } else {
                    return Ok(Value::Nil);
                }
            }
            let s = sg.as_mut().unwrap();
            loop {
                let seen = this.seen_progress.load(std::sync::atomic::Ordering::SeqCst);
                let first_event = (!seen).then(|| this.first_event_deadline.zip(this.first_event_timeout)).flatten();
                let progress_cap = seen.then_some(this.progress_idle_cap).flatten();
                let next = match next_watched(&this, &mut s.blocks, first_event, progress_cap).await {
                    Ok(v) => v,
                    Err(e) => {
                        sg.take();
                        return Err(e);
                    }
                };
                if this.bad_utf8.load(std::sync::atomic::Ordering::SeqCst) {
                    sg.take();
                    return Err(rt_err(format!("{MALFORMED}stream is not valid UTF-8")));
                }
                let block = match next {
                    Some(Ok(block)) => block,
                    Some(Err(sse::Error::Body(e))) => {
                        sg.take();
                        return Err(rt_err(format!(
                            "{TRANSPORT}stream error: {}",
                            mare_shared::redact::redact_str(&e.to_string())
                        )));
                    }
                    // over a cap, or a field that isn't UTF-8: not retried
                    Some(Err(e)) => {
                        sg.take();
                        return Err(rt_err(format!("{MALFORMED}{}", mare_shared::redact::redact_str(&e.to_string()))));
                    }
                    None => {
                        sg.take();
                        return Ok(Value::Nil);
                    }
                };
                // a block without data (only id / retry / event) dispatches nothing
                let Some(ev) = sse::dispatch(&mut s.last_id, block) else { continue };
                if !this.manual_progress {
                    this.seen_progress.store(true, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(mut last) = this.last_progress.lock() {
                        *last = std::time::Instant::now();
                    }
                }
                let t = lua.create_table()?;
                t.set("event", ev.event)?;
                t.set("data", ev.data)?;
                if !ev.id.is_empty() {
                    t.set("id", ev.id)?;
                }
                return Ok(Value::Table(t));
            }
        });
        reg::sync_method(m, "mare.Response", "header_values", |_, this, name: String| {
            let vals: Vec<String> =
                this.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(&name)).map(|(_, v)| v.clone()).collect();
            Ok(vals)
        });
        reg::sync_method(m, "mare.Response", "mark_progress", |_, this, ()| {
            this.seen_progress.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut last) = this.last_progress.lock() {
                *last = std::time::Instant::now();
            }
            Ok(())
        });
        reg::async_method(m, "mare.Response", "close", |_, this, ()| async move {
            this.close_token.cancel();
            this.body.lock().await.take();
            this.sse.lock().await.take();
            Ok(())
        });
    }
}

async fn send_open(
    lua: &Lua,
    p: &Parts,
    url: &str,
    tok: &Option<CancellationToken>,
) -> mlua::Result<(reqwest::Response, Option<ShimGuard>)> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    check_offline_url(url).map_err(rt_err)?;
    check_offline_proxy_for_url_with(url, p.route.proxy.as_deref(), &env).map_err(rt_err)?;
    // an explicit `proxy` turns the environment's proxies off; `apply_route` checks it instead
    if p.route.proxy.is_none() {
        crate::proxyenv::check_url(url).map_err(rt_err)?;
    }
    let fresh;
    let c = if p.route != Route::default() || p.redirect != Redirect::Follow || p.max_redirects != MAX_REDIRECTS {
        fresh = route_client(&p.route, p.redirect, p.max_redirects, p.fresh)?;
        &fresh
    } else if p.fresh {
        fresh = fresh_client()?;
        &fresh
    } else {
        client()?
    };
    let rb = builder(c, p, url, p.method.clone(), true, false);
    crate::exec_gate::check_unpoisoned(lua)?;
    Ok((send(rb, p, tok).await?, None))
}

/// request{url, method="GET", headers={}, body=string, json=table, form=table, timeout_ms, cancel,
/// header_timeout_ms, idle_timeout_ms, fresh, proxy, connect_timeout_ms, sse_max_line_bytes,
/// sse_max_event_bytes, redirect="follow"|"manual"|"same-origin", max_redirects=10}
/// -> Response (status/url/ok/headers fields; read/text/json/next_event methods). `authz` = the
/// calling tool's context when its network is restricted (checked per hop, pinned).
pub(super) async fn request(lua: Lua, opts: Table, authz: Option<crate::exec_ctx::Active>) -> mlua::Result<Response> {
    let url: String = opts.get("url")?;
    let p = parts(&lua, &opts)?;
    let tok = opt_token(&Some(opts.clone()));
    let deadline = p.timeout.map(|timeout| tokio::time::Instant::now() + timeout);
    let recording = crate::http_record::snapshot(p.method.as_str(), &url, &p.headers, p.body.as_deref());
    let send_res = match &authz {
        Some(a) => match &a.policy.network {
            crate::ossandbox::Network::Proxy(np) => send_authorized(&lua, Some(a), np, &p, &url, &tok, deadline).await,
            crate::ossandbox::Network::Open if p.block_private => {
                let np = crate::netauth::NetPolicy::block_private_open_with(
                    crate::netauth::fake_ip_mode_from_lua(&lua),
                    &p.allow_private_hosts,
                )
                .map_err(rt_err)?;
                send_authorized(&lua, Some(a), &np, &p, &url, &tok, deadline).await
            }
            crate::ossandbox::Network::Open => send_open(&lua, &p, &url, &tok).await,
        },
        None if p.block_private => {
            let np = crate::netauth::NetPolicy::block_private_open_with(
                crate::netauth::fake_ip_mode_from_lua(&lua),
                &p.allow_private_hosts,
            )
            .map_err(rt_err)?;
            send_authorized(&lua, None, &np, &p, &url, &tok, deadline).await
        }
        None => send_open(&lua, &p, &url, &tok).await,
    };
    let (resp, shim_guard) = match send_res {
        Ok(pair) => pair,
        Err(err) => {
            crate::http_record::record_error(recording, &err.to_string());
            return Err(err);
        }
    };
    let mut final_url = resp.url().clone();
    strip_userinfo(&mut final_url);
    let url = final_url.to_string();
    let status = resp.status().as_u16();
    let headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_ascii_lowercase(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let idle =
        opts.get::<Option<f64>>("idle_timeout_ms")?.filter(|ms| *ms > 0.0).map(|ms| Duration::from_millis(ms as u64));
    let first_event_timeout = opts
        .get::<Option<f64>>("first_event_timeout_ms")?
        .filter(|ms| *ms > 0.0)
        .map(|ms| Duration::from_millis(ms as u64));
    let first_event_deadline = first_event_timeout.map(|d| tokio::time::Instant::now() + d);
    let manual_progress = opts.get::<Option<bool>>("manual_progress")?.unwrap_or(false);
    let progress_idle_cap = opts
        .get::<Option<f64>>("progress_idle_cap_ms")?
        .filter(|ms| *ms > 0.0)
        .map(|ms| Duration::from_millis(ms as u64));
    let cap = |k: &str, d: usize| -> mlua::Result<usize> {
        Ok(opts.get::<Option<f64>>(k)?.filter(|n| *n >= 1.0).map_or(d, |n| n as usize))
    };
    let caps = SseCaps {
        line: cap("sse_max_line_bytes", sse::DEFAULT_CAP)?,
        event: cap("sse_max_event_bytes", sse::DEFAULT_CAP)?,
    };
    let now = std::time::Instant::now();
    let last_activity = std::sync::Arc::new(std::sync::Mutex::new(now));
    let last_progress = std::sync::Arc::new(std::sync::Mutex::new(now));
    let mut raw_stream: ByteStream =
        Box::pin(GuardedStream { inner: Box::pin(resp.bytes_stream()), _guard: shim_guard });
    if let Some(req) = recording {
        raw_stream = crate::http_record::tee(req, status, &headers, raw_stream);
    }
    Ok(Response {
        status,
        url,
        headers,
        body: AsyncMutex::new(Some(stamped(raw_stream, last_activity.clone()))),
        sse: AsyncMutex::new(None),
        close_token: tok.as_ref().map_or_else(CancellationToken::new, CancellationToken::child_token),
        bad_utf8: Default::default(),
        caps,
        idle,
        first_event_timeout,
        first_event_deadline,
        manual_progress,
        seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        progress_idle_cap,
        last_progress,
        deadline,
        last_activity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_response(chunks: Option<Vec<Result<bytes::Bytes, reqwest::Error>>>, cancelled: bool) -> Response {
        let close_token = CancellationToken::new();
        if cancelled {
            close_token.cancel();
        }
        let body: Option<ByteStream> = chunks.map(|items| Box::pin(futures_util::stream::iter(items)) as ByteStream);
        Response {
            status: 200,
            url: "http://127.0.0.1/test".into(),
            headers: vec![],
            body: AsyncMutex::new(body),
            sse: AsyncMutex::new(None),
            close_token,
            bad_utf8: Default::default(),
            caps: SseCaps { line: sse::DEFAULT_CAP, event: sse::DEFAULT_CAP },
            idle: None,
            first_event_timeout: None,
            first_event_deadline: None,
            manual_progress: false,
            seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress_idle_cap: None,
            last_progress: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            deadline: None,
            last_activity: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
        }
    }

    #[tokio::test]
    async fn response_reports_invalid_json_invalid_utf8_sse_empty_body_and_aborted_reads() {
        let lua = Lua::new();

        // Invalid JSON body produces a malformed error.
        let r_json = mock_response(Some(vec![Ok(bytes::Bytes::from_static(b"{not-json"))]), false);
        lua.globals().set("r_json", r_json).unwrap();
        let err = lua.load("return r_json:json()").eval_async::<Value>().await.unwrap_err().to_string();
        assert!(err.contains("invalid JSON body"), "{err}");

        // Invalid UTF-8 in an SSE stream produces a malformed UTF-8 error.
        let r_sse = mock_response(Some(vec![Ok(bytes::Bytes::from_static(b"data: \xff\xfe\n\n"))]), false);
        lua.globals().set("r_sse", r_sse).unwrap();
        let err_sse = lua.load("return r_sse:next_event()").eval_async::<Value>().await.unwrap_err().to_string();
        assert!(err_sse.contains("not valid UTF-8"), "{err_sse}");

        // Consumed/absent body returns nil on next_event().
        let r_empty = mock_response(None, false);
        lua.globals().set("r_empty", r_empty).unwrap();
        let ev: Value = lua.load("return r_empty:next_event()").eval_async().await.unwrap();
        assert!(ev.is_nil());

        // Pre-cancelled response fails reads with aborted.
        let r_abort = mock_response(Some(vec![Ok(bytes::Bytes::from_static(b"data"))]), true);
        lua.globals().set("r_abort", r_abort).unwrap();
        let err_ab = lua.load("return r_abort:read()").eval_async::<Value>().await.unwrap_err().to_string();
        assert!(err_ab.contains("aborted"), "{err_ab}");
    }

    #[tokio::test]
    async fn first_event_deadline_fires_on_keepalive_only_stream_but_clears_after_first_event() {
        let lua = Lua::new();
        let last_activity = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let keepalive_stream: ByteStream = Box::pin(futures_util::stream::unfold(0u8, |i| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some((Ok(bytes::Bytes::from_static(b": keepalive\n\n")), i.wrapping_add(1)))
        }));
        let r_hang = Response {
            status: 200,
            url: "http://127.0.0.1/sse".into(),
            headers: vec![],
            body: AsyncMutex::new(Some(stamped(keepalive_stream, last_activity.clone()))),
            sse: AsyncMutex::new(None),
            close_token: CancellationToken::new(),
            bad_utf8: Default::default(),
            caps: SseCaps { line: sse::DEFAULT_CAP, event: sse::DEFAULT_CAP },
            idle: Some(Duration::from_millis(300)),
            first_event_timeout: Some(Duration::from_millis(90)),
            first_event_deadline: Some(tokio::time::Instant::now() + Duration::from_millis(90)),
            manual_progress: false,
            seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress_idle_cap: None,
            last_progress: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            deadline: None,
            last_activity,
        };
        lua.globals().set("r_hang", r_hang).unwrap();
        let err = lua.load("return r_hang:next_event()").eval_async::<Value>().await.unwrap_err().to_string();
        assert!(
            err.contains("transport: stream timed out waiting for first event"),
            "keepalive-only SSE stream must trip first-event timeout: {err}"
        );

        // Once the first data event arrives, subsequent keepalives past first_event_timeout keep
        // the stream alive as long as bytes arrive within idle.
        let last_ok = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let chunks: Vec<(u64, &'static [u8])> = vec![
            (0, b"data: first\n\n"),
            (35, b": keepalive\n\n"),
            (35, b": keepalive\n\n"),
            (35, b": keepalive\n\n"),
            (35, b"data: second\n\n"),
        ];
        let ok_stream: ByteStream = Box::pin(futures_util::stream::unfold(chunks.into_iter(), |mut it| async move {
            let (delay_ms, chunk) = it.next()?;
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Some((Ok(bytes::Bytes::from_static(chunk)), it))
        }));
        let r_ok = Response {
            status: 200,
            url: "http://127.0.0.1/sse".into(),
            headers: vec![],
            body: AsyncMutex::new(Some(stamped(ok_stream, last_ok.clone()))),
            sse: AsyncMutex::new(None),
            close_token: CancellationToken::new(),
            bad_utf8: Default::default(),
            caps: SseCaps { line: sse::DEFAULT_CAP, event: sse::DEFAULT_CAP },
            idle: Some(Duration::from_millis(200)),
            first_event_timeout: Some(Duration::from_millis(80)),
            first_event_deadline: Some(tokio::time::Instant::now() + Duration::from_millis(80)),
            manual_progress: false,
            seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress_idle_cap: None,
            last_progress: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            deadline: None,
            last_activity: last_ok,
        };
        lua.globals().set("r_ok", r_ok).unwrap();
        let (d1, d2): (String, String) =
            lua.load("return r_ok:next_event().data, r_ok:next_event().data").eval_async().await.unwrap();
        assert_eq!((d1.as_str(), d2.as_str()), ("first", "second"));
    }

    #[tokio::test]
    async fn manual_progress_keeps_first_event_deadline_until_mark_progress_and_caps_ping_only_idle() {
        let lua = Lua::new();
        let now = std::time::Instant::now();
        let last_activity = std::sync::Arc::new(std::sync::Mutex::new(now));
        let ping_stream: ByteStream = Box::pin(futures_util::stream::unfold(0u8, |i| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some((Ok(bytes::Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")), i.wrapping_add(1)))
        }));
        let r_ping = Response {
            status: 200,
            url: "http://127.0.0.1/sse".into(),
            headers: vec![],
            body: AsyncMutex::new(Some(stamped(ping_stream, last_activity.clone()))),
            sse: AsyncMutex::new(None),
            close_token: CancellationToken::new(),
            bad_utf8: Default::default(),
            caps: SseCaps { line: sse::DEFAULT_CAP, event: sse::DEFAULT_CAP },
            idle: Some(Duration::from_millis(300)),
            first_event_timeout: Some(Duration::from_millis(90)),
            first_event_deadline: Some(tokio::time::Instant::now() + Duration::from_millis(90)),
            manual_progress: true,
            seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress_idle_cap: Some(Duration::from_millis(120)),
            last_progress: std::sync::Arc::new(std::sync::Mutex::new(now)),
            deadline: None,
            last_activity,
        };
        lua.globals().set("r_ping", r_ping).unwrap();
        let err = lua
            .load("while true do local ev = r_ping:next_event(); if not ev then break end end")
            .eval_async::<Value>()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("transport: stream timed out waiting for first event"),
            "ping-only SSE stream with manual_progress must trip first-event timeout: {err}"
        );
    }

    #[test]
    fn manual_progress_contract_is_present_in_the_public_stub_and_http_docs() {
        let types = include_str!("../../mare-plugin/preset/types/mare/net.lua");
        assert!(
            types.contains("function Response:mark_progress() end"),
            "LuaLS must declare the public Response:mark_progress() method"
        );

        let docs = [
            ("en", include_str!("../../../docs/en/extend/lua-api.md")),
            ("ja", include_str!("../../../docs/ja/extend/lua-api.md")),
            ("zh", include_str!("../../../docs/zh/extend/lua-api.md")),
        ];
        for (locale, page) in docs {
            let request = page
                .lines()
                .find(|line| line.starts_with("| `mare.http.request(opts)` |"))
                .unwrap_or_else(|| panic!("{locale} Lua API docs are missing mare.http.request"));
            for contract in [
                "first dispatched SSE data event",
                "`manual_progress`",
                "`Response:mark_progress()`",
                "`progress_idle_cap_ms`",
                "once progress has started",
                "without another `mark_progress()` call",
                "even while bytes or pings keep the `idle_timeout_ms` watchdog alive",
            ] {
                assert!(request.contains(contract), "{locale} HTTP docs are missing {contract}");
            }
        }
    }

    #[tokio::test]
    async fn response_text_bounds_max_bytes_without_draining_stream_while_unbounded_stays_single_value() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let lua = Lua::new();
        let consumed = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        struct TrackedDrop(Arc<AtomicBool>);
        impl Drop for TrackedDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let consumed_c = Arc::clone(&consumed);
        let guard = TrackedDrop(Arc::clone(&dropped));
        let bounded_stream: ByteStream = Box::pin(futures_util::stream::unfold(0usize, move |idx| {
            let consumed_c = Arc::clone(&consumed_c);
            let _keep_alive = &guard;
            async move {
                if idx >= 4 {
                    return None;
                }
                consumed_c.fetch_add(1, Ordering::SeqCst);
                let payload = match idx {
                    0 => bytes::Bytes::from_static(b"hello "),
                    1 => bytes::Bytes::from_static(b"world!"),
                    _ => bytes::Bytes::from(vec![b'x'; 64 * 1024]),
                };
                Some((Ok(payload), idx + 1))
            }
        }));
        let r_capped = Response {
            status: 500,
            url: "http://127.0.0.1/err".into(),
            headers: vec![],
            body: AsyncMutex::new(Some(bounded_stream)),
            sse: AsyncMutex::new(None),
            close_token: CancellationToken::new(),
            bad_utf8: Default::default(),
            caps: SseCaps { line: sse::DEFAULT_CAP, event: sse::DEFAULT_CAP },
            idle: None,
            first_event_timeout: None,
            first_event_deadline: None,
            manual_progress: false,
            seen_progress: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress_idle_cap: None,
            last_progress: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            deadline: None,
            last_activity: std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
        };
        lua.globals().set("r_capped", r_capped).unwrap();
        let (prefix, trunc): (String, bool) =
            lua.load("return r_capped:text({ max_bytes = 8 })").eval_async().await.unwrap();
        assert_eq!(prefix, "hello wo");
        assert!(trunc, "oversize response must report truncated = true");
        assert!(dropped.load(Ordering::SeqCst), "truncated read must drop stream immediately");
        assert_eq!(
            consumed.load(Ordering::SeqCst),
            2,
            "stream must stop after exceeding chunk without draining later chunks"
        );

        let r_exact = mock_response(Some(vec![Ok(bytes::Bytes::from_static(b"12345"))]), false);
        lua.globals().set("r_exact", r_exact).unwrap();
        let (exact_s, exact_t): (String, bool) =
            lua.load("return r_exact:text({ max_bytes = 5 })").eval_async().await.unwrap();
        assert_eq!((exact_s.as_str(), exact_t), ("12345", false));

        // Ordinary text() keeps single return value even for bodies larger than MAX_RAW_BODY_BYTES.
        let big = vec![b'a'; 32 * 1024];
        let r_full = mock_response(Some(vec![Ok(bytes::Bytes::from(big))]), false);
        lua.globals().set("r_full", r_full).unwrap();
        let (nret, full_len): (usize, usize) = lua
            .load("local function wrap(...) return select('#', ...), #select(1, ...) end return wrap(r_full:text())")
            .eval_async()
            .await
            .unwrap();
        assert_eq!((nret, full_len), (1, 32 * 1024));
    }

    #[tokio::test]
    async fn block_private_enforced_without_exec_ctx_and_respects_proxy_allow_local() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                let _ = sock.shutdown().await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::exec_ctx::install(&lua, &mare).unwrap();
        crate::proc::install(&lua, &mare, dir.path().to_string_lossy().into_owned()).unwrap();
        crate::http::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("TARGET_URL", format!("http://{addr}/secret")).unwrap();

        // 1. Without ExecCtx (`authz = None`), block_private = true denies loopback before dialing.
        let err_none: String = lua
            .load("local ok, err = pcall(function() return mare.http.request({ url = TARGET_URL, block_private = true }) end) assert(not ok) return tostring(err)")
            .eval_async()
            .await
            .unwrap();
        assert!(err_none.contains("local/private") || err_none.contains("denied"), "{err_none}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "blocked private request must never connect");

        // 2. Inside ExecCtx with Network::Proxy({ allow_local = false }), block_private = true blocks;
        //    with Network::Proxy({ allow_local = true }), explicit opt-in allows loopback.
        let (err_proxy, ok_body): (String, String) = lua
            .load(
                r#"
                mare.proc.sandbox.set_current({
                    level = "workspace-write",
                    network = { allow = { "127.0.0.1" }, allow_local = false },
                    accept_partial = { "network" },
                })
                local err_msg
                mare.exec.run({ tool = "fetch" }, function()
                    local ok, err = pcall(function() return mare.http.request({ url = TARGET_URL, block_private = true }) end)
                    assert(not ok)
                    err_msg = tostring(err)
                end)
                mare.proc.sandbox.set_current({
                    level = "workspace-write",
                    network = { allow = { "127.0.0.1" }, allow_local = true },
                    accept_partial = { "network" },
                })
                local ok_body
                mare.exec.run({ tool = "fetch" }, function()
                    ok_body = mare.http.request({ url = TARGET_URL, block_private = true }):text()
                end)
                return err_msg, ok_body
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(err_proxy.contains("local/private") || err_proxy.contains("denied"), "{err_proxy}");
        assert_eq!(ok_body, "ok");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "only explicit allow_local=true proxy policy should connect");

        // 3. Default (no ExecCtx, block_private = false) succeeds.
        let body: String = lua
            .load("mare.proc.sandbox.set_current(false) return mare.http.request({ url = TARGET_URL }):text()")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        srv.abort();
    }
}
