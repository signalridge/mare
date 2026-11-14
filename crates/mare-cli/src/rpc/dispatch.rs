//! Host → mare requests: one `handle` match over every method (with attachments, prompt
//! dedup and session lookup).

use super::access::ALL_METHODS;
use super::forward_approvals::subscribe_approvals;
use super::forward_ui::forward_ui;
use super::host_tools::{is_policy_hook, register_tool, subscribe_hook};
use super::inbound::inbound_message;
use super::options::{config_describe, options_get, options_set};
use super::*;

/// Attachments → (extra prompt text for files, image blocks).
fn attachments(list: &[proto::Attachment], cwd: &std::path::Path) -> Result<(String, Vec<J>)> {
    let mut text = String::new();
    let mut images = vec![];
    for a in list {
        if let Some(data) = &a.data {
            images.push(
                json!({ "type": "image", "data": data, "mime": a.mime.clone().unwrap_or_else(|| "image/png".into()) }),
            );
            continue;
        }
        let Some(p) = &a.path else { continue };
        let path = if std::path::Path::new(p).is_absolute() { p.into() } else { cwd.join(p) };
        if mare_binding::image::is_image_path(&path) {
            let img = mare_binding::image::load_path(&path, 2000)?;
            images.push(json!({ "type": "image", "data": img.data, "mime": img.mime }));
        } else {
            let body = std::fs::read_to_string(&path)?;
            let _ = write!(text, "\n\n<file path=\"{p}\">\n{body}\n</file>");
        }
    }
    Ok((text, images))
}

/// `prompt` requests seen per (session id, request id): the content (to detect a conflicting
/// reuse) and the answer a repeat gets. Bounded; cleared when full.
type PromptRequests = HashMap<(String, String), (String, J)>;
thread_local! {
    static PROMPT_REQUESTS: RefCell<PromptRequests> = RefCell::new(HashMap::new());
}
const PROMPT_REQUESTS_MAX: usize = 4096;

/// Handle one host → mare request. Errors become JSON-RPC errors.
pub(super) async fn handle(conn: &Rc<Conn>, method: &str, p: &Option<J>) -> Result<J, (i64, String)> {
    let host = &conn.host;
    let internal = |e: anyhow::Error| (codes::INTERNAL_ERROR, e.to_string());
    let invalid = |e: String| (codes::INVALID_PARAMS, e);
    // peer socket (SPEC §5.11): only the default methods unless the session allows more
    if !conn.allowed(method) {
        return Err((
            codes::METHOD_NOT_FOUND,
            format!(
                "`{method}` is not allowed on the peer socket (the session can allow it: peer = {{ allow = {{ \"{method}\" }} }})"
            ),
        ));
    }
    if !ALL_METHODS.contains(&method) {
        return Err((codes::METHOD_NOT_FOUND, format!("unknown method `{method}`")));
    }
    if !conn.initialized.get() && !matches!(method, methods::INITIALIZE | methods::SHUTDOWN) {
        return Err((codes::INVALID_REQUEST, "connection not initialized; call `initialize` first".into()));
    }
    match method {
        methods::INITIALIZE => {
            let ip: proto::InitializeParams = params(p).map_err(invalid)?;
            if let Some(v) = &ip.protocol_version
                && !proto::compatible(v)
            {
                return Err((
                    codes::UNSUPPORTED_VERSION,
                    format!("protocol {v} is not supported (server speaks {})", proto::PROTOCOL_VERSION),
                ));
            }
            conn.timeout
                .set(Duration::from_millis(ip.callback_timeout_ms.unwrap_or(proto::DEFAULT_CALLBACK_TIMEOUT_MS)));
            conn.approval_timeout.set(ip.approval_timeout_ms.map(Duration::from_millis));
            // a peer connection never takes over the session's UI
            let mut caps = ip.capabilities.clone();
            caps.ui &= conn.primary;
            caps.approvals &= conn.primary;
            if caps.ui {
                forward_ui(conn).map_err(|e| internal(e.into()))?;
            }
            if caps.approvals {
                subscribe_approvals(conn).map_err(|e| internal(e.into()))?;
            }
            if !caps.tools {
                conn.active_tool_calls.borrow_mut().clear();
            }
            *conn.caps.borrow_mut() = caps;
            // Admit subsequent pipelined requests before the best-effort session lookup awaits.
            conn.initialized.set(true);
            if let Ok(info) = call_service(host, "session", "info", vec![]).await
                && let Some(id) = info.get("id").and_then(|v| v.as_str())
            {
                *conn.session_id.borrow_mut() = Some(id.to_string());
            }
            let methods: Vec<String> = ALL_METHODS.iter().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect();
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities { methods, callbacks: conn.caps.borrow().clone() },
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::SESSION_NEW => {
            call_service(host, "session", "new", vec![]).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_RESUME => {
            let sp: proto::SessionResumeParams = params_req(p).map_err(invalid)?;
            let path = resolve_session(host, &sp.session).await.map_err(internal)?;
            call_service(host, "session", "load", vec![J::String(path)]).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_FORK => {
            let fp: proto::SessionForkParams = params(p).map_err(invalid)?;
            let args = match fp.before_entry {
                Some(id) => vec![J::String(id)],
                None => vec![J::Null, J::Bool(true)],
            };
            call_service(host, "session", "fork", args).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_LIST => {
            let lp: proto::SessionListParams = params(p).map_err(invalid)?;
            call_service(host, "session", "list", vec![J::Bool(lp.all)]).await.map_err(internal)
        }
        methods::PROMPT => {
            let pp: proto::PromptParams = params_req(p).map_err(invalid)?;
            // A replacement agent must support conditional abort before this connection may own
            // a turn; falling back to a global abort could cancel an unrelated peer's turn.
            if conn.primary && host.kernel.listener_count("frontend/abort-turn") == 0 {
                return Err((codes::INTERNAL_ERROR, "agent does not support turn-scoped cancellation".into()));
            }
            // a blocked startup (`-c` / `--resume` found no session) refuses prompts instead of
            // holding them or running them in a silent new session (SPEC §3.3, §5.3.2); the
            // block lifts with `session.new` / `session.resume`
            if let Some(err) = crate::headless::resume_error(host).await {
                return Err((
                    codes::INTERNAL_ERROR,
                    format!("startup blocked: {err} — session.new or session.resume can fix it"),
                ));
            }
            // idempotency (SPEC §5.8): the same `requestId` in the same session returns the first
            // answer's turn instead of starting another turn
            let dedupe_key = match pp.request_id.as_deref().filter(|r| !r.is_empty()) {
                Some(rid) => {
                    let sid = call_service(host, "session", "info", vec![])
                        .await
                        .ok()
                        .and_then(|i| i.get("id").and_then(J::as_str).map(str::to_string))
                        .unwrap_or_default();
                    let content = serde_json::to_string(&json!({ "text": pp.text, "attachments": pp.attachments }))
                        .unwrap_or_default();
                    let key = (sid, rid.to_string());
                    if let Some((prev_content, prev)) = PROMPT_REQUESTS.with(|m| m.borrow().get(&key).cloned()) {
                        if prev_content != content {
                            return Err((
                                codes::REQUEST_ID_CONFLICT,
                                format!("requestId {rid:?} was already used for a different prompt"),
                            ));
                        }
                        return Ok(prev);
                    }
                    Some((key, content))
                }
                None => None,
            };
            let remember = |v: &J| {
                if let Some((key, content)) = &dedupe_key {
                    let mut first = v.clone();
                    // a repeat reports the original turn, not its (already delivered) result
                    if let Some(o) = first.as_object_mut() {
                        o.remove("result");
                        o.insert("duplicate".into(), J::Bool(true));
                    }
                    PROMPT_REQUESTS.with(|m| {
                        let mut m = m.borrow_mut();
                        if m.len() >= PROMPT_REQUESTS_MAX {
                            m.clear();
                        }
                        m.insert(key.clone(), (content.clone(), first));
                    });
                }
            };
            let (extra, images) = attachments(&pp.attachments, &host.cwd).map_err(internal)?;
            let text = format!("{}{extra}", pp.text);
            if host.is_busy().await {
                host.follow_up_with(&text, json!({ "images": images })).await.map_err(internal)?;
                let v =
                    serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() }).unwrap_or(J::Null);
                remember(&v);
                return Ok(v);
            }
            // the agent tags every event of this run with the turn id (`agent/start`)
            let turn_id = new_turn_id();
            let opts = json!({ "images": images, "turn_id": turn_id });
            // record before running: a retry while this turn is still going is a duplicate too
            remember(&json!({ "started": true, "queued": false, "turnId": turn_id }));
            if pp.wait {
                if conn.output_lost.get() {
                    return Err((codes::INTERNAL_ERROR, "RPC output disconnected".into()));
                }
                let r = host.prompt(&text, opts).await.map_err(internal)?;
                return Ok(json!({ "started": true, "queued": false, "result": r, "turnId": turn_id }));
            }
            let h = host.clone();
            let c = conn.clone();
            tokio::task::spawn_local(async move {
                if !c.output_lost.get() {
                    let _ = h.prompt(&text, opts).await;
                }
            });
            Ok(json!({ "started": true, "queued": false, "turnId": turn_id }))
        }
        methods::STEER => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            host.steer(&tp.text).await.map_err(internal)?;
            Ok(ok())
        }
        methods::FOLLOW_UP => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            host.follow_up(&tp.text).await.map_err(internal)?;
            Ok(ok())
        }
        methods::ABORT => {
            conn.cancel_pending(Some(methods::APPROVAL_REQUEST), "turn cancelled");
            host.abort_with_inputs().await.map_err(internal)
        }
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            options_get(host, gp.keys, gp.describe).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            options_set(host, sp.values).await.map_err(internal)?;
            Ok(ok())
        }
        methods::CONFIG_DESCRIBE => {
            let dp: proto::ConfigDescribeParams = params(p).map_err(invalid)?;
            config_describe(host, dp.keys).await.map_err(internal)
        }
        methods::COMMAND_RUN => {
            let cp: proto::CommandRunParams = params_req(p).map_err(invalid)?;
            if conn.primary && host.kernel.listener_count("frontend/abort-turn") == 0 {
                return Err((codes::INTERNAL_ERROR, "agent does not support turn-scoped cancellation".into()));
            }
            if !cp.text.starts_with('/') {
                return Err((codes::INVALID_PARAMS, "commands start with `/`".into()));
            }
            // TUI-only commands (e.g. /lua runs code in mare's Lua state) are never reachable
            // over RPC or a peer connection (SPEC §5.2 lua-console)
            let local_only = call_service(host, "commands", "local_only", vec![J::String(cp.text.clone())])
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if local_only {
                return Err((codes::INVALID_PARAMS, "this command is only available in the terminal UI".into()));
            }
            host.submit(&cp.text).await;
            Ok(ok())
        }
        methods::STATE_GET => Ok(host.state().await),
        methods::SESSION_MESSAGES => {
            let m = call_service(host, "agent", "messages", vec![]).await.map_err(internal)?;
            let messages = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            Ok(serde_json::to_value(proto::SessionMessagesResult { messages }).unwrap_or(J::Null))
        }
        methods::SESSION_ENTRIES => {
            let e = call_service(host, "session", "entries", vec![]).await.map_err(internal)?;
            let leaf = call_service(host, "session", "leaf", vec![]).await.map_err(internal)?;
            let entries = match e {
                J::Array(a) => a,
                _ => vec![],
            };
            let leaf = leaf.as_str().map(str::to_string);
            Ok(serde_json::to_value(proto::SessionEntriesResult { entries, leaf }).unwrap_or(J::Null))
        }
        methods::MODELS_LIST => {
            let m = call_service(host, "llm", "models", vec![]).await.map_err(internal)?;
            let cur = call_service(host, "llm", "current", vec![]).await.unwrap_or(J::Null);
            let models = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            let current = cur.get("ref").and_then(|v| v.as_str()).map(str::to_string);
            Ok(serde_json::to_value(proto::ModelsListResult { models, current }).unwrap_or(J::Null))
        }
        methods::COMPACT => {
            let cp: proto::CompactParams = params(p).map_err(invalid)?;
            let r = call_service(host, "compact", "run", vec![cp.instructions.map(J::String).unwrap_or(J::Null)])
                .await
                .map_err(internal)?;
            Ok(json!({ "ok": !r.is_null() && r != J::Bool(false) }))
        }
        methods::SHUTDOWN => {
            conn.cancel_pending(None, "shutdown");
            conn.shutdown.set(true);
            Ok(ok())
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            *conn.event_filter.write().expect("event filter poisoned") =
                EventFilter { include: ep.include, exclude: ep.exclude.unwrap_or_default() };
            Ok(ok())
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
            for t in tp.tools {
                register_tool(conn, t).await.map_err(|e| internal(e.into()))?;
            }
            Ok(ok())
        }
        methods::HOOKS_SUBSCRIBE => {
            let hp: proto::HooksSubscribeParams = params_req(p).map_err(invalid)?;
            if !conn.caps.borrow().hooks && hp.hooks.iter().any(|h| is_policy_hook(h.mode)) {
                return Err(invalid("policy hook subscription requires capabilities.hooks".into()));
            }

            if let Some(hook) = hp.hooks.iter().find(|hook| host.kernel.is_local_event(&hook.event)) {
                return Err(invalid(format!("private process-local hook: {}", hook.event)));
            }
            for h in hp.hooks {
                subscribe_hook(conn, h).map_err(|e| internal(e.into()))?;
            }
            Ok(ok())
        }
        methods::PEER_INFO => {
            let me = mare_binding::peers::self_entry().unwrap_or(J::Null);
            let info = proto::PeerInfo {
                name: me.get("name").and_then(J::as_str).unwrap_or("mare").to_string(),
                pid: std::process::id(),
                cwd: host.cwd.to_string_lossy().into_owned(),
                version: env!("CARGO_PKG_VERSION").into(),
                allowed: ALL_METHODS.iter().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect(),
            };
            Ok(serde_json::to_value(info).unwrap_or(J::Null))
        }
        methods::OUTPUT_BACKENDS
        | methods::OUTPUT_SPILL
        | methods::OUTPUT_READ
        | methods::OUTPUT_RELEASE
        | methods::OUTPUT_SPILL_BYTES
        | methods::OUTPUT_READ_BYTES => {
            let request = super::output::parse(method, p).map_err(invalid)?;
            super::output::output(conn, request).await.map_err(internal)
        }
        methods::STATUS_GET => call_service(host, "status", "get", vec![]).await.map_err(internal),
        methods::PEER_MESSAGE => {
            let mp: proto::PeerMessageParams = params_req(p).map_err(invalid)?;
            if mp.notify_when_idle {
                conn.idle_waiters.set(conn.idle_waiters.get() + 1);
            }
            let status = inbound_message(conn, mp).await?;
            Ok(serde_json::to_value(status).unwrap_or(J::Null))
        }
        methods::PEER_NOTIFY_WHEN_IDLE => {
            conn.idle_waiters.set(conn.idle_waiters.get() + 1);
            Ok(ok())
        }
        other => Err((codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}

/// A session path, or an id / id-prefix looked up in the session list.
async fn resolve_session(host: &Host, s: &str) -> Result<String> {
    if std::path::Path::new(s).is_file() {
        return Ok(s.to_string());
    }
    let list = call_service(host, "session", "list", vec![J::Bool(true)]).await?;
    for e in list.as_array().into_iter().flatten() {
        let id = e.get("id").or_else(|| e.pointer("/header/id")).and_then(|v| v.as_str()).unwrap_or("");
        let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if !s.is_empty() && (id.starts_with(s) || path.contains(s)) {
            return Ok(path.to_string());
        }
    }
    anyhow::bail!("no session matches `{s}`")
}
