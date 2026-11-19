//! The connection loop: stdio and peer entry points, bounded line reads, the request / response
//! select loop.

use super::dispatch::handle_with_activations;
use super::inbound::fire_idle;
use super::*;

pub async fn run(host: Arc<Host>) -> Result<i32> {
    // with --peer the stdio session is also reachable over its socket (SPEC §5.11)
    // SIGTERM / SIGHUP and SIGINT (Ctrl+C in the host's terminal) all stop the running turn and
    // shut down normally, so plugins still see app/shutdown (headless does the same, headless.rs)
    let stop = async {
        tokio::select! {
            _ = crate::signals::terminate() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    serve(host, tokio::io::stdin(), tokio::io::stdout(), true, stop).await;
    Ok(0)
}

/// Serve one RPC connection until the peer closes it (or `stop` resolves, e.g. on SIGTERM).
/// `primary`: `true` for the session's own stdio frontend (Owner principal + shutdown owner);
/// `false` for secondary peer-style connections.
pub async fn serve<R, W>(
    host: Arc<Host>,
    reader: R,
    writer: W,
    primary: bool,
    stop: impl std::future::Future<Output = ()>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let principal = if primary { Principal::Owner { remote_admin: true } } else { Principal::Peer };
    serve_inner(host, reader, writer, principal, primary, None, stop).await
}

/// A peer socket connection (SPEC §5.11): secondary, default methods only (the socket already
/// admitted only the same OS user). `peer_pid`: the connecting process from the socket
/// credentials, when known.
pub async fn serve_peer<R, W>(host: Arc<Host>, reader: R, writer: W, peer_pid: Option<u32>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_inner(host, reader, writer, Principal::Peer, false, peer_pid, std::future::pending()).await
}

/// Longest accepted request line (64 MiB: room for base64 images in a prompt). A longer line is
/// skipped up to its newline and answered with -32600, never buffered without limit.
pub(crate) const MAX_LINE: usize = 64 * 1024 * 1024;
/// Longest request line on a peer socket: its default methods carry short texts, so any process
/// of the user can't make the session buffer 64 MiB per line.
pub(crate) const PEER_MAX_LINE: usize = 1024 * 1024;

/// Requests handled concurrently; more are refused with `overloaded` (Codex error_code.rs:7).
const MAX_INFLIGHT: usize = 256;

/// What reading one line produced.
enum Line {
    Text(String),
    /// longer than [`MAX_LINE`] (the rest of it was discarded)
    TooLong,
    Eof,
    Error(std::io::Error),
}

/// Read one line (without the trailing newline), at most `max` bytes.
async fn next_line<R: AsyncRead + Unpin>(r: &mut BufReader<R>, max: usize) -> Line {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let chunk = match r.fill_buf().await {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Line::Error(e),
        };
        if chunk.is_empty() {
            if too_long {
                return Line::TooLong;
            }
            if buf.is_empty() {
                return Line::Eof;
            }
            break;
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            if buf.len() + take > max + 2 {
                too_long = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        r.consume(take);
        if done {
            break;
        }
    }
    if too_long {
        return Line::TooLong;
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    if buf.len() > max {
        return Line::TooLong;
    }
    Line::Text(String::from_utf8_lossy(&buf).into_owned())
}

async fn write_output<W: AsyncWrite + Unpin>(mut writer: W, mut rx: mpsc::Receiver<OutLine>) -> std::io::Result<()> {
    while let Some(line) = rx.recv().await {
        writer.write_all(line.text.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
    Ok(())
}

pub(super) async fn serve_inner<R, W>(
    host: Arc<Host>,
    reader: R,
    writer: W,
    principal: Principal,
    owns_process_lifecycle: bool,
    peer_pid: Option<u32>,
    stop: impl std::future::Future<Output = ()>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // single writer: protocol messages only
    let (out_tx, out_rx) = mpsc::channel::<OutLine>(OUT_QUEUE);
    let out_budget = Arc::new(tokio::sync::Semaphore::new(OUT_BYTES));
    let mut writer = tokio::spawn(write_output(writer, out_rx));

    // the connection's owner record (CK-3 step 3): released by dispose_ctx when it closes
    let Ok(ctx_id) = host.kernel.open_owner("<root>", "root") else { return };
    let (event_barrier, mut event_barriers) = mpsc::channel(128);
    let is_owner = principal.is_owner();
    let conn = Rc::new(Conn {
        id: mare_host::alloc_conn_id(),
        host: host.clone(),
        out: out_tx.clone(),
        out_budget,
        out_slots: Arc::new(tokio::sync::Semaphore::new(OUT_QUEUE)),
        pending: RefCell::new(HashMap::new()),
        // Per-connection lifecycle token (cancelled on this connection's close/EOF), not a child
        // of host.cancel_token(): primary shutdown after aborting a peer-started turn must not
        // cancel the peer's committed prompt request before it delivers the `"aborted"` result.
        conn_cancel: tokio_util::sync::CancellationToken::new(),
        requests: RefCell::new(HashMap::new()),
        service_registrations: RefCell::new(HashMap::new()),
        provider_registrations: RefCell::new(HashMap::new()),
        active_provider_streams: RefCell::new(HashMap::new()),
        owned_disposers: RefCell::new(HashMap::new()),
        tool_registrations: RefCell::new(HashMap::new()),
        next_id: Cell::new(1),
        caps: RefCell::new(proto::ClientCapabilities::default()),
        timeout: Cell::new(Duration::from_millis(proto::DEFAULT_CALLBACK_TIMEOUT_MS)),
        approval_timeout: Cell::new(None),
        default_filter: RefCell::new(EventFilter::default()),
        subscriptions: RefCell::new(HashMap::new()),
        tracking_failure: RefCell::new(None),
        sub_wake: Arc::new(tokio::sync::Notify::new()),
        ctx_id,
        fiber_uid: Cell::new(None),
        initialized: Cell::new(false),
        shutdown_requested: Cell::new(false),
        shutdown: Cell::new(false),
        shutdown_notify: tokio::sync::Notify::new(),
        closed: Cell::new(false),
        overflowed: Cell::new(false),
        overflow_notify: tokio::sync::Notify::new(),
        event_barrier,
        output_lost: Cell::new(false),
        inflight: Cell::new(0),
        inflight_notify: tokio::sync::Notify::new(),
        principal,
        peer_pid,
        idle_waiters: Cell::new(0),
        idle_subscriptions: RefCell::new(std::collections::HashSet::new()),
        idle_retired: RefCell::new(std::collections::HashSet::new()),
        peer_clients: RefCell::new(HashMap::new()),
        session_id: RefCell::new(None),
        active_tool_calls: RefCell::new(HashMap::new()),
        fs_watches: RefCell::new(HashMap::new()),
        fs_watches_reserved: Cell::new(0),
        watch_wake: tokio::sync::Notify::new(),
    });
    // the cordis tree: this connection is a fiber of the rpc host plugin (remote hooks hang on it)
    super::tree_hooks::connect(&conn).await;
    // `ui/markdown-changed` is PROCESS_ONLY (carries internal `owner` fiber uid) so it bypasses taps;
    // deliver it only to the connection fiber that owns the document, projecting secrets on exit.
    if let Ok(ctx) = super::tree_hooks::connection_table(&conn) {
        let md_conn = Rc::downgrade(&conn);
        if let Ok(listener) = conn.host.lua().create_function(move |lua, payload: mlua::Value| {
            let Some(conn) = md_conn.upgrade() else {
                return Ok(());
            };
            let Ok(ev_json) = mare_shared::lua::lua_to_json(lua, payload) else {
                return Ok(());
            };
            if conn.fiber_uid.get().is_some_and(|uid| ev_json.get("owner").and_then(J::as_u64) == Some(uid))
                && let Some(presentation) = ev_json.get("presentation")
            {
                let mut projected = presentation.clone();
                if let Ok(projector) = mare_binding::projection::JsonProjector::from_lua(lua) {
                    projector.project_json(&mut projected);
                }
                conn.notify(methods::MARKDOWN_CHANGED, projected);
            }
            Ok(())
        }) && let Err(error) =
            conn.host.kernel.host_on(&ctx, conn.ctx_id, "ui/markdown-changed", listener, mare_kernel::HostOn::default())
        {
            tracing::warn!("rpc markdown-changed listener: {error}");
        }
        let del_host = Arc::downgrade(&conn.host);
        let del_conn = Rc::downgrade(&conn);
        if let Ok(on_deleted) = conn.host.lua().create_function(move |lua, payload: mlua::Value| {
            if let Ok(ev) = mare_shared::lua::lua_to_json(lua, payload)
                && let Some(sid) = ev.get("session_id").and_then(J::as_str)
            {
                if let Some(host) = del_host.upgrade() {
                    host.prompt_receipts.remove_session(sid);
                }
                if let Some(conn) = del_conn.upgrade() {
                    if conn.session_id.borrow().as_deref() == Some(sid) {
                        *conn.session_id.borrow_mut() = None;
                    }
                    if conn
                        .subscriptions
                        .borrow_mut()
                        .remove(&mare_kernel::SessionTarget::Exact(sid.to_string()))
                        .is_some()
                    {
                        conn.host.kernel.taps_changed();
                    }
                }
            }
            Ok(())
        }) && let Err(error) =
            conn.host.kernel.host_on(&ctx, conn.ctx_id, "session/deleted", on_deleted, mare_kernel::HostOn::default())
        {
            tracing::warn!("rpc session/deleted listener: {error}");
        }
    }

    // Dedicated tracking cursor for `status/changed` and `app/shutdown` notifications across all
    // sessions (never emits `event` lines on its own).
    let mut tracking_cursor = host.kernel.open_scoped_cursor(
        mare_kernel::SessionTarget::Any,
        Arc::new(|name| matches!(name, "status/changed" | "app/shutdown").then_some(false)),
        Some(conn.sub_wake.clone()),
    );
    *conn.tracking_failure.borrow_mut() = Some(tracking_cursor.failure());
    if access::events_stream_allowed(&conn) {
        let initial_target: mare_kernel::SessionTarget = host.kernel.event_log().session_identity().0.into();
        if let Ok((_, _, _, activation)) =
            conn.open_subscription(initial_target, None, None, true, EventFilter::default(), false)
            && let PendingActivation::Cursor { target, slot, .. } = activation
        {
            conn.subscriptions.borrow_mut().insert(target, slot);
        }
    }

    let ev_conn = conn.clone();
    let forward_record = |ev_conn: &Rc<Conn>, rec: mare_kernel::CursorRecord| -> bool {
        match rec {
            mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                ev_conn.notify(
                    methods::LAGGED,
                    serde_json::to_value(proto::headless::Lagged { from_seq, to_seq }).unwrap_or(J::Null),
                );
                true
            }
            mare_kernel::CursorRecord::Dropped { count } => {
                ev_conn.notify(
                    methods::DROPPED,
                    serde_json::to_value(proto::headless::Dropped { count }).unwrap_or(J::Null),
                );
                true
            }
            mare_kernel::CursorRecord::Event { event: ev, selected } => {
                if (selected || ev.name == methods::STATUS_CHANGED)
                    && let Err(error) = proto::events::validate_builtin(&ev.name, &ev.payload)
                {
                    tracing::warn!("rpc: invalid built-in event {}: {error}", ev.name);
                    ev_conn.fail_stream();
                    return false;
                }
                if ev.name == methods::STATUS_CHANGED && !selected {
                    ev_conn.notify(methods::STATUS_CHANGED, ev.payload.clone());
                    if ev.payload.get("state").and_then(J::as_str) == Some("idle") {
                        fire_idle(ev_conn, "idle");
                    }
                }
                if ev.name == "app/shutdown" && !selected {
                    fire_idle(ev_conn, "exited");
                }
                if selected {
                    ev_conn.send_raw_event(&ev.wire_json);
                }
                true
            }
        }
    };
    let mut drain_all = move |ev_conn: &Rc<Conn>| -> bool {
        if ev_conn.has_tap_failure() {
            ev_conn.fail_stream();
            return false;
        }
        loop {
            match tracking_cursor.try_recv() {
                Ok(Some(mare_kernel::CursorRecord::Lagged { .. })) => {}
                Ok(Some(rec)) => {
                    if !forward_record(ev_conn, rec) {
                        return false;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    ev_conn.fail_stream();
                    return false;
                }
            }
        }
        // Snapshot the buffered records out of each subscription without holding `RefCell` across `send`.
        // Stop draining a slot immediately upon `Lagged` so we re-cut a baseline before reading further.
        struct DrainedRecord {
            target: mare_kernel::SessionTarget,
            cursor_id: u64,
            filter: Arc<std::sync::RwLock<EventFilter>>,
            record: mare_kernel::CursorRecord,
        }
        let drained = {
            let mut subs = ev_conn.subscriptions.borrow_mut();
            let mut batch = Vec::new();
            let mut failed = false;
            for (target, slot) in subs.iter_mut() {
                if slot.failure.borrow().is_some() {
                    failed = true;
                    break;
                }
                let cursor_id = slot.cursor.id();
                loop {
                    match slot.cursor.try_recv() {
                        Ok(Some(rec)) => {
                            let is_lagged = matches!(rec, mare_kernel::CursorRecord::Lagged { .. });
                            batch.push(DrainedRecord {
                                target: target.clone(),
                                cursor_id,
                                filter: Arc::clone(&slot.filter),
                                record: rec,
                            });
                            if is_lagged {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    break;
                }
            }
            (batch, failed)
        };
        if drained.1 {
            ev_conn.fail_stream();
            return false;
        }
        let mut need_rewake = false;
        for item in drained.0 {
            match item.record {
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    let retain_filter =
                        |name: &str| event_selected_for_rpc(&ev_conn.host, ev_conn.is_owner(), &item.filter, name);
                    match ev_conn.host.kernel.reanchor_with_baseline(
                        ev_conn.ctx_id,
                        item.target.clone(),
                        item.cursor_id,
                        &retain_filter,
                        ev_conn.baseline_extra_retained(),
                    ) {
                        Ok(Some(snap)) => {
                            ev_conn.notify(
                                methods::LAGGED,
                                serde_json::to_value(proto::headless::Lagged { from_seq, to_seq }).unwrap_or(J::Null),
                            );
                            ev_conn.notify(methods::SNAPSHOT, json!(snap));
                            need_rewake = true;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!("rpc: baseline re-cut after lag failed: {e}");
                            ev_conn.fail_stream();
                            return false;
                        }
                    }
                }
                other => {
                    if !forward_record(ev_conn, other) {
                        return false;
                    }
                }
            }
        }
        if need_rewake {
            ev_conn.sub_wake.notify_one();
        }
        true
    };
    let sub_wake = conn.sub_wake.clone();
    let events = tokio::task::spawn_local(async move {
        loop {
            let notified = sub_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !drain_all(&ev_conn) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {}
                barrier = event_barriers.recv() => {
                    if !drain_all(&ev_conn) {
                        return;
                    }
                    match barrier {
                        Some(tx) => {
                            let _ = tx.send(());
                        }
                        None => return,
                    }
                }
            }
        }
    });

    let mut reader = BufReader::new(reader);
    let max_line = if is_owner { MAX_LINE } else { PEER_MAX_LINE };
    let term = stop;
    tokio::pin!(term);
    let mut signaled = false;
    let mut input_closed = false;
    let mut writer_finished = false;
    loop {
        if conn.overflowed.get() {
            conn.output_lost.set(true);
            break;
        }
        let line = tokio::select! {
            r = next_line(&mut reader, max_line) => match r {
                Line::Text(l) => l,
                Line::Eof => {
                    input_closed = true;
                    break;
                }
                Line::TooLong => {
                    conn.send(&Message::error(
                        None,
                        proto::ErrorCode::InvalidRequest,
                        format!("request line longer than {} MiB", max_line / (1024 * 1024)),
                    ));
                    continue;
                }
                // A read error also closes the transport; report it for diagnostics.
                Line::Error(e) => {
                    tracing::warn!("rpc: reading the request stream failed: {e}");
                    if owns_process_lifecycle {
                        eprintln!("mare: rpc: reading stdin failed: {e}");
                    }
                    input_closed = true;
                    break;
                }
            },
            _ = conn.overflow_notify.notified() => {
                conn.output_lost.set(true);
                break;
            },
            _ = &mut writer => {
                writer_finished = true;
                conn.output_lost.set(true);
                break;
            },
            _ = &mut term => {
                signaled = true;
                if owns_process_lifecycle {
                    crate::signals::begin_forceable_shutdown(0);
                }
                break;
            }
            _ = conn.shutdown_notify.notified() => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        // Syntax first: a line that is not JSON is a parse error (-32700, id null). A JSON value
        // that is not a valid JSON-RPC 2.0 envelope is an invalid request (-32600), answered
        // with its id when one is readable (a request's single `id`); it is never processed.
        // The members are read in order so that a duplicate (`"jsonrpc":"1.0","jsonrpc":"2.0"`,
        // two `method`s) is seen, not resolved to the last one; `Message` is decoded from the
        // raw line, whose duplicate fields serde refuses. A reply to one of our callbacks
        // carries no request of its own, so its error is not tied to its id.
        if let Err(e) = serde_json::from_str::<serde::de::IgnoredAny>(&line) {
            // the whole line, first: `[` or `[1,` is a parse error, not a wrong type
            conn.send(&Message::error(None, proto::ErrorCode::ParseError, format!("parse error: {e}")));
            continue;
        }
        let members = match serde_json::from_str::<envelope::Members>(&line) {
            Ok(members) => members,
            Err(e) => {
                conn.send(&Message::error(None, proto::ErrorCode::InvalidRequest, format!("invalid request: {e}")));
                continue;
            }
        };
        let request_id = members.request_id();
        if members.single("jsonrpc").and_then(J::as_str) != Some(proto::JSONRPC) {
            conn.send(&Message::error(request_id, proto::ErrorCode::InvalidRequest, "jsonrpc must be \"2.0\""));
            continue;
        }
        let msg: Message = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                conn.send(&Message::error(
                    request_id,
                    proto::ErrorCode::InvalidRequest,
                    format!("invalid request: {e}"),
                ));
                continue;
            }
        };
        match (msg.method.clone(), msg.id.clone()) {
            // response to one of our callbacks
            (None, Some(id)) => {
                let key = match &id {
                    RequestId::String(s) => s.clone(),
                    RequestId::Number(n) => n.to_string(),
                };
                if let Some(request) = conn.pending.borrow_mut().remove(&key) {
                    if let Some(call_id) = &request.tool_call_id {
                        conn.active_tool_calls.borrow_mut().remove(call_id);
                    }
                    let _ = request.reply.send(match (msg.result, msg.error) {
                        (Some(result), None) => Ok(result),
                        (None, Some(error)) => Err(error),
                        _ => Err(proto::RpcError::core(
                            proto::ErrorCode::Internal,
                            "callback reply requires exactly one of result or error",
                        )),
                    });
                }
            }
            // request: handled concurrently so callbacks can be answered meanwhile
            (Some(method), Some(id)) => {
                if conn.shutdown_requested.get() && method != methods::SHUTDOWN {
                    conn.send(&Message::error(Some(id), proto::ErrorCode::InvalidRequest, "server is shutting down"));
                    continue;
                }
                if conn.inflight.get() >= MAX_INFLIGHT {
                    conn.send(&Message::rpc_error(
                        Some(id),
                        proto::RpcError::coded(
                            "overloaded",
                            format!("server overloaded: {MAX_INFLIGHT} requests in flight; retry later"),
                        ),
                    ));
                    continue;
                }
                if conn.requests.borrow().contains_key(&id) {
                    conn.send(&Message::error(
                        Some(id),
                        proto::ErrorCode::InvalidRequest,
                        "duplicate in-flight request ID",
                    ));
                    continue;
                }
                let cancel = conn.conn_cancel.child_token();
                conn.requests.borrow_mut().insert(id.clone(), cancel.clone());
                conn.inflight.set(conn.inflight.get() + 1);
                let c = conn.clone();
                let params = msg.params.clone();
                tokio::task::spawn_local(async move {
                    let guard = RequestGuard { connection: c.clone(), id: id.clone() };
                    let is_shutdown = method == methods::SHUTDOWN;
                    // A peer's request runs, with everything it reaches (nested services, spawned
                    // tasks), for that peer: contract guards authorize against its grant.
                    // a request that reaches the plugin tree waits out a reload in progress, so it
                    // never runs against a tree half reloaded (the kernel's reload barrier; the
                    // whole Host::reload_all holds it); cancelling the request ends the wait
                    let settled = reload_settled(&c, &method, cancel.clone());
                    let request = REQUEST_CANCEL.scope(cancel, async {
                        settled.await?;
                        Ok::<_, proto::RpcError>(handle_with_activations(&c, &method, &params).await)
                    });
                    let (mut outcome, activations) =
                        if c.is_owner() || super::access::AGENT_WORK.contains(&method.as_str()) {
                            match request.await {
                                Ok((res, acts)) => (res, acts),
                                Err(e) => (Err(e), Vec::new()),
                            }
                        } else {
                            match mare_shared::authority::scope(super::services::grant(&c), request).await {
                                Ok((res, acts)) => (res, acts),
                                Err(e) => (Err(e), Vec::new()),
                            }
                        };
                    if !c.closed.get() && c.flush_events().await {
                        c.refresh_post_flush_filter_outcome(&mut outcome, &activations);
                        let reply = match outcome {
                            Ok(v) => Message::response(id.clone(), v),
                            Err(e) => Message::rpc_error(Some(id.clone()), e),
                        };
                        c.send(&reply);
                        c.activate_subscriptions(activations);
                    }
                    if is_shutdown {
                        c.shutdown.set(true);
                        c.shutdown_notify.notify_one();
                    }
                    drop(guard);
                });
            }
            // notification from the host (unknown methods ignored for forward compatibility)
            (Some(method), None) => {
                if method == methods::TOOL_UPDATE
                    && let Ok(tp) = params_req::<proto::ToolUpdateParams>(&msg.params)
                {
                    host_tools::handle_tool_update(&conn, tp);
                } else if method == methods::PROVIDER_STREAM_DELTA
                    && let Ok(dp) = params_req::<proto::ProviderStreamDeltaParams>(&msg.params)
                {
                    providers::handle_stream_delta(&conn, dp);
                } else if method == methods::CANCEL_REQUEST
                    && let Some(value) = msg.params.as_ref().and_then(|params| params.get("id"))
                    && let Ok(id) = serde_json::from_value::<RequestId>(value.clone())
                    && let Some(cancel) = conn.requests.borrow().get(&id)
                {
                    cancel.cancel();
                }
            }
            (None, None) => {
                conn.send(&Message::error(None, proto::ErrorCode::InvalidRequest, "neither a request nor a response"));
            }
        }
        if conn.shutdown.get() {
            break;
        }
        // let spawned handlers run (e.g. shutdown) before reading the next line
        tokio::task::yield_now().await;
        if conn.shutdown.get() {
            break;
        }
    }

    // No more replies can arrive after input EOF or connection loss.
    if conn.output_lost.get() || input_closed {
        conn.closed.set(true);
    }
    conn.conn_cancel.cancel();
    #[cfg(test)]
    tests::notify_disconnect_observed();
    conn.closed.set(true);
    if !owns_process_lifecycle || conn.output_lost.get() || signaled || input_closed || conn.shutdown.get() {
        // Let cancelled pre-start request tasks observe closure before checking host state.
        tokio::task::yield_now().await;
    }
    #[cfg(test)]
    if input_closed {
        tests::notify_test_input_eof();
    }
    // Withdraw registrations/hooks and dispose the connection's kernel ctx before waking any
    // pending reverse RPCs (`callback.call`, UI prompts), so callers observing the cancel cannot
    // race ahead of registration cleanup.
    services::withdraw_all(&conn).await;
    providers::withdraw_all(&conn).await;
    fs_rpc::cleanup_watches(&conn).await;
    super::tree_hooks::disconnect(&conn).await;
    let deferred_callback_tokens = host.kernel.dispose_ctx_defer_callbacks(conn.ctx_id).await;
    conn.owned_disposers.borrow_mut().clear();
    conn.cancel_pending(None, "disconnected");
    host.answerer.release(host.lua(), conn.id, "disconnected");
    for token in deferred_callback_tokens {
        token.cancel();
    }
    // Stdio input EOF/read failure closes the primary connection and stops its active run. A peer
    // disconnect only removes that peer. Output failure remains independently monitored below.
    if owns_process_lifecycle {
        if input_closed {
            // A disconnected client cannot receive drafts returned by frontend/abort.
            // Use the transport-loss cancellation path so acknowledged inbox entries
            // remain durable and can be resumed by the next connection.
            let state = host.state().await;
            if let Some(id) = state.get("turn_id").and_then(J::as_str) {
                let _ = host.abort_turn(id).await;
            }
        } else if signaled || conn.shutdown.get() {
            let _ = host.abort().await;
        } else {
            loop {
                let state = host.state().await;
                let busy = match state.get("busy").and_then(J::as_bool) {
                    Some(busy) => busy,
                    None => host.is_busy().await,
                };
                if conn.output_lost.get() && busy {
                    if let Some(id) = state.get("turn_id").and_then(J::as_str)
                        && host.kernel.listener_count("frontend/abort-turn") > 0
                    {
                        let _ = host.abort_turn(id).await;
                    } else {
                        // A replacement agent that cannot identify its active turn cannot be
                        // conditionally cancelled. Finish shutdown instead of waiting forever.
                        tracing::error!("rpc: active agent did not provide a turn ID for cancellation");
                        break;
                    }
                }
                if conn.inflight.get() == 0 && !busy {
                    break;
                }
                tokio::select! {
                    _ = &mut writer, if !writer_finished => {
                        writer_finished = true;
                        conn.output_lost.set(true);
                    }
                    _ = &mut term => {
                        let _ = host.abort().await;
                        break;
                    }
                    _ = conn.overflow_notify.notified() => {
                        conn.output_lost.set(true);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
        }
    }
    conn.cancel_pending(None, "disconnected");
    host.kernel.release_baselines_for_owner(conn.ctx_id);
    wait_conn_inflight(&conn, Duration::from_millis(4000)).await;
    conn.subscriptions.borrow_mut().clear();
    events.abort();
    let _ = events.await;
    if owns_process_lifecycle {
        host.shutdown().await;
    }
    drop(conn);
    drop(out_tx);
    if !writer_finished {
        let _ = tokio::time::timeout(Duration::from_millis(500), writer).await;
    }
}

/// Wait for all cancelled in-flight request handlers on a disconnected connection to exit.
async fn wait_conn_inflight(conn: &Conn, grace: Duration) {
    let deadline = tokio::time::Instant::now() + grace;
    while conn.inflight.get() > 0 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            tracing::warn!(inflight = conn.inflight.get(), "rpc: connection closed with stop_unconfirmed requests");
            break;
        }
        let notified = conn.inflight_notify.notified();
        if conn.inflight.get() == 0 {
            break;
        }
        if tokio::time::timeout(remaining, notified).await.is_err() {
            if conn.inflight.get() > 0 {
                tracing::warn!(inflight = conn.inflight.get(), "rpc: connection closed with stop_unconfirmed requests");
            }
            break;
        }
    }
}

#[cfg(test)]
#[path = "fs_proc_tests.rs"]
mod fs_proc_tests;

#[cfg(test)]
#[path = "resource_limit_tests.rs"]
mod resource_limit_tests;

#[cfg(test)]
#[path = "custom_messages_tests.rs"]
mod custom_messages_tests;

#[cfg(test)]
#[path = "baseline_tests.rs"]
mod baseline_tests;

#[cfg(test)]
#[path = "approval_capability_tests.rs"]
mod approval_capability_tests;
#[cfg(test)]
#[path = "approval_timeout_tests.rs"]
mod approval_timeout_tests;
#[cfg(test)]
#[path = "hook_number_tests.rs"]
mod hook_number_tests;
#[cfg(test)]
#[path = "policy_hooks_nonpolicy_tests.rs"]
mod policy_hooks_nonpolicy_tests;
#[cfg(test)]
#[path = "policy_hooks_request_build_tests.rs"]
mod policy_hooks_request_build_tests;
#[cfg(test)]
#[path = "policy_hooks_tests.rs"]
mod policy_hooks_tests;
#[cfg(test)]
#[path = "service_refusal_tests.rs"]
mod service_refusal_tests;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    // Host installs a process-wide network approver; concurrent hosts would steal it.
    pub(in crate::rpc) use crate::HOST_TEST_LOCK as HOST_LOCK;

    pub(in crate::rpc) async fn rpc_send(writer: &mut (impl AsyncWrite + Unpin), value: J) {
        writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
    }

    pub(in crate::rpc) async fn rpc_read(reader: &mut (impl AsyncBufReadExt + Unpin)) -> J {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Exercise network authorization -> host approver -> policy -> hook.call over the real RPC server.
    #[tokio::test]
    async fn rpc_network_approval_requires_an_explicit_affirmative_answer() {
        tokio::task::LocalSet::new().run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(), mode: mare_plugin::Mode::Print,
                config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                load_init: false, project_trusted: false, args: json!({"no_session":true}), no_user_plugins: true,
            }).await.unwrap();
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let h = host.clone();
            let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"callbacks":false},"callbackTimeoutMs":100}})).await;
            loop { if rpc_read(&mut cr).await["id"] == 1 { break; } }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"hooks.subscribe","params":{"event":"net/approval","callbacks":["handle"]}})).await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 2 { assert!(msg.get("error").is_some(), "{msg}"); break; }
            }
            let approver = mare_binding::netauth::approver(host.lua());
            assert_eq!(host.kernel.listener_count("net/approval"), 0);
            assert!(mare_binding::netauth::NetPolicy::deny_all().authorize("8.8.8.8", 4000, approver.as_ref()).await.is_err());
            // A client may reinitialize capabilities; a remote participant in the decision is a voter
            // (`mode = "policy"` on the decision point).
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"capabilities":{"callbacks":true},"callbackTimeoutMs":100}})).await;
            loop { if rpc_read(&mut cr).await["id"] == 3 { break; } }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"hooks.subscribe","params":{"event":"net/approval","callbacks":["handle"]}})).await;
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 4 { assert!(msg.get("error").is_none(), "{msg}"); break; }
            }
            for (case, (reply, expected)) in [
                (Some(json!({})), "deny"),
                (Some(json!({"value":null})), "deny"),
                (Some(json!({"value":{"decision":"maybe"}})), "deny"),
                (Some(json!({"value":false})), "deny"),
                (Some(json!({"value":{"decision":"deny"}})), "deny"),
                (Some(json!({"value":{"decision":"ask"}})), "ask"),
                (None, "deny"),
                (Some(json!({"value":{"decision":"allow","grant":"allow_session"}})), "allow"),
                (Some(json!({"value":"allow"})), "allow"),
            ].into_iter().enumerate() {
                let port = 4100 + case as u16;
                let ap = approver.clone();
                let vote = tokio::task::spawn_local(async move {
                    mare_binding::netauth::NetPolicy::deny_all().authorize("8.8.8.8", port, ap.as_ref()).await
                });
                // SPEC 5.9.0 layer order: an allowing answer is followed by the post-answer policy
                // re-check, so the same policy hook is consulted twice; any other vote ends at once.
                let calls = if expected == "allow" { 2 } else { 1 };
                for _ in 0..calls {
                    loop {
                        let msg = rpc_read(&mut cr).await;
                        if msg["method"] == "callback.call" {
                            assert_eq!(msg["params"]["arguments"]["mode"], "policy");
                            assert_eq!(msg["params"]["arguments"]["args"][0], json!({"host":"8.8.8.8","port":port}));
                            if let Some(reply) = reply.clone() {
                                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":reply})).await;
                            }
                            break;
                        }
                    }
                }
                assert_eq!(vote.await.unwrap().is_ok(), expected == "allow", "case {case}: {expected}");
            }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{"capabilities":{"callbacks":false}}})).await;
            loop { if rpc_read(&mut cr).await["id"] == 5 { break; } }
            assert!(mare_binding::netauth::NetPolicy::deny_all().authorize("8.8.8.8", 4200, approver.as_ref()).await.is_err(),
                "an existing policy listener must fail closed after capability withdrawal");
            drop(cw);
            server_task.abort();
            let _ = server_task.await;
            host.shutdown().await;
        }).await;
    }

    #[tokio::test]
    async fn rpc_policy_hooks_require_the_callbacks_capability_and_fail_closed_if_withdrawn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                    load_init: false,
                    project_trusted: false,
                    args: json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let h = host.clone();
                let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":1,"method":"initialize",
                        "params":{"capabilities":{"callbacks":false}}
                    }),
                )
                .await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 1 {
                        break;
                    }
                }
                let tool_before_listeners = host.kernel.listener_count("tool/before");

                // Policy subscriptions fail registration without the capability.
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":2,"method":"hooks.subscribe",
                        "params":{"event":"tool/before","callbacks":["handle"]}
                    }),
                )
                .await;
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 2 {
                        assert!(msg.get("error").is_some(), "{msg}");
                        break;
                    }
                }
                assert_eq!(host.kernel.listener_count("tool/before"), tool_before_listeners);

                // Non-policy subscriptions also fail registration without capabilities.callbacks (LZ261).
                let status_listeners = host.kernel.listener_count("status/changed");
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":3,"method":"hooks.subscribe",
                        "params":{"event":"status/changed","callbacks":["handle"]}
                    }),
                )
                .await;
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 3 {
                        assert!(msg.get("error").is_some(), "{msg}");
                        break;
                    }
                }
                assert_eq!(host.kernel.listener_count("status/changed"), status_listeners);

                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":4,"method":"initialize",
                        "params":{"capabilities":{"callbacks":true}}
                    }),
                )
                .await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 4 {
                        break;
                    }
                }
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":5,"method":"hooks.subscribe",
                        "params":{"event":"tool/before","callbacks":["handle"]}
                    }),
                )
                .await;
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 5 {
                        assert!(msg.get("error").is_none(), "{msg}");
                        break;
                    }
                }

                // Revoking the capability after registration cannot turn the policy callback into
                // `nil`/abstain; the listener must refuse the protected operation.
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc":"2.0","id":6,"method":"initialize",
                        "params":{"capabilities":{"callbacks":false}}
                    }),
                )
                .await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 6 {
                        break;
                    }
                }
                let lua = host.lua();
                let call = mare_shared::lua::json_to_lua(
                    lua,
                    &json!({"id":"c1","name":"bash","arguments":{"command":"true"}}),
                )
                .unwrap();
                let info = mare_shared::lua::json_to_lua(lua, &json!({"side_effect":"write"})).unwrap();
                let verdict = mare_shared::lua::json_to_lua(lua, &json!({"reason":"must be refused"})).unwrap();
                let vote =
                    host.kernel.policy("tool/before", MultiValue::from_vec(vec![call, info, verdict])).await.unwrap();
                assert_eq!(vote.get::<String>("decision").unwrap(), "deny", "{vote:?}");
                assert!(vote.get::<String>("reason").unwrap().contains("callback.call"), "{vote:?}");

                drop(cw);
                server_task.abort();
                let _ = server_task.await;
                host.shutdown().await;
            })
            .await;
    }

    struct FlushFails;
    impl AsyncWrite for FlushFails {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct Stalled;
    impl AsyncWrite for Stalled {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn output_budget_covers_the_line_being_written() {
        let budget = Arc::new(tokio::sync::Semaphore::new(9));
        let (tx, rx) = mpsc::channel(1);
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        tx.send(OutLine {
            text: "response".into(),
            _budget: budget.clone().acquire_many_owned(9).await.unwrap(),
            _slot: slots.acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        let writer = tokio::spawn(write_output(Stalled, rx));
        tokio::task::yield_now().await;
        assert_eq!(budget.available_permits(), 0);
        writer.abort();
        let _ = writer.await;
        assert_eq!(budget.available_permits(), 9);
    }

    #[tokio::test]
    async fn output_writer_reports_a_flush_failure() {
        let (tx, rx) = mpsc::channel(1);
        let budget = Arc::new(tokio::sync::Semaphore::new(32));
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        tx.send(OutLine {
            text: "response".into(),
            _budget: budget.acquire_many_owned(9).await.unwrap(),
            _slot: slots.acquire_owned().await.unwrap(),
        })
        .await
        .unwrap();
        let err = write_output(FlushFails, rx).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn uninitialized_requests_and_failed_initialize_are_rejected_until_valid_handshake() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                    load_init: false,
                    project_trusted: false,
                    args: json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let h = host.clone();
                let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);
                let mut next_id = 1u64;
                let mut call = |method: &str, params: J| {
                    let id = next_id;
                    next_id += 1;
                    (id, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                };
                async fn read_reply(cr: &mut (impl AsyncBufReadExt + Unpin), id: u64) -> J {
                    loop {
                        let msg = rpc_read(cr).await;
                        if msg["id"] == id {
                            return msg;
                        }
                    }
                }

                for (method, params) in [
                    ("prompt", json!({"text":"hi"})),
                    ("options.get", json!({})),
                    ("options.set", json!({"values":{"effort":"low"}})),
                    ("tools.register", json!({"tools":[]})),
                    ("hooks.subscribe", json!({"event":"status/changed","callbacks":["handle"]})),
                    ("models.list", json!({})),
                    ("commands.run", json!({"line":"/help"})),
                    ("state.get", json!({})),
                    ("status.get", json!({})),
                ] {
                    let (id, req) = call(method, params);
                    rpc_send(&mut cw, req).await;
                    let msg = read_reply(&mut cr, id).await;
                    assert_eq!(msg["error"]["code"], codes::INVALID_REQUEST, "{method}: {msg}");
                }

                // Unknown methods still report METHOD_NOT_FOUND before initialize.
                let (id, req) = call("no/such", json!({}));
                rpc_send(&mut cw, req).await;
                let msg = read_reply(&mut cr, id).await;
                assert_eq!(msg["error"]["code"], codes::METHOD_NOT_FOUND, "{msg}");

                for bad_version in ["1.7", "2", "2.invalid", "2.0.1", "", " 2.0"] {
                    let (id, req) = call("initialize", json!({"protocolVersion": bad_version}));
                    rpc_send(&mut cw, req).await;
                    let msg = read_reply(&mut cr, id).await;
                    assert_eq!(msg["error"]["data"]["code"], "unsupported_version", "{bad_version}: {msg}");

                    // Connection stays uninitialized after a rejected initialize.
                    let (id, req) = call("options.get", json!({}));
                    rpc_send(&mut cw, req).await;
                    let msg = read_reply(&mut cr, id).await;
                    assert_eq!(msg["error"]["code"], codes::INVALID_REQUEST, "after {bad_version}: {msg}");
                }

                // A valid 2.0 handshake succeeds and unlocks business methods.
                let (id, req) = call("initialize", json!({"protocolVersion": "2.0"}));
                rpc_send(&mut cw, req).await;
                let msg = read_reply(&mut cr, id).await;
                assert!(msg.get("result").is_some(), "{msg}");

                let (id, req) = call("options.get", json!({}));
                rpc_send(&mut cw, req).await;
                let msg = read_reply(&mut cr, id).await;
                assert!(msg.get("result").is_some(), "{msg}");

                let (id, req) = call("models.list", json!({}));
                rpc_send(&mut cw, req).await;
                let msg = read_reply(&mut cr, id).await;
                assert!(msg.get("result").is_some(), "{msg}");

                // Clean shutdown works and terminates the connection loop.
                let (id, req) = call("shutdown", json!({}));
                rpc_send(&mut cw, req).await;
                let msg = read_reply(&mut cr, id).await;
                assert_eq!(msg["result"]["ok"], true, "{msg}");
                server_task.await.unwrap();
                host.shutdown().await;
            })
            .await;
    }

    static TEST_INPUT_EOF_NOTIFY: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>> = std::sync::Mutex::new(None);

    pub(super) fn notify_test_input_eof() {
        if let Some(n) = TEST_INPUT_EOF_NOTIFY.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            n.notify_waiters();
        }
    }

    #[tokio::test]
    async fn rpc_stdin_eof_cancels_pre_start_request_before_prompt_runs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let entered_pre_start = Arc::new(tokio::sync::Notify::new());
                let release_pre_start = Arc::new(tokio::sync::Notify::new());
                let prompt_started = Arc::new(AtomicBool::new(false));
                {
                    let lua = host.lua();
                    let ctx = host.kernel.host_ctx().unwrap();
                    let owner = host.kernel.host_owner().unwrap();

                    let abort_turn_fn = lua.create_function(|_, _: mlua::MultiValue| Ok(true)).unwrap();
                    host.kernel
                        .host_on(&ctx, owner, "frontend/abort-turn", abort_turn_fn, mare_kernel::HostOn::default())
                        .unwrap();

                    let started = prompt_started.clone();
                    let prompt_fn = lua
                        .create_function(move |lua, _: mlua::MultiValue| {
                            started.store(true, Ordering::SeqCst);
                            mare_shared::lua::json_to_lua(lua, &json!({ "text": "unexpected" }))
                        })
                        .unwrap();
                    // a bail: answers before the agent's own frontend/prompt handler
                    host.kernel
                        .host_on(&ctx, owner, "frontend/prompt", prompt_fn, mare_kernel::HostOn { prepend: true })
                        .unwrap();
                }

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let h = host.clone();
                let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 1 {
                        break;
                    }
                }

                // Pause inside `resume_error(host)` (`session.info`), a pre-start async
                // boundary in `methods::PROMPT` before `frontend/prompt` or any turn ID exists.
                {
                    let lua = host.lua();
                    let entered = entered_pre_start.clone();
                    let release = release_pre_start.clone();
                    let info_fn = lua
                        .create_async_function(move |lua, _: mlua::MultiValue| {
                            let entered = entered.clone();
                            let release = release.clone();
                            async move {
                                entered.notify_one();
                                release.notified().await;
                                lua.create_table()
                            }
                        })
                        .unwrap();
                    if let Some(session_tbl) = host.service_table("session") {
                        session_tbl.set("info", info_fn).unwrap();
                    } else {
                        lua.globals().set("rpc_test_session_info", info_fn).unwrap();
                        let source = mare_kernel::PluginSource {
                            name_hint: "rpc-test-session".into(),
                            origin: mare_kernel::Origin::Builtin,
                            path: None,
                            code: Some(
                                br#"
                                return { name = "rpc-test-session", provide = { "session" },
                                    apply = function(ctx)
                                        local Session = require("cordis").class("RpcTestSession", mare.Service)
                                        function Session:constructor(c)
                                            Session.super.constructor(self, c, "session")
                                        end
                                        function Session:info(...) return rpc_test_session_info(...) end
                                        for _, name in ipairs({
                                            "record", "records", "set_sandbox_mode", "available", "switching",
                                            "child", "children", "short_id", "open_transcript", "entries",
                                            "path_to", "leaf", "entry_id", "id_of", "file_changes", "load",
                                            "create", "close", "get", "list_items", "add_record", "list_records",
                                            "set_leaf", "set_name", "update", "label_item", "archive",
                                            "unarchive", "delete", "rewind", "rewind_conversation", "fork",
                                            "list", "commit", "append_compaction", "append_prune", "transition",
                                            "search", "search_items", "get_item", "trace", "trace_item",
                                            "persist_message", "record_tool_state", "record_request",
                                            "record_request_end", "record_request_aborted",
                                            "baseline_cut",
                                        }) do
                                            Session[name] = function() end
                                        end
                                        ctx:plugin(Session)
                                    end }
                            "#,
                            ),
                        };
                        let def = host.kernel.load_def(&source).unwrap();
                        let (replaced, refused) = host.kernel.merge_defs(vec![def]);
                        assert!(replaced.is_empty() && refused.is_empty());
                        host.kernel.start().await.unwrap();
                        assert!(host.service_table("session").is_some());
                    }
                }
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"hello","wait":false}}),
                )
                .await;
                loop {
                    tokio::select! {
                        _ = entered_pre_start.notified() => break,
                        msg = rpc_read(&mut cr) => {
                            if msg["method"] == "event" {
                                continue;
                            }
                            panic!("prompt returned early instead of entering pre-start: {msg}");
                        }
                    }
                }

                // Close stdin (EOF) while the prompt request is still in its pre-start phase, and
                // wait for the server to observe stdin EOF before releasing the paused future.
                struct ClearEofHook;
                impl Drop for ClearEofHook {
                    fn drop(&mut self) {
                        *TEST_INPUT_EOF_NOTIFY.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                }
                let eof_observed = Arc::new(tokio::sync::Notify::new());
                *TEST_INPUT_EOF_NOTIFY.lock().unwrap_or_else(|e| e.into_inner()) = Some(eof_observed.clone());
                let _clear_eof_hook = ClearEofHook;
                let mut eof_notified = std::pin::pin!(eof_observed.notified());
                eof_notified.as_mut().enable();
                cw.shutdown().await.unwrap();
                drop(cw);
                tokio::time::timeout(Duration::from_secs(5), eof_notified)
                    .await
                    .expect("server must observe stdin EOF before releasing pre-start barrier");
                release_pre_start.notify_one();

                tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
                assert!(!prompt_started.load(Ordering::SeqCst), "pre-start prompt ran after stdin EOF");
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_shutdown_delivers_prior_events_and_response_before_closing() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let h = host.clone();
                let server_task = tokio::task::spawn_local(serve(h, sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                loop {
                    if rpc_read(&mut cr).await["id"] == 1 {
                        break;
                    }
                }

                // Queue a burst of events that flush_events() must drain before shutdown replies.
                let total_notices = 25usize;
                for i in 0..total_notices {
                    let payload = mare_shared::lua::json_to_lua(
                        host.lua(),
                        &json!({ "level": "info", "text": format!("notice-{i}") }),
                    )
                    .unwrap();
                    let _ = host.kernel.emit("agent/notice", mlua::MultiValue::from_vec(vec![payload])).await;
                }

                // Send shutdown; flush_events() must drain all prior notices before replying.
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}})).await;
                cw.flush().await.unwrap();

                let mut notices = Vec::new();
                let mut replies = Vec::new();
                let mut line = String::new();
                loop {
                    line.clear();
                    let n =
                        tokio::time::timeout(Duration::from_secs(5), cr.read_line(&mut line)).await.unwrap().unwrap();
                    if n == 0 {
                        break;
                    }
                    let msg: J = serde_json::from_str(&line).unwrap();
                    if msg.get("method").and_then(J::as_str) == Some("event") && msg["params"]["type"] == "agent/notice"
                    {
                        assert!(replies.is_empty(), "notice arrived after shutdown reply: {msg}");
                        notices.push(msg["params"]["data"]["text"].as_str().unwrap().to_string());
                    } else if msg.get("id").and_then(J::as_i64) == Some(2) {
                        assert_eq!(msg["result"]["ok"], true, "{msg}");
                        replies.push(2);
                    }
                }

                assert_eq!(notices.len(), total_notices);
                assert_eq!(replies, vec![2]);
                tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            })
            .await;
    }

    pub(in crate::rpc) async fn rpc_read_reply_with_pre(
        cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        id: u64,
    ) -> (J, Vec<J>) {
        let mut pre = Vec::new();
        loop {
            let msg = rpc_read(cr).await;
            if msg.get("id").and_then(J::as_u64) == Some(id) {
                return (msg, pre);
            }
            pre.push(msg);
        }
    }

    async fn rpc_read_reply(cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>, id: i64) -> J {
        rpc_read_reply_with_pre(cr, id as u64).await.0
    }

    async fn rpc_read_framed<R: tokio::io::AsyncBufRead + Unpin>(lines: &mut tokio::io::Lines<R>) -> J {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("RPC frame timed out")
            .expect("RPC frame read failed")
            .expect("RPC stream closed before reply");
        serde_json::from_str(&line).unwrap()
    }

    async fn rpc_read_framed_reply<R: tokio::io::AsyncBufRead + Unpin>(lines: &mut tokio::io::Lines<R>, id: i64) -> J {
        loop {
            let msg = rpc_read_framed(lines).await;
            if msg.get("id").and_then(J::as_i64) == Some(id) {
                return msg;
            }
        }
    }

    #[tokio::test]
    async fn rpc_reconnect_retains_prompt_request_cache_for_session() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let tmp = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "peer": { "allow": ["prompt", "session.create"] },
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                // First connection submits a prompt with requestId, then disconnects.
                let (client1, server1) = tokio::io::duplex(65536);
                let (sr1, sw1) = tokio::io::split(server1);
                let task1 = tokio::task::spawn_local(serve(host.clone(), sr1, sw1, false, std::future::pending()));
                let (cr1, mut cw1) = tokio::io::split(client1);
                let mut cr1 = BufReader::new(cr1);

                rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init1 = rpc_read_reply(&mut cr1, 1).await;
                assert!(init1.get("result").is_some(), "{init1}");

                rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})).await;
                let info1 = rpc_read_reply(&mut cr1, 2).await;
                let sid = info1["result"]["session_id"].as_str().unwrap().to_string();

                rpc_send(
                    &mut cw1,
                    json!({"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"hello-reconnect","wait":true,"requestId":"r-reconn"}}),
                )
                .await;
                let first = rpc_read_reply(&mut cr1, 3).await;
                let turn_id = first["result"]["turnId"].clone();
                assert!(turn_id.is_string(), "{first}");
                assert_ne!(first["result"]["duplicate"], true, "{first}");

                drop(cw1);
                drop(cr1);
                tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();

                assert!(
                    host.prompt_receipts.get(&sid, "r-reconn").is_some(),
                    "disconnect must not clear prompt request cache"
                );

                // Second connection retries the same requestId: must be idempotent without re-running.
                let (client2, server2) = tokio::io::duplex(65536);
                let (sr2, sw2) = tokio::io::split(server2);
                let task2 = tokio::task::spawn_local(serve(host.clone(), sr2, sw2, false, std::future::pending()));
                let (cr2, mut cw2) = tokio::io::split(client2);
                let mut cr2 = BufReader::new(cr2);

                rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init2 = rpc_read_reply(&mut cr2, 1).await;
                assert!(init2.get("result").is_some(), "{init2}");

                rpc_send(
                    &mut cw2,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"hello-reconnect","wait":true,"requestId":"r-reconn"}}),
                )
                .await;
                let replay = rpc_read_reply(&mut cr2, 2).await;
                assert_eq!(replay["result"]["turnId"], turn_id, "{replay}");
                assert_eq!(replay["result"]["duplicate"], true, "{replay}");

                rpc_send(
                    &mut cw2,
                    json!({"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"different-payload","wait":true,"requestId":"r-reconn"}}),
                )
                .await;
                let conflict = rpc_read_reply(&mut cr2, 3).await;
                assert_eq!(conflict["error"]["data"]["code"], "request_id_conflict", "{conflict}");

                drop(cw2);
                drop(cr2);
                tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();

                // Primary connection shutdown/drop must also not clear the cache.
                let (client3, server3) = tokio::io::duplex(65536);
                let (sr3, sw3) = tokio::io::split(server3);
                let task3 = tokio::task::spawn_local(serve(host.clone(), sr3, sw3, true, std::future::pending()));
                let (cr3, mut cw3) = tokio::io::split(client3);
                let mut cr3 = BufReader::new(cr3);

                rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _ = rpc_read_reply(&mut cr3, 1).await;
                rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}})).await;
                cw3.flush().await.unwrap();
                drop(cw3);
                drop(cr3);
                tokio::time::timeout(Duration::from_secs(5), task3).await.unwrap().unwrap();

                assert!(
                    host.prompt_receipts.get(&sid, "r-reconn").is_some(),
                    "primary connection close must not clear prompt request cache"
                );
                host.prompt_receipts.remove_session(&sid);
            })
            .await;
    }

    #[tokio::test]
    async fn prompt_receipts_are_isolated_per_host_instance() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let make_host = |dir: std::path::PathBuf| async move {
                    Host::new(mare_host::HostOptions {
                        cwd: dir,
                        mode: mare_plugin::Mode::Print,
                        config: json!({
                            "model": "faux/echo",
                            "plugins": { "permissions": { "enabled": false } }
                        }),
                        load_init: false,
                        project_trusted: false,
                        args: json!({ "no_session": true }),
                        no_user_plugins: true,
                    })
                    .await
                    .unwrap()
                };
                let d1 = tempfile::tempdir().unwrap();
                let d2 = tempfile::tempdir().unwrap();
                let h1 = make_host(d1.path().to_owned()).await;
                let h2 = make_host(d2.path().to_owned()).await;

                let (c1, s1) = tokio::io::duplex(65536);
                let (sr1, sw1) = tokio::io::split(s1);
                let t1 = tokio::task::spawn_local(serve(h1.clone(), sr1, sw1, true, std::future::pending()));
                let (cr1, mut cw1) = tokio::io::split(c1);
                let mut cr1 = BufReader::new(cr1);

                let (c2, s2) = tokio::io::duplex(65536);
                let (sr2, sw2) = tokio::io::split(s2);
                let t2 = tokio::task::spawn_local(serve(h2.clone(), sr2, sw2, true, std::future::pending()));
                let (cr2, mut cw2) = tokio::io::split(c2);
                let mut cr2 = BufReader::new(cr2);

                rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init1 = rpc_read_reply(&mut cr1, 1).await;
                let sid1 = init1["result"]["session_id"].as_str().unwrap_or_default().to_string();
                rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init2 = rpc_read_reply(&mut cr2, 1).await;
                let sid2 = init2["result"]["session_id"].as_str().unwrap_or_default().to_string();
                assert!(!sid1.is_empty() && !sid2.is_empty());

                rpc_send(
                    &mut cw1,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"host-one","wait":true,"requestId":"shared-rid"}}),
                )
                .await;
                let r1 = rpc_read_reply(&mut cr1, 2).await;
                assert!(r1["error"].is_null(), "h1 prompt failed: {r1}");
                assert!(h1.prompt_receipts.get(&sid1, "shared-rid").is_some());
                assert!(
                    h2.prompt_receipts.get(&sid1, "shared-rid").is_none(),
                    "h1 prompt receipt for sid1={sid1:?} must not appear in h2"
                );

                // h2 runs its own prompt with the same requestId without colliding with h1's receipts.
                rpc_send(
                    &mut cw2,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"host-two-different","wait":true,"requestId":"shared-rid"}}),
                )
                .await;
                let r2 = rpc_read_reply(&mut cr2, 2).await;
                assert!(
                    r2["error"].is_null() && r2["result"]["duplicate"].is_null(),
                    "h2 prompt receipts must be isolated from h1: {r2}"
                );
                assert!(h2.prompt_receipts.get(&sid2, "shared-rid").is_some());
                assert!(h1.prompt_receipts.get(&sid2, "shared-rid").is_none());

                drop(cw1);
                drop(cw2);
                t1.abort();
                t2.abort();
                let _ = t1.await;
                let _ = t2.await;
                h1.shutdown().await;
                h2.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn prompt_receipts_scope_and_idempotency_across_session_new_in_single_host() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let (c, s) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(s);
                let task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(c);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init = rpc_read_reply(&mut cr, 1).await;
                let sid_a = init["result"]["session_id"].as_str().unwrap_or_default().to_string();
                assert!(!sid_a.is_empty());

                // First prompt records receipt under sid_a; exact duplicate returns cached duplicate.
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"first-body","wait":true,"requestId":"r-dup"}}),
                )
                .await;
                let p1 = rpc_read_reply(&mut cr, 2).await;
                assert!(p1["error"].is_null() && p1["result"]["duplicate"].is_null(), "{p1}");

                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"first-body","wait":true,"requestId":"r-dup"}}),
                )
                .await;
                let dup = rpc_read_reply(&mut cr, 3).await;
                assert_eq!(dup["result"]["duplicate"], true, "same session + same payload must deduplicate: {dup}");

                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":4,"method":"prompt","params":{"text":"mutated-body","wait":true,"requestId":"r-dup"}}),
                )
                .await;
                let conflict = rpc_read_reply(&mut cr, 4).await;
                assert!(
                    !conflict["error"].is_null(),
                    "same requestId with different payload must fail cleanly: {conflict}"
                );

                // Starting a new session on the same Host yields a fresh session scope so r-dup is free.
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"session.create","params":{}})).await;
                let sn = rpc_read_reply(&mut cr, 5).await;
                assert!(sn["error"].is_null(), "session.create failed: {sn}");
                let sid_b = sn["result"]["session_id"].as_str().unwrap_or_default().to_string();
                assert!(!sid_b.is_empty() && sid_b != sid_a, "expected distinct session id, got {sid_b} vs {sid_a}");

                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":6,"method":"prompt","params":{"text":"second-body","wait":true,"requestId":"r-dup"}}),
                )
                .await;
                let p2 = rpc_read_reply(&mut cr, 6).await;
                assert!(
                    p2["error"].is_null() && p2["result"]["duplicate"].is_null(),
                    "new session on same Host must isolate prompt receipts from previous session: {p2}"
                );
                assert!(host.prompt_receipts.get(&sid_a, "r-dup").is_some());
                assert!(host.prompt_receipts.get(&sid_b, "r-dup").is_some());

                drop(cw);
                task.abort();
                let _ = task.await;
                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_connection_close_cancels_and_waits_for_inflight_requests() {
        use std::sync::atomic::{AtomicBool, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let entered = Arc::new(tokio::sync::Notify::new());
                let release_cleanup = Arc::new(tokio::sync::Notify::new());
                let cleanup_done = Arc::new(AtomicBool::new(false));
                {
                    let lua = host.lua();
                    let ctx = host.kernel.host_ctx().unwrap();
                    let owner = host.kernel.host_owner().unwrap();
                    let entered_c = entered.clone();
                    let release_c = release_cleanup.clone();
                    let done_c = cleanup_done.clone();
                    let on_new = lua
                        .create_async_function(move |_, _: mlua::MultiValue| {
                            let entered = entered_c.clone();
                            let release = release_c.clone();
                            let done = done_c.clone();
                            async move {
                                entered.notify_one();
                                release.notified().await;
                                done.store(true, Ordering::SeqCst);
                                Ok(())
                            }
                        })
                        .unwrap();
                    host.kernel.host_on(&ctx, owner, "session/new", on_new, mare_kernel::HostOn::default()).unwrap();
                }

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let mut server_task =
                    tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _ = rpc_read_reply(&mut cr, 1).await;

                // Start a committed `session.create` so the request task stays in flight until `on_new` finishes.
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})).await;
                entered.notified().await;

                // Close the connection while the request is in flight.
                drop(cw);
                drop(cr);
                tokio::task::yield_now().await;
                assert!(!server_task.is_finished(), "serve must wait for in-flight request to finish");

                // Release the handler and verify `serve` completes only after cleanup_done is true.
                release_cleanup.notify_one();
                tokio::time::timeout(Duration::from_secs(5), &mut server_task).await.unwrap().unwrap();
                assert!(cleanup_done.load(Ordering::SeqCst), "serve must wait for in-flight request cleanup");
                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_session_scoped_request_observes_session_cancellation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let entered = Arc::new(tokio::sync::Notify::new());
                {
                    let lua = host.lua();
                    let ctx = host.kernel.host_ctx().unwrap();
                    let owner = host.kernel.host_owner().unwrap();
                    let abort_turn = lua.create_function(|_, _: mlua::MultiValue| Ok(true)).unwrap();
                    host.kernel
                        .host_on(&ctx, owner, "frontend/abort-turn", abort_turn, mare_kernel::HostOn::default())
                        .unwrap();
                }

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _ = rpc_read_reply(&mut cr, 1).await;

                {
                    let lua = host.lua();
                    let session_tbl = host.service_table("session").unwrap();
                    let orig_info: mlua::Function = session_tbl.get("info").unwrap();
                    let entered_c = entered.clone();
                    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let info_fn = lua
                        .create_async_function(move |_, args: mlua::MultiValue| {
                            let orig = orig_info.clone();
                            let entered = entered_c.clone();
                            let paused = paused.clone();
                            async move {
                                if !paused.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                    entered.notify_one();
                                    std::future::pending::<()>().await;
                                }
                                orig.call_async::<mlua::MultiValue>(args).await
                            }
                        })
                        .unwrap();
                    session_tbl.set("info", info_fn).unwrap();
                }

                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"hello","wait":false}}),
                )
                .await;
                entered.notified().await;

                // Rotate session cancel (as on session switch/close).
                host.rotate_session_cancel();
                let reply = rpc_read_reply(&mut cr, 2).await;
                assert_eq!(reply["error"]["code"], codes::CANCELLED, "{reply}");
                assert_eq!(reply["error"]["data"]["code"], "cancelled", "{reply}");
                assert_eq!(reply["error"]["message"], "connection closed", "{reply}");

                drop(cw);
                drop(cr);
                tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_post_commit_session_switch_completion_continues_after_caller_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let before_id = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string();

                let switch_complete = Arc::new(AtomicBool::new(false));
                let switch_complete_notify = Arc::new(tokio::sync::Notify::new());
                let hold_completion_entered = Arc::new(tokio::sync::Notify::new());
                let release_completion = Arc::new(tokio::sync::Notify::new());
                {
                    let lua = host.lua();
                    let ctx = host.kernel.host_ctx().unwrap();
                    let owner = host.kernel.host_owner().unwrap();

                    // Hook `session/new` (emitted inside `finish_switch` on `st.ctx` AFTER commit)
                    // so we can cancel the RPC caller while post-commit completion is in progress.
                    let entered = hold_completion_entered.clone();
                    let release = release_completion.clone();
                    let on_new = lua
                        .create_async_function(move |_, _: mlua::MultiValue| {
                            let entered = entered.clone();
                            let release = release.clone();
                            async move {
                                entered.notify_one();
                                release.notified().await;
                                Ok(())
                            }
                        })
                        .unwrap();
                    host.kernel.host_on(&ctx, owner, "session/new", on_new, mare_kernel::HostOn::default()).unwrap();

                    let done = switch_complete.clone();
                    let done_notify = switch_complete_notify.clone();
                    let on_complete = lua
                        .create_function(move |_, _: mlua::MultiValue| {
                            done.store(true, Ordering::SeqCst);
                            done_notify.notify_waiters();
                            Ok(())
                        })
                        .unwrap();
                    host.kernel
                        .host_on(&ctx, owner, "session/switch-complete", on_complete, mare_kernel::HostOn::default())
                        .unwrap();
                }

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _ = rpc_read_reply(&mut cr, 1).await;

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})).await;
                // Wait until `session.create` has committed and entered post-commit completion on `st.ctx`.
                hold_completion_entered.notified().await;

                // Cancel the RPC caller's request while post-commit completion is running: the
                // operation has started, so it runs to its end and the reply reports it (M8-CG #1:
                // a `cancelled` reply here told the client nothing happened while the session had
                // switched, and the connection kept tracking the old session).
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":2}})).await;
                // the cancellation is delivered before the operation may continue
                tokio::task::yield_now().await;
                release_completion.notify_one();
                let reply = rpc_read_reply(&mut cr, 2).await;
                tokio::time::timeout(Duration::from_secs(5), switch_complete_notify.notified()).await.ok();
                assert!(switch_complete.load(Ordering::SeqCst), "post-commit completion must finish");

                let after_id = super::super::call_service(&host, "session", "info", vec![]).await.unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string();
                assert_ne!(after_id, before_id, "committed session switch must not roll back");
                assert!(reply.get("error").is_none(), "a started switch answers with its result: {reply}");
                assert_eq!(reply["result"]["session_id"], after_id, "the reply names the session now active: {reply}");

                drop(cw);
                drop(cr);
                tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
                host.shutdown().await;
            })
            .await;
    }

    std::thread_local! {
        static DISCONNECT_NOTIFY: std::cell::RefCell<Option<Arc<tokio::sync::Notify>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn notify_disconnect_observed() {
        DISCONNECT_NOTIFY.with(|cell| {
            if let Some(n) = cell.borrow().as_ref() {
                n.notify_one();
            }
        });
    }

    fn arm_disconnect_notify() -> Arc<tokio::sync::Notify> {
        let n = Arc::new(tokio::sync::Notify::new());
        DISCONNECT_NOTIFY.with(|cell| {
            *cell.borrow_mut() = Some(n.clone());
        });
        n
    }

    struct GatedHost {
        _dir: tempfile::TempDir,
        host: Arc<Host>,
        turn_entered: Arc<tokio::sync::Notify>,
        turn_release: Arc<tokio::sync::Notify>,
        pre_commit_entered: Arc<tokio::sync::Notify>,
        pre_commit_release: Arc<tokio::sync::Notify>,
        pub_entered: Arc<tokio::sync::Notify>,
        pub_release: Arc<tokio::sync::Notify>,
        pub_called: Arc<std::sync::atomic::AtomicBool>,
        pub_done: Arc<std::sync::atomic::AtomicBool>,
        pub_snapshot: Arc<std::sync::Mutex<Option<J>>>,
    }

    async fn setup_gated_host(block_pre: bool, block_publication: bool) -> GatedHost {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(mare_host::HostOptions {
            cwd: dir.path().to_owned(),
            mode: mare_plugin::Mode::Print,
            config: json!({
                "model": "faux/echo",
                "plugins": { "permissions": { "enabled": false } },
                "peer": { "allow": ["steer", "follow_up", "prompt"] }
            }),
            load_init: false,
            project_trusted: false,
            args: json!({}),
            no_user_plugins: true,
        })
        .await
        .unwrap();

        let turn_entered = Arc::new(tokio::sync::Notify::new());
        let turn_release = Arc::new(tokio::sync::Notify::new());
        let pre_commit_entered = Arc::new(tokio::sync::Notify::new());
        let pre_commit_release = Arc::new(tokio::sync::Notify::new());
        let pub_entered = Arc::new(tokio::sync::Notify::new());
        let pub_release = Arc::new(tokio::sync::Notify::new());
        let pub_called = Arc::new(AtomicBool::new(false));
        let pub_done = Arc::new(AtomicBool::new(false));
        let pub_snapshot = Arc::new(std::sync::Mutex::new(None));

        {
            let lua = host.lua();
            let ctx = host.kernel.host_ctx().unwrap();
            let owner = host.kernel.host_owner().unwrap();

            // Hold a real running turn (`A.busy == true`) at `agent/start` once.
            let te = turn_entered.clone();
            let tr = turn_release.clone();
            let gated = Arc::new(AtomicBool::new(false));
            let turn_gate = lua
                .create_async_function(move |_, _: mlua::MultiValue| {
                    let te = te.clone();
                    let tr = tr.clone();
                    let gated = gated.clone();
                    async move {
                        if !gated.swap(true, Ordering::SeqCst) {
                            te.notify_one();
                            tr.notified().await;
                        }
                        Ok(())
                    }
                })
                .unwrap();
            host.kernel.host_on(&ctx, owner, "agent/start", turn_gate, mare_kernel::HostOn::default()).unwrap();

            let entered_c = pre_commit_entered.clone();
            let release_c = pre_commit_release.clone();
            let commit_gate = lua
                .create_async_function(move |lua, _: mlua::MultiValue| {
                    let entered = entered_c.clone();
                    let release = release_c.clone();
                    async move {
                        if block_pre {
                            entered.notify_one();
                            release.notified().await;
                        }
                        mare_shared::lua::json_to_lua(&lua, &json!({ "decision": "allow" }))
                    }
                })
                .unwrap();
            host.kernel
                .host_voter(
                    &ctx,
                    owner,
                    "session/commit-ready",
                    commit_gate,
                    mare_kernel::HostVoter { timeout: Some(std::time::Duration::ZERO), ..Default::default() },
                )
                .unwrap();

            let pe = pub_entered.clone();
            let pr = pub_release.clone();
            let pc = pub_called.clone();
            let pd = pub_done.clone();
            let ps = pub_snapshot.clone();
            let pub_gated = Arc::new(AtomicBool::new(false));
            let on_queue = lua
                .create_async_function(move |lua, mut args: mlua::MultiValue| {
                    let pe = pe.clone();
                    let pr = pr.clone();
                    let pc = pc.clone();
                    let pd = pd.clone();
                    let ps = ps.clone();
                    let pub_gated = pub_gated.clone();
                    let val = args.pop_front().unwrap_or(mlua::Value::Nil);
                    let snap = mare_shared::lua::lua_to_json(&lua, val).ok();
                    async move {
                        pc.store(true, Ordering::SeqCst);
                        *ps.lock().unwrap() = snap;
                        if block_publication && !pub_gated.swap(true, Ordering::SeqCst) {
                            pe.notify_one();
                            pr.notified().await;
                            pd.store(true, Ordering::SeqCst);
                        }
                        Ok(())
                    }
                })
                .unwrap();
            host.kernel.host_on(&ctx, owner, "agent/queue", on_queue, mare_kernel::HostOn::default()).unwrap();
        }

        GatedHost {
            _dir: dir,
            host,
            turn_entered,
            turn_release,
            pre_commit_entered,
            pre_commit_release,
            pub_entered,
            pub_release,
            pub_called,
            pub_done,
            pub_snapshot,
        }
    }

    async fn start_busy_turn(g: &GatedHost) -> tokio::task::JoinHandle<anyhow::Result<J>> {
        let h = g.host.clone();
        let task = tokio::task::spawn_local(async move { h.prompt("initial-turn", json!({})).await });
        tokio::time::timeout(Duration::from_secs(5), g.turn_entered.notified())
            .await
            .expect("initial turn did not reach agent/start");
        assert!(g.host.is_busy().await, "real turn must set A.busy = true");
        task
    }

    // Match the RPC test client's hang guard in tests/common/rpc.rs.
    const RPC_TURN_TIMEOUT: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn rpc_cancel_stops_pre_commit_steer_follow_up_and_busy_prompt_and_completes_post_commit() {
        use std::sync::atomic::Ordering;
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let g = setup_gated_host(true, false).await;
                let turn_task = start_busy_turn(&g).await;

                // 1a. Pre-commit cancellation via $/cancelRequest on `steer`, `follow_up`, and busy `prompt`.
                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let mut server_task =
                    tokio::task::spawn_local(serve(g.host.clone(), sr, sw, false, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _ = rpc_read_reply(&mut cr, 1).await;
                // `Lines::next_line` keeps a partial frame if the commit barrier wins `select!`.
                let mut cr = cr.lines();

                for (req_id, method, params) in [
                    (2, methods::STEER, json!({ "text": "cancelled-steer" })),
                    (3, methods::FOLLOW_UP, json!({ "text": "cancelled-follow" })),
                    (4, methods::PROMPT, json!({ "text": "cancelled-busy-prompt" })),
                ] {
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":req_id,"method":method,"params":params})).await;
                    tokio::select! {
                        res = tokio::time::timeout(Duration::from_secs(5), g.pre_commit_entered.notified()) => {
                            res.unwrap_or_else(|_| panic!("pre-commit barrier timed out for {method} ($/cancelRequest)"));
                        }
                        reply = rpc_read_framed_reply(&mut cr, req_id) => {
                            panic!("unexpected early reply before pre-commit barrier for {method}: {reply}");
                        }
                    }

                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":req_id}})).await;
                    // Requests on this connection are read in order, so this reply proves the
                    // preceding cancellation notification was processed before the gate opens.
                    let barrier_id = req_id + 100;
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":barrier_id,"method":methods::PEER_INFO,"params":{}})).await;
                    let mut early_reply = None;
                    loop {
                        let msg = rpc_read_framed(&mut cr).await;
                        if msg.get("id").and_then(J::as_i64) == Some(req_id) {
                            assert!(early_reply.replace(msg).is_none(), "duplicate reply for {method}");
                        } else if msg.get("id").and_then(J::as_i64) == Some(barrier_id) {
                            assert!(msg.get("result").is_some(), "peer.info barrier failed: {msg}");
                            break;
                        }
                    }
                    g.pre_commit_release.notify_one();
                    let reply = match early_reply {
                        Some(reply) => reply,
                        None => rpc_read_framed_reply(&mut cr, req_id).await,
                    };
                    assert_eq!(
                        reply["error"]["code"],
                        codes::CANCELLED,
                        "expected cancel error for {method}: {reply}"
                    );

                    let state = g.host.state().await;
                    assert_eq!(
                        state["queued"].as_u64(),
                        Some(0),
                        "queue must stay empty after {method} cancel: {state}"
                    );
                }
                assert!(!g.pub_called.load(Ordering::SeqCst), "pre-commit cancel must never emit agent/queue");

                drop(cw);
                drop(cr);
                tokio::time::timeout(Duration::from_secs(5), &mut server_task).await.unwrap().unwrap();
                g.turn_release.notify_one();
                let _ = tokio::time::timeout(RPC_TURN_TIMEOUT, turn_task).await.unwrap().unwrap().unwrap();
                g.host.shutdown().await;

                // 1b. Pre-commit disconnect on `steer`, `follow_up`, and busy `prompt` must not enqueue or persist.
                for (method, expected_text, params) in [
                    (methods::STEER, "disconnected-steer", json!({ "text": "disconnected-steer" })),
                    (methods::FOLLOW_UP, "disconnected-follow", json!({ "text": "disconnected-follow" })),
                    (methods::PROMPT, "disconnected-busy-prompt", json!({ "text": "disconnected-busy-prompt" })),
                ] {
                    let g = setup_gated_host(true, false).await;
                    let turn_task = start_busy_turn(&g).await;
                    let (client, server) = tokio::io::duplex(65536);
                    let (sr, sw) = tokio::io::split(server);
                    let mut server_task =
                        tokio::task::spawn_local(serve(g.host.clone(), sr, sw, false, std::future::pending()));
                    let (cr, mut cw) = tokio::io::split(client);
                    let mut cr = BufReader::new(cr);

                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                    let _ = rpc_read_reply(&mut cr, 1).await;

                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":method,"params":params})).await;
                    tokio::select! {
                        res = tokio::time::timeout(Duration::from_secs(5), g.pre_commit_entered.notified()) => {
                            res.unwrap_or_else(|_| panic!("pre-commit barrier timed out for {method} (disconnect)"));
                        }
                        reply = rpc_read_reply(&mut cr, 2) => {
                            panic!("unexpected early reply before pre-commit disconnect barrier for {method}: {reply}");
                        }
                    }

                    let disconnect_observed = arm_disconnect_notify();
                    drop(cw);
                    drop(cr);
                    tokio::time::timeout(Duration::from_secs(5), disconnect_observed.notified())
                        .await
                        .unwrap_or_else(|_| panic!("server did not observe disconnect for {method}"));
                    g.pre_commit_release.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), &mut server_task).await.unwrap().unwrap();

                    assert!(
                        !g.pub_called.load(Ordering::SeqCst),
                        "queue publication must not run after {method} pre-commit disconnect"
                    );
                    let state = g.host.state().await;
                    assert_eq!(
                        state["queued"].as_u64(),
                        Some(0),
                        "actual queue must stay empty after {method} pre-commit disconnect: {state}"
                    );
                    if let Some(session_path) = state["session"].as_str()
                        && let Ok(persisted) = std::fs::read_to_string(session_path)
                    {
                        assert!(
                            !persisted.contains(expected_text),
                            "disconnected input {expected_text} must not be persisted in {session_path}"
                        );
                    }

                    g.turn_release.notify_one();
                    let _ = tokio::time::timeout(RPC_TURN_TIMEOUT, turn_task).await.unwrap().unwrap().unwrap();
                    g.host.shutdown().await;
                }

                // 2. Post-commit disconnect must still complete publication/finalization
                // for `steer`, `follow_up`, and busy `prompt`, hitting real `steer` vs `follow` queues.
                for (method, queue_key, expected_text, params) in [
                    (methods::STEER, "steer", "committed-steer", json!({ "text": "committed-steer" })),
                    (methods::FOLLOW_UP, "follow", "committed-follow", json!({ "text": "committed-follow" })),
                    (methods::PROMPT, "follow", "committed-busy-prompt", json!({ "text": "committed-busy-prompt" })),
                ] {
                    let g = setup_gated_host(false, true).await;
                    let turn_task = start_busy_turn(&g).await;
                    let (client, server) = tokio::io::duplex(65536);
                    let (sr, sw) = tokio::io::split(server);
                    let mut server_task =
                        tokio::task::spawn_local(serve(g.host.clone(), sr, sw, false, std::future::pending()));
                    let (cr, mut cw) = tokio::io::split(client);
                    let mut cr = BufReader::new(cr);

                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                    let _ = rpc_read_reply(&mut cr, 1).await;

                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":method,"params":params})).await;
                    tokio::time::timeout(Duration::from_secs(5), g.pub_entered.notified())
                        .await
                        .unwrap_or_else(|_| panic!("post-commit barrier timed out for {method}"));

                    let disconnect_observed = arm_disconnect_notify();
                    drop(cw);
                    drop(cr);
                    tokio::time::timeout(Duration::from_secs(5), disconnect_observed.notified())
                        .await
                        .unwrap_or_else(|_| panic!("server did not observe post-commit disconnect for {method}"));
                    assert!(!server_task.is_finished(), "serve must wait for post-commit finalization for {method}");

                    g.pub_release.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), &mut server_task).await.unwrap().unwrap();
                    assert!(g.pub_done.load(Ordering::SeqCst), "post-commit publication must complete for {method}");

                    let snap = g.pub_snapshot.lock().unwrap().clone().expect("agent/queue snapshot must be captured");
                    assert_eq!(
                        snap[queue_key][0]["text"].as_str(),
                        Some(expected_text),
                        "committed input must be in {queue_key} queue after {method} post-commit disconnect: {snap}"
                    );

                    g.turn_release.notify_one();
                    let turn_res = tokio::time::timeout(RPC_TURN_TIMEOUT, turn_task)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        turn_res["text"].as_str(),
                        Some(format!("echo: {expected_text}").as_str()),
                        "running turn must drain {queue_key} queue and produce result for {method}: {turn_res}"
                    );
                    g.host.shutdown().await;
                }
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_markdown_isolates_dual_connections_and_cancels_on_disconnect() {
        use mlua::ObjectLike;
        use std::sync::atomic::{AtomicBool, Ordering};
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let slow_entered = Arc::new(tokio::sync::Notify::new());
                let slow_cancelled = Arc::new(AtomicBool::new(false));
                let slow_done = Arc::new(tokio::sync::Notify::new());
                {
                    let lua = host.lua();
                    let ui = host.service_table("ui").unwrap();
                    let register: mlua::Function = ui.get("markdown_presenter").unwrap();
                    let entered_c = slow_entered.clone();
                    let cancelled_c = slow_cancelled.clone();
                    let done_c = slow_done.clone();
                    let render_slow = lua
                        .create_async_function(move |_, req: mlua::Table| {
                            let entered = entered_c.clone();
                            let cancelled = cancelled_c.clone();
                            let done = done_c.clone();
                            async move {
                                let source: String = req.get("source")?;
                                if source.contains("wait-disconnect") {
                                    let token: mlua::AnyUserData = req.get("cancel")?;
                                    entered.notify_one();
                                    let _ = token.call_async_method::<()>("wait", ()).await;
                                    cancelled.store(true, Ordering::SeqCst);
                                    done.notify_one();
                                }
                                let code_tbl = req.get::<mlua::Table>("theme")?;
                                let _ = code_tbl;
                                Ok(mlua::Value::Nil)
                            }
                        })
                        .unwrap();
                    let def = lua.create_table().unwrap();
                    def.set("render", render_slow).unwrap();
                    register.call_async::<mlua::Value>((ui.clone(), "slowrace", def)).await.unwrap();

                    let echo_fn = lua
                        .create_async_function(|lua, req: mlua::Table| async move {
                            let source: String = req.get("source")?;
                            let mare: mlua::Table = lua.globals().get("mare")?;
                            let ui_tbl: mlua::Table = mare.get("ui")?;
                            let code_fn: mlua::Function = ui_tbl.get("Code")?;
                            code_fn.call::<mlua::Value>((format!("rendered:{source}"), "text"))
                        })
                        .unwrap();
                    let def2 = lua.create_table().unwrap();
                    def2.set("render", echo_fn).unwrap();
                    register.call_async::<mlua::Value>((ui, "dual", def2)).await.unwrap();
                }

                let (c1, s1) = tokio::io::duplex(65536);
                let (c2, s2) = tokio::io::duplex(65536);
                let (s1_r, s1_w) = tokio::io::split(s1);
                let (s2_r, s2_w) = tokio::io::split(s2);
                let (c1_r, mut c1_w) = tokio::io::split(c1);
                let (c2_r, mut c2_w) = tokio::io::split(c2);
                let mut c1_r = BufReader::new(c1_r);
                let mut c2_r = BufReader::new(c2_r);

                let srv1 = mare_shared::authority::spawn_local(serve(
                    host.clone(),
                    s1_r,
                    s1_w,
                    true,
                    std::future::pending(),
                ));
                let srv2 = mare_shared::authority::spawn_local(serve(
                    host.clone(),
                    s2_r,
                    s2_w,
                    true,
                    std::future::pending(),
                ));

                rpc_send(&mut c1_w, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let init1 = rpc_read_reply(&mut c1_r, 1).await;
                let session_id = init1["result"]["session_id"].as_str().unwrap().to_string();
                rpc_send(&mut c2_w, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                let _init2 = rpc_read_reply(&mut c2_r, 1).await;

                // Wrong session_id is rejected with unknown_session.
                rpc_send(
                    &mut c1_w,
                    json!({
                        "jsonrpc":"2.0","id":2,"method":"ui.markdown_snapshot",
                        "params":{"session_id":"missing-session-id","id":"shared-doc"}
                    }),
                )
                .await;
                let bad_sess = rpc_read_reply(&mut c1_r, 2).await;
                assert_eq!(bad_sess["error"]["data"]["code"], "unknown_session", "{bad_sess}");

                // Concurrent same `id` on both connections: each receives ONLY its own `ui.markdown_changed`.
                rpc_send(
                    &mut c1_w,
                    json!({
                        "jsonrpc":"2.0","id":3,"method":"ui.markdown_document",
                        "params":{"session_id":session_id,"id":"shared-doc","source":"```dual\nconn-one\n```"}
                    }),
                )
                .await;
                rpc_send(
                    &mut c2_w,
                    json!({
                        "jsonrpc":"2.0","id":3,"method":"ui.markdown_document",
                        "params":{"session_id":session_id,"id":"shared-doc","source":"```dual\nconn-two\n```"}
                    }),
                )
                .await;

                let mut seen1 = Vec::new();
                let mut id3_1 = None;
                let mut seen_methods_1 = Vec::new();
                while seen1.iter().all(|n: &J| n["pending"].as_u64() != Some(0)) {
                    let mut line = String::new();
                    tokio::time::timeout(Duration::from_secs(3), c1_r.read_line(&mut line))
                        .await
                        .unwrap_or_else(|_| panic!("c1 timed out waiting for ui.markdown_changed; id3={id3_1:?}; methods={seen_methods_1:?}; seen1={seen1:?}"))
                        .unwrap();
                    let msg: J = serde_json::from_str(&line).unwrap();
                    if msg.get("id") == Some(&json!(3)) {
                        assert!(msg.get("error").is_none(), "c1 id=3 returned error: {msg}");
                        id3_1 = Some(msg);
                    } else if msg.get("method").and_then(J::as_str) == Some(methods::MARKDOWN_CHANGED) {
                        seen1.push(msg["params"].clone());
                    } else if let Some(m) = msg.get("method").and_then(J::as_str) {
                        seen_methods_1.push(m.to_string());
                    }
                }
                let mut seen2 = Vec::new();
                let mut id3_2 = None;
                let mut seen_methods_2 = Vec::new();
                while seen2.iter().all(|n: &J| n["pending"].as_u64() != Some(0)) {
                    let mut line = String::new();
                    tokio::time::timeout(Duration::from_secs(3), c2_r.read_line(&mut line))
                        .await
                        .unwrap_or_else(|_| panic!("c2 timed out waiting for ui.markdown_changed; id3={id3_2:?}; methods={seen_methods_2:?}; seen2={seen2:?}"))
                        .unwrap();
                    let msg: J = serde_json::from_str(&line).unwrap();
                    if msg.get("id") == Some(&json!(3)) {
                        assert!(msg.get("error").is_none(), "c2 id=3 returned error: {msg}");
                        id3_2 = Some(msg);
                    } else if msg.get("method").and_then(J::as_str) == Some(methods::MARKDOWN_CHANGED) {
                        seen2.push(msg["params"].clone());
                    } else if let Some(m) = msg.get("method").and_then(J::as_str) {
                        seen_methods_2.push(m.to_string());
                    }
                }
                assert!(seen1.iter().any(|n| n.to_string().contains("rendered:conn-one")), "conn 1 missed its own notice: {seen1:?}");
                assert!(seen2.iter().any(|n| n.to_string().contains("rendered:conn-two")), "conn 2 missed its own notice: {seen2:?}");
                assert!(!seen1.iter().any(|n| n.to_string().contains("conn-two")), "conn 1 received conn 2 notice: {seen1:?}");
                assert!(!seen2.iter().any(|n| n.to_string().contains("conn-one")), "conn 2 received conn 1 notice: {seen2:?}");

                // Disconnect conn 1 while slow presenter is active -> cancels presenter token and disposes doc.
                rpc_send(
                    &mut c1_w,
                    json!({
                        "jsonrpc":"2.0","id":4,"method":"ui.markdown_document",
                        "params":{"session_id":session_id,"id":"cancel-on-eof","source":"```slowrace\nwait-disconnect\n```"}
                    }),
                )
                .await;
                let _ = rpc_read_reply(&mut c1_r, 4).await;
                tokio::time::timeout(Duration::from_secs(5), slow_entered.notified()).await.unwrap();
                drop(c1_w);
                drop(c1_r);
                tokio::time::timeout(Duration::from_secs(5), slow_done.notified()).await.unwrap();
                assert!(slow_cancelled.load(Ordering::SeqCst), "disconnect must cancel active presenter token");
                tokio::time::timeout(Duration::from_secs(5), srv1).await.unwrap().unwrap();

                rpc_send(&mut c2_w, json!({"jsonrpc":"2.0","id":9,"method":"shutdown","params":{}})).await;
                let _ = rpc_read_reply(&mut c2_r, 9).await;
                drop(c2_w);
                drop(c2_r);
                tokio::time::timeout(Duration::from_secs(5), srv2).await.unwrap().unwrap();
                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn rpc_session_deleted_event_clears_prompt_request_cache_for_deleted_session_only() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let tmp = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
                assert!(rpc_read_reply(&mut cr, 1).await.get("result").is_some());

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}})).await;
                let info = rpc_read_reply(&mut cr, 2).await;
                let sid = info["result"]["session_id"].as_str().unwrap().to_string();

                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"hello-del","wait":true,"requestId":"r-del-ev"}}),
                )
                .await;
                let reply = rpc_read_reply(&mut cr, 3).await;
                assert!(reply["result"]["turnId"].is_string(), "{reply}");
                assert!(host.prompt_receipts.get(&sid, "r-del-ev").is_some());

                host.prompt_receipts.insert("other-session-keep".into(), "r-other".into(), [0u8; 32], json!({"turnId":"t2"}));
                host.kernel.emit_json("session/deleted", json!({ "session_id": sid })).await;

                assert!(
                    host.prompt_receipts.get(&sid, "r-del-ev").is_none(),
                    "session/deleted listener in serve.rs must clear deleted session receipts"
                );
                assert!(
                    host.prompt_receipts.get("other-session-keep", "r-other").is_some(),
                    "session/deleted for one session must not clear another session's receipts"
                );
                host.prompt_receipts.remove_session("other-session-keep");

                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"shutdown","params":{}})).await;
                let _ = rpc_read_reply(&mut cr, 4).await;
                drop(cw);
                drop(cr);
                tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
                host.shutdown().await;
            })
            .await;
    }
}

/// The top-level members of an incoming line, in order and with duplicates kept.
mod envelope {
    use super::{J, RequestId};

    pub(super) struct Members(Vec<(String, J)>);

    impl<'de> serde::Deserialize<'de> for Members {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Members;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a JSON-RPC message object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                    let mut members = Vec::new();
                    while let Some(entry) = map.next_entry::<String, J>()? {
                        members.push(entry);
                    }
                    Ok(Members(members))
                }
            }
            d.deserialize_map(V)
        }
    }

    impl Members {
        /// The value of `key` when it occurs exactly once.
        pub(super) fn single(&self, key: &str) -> Option<&J> {
            let mut found = self.0.iter().filter(|(k, _)| k == key);
            let first = found.next().map(|(_, v)| v);
            if found.next().is_some() { None } else { first }
        }

        /// A request's id, when readable: it names a method and has exactly one valid `id`.
        pub(super) fn request_id(&self) -> Option<RequestId> {
            self.0
                .iter()
                .any(|(k, _)| k == "method")
                .then(|| self.single("id"))
                .flatten()
                .and_then(|id| serde_json::from_value(id.clone()).ok())
        }
    }
}

/// Requests that never wait for a reload in progress: the connection's lifecycle, cancelling work
/// (a turn must stay cancellable while a reload runs: it may be what the turn's tools wait on),
/// reading the host's state, and the model requests, which a reload in progress refuses instead
/// ("configuration reload is in progress": the request gate, SPEC §3.6). Replies to the server's
/// own callbacks are not requests at all.
const RELOAD_EXEMPT: &[&str] = &[
    methods::INITIALIZE,
    methods::SHUTDOWN,
    methods::PROMPT,
    methods::PROMPT_TRY,
    methods::ABORT,
    "subagent.cancel",
    "cells.cancel",
    methods::STATE_GET,
    "status.get",
];

/// Wait until no reload is in progress before `method` runs (not for [`RELOAD_EXEMPT`]); a
/// cancelled request stops waiting with a cancelled error.
async fn reload_settled(
    conn: &Rc<Conn>,
    method: &str,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), proto::RpcError> {
    if RELOAD_EXEMPT.contains(&method) {
        return Ok(());
    }
    tokio::select! {
        _ = conn.host.kernel.reload_barrier() => Ok(()),
        _ = cancel.cancelled() => Err(proto::RpcError::coded("cancelled", "request cancelled")),
    }
}
