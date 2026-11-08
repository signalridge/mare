//! ACP server (`mare acp`): Agent Client Protocol over stdio via the `agent-client-protocol`
//! crate. The protocol connection runs on its own thread; mare hosts (one per ACP session) stay
//! on the main LocalSet (actor model) and are driven through channels.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, InitializeRequest, InitializeResponse, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, SessionNotification, StopReason,
};
use agent_client_protocol::{Agent, Stdio};
use anyhow::Result;
use serde_json::{Value as J, json};
use tokio::sync::{mpsc, oneshot};

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

enum Req {
    NewSession {
        cwd: PathBuf,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Prompt {
        session: String,
        text: String,
        updates: mpsc::UnboundedSender<J>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Cancel {
        session: String,
    },
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "read" => "read",
        "write" | "edit" | "apply_patch" => "edit",
        "bash" => "execute",
        _ => "other",
    }
}

/// Map a mare kernel event to an ACP `SessionUpdate` (as JSON).
fn to_update(name: &str, p: &J) -> Option<J> {
    match name {
        "agent/stream" => match p.get("type")?.as_str()? {
            "text_delta" => Some(
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": p["delta"] } }),
            ),
            "thinking_delta" => Some(
                json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": p["delta"] } }),
            ),
            _ => None,
        },
        "agent/tool-start" => {
            let c = &p["call"];
            let name = c["name"].as_str().unwrap_or("tool");
            let arg = c["arguments"]
                .as_object()
                .and_then(|o| o.get("path").or_else(|| o.get("command")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Some(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": c["id"],
                "title": if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") },
                "kind": tool_kind(name),
                "status": "in_progress",
                "rawInput": c["arguments"],
            }))
        }
        "agent/tool-end" => {
            let r = &p["result"];
            let text = match &r["content"] {
                J::String(s) => s.clone(),
                J::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            };
            let failed = r["is_error"].as_bool().unwrap_or(false);
            Some(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": p["call"]["id"],
                "status": if failed { "failed" } else { "completed" },
                "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
            }))
        }
        _ => None,
    }
}

/// Protocol side (separate thread, Send world).
async fn serve(tx: mpsc::UnboundedSender<Req>) -> agent_client_protocol::Result<()> {
    let tx_new = tx.clone();
    let tx_prompt = tx.clone();
    let tx_cancel = tx;
    Agent
        .v1()
        .name("mare")
        .on_receive_request(
            async move |init: InitializeRequest, responder, _conn| {
                responder.respond(
                    InitializeResponse::new(init.protocol_version).agent_capabilities(AgentCapabilities::new()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, _conn| {
                let (rtx, rrx) = oneshot::channel();
                let _ = tx_new.send(Req::NewSession { cwd: req.cwd.clone(), reply: rtx });
                match rrx.await {
                    Ok(Ok(id)) => responder.respond(NewSessionResponse::new(id)),
                    Ok(Err(e)) => responder.respond_with_error(agent_client_protocol::Error::internal_error().data(e)),
                    Err(_) => responder.respond_with_error(agent_client_protocol::Error::internal_error()),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, conn| {
                let text = req
                    .prompt
                    .iter()
                    .filter_map(|b| serde_json::to_value(b).ok())
                    .filter_map(|v| {
                        v.get("text").and_then(|t| t.as_str()).map(str::to_string).or_else(|| {
                            v.get("resource").and_then(|r| r.get("text")).and_then(|t| t.as_str()).map(str::to_string)
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let session = req.session_id.to_string();
                let (utx, mut urx) = mpsc::unbounded_channel::<J>();
                let (rtx, mut rrx) = oneshot::channel();
                let _ = tx_prompt.send(Req::Prompt { session: session.clone(), text, updates: utx, reply: rtx });
                // the connection dispatches incoming messages one handler at a time: run the turn in
                // its own task so `session/cancel` (and other requests) are handled meanwhile
                tokio::spawn(async move {
                let stop = loop {
                    tokio::select! {
                        Some(u) = urx.recv() => {
                            let n = json!({ "sessionId": session, "update": u });
                            if let Ok(n) = serde_json::from_value::<SessionNotification>(n) {
                                let _ = conn.send_notification(n);
                            }
                        }
                        r = &mut rrx => break r.unwrap_or_else(|_| Err("mare: prompt task ended unexpectedly".into())),
                    }
                };
                while let Ok(u) = urx.try_recv() {
                    if let Ok(n) =
                        serde_json::from_value::<SessionNotification>(json!({ "sessionId": session, "update": u }))
                    {
                        let _ = conn.send_notification(n);
                    }
                }
                // failures (provider errors, persistence failures, unknown session) are JSON-RPC
                // errors, never a successful end_turn
                let stop = match stop {
                    Ok(s) => s,
                    Err(msg) => {
                        return responder.respond_with_error(agent_client_protocol::Error::internal_error().data(msg));
                    }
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
                let _ = tx_cancel.send(Req::Cancel { session: n.session_id.to_string() });
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}

pub async fn run(opts: HostOptions) -> Result<i32> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Req>();
    let proto = std::thread::Builder::new().name("mare-acp".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("acp runtime");
        if let Err(e) = rt.block_on(serve(tx)) {
            eprintln!("mare acp: {e:?}");
        }
    })?;
    let mut sessions: HashMap<String, Arc<Host>> = HashMap::new();
    let base_config = opts.config.clone();
    while let Some(req) = rx.recv().await {
        match req {
            Req::NewSession { cwd, reply } => {
                let trusted = !opts.no_user_plugins && mare_config::trust::resolve(&cwd, false);
                let o = HostOptions {
                    cwd,
                    mode: Mode::Acp,
                    config: base_config.clone(),
                    load_init: opts.load_init,
                    // trust is per project: decide for this session's cwd (recorded decision only —
                    // ACP can't prompt), never inherit the launch directory's trust
                    project_trusted: trusted,
                    args: json!({}),
                    no_user_plugins: opts.no_user_plugins,
                };
                match Host::new(o).await {
                    Ok(h) => {
                        let id = uuid::Uuid::now_v7().to_string();
                        sessions.insert(id.clone(), h);
                        let _ = reply.send(Ok(id));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e.to_string()));
                    }
                }
            }
            Req::Prompt { session, text, updates, reply } => {
                let Some(host) = sessions.get(&session).cloned() else {
                    let _ = reply.send(Err(format!("unknown session `{session}`")));
                    continue;
                };
                tokio::task::spawn_local(async move {
                    let (etx, mut erx) = mpsc::channel(mare_kernel::TAP_CAPACITY);
                    host.kernel.add_tap(etx);
                    let fwd = tokio::spawn(async move {
                        while let Some(ev) = erx.recv().await {
                            if let Some(u) = to_update(&ev.name, &ev.payload) {
                                let _ = updates.send(u);
                            }
                        }
                    });
                    let res = host.prompt(&text, json!({})).await;
                    let stop: Result<String, String> = match &res {
                        Err(e) => Err(e.to_string()),
                        Ok(v) if v["error"] == "aborted" => Ok("cancelled".into()),
                        Ok(v) if v["error"].is_string() => Err(v["error"].as_str().unwrap_or("error").to_string()),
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
                    // let queued events flush, then detach the tap
                    tokio::task::yield_now().await;
                    fwd.abort();
                    let _ = reply.send(stop);
                });
            }
            Req::Cancel { session } => {
                if let Some(h) = sessions.get(&session) {
                    let _ = h.abort().await;
                }
            }
        }
    }
    for (_, h) in sessions {
        h.shutdown().await;
    }
    let _ = proto.join();
    Ok(0)
}
