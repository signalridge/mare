//! RPC dispatch for `mcp.*` management methods and `mcp.elicitation` callback forwarding.

use super::*;

fn normalize_array_field(v: &mut J, key: &str) {
    if let Some(obj) = v.as_object_mut()
        && !obj.get(key).is_some_and(J::is_array)
    {
        obj.insert(key.into(), J::Array(vec![]));
    }
}

fn ensure_array_fields(mut v: J, keys: &[&str]) -> J {
    for key in keys {
        normalize_array_field(&mut v, key);
    }
    v
}

/// Handle `mcp.*` host → mare requests by delegating to the `mcp` service.
pub(super) async fn handle(conn: &Rc<Conn>, method: &str, p: &Option<J>) -> Result<J, (i64, String)> {
    let host = &conn.host;
    let internal = |e: anyhow::Error| (codes::INTERNAL_ERROR, e.to_string());
    let invalid = |e: String| (codes::INVALID_PARAMS, e);

    match method {
        methods::MCP_SERVERS => {
            let _: proto::EmptyParams = params(p).map_err(invalid)?;
            let mut r = call_service(host, "mcp", "status", vec![]).await.map_err(internal)?;
            r = ensure_array_fields(r, &["servers", "errors"]);
            let parsed: proto::McpServersResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_LIST => {
            let fp: proto::McpServerFilterParams = params(p).map_err(invalid)?;
            let arg = json!({ "server": fp.server, "connect": fp.connect });
            let mut r = call_service(host, "mcp", "list", vec![arg]).await.map_err(internal)?;
            r = ensure_array_fields(r, &["tools"]);
            let parsed: proto::McpListResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_CONNECT => {
            let sp: proto::McpServerParams = params_req(p).map_err(invalid)?;
            let r = call_service(host, "mcp", "connect", vec![J::String(sp.server)]).await.map_err(internal)?;
            let parsed: proto::McpServerActionResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_RECONNECT => {
            let sp: proto::McpServerParams = params_req(p).map_err(invalid)?;
            let r = call_service(host, "mcp", "reconnect", vec![J::String(sp.server)]).await.map_err(internal)?;
            let parsed: proto::McpServerActionResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_RESOURCES => {
            let fp: proto::McpServerFilterParams = params(p).map_err(invalid)?;
            let arg = json!({ "server": fp.server, "connect": fp.connect });
            let mut r = call_service(host, "mcp", "resources", vec![arg]).await.map_err(internal)?;
            r = ensure_array_fields(r, &["resources", "resourceTemplates"]);
            let parsed: proto::McpResourcesResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_READ => {
            let rp: proto::McpReadParams = params_req(p).map_err(invalid)?;
            let mut r = call_service(host, "mcp", "read", vec![J::String(rp.server), J::String(rp.uri)])
                .await
                .map_err(internal)?;
            r = ensure_array_fields(r, &["contents"]);
            let parsed: proto::McpReadResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_PROMPTS => {
            let fp: proto::McpServerFilterParams = params(p).map_err(invalid)?;
            let arg = json!({ "server": fp.server, "connect": fp.connect });
            let mut r = call_service(host, "mcp", "prompts", vec![arg]).await.map_err(internal)?;
            r = ensure_array_fields(r, &["prompts"]);
            let parsed: proto::McpPromptsResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        methods::MCP_GET => {
            let gp: proto::McpGetPromptParams = params_req(p).map_err(invalid)?;
            let args_json = gp.arguments.map(|m| serde_json::to_value(m).unwrap_or(J::Null)).unwrap_or(J::Null);
            let mut r = call_service(host, "mcp", "get", vec![J::String(gp.server), J::String(gp.name), args_json])
                .await
                .map_err(internal)?;
            r = ensure_array_fields(r, &["messages"]);
            let parsed: proto::McpGetPromptResult = serde_json::from_value(r).map_err(|e| internal(e.into()))?;
            Ok(serde_json::to_value(parsed).unwrap_or(J::Null))
        }
        other => Err((codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}

/// Forward `mcp/elicit` bail events to the host's `mcp.elicitation` callback when
/// `capabilities.elicitation` is enabled on the primary connection.
pub(super) fn subscribe_elicitation(conn: &Rc<Conn>) -> mlua::Result<()> {
    if conn.elicitation_subscribed.replace(true) {
        return Ok(());
    }
    let lua = conn.host.lua();
    let weak = Rc::downgrade(conn);
    let f = lua.create_async_function(move |lua, args: MultiValue| {
        let weak = weak.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return Ok(Value::Nil);
            };
            if !conn.caps.borrow().elicitation {
                return Ok(Value::Nil);
            }
            let payload = args.front().cloned().map(|v| lua_to_json(&lua, v)).transpose()?.unwrap_or(J::Null);
            let cancel = args.get(1).and_then(|v| match v {
                Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                _ => None,
            });
            let p = payload.get("params").cloned().unwrap_or(J::Null);
            let s = |k: &str| p.get(k).and_then(J::as_str).map(str::to_string);
            let req = proto::McpElicitationParams {
                server: payload.get("server").and_then(J::as_str).unwrap_or_default().to_string(),
                request_id: payload.get("id").cloned().filter(|v| !v.is_null()),
                mode: s("mode"),
                message: s("message").unwrap_or_default(),
                requested_schema: p.get("requestedSchema").cloned().filter(|v| !v.is_null()),
                url: s("url"),
                elicitation_id: s("elicitationId"),
                meta: p.get("_meta").cloned().filter(|v| !v.is_null()),
            };
            let request = conn.call_with_timeout(
                methods::MCP_ELICITATION,
                serde_json::to_value(req).unwrap_or(J::Null),
                conn.approval_timeout.get(),
            );
            let (cancelled, result) = if let Some(cancel) = cancel {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => (true, None),
                    value = request => if cancel.is_cancelled() { (true, None) } else { (false, value) },
                }
            } else {
                (false, request.await)
            };
            let answer = if cancelled {
                json!({ "action": "cancel" })
            } else if let Some(v) = result {
                match serde_json::from_value::<proto::McpElicitationResult>(v) {
                    Ok(r) => {
                        let mut out = json!({ "action": r.action.as_str() });
                        if let Some(content) = r.content
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert("content".into(), content);
                        }
                        out
                    }
                    Err(e) => {
                        tracing::debug!("rpc callback {} returned invalid result: {e}", methods::MCP_ELICITATION);
                        json!({ "action": "decline" })
                    }
                }
            } else {
                json!({ "action": "decline" })
            };
            json_to_lua(&lua, &answer)
        }
    })?;
    // a listener of the connection's fiber (CK-3 step 4), withdrawn with it
    let ctx = super::tree_hooks::connection_ctx(conn)
        .and_then(|v| v.as_table().cloned())
        .ok_or_else(|| mlua::Error::runtime("the connection is closed"))?;
    conn.host.kernel.host_on(&ctx, conn.ctx_id, "mcp/elicit", f, mare_kernel::HostOn::default())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::serve::serve_peer;
    use super::serve::tests::{HOST_LOCK, rpc_read, rpc_send};
    use super::*;

    #[tokio::test]
    async fn peer_connection_rejects_mcp_management_methods_and_elicitation_capability() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = HOST_LOCK.lock().await;
                let dir = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                let server_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = BufReader::new(cr);

                rpc_send(
                    &mut cw,
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": { "elicitation": true } } }),
                )
                .await;
                let init = rpc_read(&mut cr).await;
                assert_eq!(init["result"]["capabilities"]["callbacks"]["elicitation"], false, "{init}");

                for (id, method) in [
                    (2, "mcp.servers"),
                    (3, "mcp.list"),
                    (4, "mcp.connect"),
                    (5, "mcp.reconnect"),
                    (6, "mcp.resources"),
                    (7, "mcp.read"),
                    (8, "mcp.prompts"),
                    (9, "mcp.get"),
                ] {
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} })).await;
                    let resp = rpc_read(&mut cr).await;
                    assert_eq!(resp["error"]["code"], codes::METHOD_NOT_FOUND, "{method}: {resp}");
                }

                drop(cw);
                drop(cr);
                server_task.abort();
                let _ = server_task.await;
                host.shutdown().await;
            })
            .await;
    }
}
