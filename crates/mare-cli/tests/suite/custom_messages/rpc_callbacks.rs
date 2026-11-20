use super::*;

#[tokio::test]
async fn rpc_schema_events_and_custom_message_vs_entry_parity() {
    local(async {
        let env = TestEnv::new().await;
        let cfg_dir = env.config_dir();
        std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
        std::fs::write(
            cfg_dir.join("plugins/c10_test.lua"),
            r#"
            return {
                name = "c10_test",
                inject = { "message", "ui" },
                apply = function(ctx)
                    ctx.message:register_type("rpc/card", {
                        validate = function(msg)
                            if type(msg.details) ~= "table" or msg.details.valid ~= true then
                                return false, "rpc validation rejected"
                            end
                            return true
                        end,
                    })
                    ctx.ui:markdown_transform(function(md)
                        return (md:gsub("RAW", "TRANSFORMED"))
                    end, { message_types = { "custom" } })
                end,
            }
            "#,
        )
        .unwrap();

        let script_path = env.home.path().join("faux_script.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut rpc =
            RpcClient::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        let init = rpc.call_raw(
            "initialize",
            json!({ "protocolVersion": "3.0", "client": { "name": "c10-rpc-test" } }),
            |_| json!(null),
        );
        assert!(init["error"].is_null(), "{init}");
        let advertised = init["result"]["capabilities"]["methods"].as_array().unwrap();
        for name in ["message.append", "message.list_types", "session.record", "ui.transform_markdown"] {
            assert!(advertised.iter().any(|m| m == name), "missing capability {name}: {advertised:?}");
        }
        assert!(
            !advertised.iter().any(|m| m == "markdown.transform") && !advertised.iter().any(|m| m == "message.types"),
            "legacy markdown.transform and message.types must not be advertised: {advertised:?}"
        );

        let mut events = vec![];
        let sub = rpc_call_collecting(&mut rpc, "events.subscribe", json!({}), &mut events);
        assert!(sub["error"].is_null(), "{sub}");

        let sess = rpc_call_collecting(&mut rpc, "session.new", json!({}), &mut events);
        assert!(sess["error"].is_null(), "{sess}");
        let sid = sess["result"]["id"].as_str().unwrap().to_string();

        let old_types = rpc_call_collecting(&mut rpc, "message.types", json!({}), &mut events);
        assert_eq!(old_types["error"]["data"]["code"], "method_not_found", "{old_types}");

        let types = rpc_call_collecting(&mut rpc, "message.list_types", json!({}), &mut events);
        assert!(types["error"].is_null(), "{types}");
        assert_eq!(types["result"]["data"], json!([{ "type": "rpc/card" }]), "{types}");

        // Session-scoped message.append requires valid session_id.
        let missing_sid =
            rpc_call_collecting(&mut rpc, "message.append", json!({ "type": "rpc/card", "content": "x" }), &mut events);
        assert_eq!(missing_sid["error"]["data"]["code"], "invalid_arguments", "{missing_sid}");

        let bad = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({ "session_id": sid, "type": "rpc/card", "content": "nope", "details": { "valid": false } }),
            &mut events,
        );
        assert!(bad["error"]["message"].as_str().unwrap_or("").contains("rpc validation rejected"), "{bad}");

        let rec = rpc_call_collecting(
            &mut rpc,
            "session.record",
            json!({
                "kind": "rpc/entry",
                "data": { "k": "display-only" },
                "sessionId": sess["result"]["id"],
                "expectedEpoch": sess["result"]["session_epoch"],
                "persist": true,
            }),
            &mut events,
        );
        assert_eq!(rec["result"]["written"], true, "{rec}");

        let app = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert!(app["result"].get("ok").is_none(), "{app}");
        assert_eq!(app["result"]["status"], "appended", "{app}");
        assert!(app["result"].get("duplicate").is_none(), "{app}");

        // Retrying the same request_id replays without appending a duplicate message.
        let replay = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert!(replay["result"].get("ok").is_none(), "{replay}");
        assert_eq!(replay["result"]["status"], "appended", "{replay}");
        assert_eq!(replay["result"]["duplicate"], true, "{replay}");

        // Reusing request_id with different content returns request_id_conflict.
        let conflict = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "different-content",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(conflict["error"]["data"]["code"], "request_id_conflict", "{conflict}");

        let legacy_xform = rpc_call_collecting(
            &mut rpc,
            "markdown.transform",
            json!({ "text": "hello RAW", "message_type": "custom" }),
            &mut events,
        );
        assert_eq!(legacy_xform["error"]["code"], -32601, "legacy markdown.transform must be removed: {legacy_xform}");

        let xform = rpc_call_collecting(
            &mut rpc,
            "ui.transform_markdown",
            json!({ "text": "hello RAW", "message_type": "custom" }),
            &mut events,
        );
        assert_eq!(xform["result"]["text"], "hello TRANSFORMED", "{xform}");

        let msgs = rpc_call_collecting(&mut rpc, "session.messages", json!({}), &mut events);
        let msg_arr = msgs["result"]["messages"].as_array().unwrap();
        assert_eq!(msg_arr.len(), 1, "only custom message enters session.messages: {msgs}");
        assert_eq!(msg_arr[0]["role"], "custom");
        assert_eq!(msg_arr[0]["custom_type"], "rpc/card");

        // Switch away to a fresh session, then resume the first session so the receipt reloads from disk.
        let other = rpc_call_collecting(&mut rpc, "session.new", json!({}), &mut events);
        assert!(other["error"].is_null(), "{other}");
        let resumed = rpc_call_collecting(&mut rpc, "session.resume", json!({ "session": sid }), &mut events);
        assert!(resumed["error"].is_null(), "{resumed}");
        let resumed_sid = resumed["result"]["id"].as_str().unwrap().to_string();
        let replay_after_resume = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": resumed_sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(replay_after_resume["result"]["duplicate"], true, "{replay_after_resume}");

        let entries = rpc_call_collecting(&mut rpc, "session.entries", json!({}), &mut events);
        let entry_arr = entries["result"]["entries"].as_array().unwrap();
        assert!(entry_arr.iter().any(|e| e["type"] == "custom" && e["kind"] == "rpc/entry"), "{entries}");
        assert!(entry_arr.iter().any(|e| e["type"] == "message" && e["message"]["role"] == "custom"), "{entries}");

        let prompt =
            rpc_call_collecting(&mut rpc, "prompt", json!({ "text": "after-rpc-custom", "wait": true }), &mut events);
        assert!(prompt["error"].is_null(), "{prompt}");
        assert_eq!(prompt["result"]["result"]["text"], "echo: after-rpc-custom", "{prompt}");

        assert!(
            events.iter().any(|e| e["type"] == "item/completed"
                && e["data"]["item"]["type"] == "custom"
                && e["data"]["item"]["kind"] == "rpc/entry"),
            "expected custom item/completed notification for rpc/entry in RPC stream: {events:?}"
        );
        assert!(
            events.iter().any(|e| e["type"] == "item/completed"
                && e["data"]["item"]["message"]["role"] == "custom"
                && e["data"]["item"]["message"]["custom_type"] == "rpc/card"),
            "expected custom item/completed notification for rpc/card in RPC stream: {events:?}"
        );

        let shut = rpc_call_collecting(&mut rpc, "shutdown", json!({}), &mut events);
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

#[tokio::test]
async fn rpc_client_registers_message_type_entry_renderer_and_markdown_transform_with_callbacks() {
    local(async {
        let env = TestEnv::new().await;
        let script_path = env.home.path().join("faux_script.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut rpc =
            RpcClient::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        // Missing capabilities.callbacks refuses remote callback registration with `unsupported`.
        let init_no_cb = rpc.call_raw(
            "initialize",
            json!({
                "protocolVersion": "3.0",
                "client": { "name": "c10-client-parity" },
                "capabilities": { "renderers": true }
            }),
            |_| json!(null),
        );
        assert!(init_no_cb["error"].is_null(), "{init_no_cb}");
        let unsupported =
            rpc.call_raw("message.register_type", json!({ "type": "client/card", "callbacks": ["validate"] }), |_| {
                json!(null)
            });
        assert_eq!(unsupported["error"]["data"]["code"], "unsupported", "{unsupported}");

        let init = rpc.call_raw(
            "initialize",
            json!({
                "protocolVersion": "3.0",
                "client": { "name": "c10-client-parity" },
                "capabilities": { "callbacks": true }
            }),
            |_| json!(null),
        );
        assert!(init["error"].is_null(), "{init}");
        let advertised = init["result"]["capabilities"]["methods"].as_array().unwrap();
        for name in ["message.register_type", "entry.renderer", "markdown.register_transform"] {
            assert!(advertised.iter().any(|m| m == name), "missing capability {name}: {advertised:?}");
        }
        assert_eq!(init["result"]["capabilities"]["callbacks"]["callbacks"], true, "{init}");

        let sess = rpc.call_raw("session.new", json!({}), |_| json!(null));
        let sid = sess["result"]["id"].as_str().unwrap().to_string();

        let reg_type = rpc.call_raw(
            "message.register_type",
            json!({ "type": "client/card", "callbacks": ["validate", "render"] }),
            |_| json!(null),
        );
        let reg_id = reg_type["result"]["registration_id"].as_str().expect("registration_id").to_string();

        let types = rpc.call_raw("message.list_types", json!({}), |_| json!(null));
        assert_eq!(types["result"]["data"], json!([{ "type": "client/card" }]), "{types}");

        let mut validate_calls = vec![];
        let bad = rpc.call_raw(
            "message.append",
            json!({ "session_id": sid, "type": "client/card", "content": "nope", "details": { "ok": false } }),
            |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "validate" {
                    validate_calls.push(cb.clone());
                    let ok = cb["params"]["arguments"]["message"]["details"]["ok"].as_bool().unwrap_or(false);
                    return json!({ "valid": ok, "reason": "client rejected" });
                }
                json!(null)
            },
        );
        assert_eq!(bad["error"]["data"]["code"], "invalid_arguments", "{bad}");
        assert!(bad["error"]["message"].as_str().unwrap_or("").contains("client rejected"), "{bad}");
        assert_eq!(validate_calls.len(), 1, "{validate_calls:?}");
        assert_eq!(validate_calls[0]["params"]["registration_id"], reg_id, "{validate_calls:?}");

        let good = rpc.call_raw(
            "message.append",
            json!({ "session_id": sid, "type": "client/card", "content": "accepted", "details": { "ok": true } }),
            |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "validate" {
                    validate_calls.push(cb.clone());
                    let ok = cb["params"]["arguments"]["message"]["details"]["ok"].as_bool().unwrap_or(false);
                    return json!({ "valid": ok });
                }
                json!(null)
            },
        );
        assert_eq!(good["result"]["status"], "appended", "{good}");
        assert!(good["result"].get("ok").is_none(), "{good}");
        assert_eq!(validate_calls.len(), 2, "{validate_calls:?}");

        // Releasing the registration removes the custom message type cleanly.
        let rel = rpc.call_raw("registrations.release", json!({ "registration_id": reg_id }), |_| json!(null));
        assert_eq!(rel["result"], json!({}), "{rel}");
        let after_rel = rpc.call_raw("message.list_types", json!({}), |_| json!(null));
        assert_eq!(after_rel["result"]["data"], json!([]), "{after_rel}");

        let reg_entry = rpc.call_raw("entry.renderer", json!({ "kind": "client/entry" }), |_| json!(null));
        assert!(reg_entry["result"]["registration_id"].is_string(), "{reg_entry}");

        let reg_xform =
            rpc.call_raw("markdown.register_transform", json!({ "messageTypes": ["custom"] }), |_| json!(null));
        assert!(reg_xform["result"]["registration_id"].is_string(), "{reg_xform}");
        let xform_id = reg_xform["result"]["registration_id"].as_str().unwrap().to_string();

        let mut xform_calls = vec![];
        let xformed =
            rpc.call_raw("ui.transform_markdown", json!({ "text": "hello RAW", "message_type": "custom" }), |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "markdown.transform" {
                    xform_calls.push(cb.clone());
                    let text = cb["params"]["arguments"]["text"].as_str().unwrap_or("");
                    return json!({ "text": text.replace("RAW", "CLIENT_TRANSFORMED") });
                }
                json!(null)
            });
        assert_eq!(xformed["result"]["text"], "hello CLIENT_TRANSFORMED", "{xformed}");
        assert_eq!(xform_calls.len(), 1, "{xform_calls:?}");
        assert_eq!(xform_calls[0]["params"]["arguments"]["id"], xform_id);

        let untouched =
            rpc.call_raw("ui.transform_markdown", json!({ "text": "hello RAW", "message_type": "user" }), |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "markdown.transform" {
                    xform_calls.push(cb.clone());
                }
                json!(null)
            });
        assert_eq!(untouched["result"]["text"], "hello RAW", "{untouched}");
        assert_eq!(xform_calls.len(), 1, "user surface should not invoke custom-only transform");

        let shut = rpc.call_raw("shutdown", json!({}), |_| json!(null));
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

/// Ported from dsh `packages/sdk/client/tests/user-questions.spec.ts:34,45` and
/// `packages/acp/acp/tests/edges.spec.ts:120` (missing capability / invalid payloads fail closed).
#[tokio::test]
async fn rpc_custom_message_capabilities_and_invalid_inputs_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let script_path = env.home.path().join("faux_c10_neg.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo", "--no-session"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc =
            RpcClient::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        // Initialize WITHOUT capabilities.callbacks or capabilities.renderers.
        let init = rpc.call_raw("initialize", json!({ "protocolVersion": "3.0", "capabilities": {} }), |_| json!(null));
        assert!(init["error"].is_null(), "{init}");
        let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();

        let empty_type = rpc.call_raw("message.register_type", json!({ "type": "   " }), |_| json!(null));
        assert_eq!(empty_type["error"]["code"], -32602, "{empty_type}");
        let empty_kind = rpc.call_raw("entry.renderer", json!({ "kind": "" }), |_| json!(null));
        assert_eq!(empty_kind["error"]["code"], -32602, "{empty_kind}");

        let reg =
            rpc.call_raw("message.register_type", json!({ "type": "nocap/card", "callbacks": ["validate"] }), |_| {
                panic!("unexpected callback when capability absent")
            });
        assert_eq!(reg["error"]["data"]["code"], "unsupported", "{reg}");
        assert!(
            reg["error"]["message"].as_str().unwrap_or("").contains("callback.call"),
            "missing capabilities.callbacks must fail explicitly without callback or hang: {reg}"
        );

        let bad_delivery = rpc.call_raw(
            "message.append",
            json!({ "session_id": sid, "type": "free/card", "content": "x", "delivery": { "deliver_as": "bogus" } }),
            |_| json!(null),
        );
        assert!(bad_delivery["error"].is_object(), "invalid deliver_as must fail: {bad_delivery}");

        let msgs = rpc.call_raw("session.messages", json!({}), |_| json!(null));
        assert_eq!(msgs["result"]["messages"], json!([]), "failed appends must not leak into messages: {msgs}");

        let shut = rpc.call_raw("shutdown", json!({}), |_| json!(null));
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

/// Ported from dsh `packages/sdk/client/tests/user-questions.spec.ts:34,45` and
/// `packages/acp/acp/tests/edges.spec.ts:120` (explicit false capabilities & malformed
/// `message.render`/`entry.render` results must neither silently pass nor hang later requests).
#[tokio::test]
async fn rpc_malformed_render_callbacks_and_false_capabilities_fail_explicitly_without_hanging() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    local(async {
        async fn rpc_send(w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: Value) {
            let line = serde_json::to_string(&msg).unwrap();
            w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();
        }
        async fn rpc_read(r: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>) -> Value {
            let mut line = String::new();
            let n = r.read_line(&mut line).await.unwrap();
            assert!(n > 0, "unexpected EOF waiting for RPC line");
            serde_json::from_str(&line).unwrap()
        }
        async fn call_with(
            cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            id: u64,
            method: &str,
            params: Value,
            on_cb: &mut dyn FnMut(&str) -> Value,
        ) -> Value {
            rpc_send(cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
            loop {
                let msg = rpc_read(cr).await;
                if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    return msg;
                }
                if let Some(cb_method) = msg.get("method").and_then(|v| v.as_str())
                    && let Some(cb_id) = msg.get("id")
                {
                    let res = on_cb(cb_method);
                    rpc_send(cw, json!({ "jsonrpc": "2.0", "id": cb_id, "result": res })).await;
                }
            }
        }

        // 1) Explicit `capabilities.callbacks = false`: registering callback type rejects without callback or hang.
        {
            let env1 = TestEnv::new().await;
            let (h1, _rx1, _ui1) = tui_host(&env1, json!([])).await;
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let srv = tokio::task::spawn_local(mare_cli::rpc::serve(h1.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init = call_with(
                &mut cr,
                &mut cw,
                1,
                "initialize",
                json!({ "protocolVersion": "3.0", "capabilities": { "callbacks": false, "renderers": false } }),
                &mut |_| json!(null),
            )
            .await;
            assert!(init["error"].is_null(), "{init}");
            let denied = call_with(
                &mut cr,
                &mut cw,
                2,
                "message.register_type",
                json!({ "type": "falsecap/card", "callbacks": ["validate", "render"] }),
                &mut |m| panic!("unexpected callback {m} when capability is false"),
            )
            .await;
            assert_eq!(denied["error"]["data"]["code"], "unsupported", "{denied}");
            assert!(
                denied["error"]["message"].as_str().unwrap_or("").contains("callback.call"),
                "capabilities.callbacks=false must fail explicitly: {denied}"
            );
            drop(cw);
            drop(cr);
            tokio::time::timeout(std::time::Duration::from_secs(5), srv).await.unwrap().unwrap();
            h1.shutdown().await;
        }

        // 2) Malformed `message.render` / `entry.render` results must surface fallback/error blocks
        //    and leave subsequent RPC calls responsive.
        let env2 = TestEnv::new().await;
        let (h, mut rx, _ui) = tui_host(&env2, json!([])).await;
        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let srv = tokio::task::spawn_local(mare_cli::rpc::serve(h.clone(), sr, sw, true, std::future::pending()));
        let (cr, mut cw) = tokio::io::split(client);
        let mut cr = BufReader::new(cr);

        let init = call_with(
            &mut cr,
            &mut cw,
            10,
            "initialize",
            json!({ "protocolVersion": "3.0", "capabilities": { "callbacks": true } }),
            &mut |_| json!(null),
        )
        .await;
        assert!(init["error"].is_null(), "{init}");

        let sess = call_with(&mut cr, &mut cw, 11, "session.new", json!({}), &mut |_| json!(null)).await;
        assert!(sess["error"].is_null(), "{sess}");
        let sid = sess["result"]["id"].clone();
        let session_epoch = sess["result"]["session_epoch"].clone();

        for (id, method, params) in [
            (12, "message.register_type", json!({ "type": "badrender/empty", "callbacks": ["render"] })),
            (13, "message.register_type", json!({ "type": "badrender/malformed", "callbacks": ["render"] })),
        ] {
            let reg = call_with(&mut cr, &mut cw, id, method, params, &mut |_| json!(null)).await;
            assert!(reg["result"]["registration_id"].is_string(), "{reg}");
        }
        assert!(
            call_with(&mut cr, &mut cw, 14, "entry.renderer", json!({ "kind": "badentry/malformed" }), &mut |_| json!(null))
                .await["result"]["registration_id"]
                .is_string()
        );

        drain_cmds(&mut rx);
        let r_empty = call_with(
            &mut cr,
            &mut cw,
            15,
            "message.append",
            json!({ "session_id": sid, "type": "badrender/empty", "content": "FALLBACK_BODY" }),
            &mut |_| json!({}),
        )
        .await;
        assert_eq!(r_empty["result"]["status"], "appended", "{r_empty}");
        assert!(r_empty["result"].get("ok").is_none(), "{r_empty}");

        let r_bad_msg = call_with(
            &mut cr,
            &mut cw,
            16,
            "message.append",
            json!({ "session_id": sid, "type": "badrender/malformed", "content": "IGNORED" }),
            &mut |_| json!("not-an-object"),
        )
        .await;
        assert_eq!(r_bad_msg["result"]["status"], "appended", "{r_bad_msg}");
        assert!(r_bad_msg["result"].get("ok").is_none(), "{r_bad_msg}");

        let r_bad_entry = call_with(
            &mut cr,
            &mut cw,
            17,
            "session.record",
            json!({ "kind": "badentry/malformed", "data": { "x": 1 }, "sessionId": sid, "expectedEpoch": session_epoch, "persist": false }),
            &mut |_| json!("not-an-object"),
        )
        .await;
        assert_eq!(r_bad_entry["result"]["written"], true, "{r_bad_entry}");

        let types_after = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            call_with(&mut cr, &mut cw, 18, "message.list_types", json!({}), &mut |_| json!(null)),
        )
        .await
        .expect("subsequent message.list_types must not hang");
        assert!(types_after["error"].is_null(), "{types_after}");

        let blocks = collect_pushed_blocks(&drain_cmds(&mut rx));
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "custom" && t.contains("[badrender/empty]") && t.contains("FALLBACK_BODY")),
            "missing-node message.render must fall back to default custom block: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "error" && t.contains("message renderer error (badrender/malformed)")),
            "malformed message.render must emit an error block: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "error" && t.contains("entry renderer error (badentry/malformed)")),
            "malformed entry.render must emit an error block: {blocks:?}"
        );

        drop(cw);
        drop(cr);
        tokio::time::timeout(std::time::Duration::from_secs(5), srv).await.unwrap().unwrap();
        h.shutdown().await;
    })
    .await;
}
