//! RPC mode (`mare --mode rpc`): JSON lines over stdin/stdout, modelled on pi's rpc mode.
//!
//! Commands (stdin): `{"id"?: any, "type": "prompt", "message": "..."}`, `steer`, `follow_up`,
//! `abort`, `get_state`, `get_messages`, `set_model {"model": "provider/id"}`,
//! `set_thinking_level {"level": "high"}`, `new_session`, `compact {"instructions"?}`,
//! `get_models`, `command {"text": "/name args"}`.
//! Output (stdout): every kernel event as `{"type": "event", "event": name, "data": ...}` and a
//! `{"type": "response", "id", "command", "success", "data"|"error"}` per command.

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use mlua::{MultiValue, Value};
use serde_json::{Value as J, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::host::Host;

fn out(v: &J) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

async fn call(host: &Host, service: &str, method: &str, args: Vec<J>) -> Result<J> {
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(crate::lua::util::json_to_lua(lua, &a)?);
    }
    let r = host.call_service(service, method, mv).await?;
    Ok(match r.into_iter().next() {
        Some(Value::Nil) | None => J::Null,
        Some(v) => crate::lua::util::lua_to_json(lua, v)?,
    })
}

pub async fn handle(host: &Arc<Host>, cmd: &J) -> Result<J> {
    let ty = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let s = |k: &str| cmd.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(match ty {
        "prompt" => {
            let msg = s("message");
            if host.is_busy().await {
                host.follow_up(&msg).await?;
                json!({ "queued": true })
            } else {
                let h = host.clone();
                tokio::task::spawn_local(async move {
                    let _ = h.prompt(&msg, json!({})).await;
                });
                json!({ "started": true })
            }
        }
        "steer" => {
            host.steer(&s("message")).await?;
            J::Null
        }
        "follow_up" => {
            host.follow_up(&s("message")).await?;
            J::Null
        }
        "abort" => {
            host.abort().await?;
            J::Null
        }
        "get_state" => host.state().await,
        "get_messages" => call(host, "agent", "messages", vec![]).await?,
        "set_model" => call(host, "llm", "set_model", vec![J::String(s("model"))]).await?,
        "set_thinking_level" => call(host, "llm", "set_effort", vec![J::String(s("level"))]).await?,
        "get_models" => call(host, "llm", "models", vec![]).await?,
        "new_session" => call(host, "session", "new", vec![]).await?,
        "compact" => call(host, "compact", "run", vec![cmd.get("instructions").cloned().unwrap_or(J::Null)]).await?,
        "command" => {
            host.submit(&s("text")).await;
            J::Null
        }
        other => anyhow::bail!("unknown command type `{other}`"),
    })
}

pub async fn run(host: Arc<Host>) -> Result<i32> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    host.kernel.add_tap(tx);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            out(&json!({ "type": "event", "event": ev.name, "data": ev.payload }));
        }
    });
    out(&json!({ "type": "ready", "version": env!("CARGO_PKG_VERSION") }));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let cmd: J = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                out(&json!({ "type": "response", "success": false, "error": format!("invalid JSON: {e}") }));
                continue;
            }
        };
        let id = cmd.get("id").cloned().unwrap_or(J::Null);
        let command = cmd.get("type").cloned().unwrap_or(J::Null);
        match handle(&host, &cmd).await {
            Ok(data) => {
                out(&json!({ "type": "response", "id": id, "command": command, "success": true, "data": data }))
            }
            Err(e) => out(
                &json!({ "type": "response", "id": id, "command": command, "success": false, "error": e.to_string() }),
            ),
        }
    }
    // stdin closed: wait for a running prompt to finish, then exit
    while host.is_busy().await {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    host.shutdown().await;
    Ok(0)
}
