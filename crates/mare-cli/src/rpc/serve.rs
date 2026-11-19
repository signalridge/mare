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
                    let settled = envelope::reload_settled(&c, &method, cancel.clone());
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
                } else if method == methods::CALLBACK_UPDATE
                    && let Ok(cu) = params_req::<proto::CallbackUpdateParams>(&msg.params)
                {
                    services::handle_callback_update(&conn, cu);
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
    conn.cancel_pending(None, "disconnected");
    host.answerer.release(host.lua(), conn.id, "disconnected");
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
    services::withdraw_all(&conn).await;
    providers::withdraw_all(&conn).await;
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
    fs_rpc::cleanup_watches(&conn).await;
    super::tree_hooks::disconnect(&conn).await;
    host.kernel.dispose_ctx(conn.ctx_id).await;
    conn.owned_disposers.borrow_mut().clear();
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
#[path = "serve_tests.rs"]
pub(super) mod tests;
