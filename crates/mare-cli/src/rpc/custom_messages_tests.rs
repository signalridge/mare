use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

#[tokio::test]
async fn rpc_render_callbacks_and_disconnect_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let ui = mare_binding::ui::UiShared::new();
            let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(ui_tx);
            let host = Host::with_ui(
                mare_host::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Tui,
                    config: json!({
                        "model": "faux/echo",
                        "plugins": { "permissions": { "enabled": false } },
                        "peer": { "allow": ["*"] }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: true,
                },
                ui,
            )
            .await
            .unwrap();
            assert!(host.kernel.problems().is_empty(), "plugin problems: {:?}", host.kernel.problems());

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let h = host.clone();
            let server_task = tokio::task::spawn_local(serve(h, sr, sw, false, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            async fn rpc_call_handling_callbacks(
                cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
                id: u64,
                method: &str,
                params: J,
                seen_callbacks: &mut Vec<String>,
            ) -> J {
                rpc_send(cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
                loop {
                    let msg = rpc_read(cr).await;
                    if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        return msg;
                    }
                    if let Some(cb_method) = msg.get("method").and_then(|v| v.as_str())
                        && let Some(cb_id) = msg.get("id")
                    {
                        let cb_label = match cb_method {
                            "callback.call" => {
                                let cb_name = msg["params"]["callback"].as_str().unwrap_or("");
                                format!("callback.call:{cb_name}")
                            }
                            _ => cb_method.to_string(),
                        };
                        seen_callbacks.push(cb_label);
                        let result = match cb_method {
                            "callback.call" => match msg["params"]["callback"].as_str().unwrap_or("") {
                                "validate" => json!({ "valid": true }),
                                "render" => {
                                    let expanded =
                                        msg["params"]["arguments"]["opts"]["expanded"].as_bool().unwrap_or(false);
                                    json!({ "node": if expanded { "MSG_EXPANDED" } else { "MSG_COMPACT" } })
                                }
                                _ => json!(null),
                            },
                            "entry.render" => {
                                let expanded = msg["params"]["expanded"].as_bool().unwrap_or(false);
                                json!({ "node": if expanded { "ENTRY_EXPANDED" } else { "ENTRY_COMPACT" } })
                            }
                            "markdown.transform_call" => {
                                let text = msg["params"]["text"].as_str().unwrap_or("");
                                json!({ "text": text.replace("RAW", "CLEAN") })
                            }
                            _ => json!(null),
                        };
                        rpc_send(cw, json!({ "jsonrpc": "2.0", "id": cb_id, "result": result })).await;
                    }
                }
            }

            let mut callbacks = vec![];
            let init = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                1,
                "initialize",
                json!({
                    "protocolVersion": "2.1",
                    "capabilities": { "callbacks": true, "renderers": true }
                }),
                &mut callbacks,
            )
            .await;
            assert!(init["error"].is_null(), "{init}");

            let sess =
                rpc_call_handling_callbacks(&mut cr, &mut cw, 100, "session.new", json!({}), &mut callbacks).await;
            assert!(sess["error"].is_null(), "{sess}");
            let sid = sess["result"]["id"].as_str().unwrap().to_string();

            let reg_type = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                2,
                "message.register_type",
                json!({ "type": "disconnect/card", "callbacks": ["validate", "render"] }),
                &mut callbacks,
            )
            .await;
            assert!(reg_type["result"]["registration_id"].as_str().is_some(), "{reg_type}");

            let reg_entry = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                3,
                "entry.renderer",
                json!({ "kind": "disconnect/entry" }),
                &mut callbacks,
            )
            .await;
            assert_eq!(reg_entry["result"]["ok"], true, "{reg_entry}");

            let reg_xform = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                4,
                "markdown.register_transform",
                json!({ "messageTypes": ["custom"] }),
                &mut callbacks,
            )
            .await;
            assert_eq!(reg_xform["result"]["ok"], true, "{reg_xform}");

            let app = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                5,
                "message.append",
                json!({ "session_id": sid, "type": "disconnect/card", "content": "hi" }),
                &mut callbacks,
            )
            .await;
            assert_eq!(app["result"]["ok"], true, "{app}");

            let peer_rec = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                6,
                "session.record",
                json!({
                    "kind": "disconnect/entry",
                    "data": { "x": 1 },
                    "sessionId": sess["result"]["id"],
                    "generation": sess["result"]["generation"],
                    "persist": true,
                }),
                &mut callbacks,
            )
            .await;
            assert_eq!(peer_rec["error"]["code"], -32601, "{peer_rec}");
            assert!(
                peer_rec["error"]["message"].as_str().unwrap_or("").contains("not allowed on the peer socket"),
                "expected peer rejection on session.record: {peer_rec}"
            );

            let (p_client, p_server) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_server);
            let primary_task = tokio::task::spawn_local(serve(host.clone(), psr, psw, true, std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_client);
            let mut pcr = BufReader::new(pcr);
            let mut primary_callbacks = vec![];
            let p_init = rpc_call_handling_callbacks(
                &mut pcr,
                &mut pcw,
                1,
                "initialize",
                json!({ "protocolVersion": "2.1", "capabilities": {} }),
                &mut primary_callbacks,
            )
            .await;
            assert!(p_init["error"].is_null(), "{p_init}");

            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
            let peer_cb_fut = async {
                loop {
                    tokio::select! {
                        _ = &mut done_rx => break,
                        msg = rpc_read(&mut cr) => {
                            if let Some(cb_method) = msg.get("method").and_then(|v| v.as_str())
                                && let Some(cb_id) = msg.get("id")
                            {
                                callbacks.push(cb_method.to_string());
                                let result = match cb_method {
                                    "entry.render" => {
                                        let expanded = msg["params"]["expanded"].as_bool().unwrap_or(false);
                                        json!({ "node": if expanded { "ENTRY_EXPANDED" } else { "ENTRY_COMPACT" } })
                                    }
                                    _ => json!(null),
                                };
                                rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": cb_id, "result": result })).await;
                            }
                        }
                    }
                }
            };
            let primary_rec_fut = async {
                let rec = rpc_call_handling_callbacks(
                    &mut pcr,
                    &mut pcw,
                    2,
                    "session.record",
                    json!({
                        "kind": "disconnect/entry",
                        "data": { "x": 1 },
                        "sessionId": sess["result"]["id"],
                        "generation": sess["result"]["generation"],
                        "persist": true,
                    }),
                    &mut primary_callbacks,
                )
                .await;
                let _ = done_tx.send(());
                rec
            };
            let (rec, ()) = tokio::join!(primary_rec_fut, peer_cb_fut);
            assert_eq!(rec["result"]["written"], true, "{rec}");

            let xform = rpc_call_handling_callbacks(
                &mut cr,
                &mut cw,
                7,
                "ui.transform_markdown",
                json!({ "text": "RAW", "message_type": "custom" }),
                &mut callbacks,
            )
            .await;
            assert_eq!(xform["result"]["text"], "CLEAN", "{xform}");

            assert!(callbacks.iter().any(|c| c == "callback.call:validate"), "{callbacks:?}");
            assert!(callbacks.iter().any(|c| c == "callback.call:render"), "{callbacks:?}");
            assert!(callbacks.iter().any(|c| c == "entry.render"), "{callbacks:?}");
            assert!(callbacks.iter().any(|c| c == "markdown.transform_call"), "{callbacks:?}");

            // Disconnect the RPC client and wait for the server loop to dispose conn.ctx.
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();

            let msg_svc = host.service_table("message").unwrap();
            let types_fn: Function = msg_svc.get("list_types").unwrap();
            let types: Value = types_fn.call_async(msg_svc).await.unwrap();
            let types_json = mare_shared::lua::lua_to_json(host.lua(), types).unwrap();
            assert_eq!(
                types_json,
                json!({ "data": [] }),
                "custom message type must be cleaned up on disconnect: {types_json}"
            );

            let entry_renderer: Value =
                host.lua().load("return mare.ui.get_entry_renderer('disconnect/entry')").eval().unwrap();
            assert!(entry_renderer.is_nil(), "entry renderer must be cleaned up on disconnect");

            let ui_svc = host.service_table("ui").unwrap();
            let xform_fn: Function = ui_svc.get("transform_markdown").unwrap();
            let ctx_lua = json_to_lua(host.lua(), &json!({ "message_type": "custom" })).unwrap();
            let out: mlua::Table = xform_fn.call_async((ui_svc, "RAW", ctx_lua)).await.unwrap();
            assert_eq!(
                out.get::<String>("text").unwrap(),
                "RAW",
                "markdown transform must be cleaned up on disconnect"
            );

            drop(pcw);
            drop(pcr);
            tokio::time::timeout(Duration::from_secs(5), primary_task).await.unwrap().unwrap();
        })
        .await;
}
