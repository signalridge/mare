//! ACP server (`mare acp`): Agent Client Protocol over stdio via the `agent-client-protocol`
//! crate. The protocol connection runs on its own thread; mare hosts (one per ACP session) stay
//! on the main LocalSet (actor model) and are driven through channels.

mod approvals;
mod helpers;
mod turns;
mod wire;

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

use mare_host::{Host, HostManager, HostOptions, SessionError};
use mare_shared::ui::Mode;

use crate::rpc::call_service;
use helpers::{
    config_options, extract_prompt, find_session, image_refusal, list_sessions, messages_to_updates, resolve_cwd,
    same_directory, set_config_option, translate_mcp_servers,
};
use mare_shared::wire_projection::WireProjector;
use turns::{PROMPT_DRAIN_TIMEOUT, TurnCancels, drain_prompt_forwarder, spawn_prompt_forwarder};
use wire::{send_reply, send_update};

enum AcpErr {
    InvalidParams(String),
    Internal(String),
    Scoped(Box<Self>, Vec<WireProjector>),
}

impl AcpErr {
    fn into_rpc(self) -> agent_client_protocol::Error {
        match self {
            Self::InvalidParams(msg) => agent_client_protocol::Error::invalid_params().data(msg),
            Self::Internal(msg) => agent_client_protocol::Error::internal_error().data(msg),
            Self::Scoped(error, projectors) => wire::project_error(error.into_rpc(), &projectors),
        }
    }

    fn with_projector(self, host: &Host) -> Self {
        self.with_hook(mare_shared::wire_projection::hook(host.lua()))
    }

    fn with_hook(self, projector: Option<WireProjector>) -> Self {
        self.with_hooks(projector.into_iter().collect())
    }

    fn with_hooks(self, projectors: Vec<WireProjector>) -> Self {
        if projectors.is_empty() {
            return self;
        }
        match self {
            Self::Scoped(error, mut existing) => {
                existing.extend(projectors);
                Self::Scoped(error, existing)
            }
            error => Self::Scoped(Box::new(error), projectors),
        }
    }
}

struct RestoredSession {
    config_options: Vec<SessionConfigOption>,
    updates: Vec<J>,
    projector: Option<WireProjector>,
}

type NewSessionReply = Result<(String, Vec<SessionConfigOption>, Option<WireProjector>), AcpErr>;
type ConfigReply = Result<(Vec<SessionConfigOption>, Option<WireProjector>), AcpErr>;

enum Req {
    NewSession {
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        mcp_servers: Vec<McpServer>,
        conn: ConnectionTo<Client>,
        reply: oneshot::Sender<NewSessionReply>,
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
        reply: oneshot::Sender<Result<(ListSessionsResponse, Vec<WireProjector>), AcpErr>>,
    },
    CloseSession {
        session: String,
        reply: oneshot::Sender<Result<(), AcpErr>>,
    },
    SetConfigOption {
        session: String,
        config_id: String,
        value: SessionConfigOptionValue,
        reply: oneshot::Sender<ConfigReply>,
    },
    Prompt {
        session: String,
        text: String,
        images: Vec<J>,
        content: Vec<J>,
        updates: mpsc::Sender<(J, Option<WireProjector>)>,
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
    T: serde::Serialize + serde::de::DeserializeOwned + JsonRpcResponse + Send + 'static,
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
                let RestoredSession { config_options, updates, projector } = restored;
                for u in updates {
                    send_update(&conn, &session_id, u, projector.as_slice());
                }
                send_reply(responder, Ok(make_response(config_options)), projector.as_slice())
            }
            Ok(Err(e)) => send_reply(responder, Err(e), &[]),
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
                        Ok(Ok((id, opts, projector))) => {
                            send_reply(responder, Ok(NewSessionResponse::new(id).config_options(opts)), projector.as_slice())
                        }
                        Ok(Err(e)) => send_reply(responder, Err(e), &[]),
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
                        Ok(Ok((res, projectors))) => send_reply(responder, Ok(res), &projectors),
                        Ok(Err(e)) => send_reply(responder, Err(e), &[]),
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
                        Ok(Ok(())) => send_reply(responder, Ok(CloseSessionResponse::new()), &[]),
                        Ok(Err(e)) => send_reply(responder, Err(e), &[]),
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
                        Ok(Ok((opts, projector))) => {
                            send_reply(responder, Ok(SetSessionConfigOptionResponse::new(opts)), projector.as_slice())
                        }
                        Ok(Err(e)) => send_reply(responder, Err(e), &[]),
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
                let (utx, mut urx) = mpsc::channel::<(J, Option<WireProjector>)>(mare_kernel::SESSION_LOG_CAPACITY);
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
                            Some((u, projector)) = urx.recv() => send_update(&conn, &session, u, projector.as_slice()),
                            r = &mut rrx => break r.unwrap_or_else(|_| Err(AcpErr::Internal("mare: prompt task ended unexpectedly".into()))),
                        }
                    };
                    while let Ok((u, projector)) = urx.try_recv() {
                        send_update(&conn, &session, u, projector.as_slice());
                    }
                    let stop = match stop {
                        Ok(s) => s,
                        Err(err) => return send_reply(responder, Err(err), &[]),
                    };
                    let reason = match stop.as_str() {
                        "cancelled" => StopReason::Cancelled,
                        "max_tokens" => StopReason::MaxTokens,
                        _ => StopReason::EndTurn,
                    };
                    send_reply(responder, Ok(PromptResponse::new(reason)), &[])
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
        let err = AcpErr::InvalidParams(msg).with_projector(&host);
        host.shutdown().await;
        return Err(err);
    }
    if let Some(msg) = host.config_error() {
        let err = AcpErr::Internal(msg).with_projector(&host);
        host.shutdown().await;
        return Err(err);
    }
    crate::report_plugin_warnings(&host);
    if let Err(e) = crate::settle_headless_trust(&host).await {
        let err = AcpErr::Internal(format!("{e:#}")).with_projector(&host);
        host.shutdown().await;
        return Err(err);
    }
    if resume.is_some()
        && let Some(err) = crate::headless::resume_error(&host).await
    {
        let err = AcpErr::InvalidParams(err).with_projector(&host);
        host.shutdown().await;
        return Err(err);
    }
    Ok(host)
}

fn map_additional_directories_error(err: anyhow::Error) -> AcpErr {
    let msg = err.to_string();
    let code = err.chain().find_map(|cause| {
        if let Some(mare_kernel::ServiceCallError::Coded(ev)) = cause.downcast_ref::<mare_kernel::ServiceCallError>() {
            return Some(ev.code.as_str());
        }
        if let Some(coded) = cause.downcast_ref::<mare_shared::errors::Coded>() {
            return Some(coded.code);
        }
        if let Some(lua) = cause.downcast_ref::<mlua::Error>()
            && let Some(coded) = lua.downcast_ref::<mare_shared::errors::Coded>()
        {
            return Some(coded.code);
        }
        None
    });
    match code {
        Some("invalid_arguments" | "denied" | mare_binding::ossandbox::SANDBOX_INVALID_ROOT) => {
            AcpErr::InvalidParams(msg)
        }
        _ => AcpErr::Internal(msg),
    }
}

async fn apply_additional_directories(host: &Host, dirs: &[PathBuf]) -> Result<(), AcpErr> {
    if dirs.is_empty() {
        return Ok(());
    }
    let dir_strings: Vec<String> = dirs.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    if let Err(err) = call_service(host, "session", "add_workspace_dirs", vec![json!(dir_strings)]).await {
        return Err(map_additional_directories_error(err).with_projector(host));
    }
    Ok(())
}

async fn finish_acp_session(
    manager: &std::rc::Rc<HostManager>,
    rt: &mare_host::SessionRuntime,
    conn: &ConnectionTo<Client>,
    cancels: &TurnCancels,
) -> std::result::Result<Vec<SessionConfigOption>, AcpErr> {
    if let Err(e) = approvals::install(&rt.host, &rt.session_id, conn, rt.cancel.clone()) {
        let err = AcpErr::Internal(e.to_string()).with_projector(&rt.host);
        let _ = manager.close_session(&rt.session_id).await;
        return Err(err);
    }
    let cfg_opts = config_options(&rt.host).await;
    cancels.open(&rt.session_id);
    Ok(cfg_opts)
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
    let manager = HostManager::new();
    while let Some(req) = rx.recv().await {
        match req {
            Req::NewSession { cwd, additional_directories, mcp_servers, conn, reply } => {
                let cwd = match resolve_cwd(&cwd, &opts.cwd) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e)));
                        continue;
                    }
                };
                let validated_dirs =
                    match mare_binding::workspace::validate_additional_dirs(&cwd, &additional_directories) {
                        Ok(dirs) => dirs,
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
                        if reply.is_closed() {
                            host.shutdown().await;
                            continue;
                        }
                        if let Err(err) = apply_additional_directories(&host, &validated_dirs).await {
                            host.shutdown().await;
                            let _ = reply.send(Err(err));
                            continue;
                        }
                        let projector = mare_shared::wire_projection::hook(host.lua());
                        let rt = match manager.register_host(host, None, false).await {
                            Ok(rt) => rt,
                            Err(SessionError::MissingSessionId) => {
                                let _ = reply
                                    .send(Err(AcpErr::Internal("session service did not return a session id".into())
                                        .with_hook(projector.clone())));
                                continue;
                            }
                            Err(e) => {
                                let _ = reply.send(Err(AcpErr::Internal(e.to_string()).with_hook(projector.clone())));
                                continue;
                            }
                        };
                        let res = finish_acp_session(&manager, &rt, &conn, &cancels).await.map(|cfg_opts| {
                            (rt.session_id.clone(), cfg_opts, mare_shared::wire_projection::hook(rt.host.lua()))
                        });
                        let _ = reply.send(res);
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
                match manager.session(&session_id) {
                    Ok(entry) => {
                        let error = AcpErr::InvalidParams(SessionError::AlreadyLoaded(session_id).to_string())
                            .with_projector(&entry.host);
                        let _ = reply.send(Err(error));
                        continue;
                    }
                    Err(e @ SessionError::Closing(_)) => {
                        let _ = reply.send(Err(AcpErr::InvalidParams(e.to_string())));
                        continue;
                    }
                    Err(SessionError::NotLoaded(_)) => {}
                    Err(e) => {
                        let _ = reply.send(Err(AcpErr::Internal(e.to_string())));
                        continue;
                    }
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
                        let projector = mare_shared::wire_projection::hook(host.lua());
                        let rt = match manager.register_host(host, Some(&session_id), false).await {
                            Ok(rt) => rt,
                            Err(SessionError::SessionIdMismatch { .. }) => {
                                let _ = reply
                                    .send(Err(AcpErr::Internal("resumed session id mismatch".into())
                                        .with_hook(projector.clone())));
                                continue;
                            }
                            Err(e) => {
                                let _ = reply.send(Err(AcpErr::Internal(e.to_string()).with_hook(projector.clone())));
                                continue;
                            }
                        };
                        let updates = if replay {
                            match call_service(&rt.host, "agent", "messages", vec![]).await {
                                Ok(J::Array(msgs)) => messages_to_updates(&msgs),
                                Ok(_) => Vec::new(),
                                Err(e) => {
                                    let err = AcpErr::Internal(e.to_string()).with_projector(&rt.host);
                                    let _ = manager.close_session(&rt.session_id).await;
                                    let _ = reply.send(Err(err));
                                    continue;
                                }
                            }
                        } else {
                            Vec::new()
                        };
                        let res =
                            finish_acp_session(&manager, &rt, &conn, &cancels).await.map(|cfg_opts| RestoredSession {
                                config_options: cfg_opts,
                                updates,
                                projector: mare_shared::wire_projection::hook(rt.host.lua()),
                            });
                        let _ = reply.send(res);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Req::ListSessions { cwd, cursor, reply } => {
                let active = manager.active_and_closing_ids();
                let projectors: Vec<WireProjector> = active
                    .iter()
                    .filter_map(|id| manager.session(id).ok())
                    .filter_map(|rt| mare_shared::wire_projection::hook(rt.host.lua()))
                    .collect();
                let res = match list_sessions(cwd.as_deref(), cursor.as_deref(), &active) {
                    Ok(result) => Ok((result, projectors)),
                    Err(error) => Err(AcpErr::InvalidParams(error).with_hooks(projectors)),
                };
                let _ = reply.send(res);
            }
            Req::CloseSession { session, reply } => {
                if manager.is_shutting_down() {
                    let _ = reply.send(Err(AcpErr::Internal(SessionError::ShuttingDown.to_string())));
                    continue;
                }
                let entry = match manager.session(&session) {
                    Ok(entry) => entry,
                    Err(err) => {
                        let msg = match err {
                            SessionError::Closing(_) => format!("session is already closing: {session}"),
                            SessionError::NotLoaded(_) => format!("unknown session `{session}`"),
                            other => other.to_string(),
                        };
                        let _ = reply.send(Err(AcpErr::InvalidParams(msg)));
                        continue;
                    }
                };
                let projector = mare_shared::wire_projection::hook(entry.host.lua());
                if let Err(err) = manager.begin_close(&session, true, move |res| {
                    let _ = reply.send(res.map_err(|error| AcpErr::Internal(error).with_hook(projector)));
                }) {
                    tracing::error!("unexpected begin_close failure for `{session}`: {err}");
                } else {
                    cancels.close(&session);
                }
            }
            Req::SetConfigOption { session, config_id, value, reply } => {
                let Ok(entry) = manager.session(&session) else {
                    let _ = reply.send(Err(AcpErr::InvalidParams(format!("unknown session `{session}`"))));
                    continue;
                };
                let projector = mare_shared::wire_projection::hook(entry.host.lua());
                match entry.enqueue_config(move |host| async move {
                    set_config_option(&host, &config_id, &value)
                        .await
                        .map(|options| (options, mare_shared::wire_projection::hook(host.lua())))
                        .map_err(|e| AcpErr::InvalidParams(e).with_projector(&host))
                }) {
                    Ok(rx) => {
                        tokio::task::spawn_local(async move {
                            let res = match rx.await {
                                Ok(res) => res,
                                Err(_) => {
                                    Err(AcpErr::Internal("session config worker closed".into()).with_hook(projector))
                                }
                            };
                            let _ = reply.send(res);
                        });
                    }
                    Err(_) => {
                        let _ = reply
                            .send(Err(AcpErr::Internal("session config worker closed".into()).with_hook(projector)));
                    }
                }
            }
            Req::Prompt { session, text, images, content, updates, turn_cancel, reply } => {
                let Ok(entry) = manager.session(&session) else {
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
                        let _ = reply.send(Err(err.with_projector(&host)));
                        return;
                    }
                    let cursor = host
                        .kernel
                        .open_cursor(std::sync::Arc::new(|name| helpers::handles_event(name).then_some(true)));
                    let stop_tap = CancellationToken::new();
                    let projector = mare_shared::wire_projection::hook(host.lua());
                    let fwd = spawn_prompt_forwarder(cursor, updates, stop_tap.clone(), projector);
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
                    let _ = reply.send(stop.map_err(|e| e.with_projector(&host)));
                });
            }
        }
    }
    manager.shutdown_all().await;
    let _ = proto.join();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additional_directories_error_mapping_uses_structured_codes() {
        for (code, message, expect_invalid_params) in [
            ("invalid_arguments", "not a directory", true),
            ("denied", "sandbox ceiling rejected", true),
            (mare_binding::ossandbox::SANDBOX_INVALID_ROOT, "symlink rejected", true),
            ("session.persist_failed", "permission denied writing journal", false),
            ("internal", "unexpected invalid state", false),
        ] {
            let err = anyhow::Error::new(mare_kernel::ServiceCallError::Coded(mare_kernel::ErrorValue {
                code: code.to_owned(),
                message: message.to_owned(),
                data: None,
            }));
            let mapped = map_additional_directories_error(err);
            assert_eq!(
                matches!(mapped, AcpErr::InvalidParams(_)),
                expect_invalid_params,
                "unexpected mapping for code={code}"
            );
        }
        let uncoded = anyhow::anyhow!("session write failed: permission denied");
        assert!(matches!(map_additional_directories_error(uncoded), AcpErr::Internal(_)));
    }
}
