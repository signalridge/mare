//! RPC `mcp.elicitation` callback forwarding.

use super::*;

/// Forward `mcp/elicit` bail events to the host's `mcp.elicitation` callback when
/// `capabilities.elicitation` is enabled on the active answerer connection.
pub(super) fn set_elicitation(conn: &Rc<Conn>, on: bool) -> mlua::Result<()> {
    if on == conn.host.answerer.has_elicitation(conn.id) {
        return Ok(());
    }
    if !on {
        if let Some(release) = conn.host.answerer.take_elicitation_release(conn.id)
            && let Err(e) = release.call::<()>(())
        {
            tracing::warn!("elicitation listener release: {e}");
        }
        conn.cancel_pending(Some(methods::MCP_ELICITATION), "elicitation capability withdrawn");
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
            if !conn.is_answerer() || !conn.caps.borrow().elicitation {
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
    // a listener of the connection's fiber (CK-3 step 4), withdrawn with it or on answerer revoke
    let ctx = super::tree_hooks::connection_table(conn)?;
    let release = conn.host.kernel.host_on(&ctx, conn.ctx_id, "mcp/elicit", f, mare_kernel::HostOn::default())?;
    conn.host.answerer.set_elicitation_release(conn.id, release);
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
                    (2, "mcp.list_servers"),
                    (3, "mcp.list_tools"),
                    (4, "mcp.connect"),
                    (5, "mcp.reconnect"),
                    (6, "mcp.list_resources"),
                    (7, "mcp.read_resource"),
                    (8, "mcp.list_prompts"),
                    (9, "mcp.get_prompt"),
                ] {
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} })).await;
                    let resp = rpc_read(&mut cr).await;
                    assert_eq!(resp["error"]["data"]["code"], "denied", "{method}: {resp}");
                }
                for (id, legacy) in [
                    (10, "mcp.servers"),
                    (11, "mcp.list"),
                    (12, "mcp.resources"),
                    (13, "mcp.read"),
                    (14, "mcp.prompts"),
                    (15, "mcp.get"),
                ] {
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": id, "method": legacy, "params": {} })).await;
                    let resp = rpc_read(&mut cr).await;
                    assert_eq!(resp["error"]["code"], codes::METHOD_NOT_FOUND, "{legacy}: {resp}");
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
