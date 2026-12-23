//! Headless mode: `mare -p "prompt"` prints the final text; `--json` streams the public event
//! contract (`mare_protocol::headless`): a `session` record first, the public agent events one
//! per line, `turn.failed` on failure and `settled` last.
//! Internal plugin events are not forwarded; streaming deltas only with `--stream-deltas`.

use std::sync::Arc;

use anyhow::Result;
use mare_protocol::headless;
use serde_json::{Value, json};

use mare_host::Host;

/// Runtime-owned records are serialized/flushed on the dedicated bounded writer.
async fn write_out(output: &crate::headless_output::Output, line: crate::headless_output::Line) {
    if output.has_error() {
        return;
    }
    if let Err(err) = output.line(line).await {
        output.record_error(&err);
    }
}

fn settle_stdout_error(output: &crate::headless_output::Output) -> Option<i32> {
    match output.first_error()? {
        crate::headless_output::StdoutError::BrokenPipe => {
            tracing::info!("headless: stdout closed — the turn was stopped");
            Some(STDOUT_CLOSED_CODE)
        }
        crate::headless_output::StdoutError::Io(msg) => {
            output.stderr(&format!("mare: failed to write stdout: {msg}"));
            Some(Outcome::Error.code())
        }
    }
}

async fn write_line(output: &crate::headless_output::Output, kind: &str, data: Value) {
    write_out(output, crate::headless_output::Line::Json(json!({ "type": kind, "data": data }))).await;
}

// Argument parsing can run before any runtime exists. These few usage records have no
// running producer or --timeout; keep that synchronous entry point separate.
fn usage_line(kind: &str, data: Value) {
    let line = json!({ "type": kind, "data": data }).to_string();
    let _ = crate::write_protocol_stdout_line(&line);
}

fn schedule_abort(host: Arc<Host>) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        let _ = host.abort().await;
        let _ = tx.send(());
    });
    rx
}

/// Unix: is `fd` a pipe/FIFO (`S_ISFIFO`) or Unix socket (`S_IFSOCK`) whose peer has closed?
/// `poll` reports `POLLERR | POLLHUP` on both a broken pipe and a closed PTY slave, even though
/// writing to a closed PTY slave fails with `EIO` rather than `BrokenPipe`. Restricting the
/// poll-based pre-check to confirmed FIFOs and sockets ensures non-pipe outputs (PTYs, regular
/// files, `/dev/full`) report their actual write error instead of exiting quietly with 141.
#[cfg(unix)]
fn fifo_or_socket_reader_gone_on_fd(fd: libc::c_int) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid stat pointer for `fd`.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind != libc::S_IFIFO && kind != libc::S_IFSOCK {
        return false;
    }
    let mut p = libc::pollfd { fd, events: 0, revents: 0 };
    // SAFETY: one valid pollfd, zero timeout
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n > 0 && p.revents & (libc::POLLERR | libc::POLLHUP) != 0
}

#[cfg(unix)]
fn stdout_reader_gone() -> bool {
    fifo_or_socket_reader_gone_on_fd(crate::protocol_stdout_raw_fd())
}
#[cfg(not(unix))]
fn stdout_reader_gone() -> bool {
    false
}

/// Exit code when stdout closed under us (128 + SIGPIPE, what a shell reports for `… | head`).
pub use crate::signals::STDOUT_CLOSED_CODE;

/// The `session` record: id and file of the session the run writes (what `mare -r` takes).
async fn session_record(host: &Host) -> headless::SessionRecord {
    let mut rec = headless::SessionRecord { cwd: host.cwd().to_string_lossy().into_owned(), ..Default::default() };
    if let Some(s) = host.service_table("session")
        && let Ok(info) = s.get::<mlua::Function>("info")
        && let Ok(mlua::Value::Table(t)) = info.call_async::<mlua::Value>(s).await
    {
        rec.session_id = t.get::<Option<String>>("session_id").ok().flatten();
        let path = t.get::<Option<String>>("path").ok().flatten();
        let planned = t.get::<Option<String>>("planned").ok().flatten();
        let has_resume_error = t.get::<Option<String>>("resume_error").ok().flatten().is_some();
        rec.ephemeral = t.get::<Option<bool>>("ephemeral").ok().flatten().unwrap_or(false);
        rec.path = if rec.ephemeral || has_resume_error { None } else { path.or(planned) };
    }
    rec.model = host.state().await.get("model").and_then(|m| m.as_str()).map(str::to_string);
    rec
}

/// How a headless run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Error,
    ApprovalUnavailable,
    MaxTurns,
    Timeout,
    /// a plugin's limit: an `agent/step-ready` deny with `kind = "limit"` (a spend cap)
    Limit,
    SaveFailed,
    Interrupted,
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Self::Completed => 0,
            Self::Error => 1,
            Self::ApprovalUnavailable => 3,
            Self::MaxTurns | Self::Timeout | Self::Limit => 4,
            Self::SaveFailed => 5,
            Self::Interrupted => 130,
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Error => "error",
            Self::ApprovalUnavailable => "approval_unavailable",
            Self::MaxTurns => "max_turns",
            Self::Timeout => "timeout",
            Self::Limit => "limit",
            Self::SaveFailed => "save_failed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// An error as one clear line for stderr and the `settled` / `turn.failed` records: a Lua error
/// that crossed the plugin boundary carries mlua's `runtime error: ` prefix and a stack traceback
/// (a dozen lines of plugin internals for an unreachable proxy); both are dropped, the message
/// itself is kept.
pub fn clean_error(e: &str) -> String {
    let msg = match e.find("stack traceback:") {
        Some(i) => &e[..i],
        None => e,
    };
    let mut msg = msg.trim();
    while let Some(rest) = msg.strip_prefix("runtime error: ") {
        msg = rest.trim_start();
    }
    msg.to_string()
}

fn event_error(
    code: impl Into<String>,
    message: impl Into<String>,
    data: Option<Value>,
) -> mare_protocol::events::EventError {
    mare_protocol::events::EventError { code: code.into(), message: message.into(), data }
}

fn parse_agent_error(v: &Value) -> Option<mare_protocol::events::EventError> {
    let err = v.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(obj) = err.as_object() {
        let message = obj
            .get("message")
            .and_then(Value::as_str)
            .map(clean_error)
            .unwrap_or_else(|| clean_error(&err.to_string()));
        let code = obj.get("code").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or("internal").to_string();
        let data = obj.get("data").filter(|d| !d.is_null()).cloned();
        return Some(event_error(code, message, data));
    }
    err.as_str().map(|s| event_error("internal", clean_error(s), None))
}

/// Settled line for a run that never started (usage error or `--timeout` while reading stdin).
fn pre_run_error(json: bool, exit_code: i32, reason: &str, error_code: &str, msg: &str) -> i32 {
    if json {
        let record = headless::SessionRecord {
            cwd: std::env::current_dir().unwrap_or_default().to_string_lossy().into_owned(),
            ..Default::default()
        };
        usage_line("session", serde_json::to_value(record).unwrap_or_default());
        let err = event_error(error_code, msg, None);
        let s = headless::Settled { error: Some(err.clone()), exit_code, reason: reason.into(), ..Default::default() };
        usage_line("turn.failed", serde_json::to_value(headless::TurnFailed { error: err }).unwrap_or_default());
        usage_line("settled", serde_json::to_value(&s).unwrap_or_default());
    }
    eprintln!("mare: {msg}");
    exit_code
}

/// Settled line for a run that never started (bad arguments or configuration): exit code 2.
pub fn usage_error(json: bool, msg: &str) -> i32 {
    pre_run_error(json, 2, "usage", "invalid_arguments", msg)
}

/// Settled line when `--timeout` expires before a host starts (e.g. waiting on piped stdin): exit code 4.
pub fn timeout_error(json: bool, msg: &str) -> i32 {
    pre_run_error(json, Outcome::Timeout.code(), Outcome::Timeout.reason(), "timed_out", msg)
}

/// `--timeout` values: `90`, `90s`, `5m`, `1h`, `1500ms`.
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    let (num, mul_ms) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else {
        (s, 1000)
    };
    let n: f64 = num.trim().parse().map_err(|_| format!("invalid duration {s:?} (e.g. 90s, 5m, 1h)"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("invalid duration {s:?}"));
    }
    Ok(std::time::Duration::from_millis((n * mul_ms as f64) as u64))
}

/// Why `-c` / `--resume` found no session (`info().resume_error` and `info().resume_error_code`).
pub(crate) async fn resume_error_details(host: &Host) -> Option<(String, Option<String>)> {
    let s = host.service_table("session")?;
    let info = s.get::<mlua::Function>("info").ok()?;
    match info.call_async::<mlua::Value>(s).await {
        Ok(mlua::Value::Table(t)) => {
            let msg = t.get::<Option<String>>("resume_error").ok().flatten()?;
            let code = t.get::<Option<String>>("resume_error_code").ok().flatten();
            Some((msg, code))
        }
        _ => None,
    }
}

/// Why `-c` / `--resume` found no session (the session plugin's `info().resume_error`).
pub(crate) async fn resume_error(host: &Host) -> Option<String> {
    resume_error_details(host).await.map(|(msg, _)| msg)
}

/// Whether a public event goes to the `--json` stream (`--stream-deltas` includes ignorable
/// events from the protocol or contract event registry; plain `--json` keeps only non-ignorable
/// records).
pub(crate) fn json_event(log: &mare_kernel::EventLog, name: &str, stream_deltas: bool) -> bool {
    log.is_external_event(name) && (stream_deltas || !log.event_ignorable(name))
}

/// These selected records define the transcript/result projection; delivery policy comes from the
/// protocol or contract event registry.
fn required_event(log: &mare_kernel::EventLog, name: &str) -> bool {
    log.event_delivery(name) == Some(mare_protocol::event_registry::EventDelivery::Required)
}

/// The deadline covers output acknowledgement and final draining as well as agent work.
/// A blocked reader cannot freeze Tokio or defeat --timeout. If it never resumes, the stream
/// ends explicitly incomplete (stderr/nonzero exit), rather than inventing a settled record.
pub async fn run(
    host: Arc<Host>,
    prompt: String,
    json: bool,
    stream_deltas: bool,
    timeout: Option<std::time::Duration>,
    output_schema: Option<serde_json::Value>,
) -> Result<i32> {
    let output = crate::headless_output::Output::new(mare_shared::wire_projection::hook(host.lua()))?;
    run_with_output(host, prompt, json, stream_deltas, timeout, output_schema, &output).await
}

async fn run_with_output(
    host: Arc<Host>,
    prompt: String,
    json: bool,
    stream_deltas: bool,
    timeout: Option<std::time::Duration>,
    output_schema: Option<serde_json::Value>,
    output: &crate::headless_output::Output,
) -> Result<i32> {
    let deadline = timeout.map(tokio::time::sleep);
    run_with_deadline(host, prompt, json, stream_deltas, deadline, output_schema, output).await
}

async fn run_with_deadline<F>(
    host: Arc<Host>,
    prompt: String,
    json: bool,
    stream_deltas: bool,
    deadline: Option<F>,
    output_schema: Option<serde_json::Value>,
    output: &crate::headless_output::Output,
) -> Result<i32>
where
    F: std::future::Future<Output = ()>,
{
    let run = run_inner(host.clone(), prompt, json, stream_deltas, output_schema, output);
    let Some(deadline) = deadline else {
        return run.await;
    };
    tokio::select! {
        biased;
        result = run => result,
        _ = deadline => {
            crate::signals::begin_forceable_shutdown(Outcome::Timeout.code());
            output.stderr(
                "mare: --timeout reached — cancelling the turn; output may be incomplete if the reader is blocked",
            );
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), host.abort()).await;
            crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::HostShutdown);
            host.shutdown().await;
            crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::RuntimeDrain);
            if json && !output.has_error() {
                let err = event_error("timed_out", "timeout; event delivery interrupted", None);
                write_line(
                    output,
                    "turn.failed",
                    serde_json::to_value(headless::TurnFailed { error: err.clone() })?,
                )
                .await;
                write_line(
                    output,
                    "settled",
                    serde_json::to_value(headless::Settled {
                        error: Some(err),
                        exit_code: 4,
                        reason: "timeout".into(),
                        ..Default::default()
                    })?,
                )
                .await;
            }
            if let Some(code) = settle_stdout_error(output) {
                return Ok(code);
            }
            Ok(4)
        }
    }
}

struct HeadlessRunState {
    json: bool,
    approval_unavailable: bool,
    approval_abort: bool,
    denials: Vec<String>,
    // Only public model-authored calls supply display text. Never retain execution rewrites.
    requested_calls: std::collections::HashMap<String, serde_json::Value>,
    child_requests: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, serde_json::Value>>>,
    approval_contexts: std::collections::HashMap<String, (Option<u64>, Option<serde_json::Value>)>,
    /// the run's cost so far (the usage plugin's running total): `settled.usage.cost` (the agent
    /// result's usage has tokens only)
    run_cost: Option<serde_json::Value>,
}

impl HeadlessRunState {
    fn new(json: bool) -> Self {
        Self {
            json,
            approval_unavailable: false,
            approval_abort: false,
            denials: Vec::new(),
            requested_calls: std::collections::HashMap::new(),
            child_requests: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            approval_contexts: std::collections::HashMap::new(),
            run_cost: None,
        }
    }

    async fn handle_record(
        &mut self,
        output: &crate::headless_output::Output,
        record: mare_kernel::HeadlessEvent,
    ) -> Result<()> {
        let selected = record.selected;
        let ev = match record.record {
            mare_kernel::HeadlessRecord::Lagged { from_seq, to_seq } => {
                if self.json {
                    write_line(
                        output,
                        "lagged",
                        serde_json::to_value(headless::Lagged {
                            from_seq,
                            to_seq,
                            session_id: None,
                            session_epoch: None,
                        })?,
                    )
                    .await;
                }
                return Ok(());
            }
            mare_kernel::HeadlessRecord::Dropped { count, session_id, session_epoch } => {
                if self.json {
                    write_line(
                        output,
                        "dropped",
                        serde_json::to_value(headless::Dropped {
                            count,
                            session_id,
                            session_epoch: Some(session_epoch),
                        })?,
                    )
                    .await;
                }
                return Ok(());
            }
            mare_kernel::HeadlessRecord::Event(event) => event,
        };
        if ev.name == "usage/changed"
            && let Some(c) = ev.payload.get("cost")
        {
            self.run_cost = Some(c.clone());
        }
        if ev.name == "item/completed"
            && let Some(item) = ev.payload.get("item")
        {
            match item.get("type").and_then(|t| t.as_str()) {
                Some("assistant_message") => {
                    if let Some(blocks) = item.pointer("/message/content").and_then(|c| c.as_array()) {
                        for call in blocks
                            .iter()
                            .filter(|block| block["type"] == "tool_call" && block["hosted"].as_bool() != Some(true))
                        {
                            if let Some(id) = call["id"].as_str() {
                                self.requested_calls.insert(id.into(), call.clone());
                            }
                        }
                    }
                }
                Some("tool_call") => {
                    if let Some(id) = item.get("tool_call_id").and_then(|v| v.as_str()) {
                        self.requested_calls.remove(id);
                    }
                }
                _ => {}
            }
        }
        if ev.name == "approval/requested"
            && let Some(aid) = ev.payload.get("approval_id").and_then(|v| v.as_str())
        {
            let child_id = ev.payload.get("child_approval_id").and_then(|v| v.as_u64());
            let snapshot = ev.payload.get("snapshot").cloned();
            self.approval_contexts.insert(aid.to_string(), (child_id, snapshot));
        }
        if ev.name == "approval/resolved" {
            let result = ev.payload.get("result").unwrap_or(&ev.payload);
            let call_id = ev
                .payload
                .get("tool_call_id")
                .and_then(|id| id.as_str())
                .or_else(|| result.pointer("/call/tool_call_id").and_then(|id| id.as_str()));
            let requested = call_id.and_then(|id| self.requested_calls.remove(id));
            let approval_ctx = ev
                .payload
                .get("approval_id")
                .and_then(|v| v.as_str())
                .and_then(|aid| self.approval_contexts.remove(aid));
            let child_id = approval_ctx
                .as_ref()
                .and_then(|(cid, _)| *cid)
                .or_else(|| result.get("child_approval_id").and_then(|v| v.as_u64()));
            let child_req =
                child_id.and_then(|cid| self.child_requests.lock().unwrap_or_else(|e| e.into_inner()).remove(&cid));
            let snapshot = approval_ctx.and_then(|(_, snap)| snap);
            match result.get("decision").and_then(|d| d.as_str()) {
                Some("unavailable") => {
                    self.approval_unavailable = true;
                    self.denials.push(denial_line(result, requested.as_ref(), child_req.as_ref(), snapshot.as_ref()));
                }
                Some("abort") => self.approval_abort = true,
                _ => {}
            }
        }
        if self.json && selected {
            if matches!(ev.name.as_str(), "session" | "turn.failed" | "settled" | "lagged" | "dropped") {
                anyhow::bail!("plugin event {} conflicts with a headless lifecycle record", ev.name);
            }
            mare_protocol::events::validate_protocol(&ev.name, &ev.payload)
                .map_err(|e| anyhow::anyhow!("invalid built-in event {}: {e}", ev.name))?;
            write_out(output, crate::headless_output::Line::Event(ev.wire_json.to_string())).await;
        }
        Ok(())
    }
}

struct TurnLoopResult {
    res: Result<Value>,
    forced: Option<Outcome>,
    event_failed: bool,
    abort: Option<tokio::sync::oneshot::Receiver<()>>,
}

async fn handle_resume_error(host: &Host, json: bool, output: &crate::headless_output::Output) -> Result<Option<i32>> {
    // `--resume <unknown>` / `-c` with nothing to continue: an error (exit 1), never a silent
    // new session; usage-level conflicts (e.g. duplicate `--session-id`) exit 2.
    let Some((err, code)) = resume_error_details(host).await else {
        return Ok(None);
    };
    let is_usage = code.as_deref() == Some("usage");
    let exit_code = if is_usage { 2 } else { 1 };
    let reason = if is_usage { "usage" } else { "error" };
    let err_code = if is_usage { "invalid_arguments" } else { "internal" };
    if json {
        let session = serde_json::to_value(session_record(host).await)?;
        write_line(output, "session", session).await;
        let err_obj = event_error(err_code, &err, None);
        let s =
            headless::Settled { error: Some(err_obj.clone()), exit_code, reason: reason.into(), ..Default::default() };
        write_line(output, "turn.failed", serde_json::to_value(headless::TurnFailed { error: err_obj })?).await;
        write_line(output, "settled", serde_json::to_value(&s).unwrap_or_default()).await;
    }
    output.stderr(&format!("mare: {err}"));
    host.shutdown().await;
    if let Some(code) = settle_stdout_error(output) {
        return Ok(Some(code));
    }
    Ok(Some(exit_code))
}

fn setup_tap(
    host: &Host,
    json: bool,
    stream_deltas: bool,
) -> (mare_kernel::HeadlessTapHandle, mare_kernel::HeadlessCursor) {
    // Even text mode observes approvals and usage; JSON mode also selects its public events.
    let event_log = host.kernel.event_log().clone();
    host.kernel.open_headless_cursor(Arc::new(move |name| {
        let output = json && json_event(&event_log, name, stream_deltas);
        let tracking = matches!(name, "approval/resolved" | "usage/changed");
        let cache = matches!(name, "item/completed" | "approval/requested");
        (output || tracking || cache).then_some(mare_kernel::HeadlessSelection {
            selected: output,
            required: tracking || (output && required_event(&event_log, name)),
        })
    }))
}

async fn run_turn_loop(
    host: &Arc<Host>,
    prompt: String,
    output_schema: Option<serde_json::Value>,
    rx: &mut mare_kernel::HeadlessCursor,
    tap_failure: &mut tokio::sync::watch::Receiver<Option<String>>,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
) -> TurnLoopResult {
    let mut forced: Option<Outcome> = None;
    let mut event_failed = false;
    let mut abort = None;
    // listening before the turn starts, for the whole loop (see `Interrupts`)
    let mut sigint = crate::signals::Interrupts::new();
    // empty prompt + -c: continue the interrupted turn instead of starting a new one
    let mut opts = serde_json::Map::new();
    if let Some(schema) = output_schema {
        opts.insert("output_schema".into(), schema);
    }
    let opts = serde_json::Value::Object(opts);
    let producer_host = host.clone();
    let mut fut = tokio::task::spawn_local(async move {
        if prompt.trim().is_empty() {
            producer_host.continue_turn_with(opts).await
        } else {
            producer_host.prompt(&prompt, opts).await
        }
    });
    // The producer keeps polling while the output consumer awaits an I/O acknowledgement.
    // Cancellation of the enclosing run must not leave that producer running detached.
    struct StopProducer(tokio::task::AbortHandle);
    impl Drop for StopProducer {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _stop_producer = StopProducer(fut.abort_handle());
    let term = crate::signals::terminate();
    tokio::pin!(term);
    // SIGINT: the first cancels the turn (it then ends as aborted),
    // a second one exits right away
    let mut interrupts = 0u32;
    let mut pipe_check = tokio::time::interval(std::time::Duration::from_millis(250));
    pipe_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let res = loop {
        if output.has_error() {
            // stdout failed or its reader went away: stop the turn and settle the error
            rx.close();
            let _ = host.abort().await;
            break Err(anyhow::anyhow!("stdout closed"));
        }
        tokio::select! {
            biased;
            _ = tap_failure.changed() => {
                rx.close();
                event_failed = true;
                let _ = host.abort().await;
                break Err(anyhow::anyhow!("event stream incomplete: delivery failed"));
            }
            Some(record) = rx.recv() => {
                if let Err(error) = state.handle_record(output, record).await {
                    rx.close();
                    event_failed = true;
                    let _ = host.abort().await;
                    break Err(error);
                }
            },
            _ = pipe_check.tick() => {
                if stdout_reader_gone() {
                    output.record_broken_pipe();
                }
            }
            r = &mut fut => break r.map_err(anyhow::Error::from).and_then(|result| result),
            _ = sigint.recv() => {
                interrupts += 1;
                forced = Some(Outcome::Interrupted);
                if interrupts == 1 {
                    crate::signals::begin_forceable_shutdown(130);
                    output.stderr("mare: interrupted — cancelling the turn (interrupt again to exit)");
                    if abort.is_none() {
                        abort = Some(schedule_abort(host.clone()));
                    }
                } else {
                    crate::signals::force_exit_now(130);
                }
            }
            // SIGTERM/SIGHUP: stop the turn, then shut down normally (plugins get app/shutdown)
            _ = &mut term => {
                crate::signals::begin_forceable_shutdown(1);
                rx.close();
                let _ = host.abort().await;
                break Err(anyhow::anyhow!("terminated by signal"));
            }
        }
    };
    TurnLoopResult { res, forced, event_failed, abort }
}

async fn drain_abort(
    mut abort_done: tokio::sync::oneshot::Receiver<()>,
    rx: &mut mare_kernel::HeadlessCursor,
    tap_failure: &mut tokio::sync::watch::Receiver<Option<String>>,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
    event_failed: &mut bool,
    res: &mut Result<Value>,
) {
    let mut abort_finished = false;
    loop {
        tokio::select! {
            _ = &mut abort_done => {
                abort_finished = true;
                break;
            }
            _ = tap_failure.changed() => {
                if tap_failure.borrow().is_some() {
                    *event_failed = true;
                    rx.close();
                    break;
                }
            }
            Some(record) = rx.recv() => {
                if let Err(error) = state.handle_record(output, record).await {
                    *event_failed = true;
                    *res = Err(error);
                    rx.close();
                    break;
                }
                if output.has_error() {
                    rx.close();
                    break;
                }
            }
        }
    }
    if !abort_finished {
        let _ = abort_done.await;
    }
}

async fn drain_ready(
    rx: &mut mare_kernel::HeadlessCursor,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
    res: &mut Result<Value>,
) {
    while let Some(record) = rx.try_recv() {
        if let Err(error) = state.handle_record(output, record).await {
            *res = Err(error);
            rx.close();
            break;
        }
    }
}

async fn handle_drain_record(
    record: mare_kernel::HeadlessEvent,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
    event_failed: &mut bool,
    res: &mut Result<Value>,
) -> bool {
    if let Err(error) = state.handle_record(output, record).await {
        *event_failed = true;
        *res = Err(error);
        false
    } else {
        true
    }
}

struct DrainContext<'a> {
    rx: &'a mut mare_kernel::HeadlessCursor,
    tap_failure: &'a mut tokio::sync::watch::Receiver<Option<String>>,
    state: &'a mut HeadlessRunState,
    output: &'a crate::headless_output::Output,
    event_failed: &'a mut bool,
    res: &'a mut Result<Value>,
}

fn handle_drain_tap_failure(
    tap_failure: &tokio::sync::watch::Receiver<Option<String>>,
    rx: &mut mare_kernel::HeadlessCursor,
    event_failed: &mut bool,
    res: &mut Result<Value>,
) -> bool {
    if tap_failure.borrow().is_some() {
        *event_failed = true;
        *res = Err(anyhow::anyhow!("event stream incomplete: delivery failed"));
        rx.close();
        true
    } else {
        false
    }
}

async fn drain_until<C>(
    completion: &mut C,
    drain: &mut DrainContext<'_>,
    stop_on_output_error: bool,
) -> Option<C::Output>
where
    C: std::future::Future + Unpin,
{
    loop {
        if stop_on_output_error && (*drain.event_failed || drain.output.has_error()) {
            drain.rx.close();
            return None;
        }
        tokio::select! {
            result = &mut *completion => return Some(result),
            _ = drain.tap_failure.changed() => {
                if handle_drain_tap_failure(drain.tap_failure, drain.rx, drain.event_failed, drain.res) {
                    return None;
                }
            }
            Some(record) = drain.rx.recv() => {
                if !handle_drain_record(record, drain.state, drain.output, drain.event_failed, drain.res).await {
                    drain.rx.close();
                    return None;
                }
            }
        }
    }
}

async fn drain_shutdown(
    host: Arc<Host>,
    rx: &mut mare_kernel::HeadlessCursor,
    tap_failure: &mut tokio::sync::watch::Receiver<Option<String>>,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
    event_failed: &mut bool,
    res: &mut Result<Value>,
) {
    let mut shutdown = tokio::task::spawn_local(async move { host.shutdown().await });
    let mut drain = DrainContext { rx, tap_failure, state, output, event_failed, res };
    if let Some(result) = drain_until(&mut shutdown, &mut drain, true).await
        && let Err(error) = result
    {
        tracing::warn!("headless host shutdown task failed: {error}");
    }
    if !shutdown.is_finished() {
        let _ = shutdown.await;
    }
}

async fn drain_flush_lagged(
    tap: &mare_kernel::HeadlessTapHandle,
    rx: &mut mare_kernel::HeadlessCursor,
    tap_failure: &mut tokio::sync::watch::Receiver<Option<String>>,
    state: &mut HeadlessRunState,
    output: &crate::headless_output::Output,
    event_failed: &mut bool,
    res: &mut Result<Value>,
) {
    let flush = tap.flush_lagged();
    tokio::pin!(flush);
    let mut drain = DrainContext { rx, tap_failure, state, output, event_failed, res };
    if let Some(Err(error)) = drain_until(&mut flush, &mut drain, false).await {
        *drain.event_failed = true;
        *drain.res = Err(anyhow::anyhow!("event stream incomplete: {error}"));
        drain.rx.close();
    }
}

fn build_settled(
    res: &Result<Value>,
    forced: Option<Outcome>,
    approval_abort: bool,
    run_cost: &mut Option<Value>,
) -> (headless::Settled, bool, Option<String>) {
    let mut invalid_output = false;
    let mut save_warning = None;
    let (mut settled, outcome) = match res {
        Ok(v) => {
            let error = parse_agent_error(v);
            let kind = v.get("error_kind").and_then(|e| e.as_str());
            save_warning = v.get("save_warning").and_then(|w| w.as_str()).map(clean_error);
            let termination_reason = v
                .get("termination_reason")
                .cloned()
                .and_then(|value| serde_json::from_value::<mare_protocol::AgentTerminationReason>(value).ok());
            invalid_output = kind == Some("invalid_output");
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let structured =
                if error.is_none() || kind == Some("save_failed") { v.get("structured").cloned() } else { None };
            let outcome = match (forced, termination_reason, kind, &error) {
                (Some(f), _, _, _) => f,
                (None, Some(mare_protocol::AgentTerminationReason::TurnLimit), _, _)
                | (None, _, Some("max_turns"), _) => Outcome::MaxTurns,
                // exit 3 only when the run *stopped* because of an approval: the turn was aborted
                // and an approval answered `abort` in it; a denial nobody could answer never
                // changes the exit code (a completed turn is 0, an unrelated abort is 1)
                (None, Some(mare_protocol::AgentTerminationReason::Interrupted), _, _)
                | (None, _, Some("aborted"), _)
                    if approval_abort =>
                {
                    Outcome::ApprovalUnavailable
                }
                (None, _, Some("save_failed"), _) => Outcome::SaveFailed,
                // a run a plugin stopped at its limit ends like `--max-turns` (dsh classifies a
                // budget stop with the turn limit: subagent-claude-code/src/run.ts:114-118)
                (None, _, Some("limit"), _) => Outcome::Limit,
                (None, _, _, Some(_)) => Outcome::Error,
                (None, _, _, None) => Outcome::Completed,
            };
            let mut usage = v.get("usage").cloned();
            if let (Some(serde_json::Value::Object(u)), Some(c)) = (usage.as_mut(), run_cost.take()) {
                u.insert("cost".into(), c);
            }
            let stop_reason = v.get("stop_reason").and_then(|s| s.as_str()).map(str::to_string);
            let truncated = v.get("truncated").and_then(|t| t.as_bool()).unwrap_or(false);
            (
                headless::Settled {
                    text,
                    structured,
                    usage,
                    error,
                    termination_reason,
                    truncated,
                    stop_reason,
                    ..Default::default()
                },
                outcome,
            )
        }
        Err(e) => (
            headless::Settled {
                error: Some(event_error("internal", clean_error(&format!("{e:#}")), None)),
                ..Default::default()
            },
            forced.unwrap_or(Outcome::Error),
        ),
    };
    if outcome == Outcome::ApprovalUnavailable
        && (settled.termination_reason == Some(mare_protocol::AgentTerminationReason::Interrupted)
            || settled.error.as_ref().is_none_or(|e| e.code == "aborted" || e.message == "aborted"))
    {
        settled.error =
            Some(event_error("unavailable", "an approval was needed and nobody could answer (denied)", None));
    }
    settled.exit_code = outcome.code();
    settled.reason = outcome.reason().into();
    (settled, invalid_output, save_warning)
}

/// Effort clamping or unsupported-effort notices collected from the host's `llm` service.
async fn effort_adjustment_warnings(host: &Host) -> Vec<String> {
    let mut warnings = Vec::new();
    let Some(llm) = host.service_table("llm") else {
        return warnings;
    };
    let mut seen = std::collections::HashSet::new();
    if let Ok(params_log) = llm.get::<mlua::Function>("params_log")
        && let Ok(mlua::Value::Table(entries)) = params_log.call_async::<mlua::Value>(llm.clone()).await
    {
        for i in 1..=entries.raw_len() {
            if let Ok(mlua::Value::Table(entry)) = entries.raw_get::<mlua::Value>(i) {
                let param = entry.get::<Option<String>>("param").ok().flatten();
                let kind = entry.get::<Option<String>>("kind").ok().flatten();
                if param.as_deref() != Some("effort")
                    || !matches!(kind.as_deref(), Some("clamp" | "as_is_clamped" | "unsupported"))
                {
                    continue;
                }
                let msg = entry.get::<Option<String>>("message").ok().flatten().or_else(|| {
                    let model = entry.get::<Option<String>>("model").ok().flatten()?;
                    let from = entry.get::<Option<String>>("from").ok().flatten()?;
                    let to = entry.get::<Option<String>>("to").ok().flatten();
                    match to {
                        Some(to) if from != to => Some(format!("{model} doesn't support effort {from} — using {to}")),
                        None => Some(format!("{model} doesn't support effort {from} — ignoring effort")),
                        _ => None,
                    }
                });
                if let Some(msg) = msg
                    && seen.insert(msg.clone())
                {
                    warnings.push(msg);
                }
            }
        }
    }
    let lua = host.kernel.lua();
    let Ok(check) = lua
        .load(
            r#"
            local llm = ...
            local m = llm:current()
            if not m then return nil end
            local has_effort = false
            for _, d in ipairs(llm:param_list(m) or {}) do
                if d.id == "effort" then has_effort = true break end
            end
            if not has_effort then
                local sources = mare.config_sources and mare.config_sources() or {}
                local src = sources.effort and sources.effort.layer
                if (src == "cli" or (type(src) == "string" and src:find("^env "))) and mare.config.effort ~= nil then
                    return ("%s doesn't support effort %s — ignoring effort"):format(m.ref, tostring(mare.config.effort))
                end
                return nil
            end
            local raw = llm:raw_effort()
            local eff = llm:effort()
            if raw and eff and raw ~= eff then
                return ("%s doesn't support effort %s — using %s"):format(m.ref, tostring(raw), tostring(eff))
            end
            return nil
            "#,
        )
        .into_function()
    else {
        return warnings;
    };
    if let Ok(Some(msg)) = check.call_async::<Option<String>>(llm).await
        && seen.insert(msg.clone())
    {
        warnings.push(msg);
    }
    warnings
}

/// Stderr notes printed after the settled result: a save-failure warning, effort adjustment
/// warnings, and the resume hint for a persisted session (headless-resume-hint).
#[derive(Default, Clone, Copy)]
struct StderrNotes<'a> {
    save_warning: Option<&'a str>,
    effort_warnings: &'a [String],
    resume_hint: Option<&'a str>,
}

async fn emit_settled_and_denials(
    output: &crate::headless_output::Output,
    json: bool,
    res_ok: bool,
    invalid_output: bool,
    settled: &headless::Settled,
    denials: &[String],
    notes: StderrNotes<'_>,
) -> Result<i32> {
    if json {
        if let Some(e) = &settled.error {
            write_line(output, "turn.failed", serde_json::to_value(headless::TurnFailed { error: e.clone() })?).await;
        }
        write_line(output, "settled", serde_json::to_value(settled)?).await;
    } else if !invalid_output
        && ((settled.exit_code == Outcome::SaveFailed.code() && !settled.text.is_empty())
            || (res_ok && settled.error.is_none()))
    {
        write_out(output, crate::headless_output::Line::Text(settled.text.clone())).await;
    }
    if let Some(code) = settle_stdout_error(output) {
        return Ok(code);
    }
    // what was denied, whatever the exit code
    if !denials.is_empty() {
        let n = denials.len();
        let (s, were) = if n == 1 { ("", "was") } else { ("s", "were") };
        output.stderr(&format!("mare: {n} approval{s} {were} needed and nobody could answer (denied)"));
        for d in denials {
            output.stderr(d);
        }
    }
    for w in notes.effort_warnings {
        output.stderr(&format!("mare: warning: {w}"));
    }
    if let Some(w) = notes.save_warning
        && settled.exit_code != Outcome::SaveFailed.code()
    {
        output.stderr(&format!("mare: warning: {w}"));
    }
    if let Some(e) = &settled.error {
        if settled.exit_code == Outcome::SaveFailed.code() {
            output.stderr(&format!("mare: warning: {}", e.message));
        } else {
            output.stderr(&format!("mare: {}", e.message));
        }
    }
    if let Some(hint) = notes.resume_hint {
        output.stderr(hint);
    }
    Ok(settled.exit_code)
}

fn install_headless_kernel_error_listener(
    host: &Host,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<mlua::Function> {
    let (ctx, owner) = (host.kernel.host_ctx().ok()?, host.kernel.host_owner().ok()?);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::<(String, String)>::new()));
    let f = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |_, ev: mlua::Value| {
        let mlua::Value::Table(t) = ev else {
            return Ok(());
        };
        let plugin = t.get::<Option<String>>("plugin").ok().flatten().unwrap_or_else(|| "?".into());
        let event = t.get::<Option<String>>("event").ok().flatten().unwrap_or_default();
        let what = t.get::<Option<String>>("what").ok().flatten().unwrap_or_else(|| format!("hook `{event}`"));
        let raw_err = t
            .get::<Option<String>>("error")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<String>>(mare_shared::MESSAGE_KEY).ok().flatten())
            .unwrap_or_default();
        if !seen.lock().unwrap_or_else(|e| e.into_inner()).insert((plugin.clone(), what.clone())) {
            return Ok(());
        }
        let cleaned = clean_error(&raw_err);
        let safe_err = mare_shared::ansi::label(&mare_shared::redact::redact_str(&cleaned), usize::MAX);
        let safe_plugin = mare_shared::ansi::label(&plugin, usize::MAX);
        let safe_what = mare_shared::ansi::label(&what, usize::MAX);
        let _ = tx.send(format!("mare: plugin `{safe_plugin}` {safe_what} failed: {safe_err}"));
        Ok(())
    })
    .ok()?;
    host.kernel.host_on(&ctx, owner, "kernel/error", f, mare_kernel::HostOn::default()).ok()
}

/// Observe `agent/child-approval` (`expose = "process"`) in-process so headless denial lines can
/// report the subagent identity and command/path without leaking process-only events over taps.
fn install_headless_child_approval_listener(
    host: &Host,
    child_requests: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, serde_json::Value>>>,
) -> Option<mlua::Function> {
    let (ctx, owner) = (host.kernel.host_ctx().ok()?, host.kernel.host_owner().ok()?);
    let f = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |lua, ev: mlua::Value| {
        if let Ok(payload) = mare_shared::lua::lua_to_json(lua, ev)
            && let Some(req_id) = payload.get("request_id").and_then(|v| v.as_u64())
        {
            child_requests.lock().unwrap_or_else(|e| e.into_inner()).insert(req_id, payload);
        }
        Ok(())
    })
    .ok()?;
    host.kernel.host_on(&ctx, owner, "agent/child-approval", f, mare_kernel::HostOn::default()).ok()
}

async fn run_inner(
    host: Arc<Host>,
    prompt: String,
    json: bool,
    stream_deltas: bool,
    output_schema: Option<serde_json::Value>,
    output: &crate::headless_output::Output,
) -> Result<i32> {
    if let Some(code) = handle_resume_error(&host, json, output).await? {
        return Ok(code);
    }
    let (kernel_err_tx, mut kernel_err_rx) = tokio::sync::mpsc::unbounded_channel();
    let kernel_err_release = install_headless_kernel_error_listener(&host, kernel_err_tx);
    let (tap, mut rx) = setup_tap(&host, json, stream_deltas);
    if json {
        let rec = serde_json::to_value(session_record(&host).await)?;
        write_line(output, "session", rec).await;
    }
    let mut tap_failure = tap.failure.clone();
    let mut state = HeadlessRunState::new(json);
    let child_req_release = install_headless_child_approval_listener(&host, state.child_requests.clone());
    let TurnLoopResult { mut res, forced, mut event_failed, mut abort } =
        run_turn_loop(&host, prompt, output_schema, &mut rx, &mut tap_failure, &mut state, output).await;

    if let Some(abort_done) = abort.take() {
        drain_abort(abort_done, &mut rx, &mut tap_failure, &mut state, output, &mut event_failed, &mut res).await;
    }
    if tap_failure.borrow().is_some() {
        event_failed = true;
        res = Err(anyhow::anyhow!("event stream incomplete: delivery failed"));
        rx.close();
        let _ = host.abort().await;
    } else if !event_failed {
        drain_ready(&mut rx, &mut state, output, &mut res).await;
    }
    let resume_hint = crate::app::resume_hint(&host).await;
    let effort_warnings = effort_adjustment_warnings(&host).await;
    drain_shutdown(host.clone(), &mut rx, &mut tap_failure, &mut state, output, &mut event_failed, &mut res).await;
    if tap_failure.borrow().is_some() {
        event_failed = true;
        res = Err(anyhow::anyhow!("event stream incomplete: delivery failed"));
        rx.close();
    }
    if !event_failed && !output.has_error() {
        drain_flush_lagged(&tap, &mut rx, &mut tap_failure, &mut state, output, &mut event_failed, &mut res).await;
    }
    if tap_failure.borrow().is_some() {
        event_failed = true;
        res = Err(anyhow::anyhow!("event stream incomplete: delivery failed"));
        rx.close();
    }
    if !event_failed && !output.has_error() {
        drain_ready(&mut rx, &mut state, output, &mut res).await;
    }
    // Let any `kernel/error` spawned from `turn/completed` or `app/shutdown` run before releasing.
    tokio::task::yield_now().await;
    if let Some(release) = kernel_err_release {
        let _ = release.call::<()>(());
    }
    if let Some(release) = child_req_release {
        let _ = release.call::<()>(());
    }
    while let Ok(line) = kernel_err_rx.try_recv() {
        output.stderr(&line);
    }
    drop(host);
    if let Some(code) = settle_stdout_error(output) {
        return Ok(code);
    }
    let (settled, invalid_output, save_warning) =
        build_settled(&res, forced, state.approval_abort, &mut state.run_cost);
    let notes = StderrNotes {
        save_warning: save_warning.as_deref(),
        effort_warnings: &effort_warnings,
        resume_hint: resume_hint.as_deref(),
    };
    emit_settled_and_denials(output, json, res.is_ok(), invalid_output, &settled, &state.denials, notes).await
}

/// Widest a denied call's summary goes on its stderr line.
const DENIAL_SUMMARY_WIDTH: usize = 100;

/// `mare: denied <tool>[ (subagent <id>)]: <one-line summary> (<reason or source>)` for an
/// `approval/resolved` nobody answered (prints one declined line per command).
fn denial_line(
    payload: &serde_json::Value,
    requested: Option<&serde_json::Value>,
    child_req: Option<&serde_json::Value>,
    snapshot: Option<&serde_json::Value>,
) -> String {
    let call = payload.get("call");
    let tool = call
        .and_then(|c| c.get("name"))
        .and_then(|n| n.as_str())
        .or_else(|| child_req.and_then(|c| c.get("tool")).and_then(|n| n.as_str()))
        .unwrap_or("tool");
    let safe_request = requested.map(mare_shared::redact::redact_json);
    let safe_child = child_req.map(mare_shared::redact::redact_json);
    let safe_snap = snapshot.map(mare_shared::redact::redact_json);
    let args = safe_request
        .as_ref()
        .and_then(|call| call.get("arguments"))
        .or_else(|| safe_snap.as_ref().and_then(|s| s.get("arguments")));
    fn text<'a>(obj: Option<&'a serde_json::Value>, k: &str) -> Option<&'a str> {
        obj.and_then(|a| a.get(k)).and_then(|v| v.as_str())
    }
    let what = text(args, "command")
        .or_else(|| text(args, "path"))
        .or_else(|| text(args, "file_path"))
        .or_else(|| text(safe_child.as_ref(), "command"))
        .or_else(|| text(safe_child.as_ref(), "path"))
        .or_else(|| text(safe_child.as_ref(), "file_path"))
        .or_else(|| text(safe_snap.as_ref(), "command"))
        .or_else(|| text(safe_snap.as_ref(), "path"))
        .map(str::to_string)
        .or_else(|| args.filter(|a| !a.is_null()).map(|a| a.to_string()))
        .unwrap_or_default();
    let mut one_line = what.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > DENIAL_SUMMARY_WIDTH {
        one_line = one_line.chars().take(DENIAL_SUMMARY_WIDTH - 1).collect::<String>() + "…";
    }
    let subagent = safe_child
        .as_ref()
        .and_then(|c| c.get("origin"))
        .and_then(|o| o.get("agent_id").or_else(|| o.get("label")).or_else(|| o.get("id")).and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (subagent {s})"))
        .unwrap_or_default();
    let why = payload
        .get("reason")
        .and_then(|r| r.as_str())
        .filter(|r| !r.is_empty())
        .or_else(|| {
            payload
                .get("source")
                .and_then(|s| s.as_str())
                .map(|s| if s == "none" { "no interactive responder" } else { s })
        })
        .unwrap_or("no answer");
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("mare:   denied {tool}{subagent}: {one_line} ({why})")
}

#[cfg(test)]
mod tests {
    use super::{DrainContext, HeadlessRunState, drain_until};
    use crate::headless_output::tests::GatedWriter;
    use std::future::Future;
    use std::sync::{Arc, Mutex, mpsc};
    use std::task::Poll;

    use tokio::sync::oneshot;

    #[test]
    fn errors_are_one_line_without_the_lua_traceback() {
        let raw = "runtime error: transport: request failed: error sending request for url (https://x/v1)\n\
                   stack traceback:\n\t[C]: in local 'poll'\n\t...llm.lua:1153: in function <...>";
        assert_eq!(super::clean_error(raw), "transport: request failed: error sending request for url (https://x/v1)");
        assert_eq!(super::clean_error("max turns reached"), "max turns reached");
        let log = mare_kernel::EventLog::new();
        assert!(super::json_event(&log, "turn/started", false));
        assert!(super::json_event(&log, "item/started", false));
        assert!(super::json_event(&log, "item/completed", false));
        assert!(!super::json_event(&log, "item/delta", false) && super::json_event(&log, "item/delta", true));
        // per-listener hook/start / hook/end are not public on the cordis tree (cke-interface.md, A)
        assert!(!super::json_event(&log, "hook/start", false));
        assert!(!super::json_event(&log, "hook/end", false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn flush_completion_does_not_cancel_a_selected_record_waiting_for_stdout_capacity() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let output = crate::headless_output::Output::from_writer(
            GatedWriter::new(lines.clone(), Some(entered_tx), Some(release_rx)),
            None,
        )
        .unwrap();

        let mut first = Box::pin(output.line(crate::headless_output::Line::Event("blocker-1".into())));
        let mut entered_rx = Box::pin(entered_rx);
        tokio::select! {
            biased;
            result = &mut first => panic!("first write unexpectedly completed: {result:?}"),
            _ = &mut entered_rx => {}
        }
        let mut second = Box::pin(output.line(crate::headless_output::Line::Event("blocker-2".into())));
        std::future::poll_fn(|cx| match second.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(result) => panic!("second write unexpectedly completed: {result:?}"),
        })
        .await;

        let log = mare_kernel::EventLog::new();
        let (tap, mut rx) = log.open_headless_cursor(Arc::new(|_| {
            Some(mare_kernel::HeadlessSelection { required: false, selected: true })
        }));
        let mut tap_failure = tap.failure.clone();
        log.admit_json("host/notice", serde_json::json!({ "level": "info", "text": "HEADLESS_DRAIN_RECORD" }))
            .await
            .unwrap();
        let mut state = HeadlessRunState::new(true);
        let mut event_failed = false;
        let mut res = Ok(serde_json::Value::Null);
        let (flush_tx, mut flush_rx) = oneshot::channel();
        {
            let mut drain_context = DrainContext {
                rx: &mut rx,
                tap_failure: &mut tap_failure,
                state: &mut state,
                output: &output,
                event_failed: &mut event_failed,
                res: &mut res,
            };
            let mut drain = Box::pin(drain_until(&mut flush_rx, &mut drain_context, false));
            std::future::poll_fn(|cx| match drain.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => panic!("drain completed before selecting the queued record: {result:?}"),
            })
            .await;

            let _ = flush_tx.send(());
            let flush_cancelled_the_record = std::future::poll_fn(|cx| match drain.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(false),
                Poll::Ready(_) => Poll::Ready(true),
            })
            .await;
            release_tx.send(()).unwrap();
            assert!(!flush_cancelled_the_record, "flush cancelled the selected record acknowledgement");
            assert!(matches!(drain.await, Some(Ok(()))));
        }
        assert!(!event_failed);
        first.await.unwrap();
        second.await.unwrap();

        let written = String::from_utf8(lines.lock().unwrap().clone()).unwrap();
        assert!(written.contains("HEADLESS_DRAIN_RECORD"), "selected output record was lost: {written:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_detects_closed_fifo_and_unix_socket_but_not_closed_pty() {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::net::UnixStream;

        // 1. Open and closed Unix socket pair.
        let (sock_r, sock_w) = UnixStream::pair().unwrap();
        assert!(!super::fifo_or_socket_reader_gone_on_fd(sock_w.as_raw_fd()));
        drop(sock_r);
        assert!(super::fifo_or_socket_reader_gone_on_fd(sock_w.as_raw_fd()));

        // 2. Open and closed pipe (FIFO).
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let pipe_r = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let pipe_w = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        assert!(!super::fifo_or_socket_reader_gone_on_fd(pipe_w.as_raw_fd()));
        drop(pipe_r);
        assert!(super::fifo_or_socket_reader_gone_on_fd(pipe_w.as_raw_fd()));

        // 3. Closed PTY slave must return false so write() reports EIO instead of BrokenPipe.
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) },
            0
        );
        let master_file = unsafe { std::fs::File::from_raw_fd(master) };
        let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
        drop(master_file);
        assert!(!super::fifo_or_socket_reader_gone_on_fd(slave_file.as_raw_fd()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timeout_cancelling_in_flight_write_reports_stdout_io_error_and_exits_1() {
        let _lock = crate::HOST_TEST_LOCK.lock().await;
        let _shutdown_guard = crate::signals::ShutdownStateGuard::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let script = serde_json::json!([{ "text": "delayed", "delay_ms": 5000 }]);
                let host = mare_host::Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Print,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "provider-faux": { "script_json": script.to_string() },
                        },
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();

                let (entered_tx, entered_rx) = oneshot::channel();
                let (release_tx, release_rx) = mpsc::sync_channel(1);
                let (timeout_tx, timeout_rx) = oneshot::channel();
                let stderr_buf = Arc::new(Mutex::new(Vec::new()));
                let output = crate::headless_output::Output::from_writer_with_stderr(
                    GatedWriter::failing(
                        entered_tx,
                        release_rx,
                        std::io::ErrorKind::StorageFull,
                        "No space left on device",
                    ),
                    None,
                    stderr_buf.clone(),
                )
                .unwrap();

                // Release the blocked writer only once `--timeout` enters `host.shutdown()` and
                // emits `app/shutdown`, proving the writer thread error is preserved across
                // cancellation of `run_inner`'s `Output::line` future.
                let release_cb = mare_shared::lua::reg::test_sync_fn(host.lua(), move |_, ()| {
                    let _ = release_tx.send(());
                    Ok(())
                })
                .unwrap();
                let mare = host.lua().globals().get::<mlua::Table>("mare").unwrap();
                let on = mare.get::<mlua::Function>("on").unwrap();
                on.call::<mlua::Value>(("app/shutdown", release_cb)).unwrap();

                let mut run = Box::pin(super::run_with_deadline(
                    host,
                    "hello".into(),
                    true,
                    false,
                    Some(async move {
                        let _ = timeout_rx.await;
                    }),
                    None,
                    &output,
                ));
                tokio::select! {
                    biased;
                    res = &mut run => panic!("headless run finished before initial session write entered gate: {res:?}"),
                    entered = entered_rx => entered.expect("writer gate sender dropped before entering write"),
                }
                // Deterministic barrier: the writer thread is now blocked inside writing the
                // initial `session` record, so firing `--timeout` cancels that in-flight write.
                timeout_tx.send(()).unwrap();
                let code = run.await.unwrap();
                let stderr = String::from_utf8(stderr_buf.lock().unwrap().clone()).unwrap();
                assert_eq!(code, 1, "stdout I/O error across --timeout must exit 1, not 4; stderr={stderr:?}");
                assert!(
                    stderr.contains("failed to write stdout: No space left on device"),
                    "expected raw stdout I/O diagnostic on stderr, got: {stderr:?}"
                );
            })
            .await;
    }

    #[test]
    fn denial_line_maps_none_source_and_uses_child_approval_context() {
        let payload = serde_json::json!({
            "source": "none",
            "child_approval_id": "ca-1"
        });
        let child_req = serde_json::json!({
            "origin": { "agent_id": "worker-1" },
            "tool": "bash",
            "command": "rm -rf /tmp/nonexistent"
        });
        let line = super::denial_line(&payload, None, Some(&child_req), None);
        assert!(line.contains("denied bash"), "missing tool: {line}");
        assert!(line.contains("(subagent worker-1)"), "missing subagent context: {line}");
        assert!(line.contains("rm -rf /tmp/nonexistent"), "missing command: {line}");
        assert!(line.contains("no interactive responder"), "must map source=none: {line}");
        assert!(!line.contains("source: none"), "must not leak raw source=none: {line}");

        let write_payload = serde_json::json!({
            "call": { "name": "write" },
            "source": "none"
        });
        let snapshot = serde_json::json!({
            "kind": "tool",
            "tool": "write",
            "path": "/tmp/foo.txt"
        });
        let line2 = super::denial_line(&write_payload, None, None, Some(&snapshot));
        assert!(line2.contains("denied write"), "missing write tool: {line2}");
        assert!(line2.contains("/tmp/foo.txt"), "missing snapshot path: {line2}");
        assert!(line2.contains("no interactive responder"), "missing source mapping: {line2}");
    }
}
