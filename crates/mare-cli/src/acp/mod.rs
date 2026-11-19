//! ACP server (`mare acp`): Agent Client Protocol over stdio via the `agent-client-protocol`
//! crate. The protocol connection runs on its own thread; mare hosts (one per ACP session) stay
//! on the main LocalSet (actor model) and are driven through channels.

mod approvals;
mod helpers;
mod turns;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthenticateRequest, AuthenticateResponse, CancelNotification, CloseSessionRequest,
    CloseSessionResponse, Implementation, InitializeRequest, InitializeResponse, ListSessionsRequest,
    ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, McpCapabilities, McpServer, NewSessionRequest,
    NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse, ResumeSessionRequest, ResumeSessionResponse,
    SessionCapabilities, SessionCloseCapabilities, SessionConfigOption, SessionConfigOptionValue,
    SessionListCapabilities, SessionResumeCapabilities, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    StopReason,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, JsonRpcResponse, Stdio};
use anyhow::Result;
use serde_json::{Map, Value as J, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

use crate::rpc::call_service;
use helpers::{
    config_options, extract_prompt, find_session, image_refusal, list_sessions, messages_to_updates, resolve_cwd,
    same_directory, send_update, set_config_option, translate_mcp_servers,
};
use turns::{PROMPT_DRAIN_TIMEOUT, TurnCancels, close_until_confirmed, drain_prompt_forwarder, spawn_prompt_forwarder};

enum AcpErr {
    InvalidParams(String),
    Internal(String),
}

impl AcpErr {
    fn into_rpc(self) -> agent_client_protocol::Error {
        match self {
            Self::InvalidParams(msg) => agent_client_protocol::Error::invalid_params().data(msg),
            Self::Internal(msg) => agent_client_protocol::Error::internal_error().data(msg),
        }
    }

    fn project(self, host: &Host) -> Self {
        let Some(proj) = mare_shared::wire_projection::active_projector(host.lua()) else {
            return self;
        };
        match self {
            Self::InvalidParams(msg) => Self::InvalidParams(proj.project_str(&msg)),
            Self::Internal(msg) => Self::Internal(proj.project_str(&msg)),
        }
    }
}

struct RestoredSession {
    config_options: Vec<SessionConfigOption>,
    updates: Vec<J>,
}

enum Req {
    NewSession {
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        mcp_servers: Vec<McpServer>,
        conn: ConnectionTo<Client>,
        reply: oneshot::Sender<Result<(String, Vec<SessionConfigOption>), AcpErr>>,
    },
    RestoreSession {
        session_id: String,
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        mcp_servers: Vec<McpServer>,
        replay: bool,
        conn: ConnectionTo<Client>,
        reply: oneshot::Sender<Result<RestoredSession, AcpErr>>,
    },
    ListSessions {
        cwd: Option<PathBuf>,
        cursor: Option<String>,
        reply: oneshot::Sender<Result<ListSessionsResponse, AcpErr>>,
    },
    CloseSession {
        session: String,
        reply: oneshot::Sender<Result<(), AcpErr>>,
    },
    SetConfigOption {
        session: String,
        config_id: String,
        value: SessionConfigOptionValue,
        reply: oneshot::Sender<Result<Vec<SessionConfigOption>, AcpErr>>,
    },
    Prompt {
        session: String,
        text: String,
        images: Vec<J>,
        content: Vec<J>,
        updates: mpsc::Sender<J>,
        /// the session's turn token when the protocol thread accepted the prompt
        turn_cancel: CancellationToken,
        reply: oneshot::Sender<Result<String, AcpErr>>,
    },
}

fn try_enqueue_req<T>(tx: &mpsc::Sender<Req>, req: Req, responder: Responder<T>) -> Option<Responder<T>>
where
    T: serde::Serialize + JsonRpcResponse,
{
    match tx.try_send(req) {
        Ok(()) => Some(responder),
        Err(mpsc::error::TrySendError::Full(_)) => {
            let _ = responder.respond_with_error(AcpErr::Internal("mare: ACP request queue full".into()).into_rpc());
            None
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            let _ = channel_closed(responder);
            None
        }
    }
}

fn send_reply<T>(responder: Responder<T>, res: Result<T, AcpErr>) -> agent_client_protocol::Result<()>
where
    T: serde::Serialize + JsonRpcResponse,
{
    match res {
        Ok(val) => responder.respond(val),
        Err(err) => responder.respond_with_error(err.into_rpc()),
    }
}

fn channel_closed<T>(responder: Responder<T>) -> agent_client_protocol::Result<()>
where
    T: serde::Serialize + JsonRpcResponse,
{
    responder.respond_with_error(agent_client_protocol::Error::internal_error())
}

#[allow(clippy::too_many_arguments)]
fn handle_restore_request<T, F>(
    tx: &mpsc::Sender<Req>,
    session_id: String,
    cwd: PathBuf,
    additional_directories: Vec<PathBuf>,
    mcp_servers: Vec<McpServer>,
    replay: bool,
    conn: ConnectionTo<Client>,
    responder: Responder<T>,
    make_response: F,
) -> agent_client_protocol::Result<()>
where
    T: serde::Serialize + JsonRpcResponse + Send + 'static,
    F: FnOnce(Vec<SessionConfigOption>) -> T + Send + 'static,
{
    let (rtx, rrx) = oneshot::channel();
    let Some(responder) = try_enqueue_req(
        tx,
        Req::RestoreSession {
            session_id: session_id.clone(),
            cwd,
            additional_directories,
            mcp_servers,
            replay,
            conn: conn.clone(),
            reply: rtx,
        },
        responder,
    ) else {
        return Ok(());
    };
    // the connection dispatches one handler at a time: stream any replay updates before
    // answering so the response lands strictly after the replay batch
    tokio::spawn(async move {
        let _ = match rrx.await {
            Ok(Ok(restored)) => {
                for u in restored.updates {
                    send_update(&conn, &session_id, u);
                }
                responder.respond(make_response(restored.config_options))
            }
            Ok(Err(e)) => responder.respond_with_error(e.into_rpc()),
            Err(_) => channel_closed(responder),
        };
    });
    Ok(())
}

/// Protocol side (separate thread, Send world).
async fn serve(tx: mpsc::Sender<Req>, cancels: TurnCancels) -> agent_client_protocol::Result<()> {
    let prompt_cancels = cancels.clone();
    let tx_new = tx.clone();
    let tx_load = tx.clone();
    let tx_resume = tx.clone();
    let tx_list = tx.clone();
    let tx_close = tx.clone();
    let tx_cfg = tx.clone();
    let tx_prompt = tx;

    Agent
        .v1()
        .name("mare")
        .on_receive_request(
            async move |init: InitializeRequest, responder, _conn| {
                let caps = AgentCapabilities::new()
                    .load_session(true)
                    .mcp_capabilities(McpCapabilities::new().http(true))
                    .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
                    .session_capabilities(
                        SessionCapabilities::new()
                            .list(SessionListCapabilities::new())
                            .resume(SessionResumeCapabilities::new())
                            .close(SessionCloseCapabilities::new()),
                    );
                responder.respond(
                    InitializeResponse::new(init.protocol_version)
                        .agent_info(Implementation::new("mare", env!("CARGO_PKG_VERSION")))
                        .agent_capabilities(caps),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_auth: AuthenticateRequest, responder, _conn| responder.respond(AuthenticateResponse::new()),
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, conn| {
                let (rtx, rrx) = oneshot::channel();
                let Some(responder) = try_enqueue_req(
                    &tx_new,
                    Req::NewSession {
                        cwd: req.cwd,
                        additional_directories: req.additional_directories,
                        mcp_servers: req.mcp_servers,
                        conn,
                        reply: rtx,
                    },
                    responder,
                ) else {
                    return Ok(());
                };
                // the connection dispatches one handler at a time: answer from a task, so a
                // busy session actor never holds up later messages (other requests, cancels)
                tokio::spawn(async move {
                    let _ = match rrx.await {
                        Ok(Ok((id, opts))) => responder.respond(NewSessionResponse::new(id).config_options(opts)),
                        Ok(Err(e)) => responder.respond_with_error(e.into_rpc()),
                        Err(_) => channel_closed(responder),
                    };
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, conn| {
                handle_restore_request(
                    &tx_load,
                    req.session_id.to_string(),
                    req.cwd,
                    req.additional_directories,
                    req.mcp_servers,
                    true,
                    conn,
                    responder,
                    |opts| LoadSessionResponse::new().config_options(opts),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ResumeSessionRequest, responder, conn| {
                handle_restore_request(
                    &tx_resume,
                    req.session_id.to_string(),
                    req.cwd,
                    req.additional_directories,
                    req.mcp_servers,
                    false,
                    conn,
                    responder,
                    |opts| ResumeSessionResponse::new().config_options(opts),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ListSessionsRequest, responder, _conn| {
                let (rtx, rrx) = oneshot::channel();
                let Some(responder) =
                    try_enqueue_req(&tx_list, Req::ListSessions { cwd: req.cwd, cursor: req.cursor, reply: rtx }, responder)
                else {
                    return Ok(());
                };
                // the connection dispatches one handler at a time: answer from a task, so a
                // busy session actor never holds up later messages (other requests, cancels)
                tokio::spawn(async move {
                    let _ = match rrx.await {
                        Ok(res) => send_reply(responder, res),
                        Err(_) => channel_closed(responder),
                    };
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: CloseSessionRequest, responder, _conn| {
                let (rtx, rrx) = oneshot::channel();
                let Some(responder) = try_enqueue_req(
                    &tx_close,
                    Req::CloseSession { session: req.session_id.to_string(), reply: rtx },
                    responder,
                ) else {
                    return Ok(());
                };
                // the connection dispatches incoming messages one handler at a time: await the
                // close result in a separate task so slow session shutdown never blocks other
                // sessions' requests or approval replies
                tokio::spawn(async move {
                    let _ = match rrx.await {
                        Ok(Ok(())) => responder.respond(CloseSessionResponse::new()),
                        Ok(Err(e)) => responder.respond_with_error(e.into_rpc()),
                        Err(_) => channel_closed(responder),
                    };
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, _conn| {
                let (rtx, rrx) = oneshot::channel();
                let Some(responder) = try_enqueue_req(
                    &tx_cfg,
                    Req::SetConfigOption {
                        session: req.session_id.to_string(),
                        config_id: req.config_id.to_string(),
                        value: req.value,
                        reply: rtx,
                    },
                    responder,
                ) else {
                    return Ok(());
                };
                // the connection dispatches incoming messages one handler at a time: await the
                // result in a separate task so a slow config switch (e.g. compaction on model
                // change) never blocks other sessions' requests, approvals, or cancel
                tokio::spawn(async move {
                    let _ = match rrx.await {
                        Ok(Ok(opts)) => responder.respond(SetSessionConfigOptionResponse::new(opts)),
                        Ok(Err(e)) => responder.respond_with_error(e.into_rpc()),
                        Err(_) => channel_closed(responder),
                    };
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, conn| {
                let extracted = match extract_prompt(&req.prompt) {
                    Ok(v) => v,
                    Err(msg) => return responder.respond_with_error(AcpErr::InvalidParams(msg).into_rpc()),
                };
                let session = req.session_id.to_string();
                // taken in dispatch order: a later `session/cancel` covers this prompt even before
                // the session actor starts it; an unknown session gets a token nobody cancels
                let turn_cancel = prompt_cancels.current(&session).unwrap_or_default();
                let (utx, mut urx) = mpsc::channel::<J>(mare_kernel::SESSION_LOG_CAPACITY);
                let (rtx, mut rrx) = oneshot::channel();
                let Some(responder) = try_enqueue_req(
                    &tx_prompt,
                    Req::Prompt {
                        session: session.clone(),
                        text: extracted.text,
                        images: extracted.images,
                        content: extracted.content,
                        updates: utx,
                        turn_cancel,
                        reply: rtx,
                    },
                    responder,
                ) else {
                    return Ok(());
                };
                // the connection dispatches incoming messages one handler at a time: run the turn in
                // its own task so `session/cancel` (and other requests) are handled meanwhile
                tokio::spawn(async move {
                    let stop = loop {
                        tokio::select! {
                            Some(u) = urx.recv() => send_update(&conn, &session, u),
                            r = &mut rrx => break r.unwrap_or_else(|_| Err(AcpErr::Internal("mare: prompt task ended unexpectedly".into()))),
                        }
                    };
                    while let Ok(u) = urx.try_recv() {
                        send_update(&conn, &session, u);
                    }
                    let stop = match stop {
                        Ok(s) => s,
                        Err(err) => return responder.respond_with_error(err.into_rpc()),
                    };
                    let reason = match stop.as_str() {
                        "cancelled" => StopReason::Cancelled,
                        "max_tokens" => StopReason::MaxTokens,
                        _ => StopReason::EndTurn,
                    };
                    responder.respond(PromptResponse::new(reason))
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: CancelNotification, _conn| {
                cancels.cancel(&n.session_id.to_string());
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}

fn build_session_config(mut base: J, mcp_servers: Map<String, J>) -> J {
    if mcp_servers.is_empty() {
        return base;
    }
    let root = base.as_object_mut();
    if let Some(root) = root {
        let plugins = root.entry("plugins").or_insert_with(|| json!({}));
        if let Some(plugins_obj) = plugins.as_object_mut() {
            let mcp = plugins_obj.entry("mcp").or_insert_with(|| json!({}));
            if let Some(mcp_obj) = mcp.as_object_mut() {
                let servers = mcp_obj.entry("servers").or_insert_with(|| json!({}));
                if let Some(servers_obj) = servers.as_object_mut() {
                    for (k, v) in mcp_servers {
                        servers_obj.insert(k, v);
                    }
                }
            }
        }
    }
    base
}

fn session_trust(opts: &HostOptions, cwd: &std::path::Path) -> bool {
    if opts.no_user_plugins {
        return false;
    }
    if opts.args.get("trust_source").and_then(|v| v.as_str()) == Some("cli") {
        return opts.args.get("trust").and_then(|v| v.as_str()) == Some("trusted");
    }
    mare_config::trust::resolve(cwd, false)
}

fn session_args(opts: &HostOptions, trusted: bool, resume: Option<&str>) -> J {
    let mut args = opts.args.clone();
    if let Some(obj) = args.as_object_mut() {
        obj.insert("trust".into(), J::String(if trusted { "trusted" } else { "untrusted" }.into()));
        if obj.get("trust_source").and_then(|v| v.as_str()) != Some("cli") {
            obj.insert("trust_source".into(), J::String(if trusted { "saved" } else { "none" }.into()));
        }
        if let Some(r) = resume {
            obj.insert("resume".into(), J::String(r.to_string()));
        }
    }
    args
}

async fn start_host(
    base_opts: &HostOptions,
    cwd: PathBuf,
    mcp_servers: Map<String, J>,
    resume: Option<&str>,
    strict_config: bool,
) -> Result<Arc<Host>, AcpErr> {
    let trusted = session_trust(base_opts, &cwd);
    let o = HostOptions {
        cwd,
        mode: Mode::Acp,
        config: build_session_config(base_opts.config.clone(), mcp_servers),
        load_init: base_opts.load_init,
        project_trusted: trusted,
        args: session_args(base_opts, trusted, resume),
        no_user_plugins: base_opts.no_user_plugins,
    };
    let host = Host::new(o).await.map_err(|e| AcpErr::Internal(e.to_string()))?;
    if let Err(msg) = crate::report_config_warnings(&host, strict_config) {
        let err = AcpErr::InvalidParams(msg).project(&host);
        host.shutdown().await;
        return Err(err);
    }
    if let Some(msg) = host.config_error() {
        let err = AcpErr::Internal(msg).project(&host);
        host.shutdown().await;
        return Err(err);
    }
    crate::report_plugin_warnings(&host);
    if let Err(e) = crate::settle_headless_trust(&host).await {
        let err = AcpErr::Internal(format!("{e:#}")).project(&host);
        host.shutdown().await;
        return Err(err);
    }
    if resume.is_some()
        && let Some(err) = crate::headless::resume_error(&host).await
    {
        let err = AcpErr::InvalidParams(err).project(&host);
        host.shutdown().await;
        return Err(err);
    }
    Ok(host)
}

type ConfigMutation = (String, SessionConfigOptionValue, oneshot::Sender<Result<Vec<SessionConfigOption>, AcpErr>>);

struct SessionEntry {
    host: Arc<Host>,
    cancel: CancellationToken,
    config_tx: mpsc::UnboundedSender<ConfigMutation>,
}

impl SessionEntry {
    fn new(host: Arc<Host>, cancel: CancellationToken) -> Self {
        let (config_tx, mut config_rx) = mpsc::unbounded_channel::<ConfigMutation>();
        let cfg_host = host.clone();
        // Serialize config mutations per session in receive order without blocking other sessions.
        tokio::task::spawn_local(async move {
            while let Some((config_id, value, reply)) = config_rx.recv().await {
                // a config mutation reaches the plugin tree: it waits out a reload in progress
                // (prompts wait in Host::frontend, cancel does not wait)
                cfg_host.kernel.reload_barrier().await;
                let res = set_config_option(&cfg_host, &config_id, &value)
                    .await
                    .map_err(|e| AcpErr::InvalidParams(e).project(&cfg_host));
                let _ = reply.send(res);
            }
        });
        Self { host, cancel, config_tx }
    }
}

async fn session_id_of(host: &Host) -> Option<String> {
    call_service(host, "session", "info", vec![])
        .await
        .ok()
        .and_then(|v| v.get("id").and_then(|s| s.as_str()).map(str::to_string))
        .filter(|s| !s.is_empty())
}

pub async fn run(opts: HostOptions, strict_config: bool) -> Result<i32> {
    if strict_config {
        let warnings = mare_config::env_warnings();
        if !warnings.is_empty() {
            eprintln!("mare: configuration warnings (--strict-config): {}", warnings.join("; "));
            return Ok(2);
        }
    }
    let (tx, mut rx) = mpsc::channel::<Req>(256);
    let cancels = TurnCancels::default();
    let proto_cancels = cancels.clone();
    let proto = std::thread::Builder::new().name("mare-acp".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("acp runtime");
        if let Err(e) = rt.block_on(serve(tx, proto_cancels)) {
            eprintln!("mare acp: {e:?}");
        }
    })?;
    let mut sessions: HashMap<String, SessionEntry> = HashMap::new();
    let mut closing: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let (close_done_tx, mut close_done_rx) = mpsc::unbounded_channel::<String>();
    loop {
        let req = tokio::select! {
            biased;
            Some(sid) = close_done_rx.recv() => {
                closing.remove(&sid);
                continue;
            }
            req = rx.recv() => {
                let Some(req) = req else { break; };
                req
            }
        };
        match req {
            Req::NewSession { cwd, additional_directories, mcp_servers, conn, reply } => {
                if !additional_directories.is_empty() {
                    let _ = reply.send(Err(AcpErr::InvalidParams("additionalDirectories is not supported".into())));
                    continue;
                }
                let cwd = match resolve_cwd(&cwd, &opts.cwd) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e)));
                        continue;
                    }
                };
                let mcp = match translate_mcp_servers(&mcp_servers, &cwd) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e)));
                        continue;
                    }
                };
                match start_host(&opts, cwd, mcp, None, strict_config).await {
                    Ok(host) => {
                        let Some(id) = session_id_of(&host).await else {
                            host.shutdown().await;
                            let _ =
                                reply.send(Err(AcpErr::Internal("session service did not return a session id".into())));
                            continue;
                        };
                        let cancel = CancellationToken::new();
                        if let Err(e) = approvals::install(&host, &id, &conn, cancel.clone()) {
                            let err = AcpErr::Internal(e.to_string()).project(&host);
                            host.shutdown().await;
                            let _ = reply.send(Err(err));
                            continue;
                        }
                        let cfg_opts = config_options(&host).await;
                        cancels.open(&id);
                        sessions.insert(id.clone(), SessionEntry::new(host, cancel));
                        let _ = reply.send(Ok((id, cfg_opts)));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Req::RestoreSession { session_id, cwd, additional_directories, mcp_servers, replay, conn, reply } => {
                if !additional_directories.is_empty() {
                    let _ = reply.send(Err(AcpErr::InvalidParams("additionalDirectories is not supported".into())));
                    continue;
                }
                let cwd = match resolve_cwd(&cwd, &opts.cwd) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e)));
                        continue;
                    }
                };
                if sessions.contains_key(&session_id) {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("session is already active: {session_id}"))));
                    continue;
                }
                if closing.contains_key(&session_id) {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("session is closing: {session_id}"))));
                    continue;
                }
                let Some(persisted) = find_session(&session_id) else {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("session is not resumable: {session_id}"))));
                    continue;
                };
                if !same_directory(&persisted.cwd, &cwd) {
                    let _ = reply
                        .send(Err(AcpErr::InvalidParams(format!("session cwd does not match: {}", cwd.display()))));
                    continue;
                }
                let mcp = match translate_mcp_servers(&mcp_servers, &cwd) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e)));
                        continue;
                    }
                };
                let path_str = persisted.path.to_string_lossy().into_owned();
                match start_host(&opts, cwd, mcp, Some(&path_str), strict_config).await {
                    Ok(host) => {
                        if session_id_of(&host).await.as_deref() != Some(session_id.as_str()) {
                            host.shutdown().await;
                            let _ = reply.send(Err(AcpErr::Internal("resumed session id mismatch".into())));
                            continue;
                        }
                        let mut updates = if replay {
                            match call_service(&host, "agent", "messages", vec![]).await {
                                Ok(J::Array(msgs)) => messages_to_updates(&msgs),
                                Ok(_) => Vec::new(),
                                Err(e) => {
                                    let err = AcpErr::Internal(e.to_string()).project(&host);
                                    host.shutdown().await;
                                    let _ = reply.send(Err(err));
                                    continue;
                                }
                            }
                        } else {
                            Vec::new()
                        };
                        if let Some(proj) = mare_shared::wire_projection::active_projector(host.lua()) {
                            for u in &mut updates {
                                proj.project_json(u);
                            }
                        }
                        let cancel = CancellationToken::new();
                        if let Err(e) = approvals::install(&host, &session_id, &conn, cancel.clone()) {
                            let err = AcpErr::Internal(e.to_string()).project(&host);
                            host.shutdown().await;
                            let _ = reply.send(Err(err));
                            continue;
                        }
                        let cfg_opts = config_options(&host).await;
                        cancels.open(&session_id);
                        sessions.insert(session_id, SessionEntry::new(host, cancel));
                        let _ = reply.send(Ok(RestoredSession { config_options: cfg_opts, updates }));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Req::ListSessions { cwd, cursor, reply } => {
                let mut active: HashSet<String> = sessions.keys().cloned().collect();
                active.extend(closing.keys().cloned());
                let res = list_sessions(cwd.as_deref(), cursor.as_deref(), &active).map_err(AcpErr::InvalidParams);
                let _ = reply.send(res);
            }
            Req::CloseSession { session, reply } => {
                let Some(entry) = sessions.remove(&session) else {
                    let msg = if closing.contains_key(&session) {
                        format!("session is already closing: {session}")
                    } else {
                        format!("unknown session `{session}`")
                    };
                    let _ = reply.send(Err(AcpErr::InvalidParams(msg)));
                    continue;
                };
                entry.cancel.cancel();
                cancels.close(&session);
                let done_tx = close_done_tx.clone();
                let sid = session.clone();
                let handle = tokio::task::spawn_local(async move {
                    let _ = entry.host.abort().await;
                    let host = entry.host.clone();
                    let attempt = || {
                        let host = host.clone();
                        let sid = sid.clone();
                        async move {
                            let report = host.shutdown_report().await;
                            if report.stop_unconfirmed() {
                                Err(mare_shared::wire_projection::project_str(
                                    host.lua(),
                                    &format!(
                                        "stop_unconfirmed: session `{sid}` did not confirm stop (tasks: {:?}, trees: {:?})",
                                        report.unconfirmed_tasks, report.unconfirmed_trees
                                    ),
                                ))
                            } else {
                                Ok(())
                            }
                        }
                    };
                    // the session stays "closing" (refusing resume / a second close) until a stop
                    // is confirmed, then it is released
                    close_until_confirmed(
                        attempt,
                        |res| {
                            let _ = reply.send(res.map_err(AcpErr::Internal));
                        },
                        || {
                            let _ = done_tx.send(sid.clone());
                        },
                    )
                    .await;
                });
                closing.insert(session, handle);
            }
            Req::SetConfigOption { session, config_id, value, reply } => {
                let Some(entry) = sessions.get(&session) else {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("unknown session `{session}`"))));
                    continue;
                };
                if let Err(mpsc::error::SendError((_, _, reply))) = entry.config_tx.send((config_id, value, reply)) {
                    let _ = reply.send(Err(AcpErr::Internal("session config worker closed".into())));
                }
            }
            Req::Prompt { session, text, images, content, updates, turn_cancel, reply } => {
                let Some(entry) = sessions.get(&session) else {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("unknown session `{session}`"))));
                    continue;
                };
                // cancelled while it waited in the queue: never start it
                if turn_cancel.is_cancelled() {
                    let _ = reply.send(Ok("cancelled".into()));
                    continue;
                }
                let host = entry.host.clone();
                tokio::task::spawn_local(async move {
                    // refused before anything is queued or saved
                    if !images.is_empty()
                        && let Err(err) = image_refusal(&host).await
                    {
                        let _ = reply.send(Err(err.project(&host)));
                        return;
                    }
                    let cursor = host
                        .kernel
                        .open_cursor(std::sync::Arc::new(|name| helpers::handles_event(name).then_some(true)));
                    let stop_tap = CancellationToken::new();
                    let fwd = spawn_prompt_forwarder(cursor, updates, stop_tap.clone());
                    let mut prompt_opts = json!({ "source": "acp" });
                    if !images.is_empty() {
                        prompt_opts["images"] = json!(images);
                    }
                    if !content.is_empty() {
                        prompt_opts["content"] = json!(content);
                    }
                    let run = host.prompt(&text, prompt_opts);
                    tokio::pin!(run);
                    let res = tokio::select! {
                        res = &mut run => res,
                        _ = turn_cancel.cancelled() => {
                            let _ = host.abort().await;
                            run.await
                        }
                    };
                    let stop: Result<String, AcpErr> = match &res {
                        Err(e) => Err(AcpErr::Internal(e.to_string())),
                        Ok(v) if v["error"] == "aborted" => Ok("cancelled".into()),
                        Ok(v) if v["error"].is_string() => {
                            Err(AcpErr::Internal(v["error"].as_str().unwrap_or("error").to_string()))
                        }
                        Ok(v)
                            if v["messages"]
                                .as_array()
                                .and_then(|m| m.last())
                                .map(|m| m["stop_reason"] == "length")
                                .unwrap_or(false) =>
                        {
                            Ok("max_tokens".into())
                        }
                        _ => Ok("end_turn".into()),
                    };
                    // Close the tap producer and drain all queued updates before sending the final reply.
                    let stop = match drain_prompt_forwarder(&stop_tap, fwd, PROMPT_DRAIN_TIMEOUT).await {
                        Ok(()) => stop,
                        Err(e) => Err(AcpErr::Internal(e)),
                    };
                    let _ = reply.send(stop.map_err(|e| e.project(&host)));
                });
            }
        }
    }
    for (_, entry) in sessions {
        entry.cancel.cancel();
        let _ = entry.host.abort().await;
        entry.host.shutdown().await;
    }
    for (_, handle) in closing {
        let _ = handle.await;
    }
    let _ = proto.join();
    Ok(0)
}
