use super::*;

/// Send `method` with `id` and read until its reply (other frames are dropped).
async fn request(
    cr: &mut Reader,
    cw: &mut Writer,
    id: &str,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    rpc_send(cw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
    loop {
        let msg = read_until_eof(cr).await.expect("EOF before the reply");
        if msg["id"] == id {
            return msg;
        }
    }
}

fn start_request_build_waterfall(host: &Arc<Host>) -> tokio::task::JoinHandle<mlua::Result<mlua::Value>> {
    let lua = host.lua().clone();
    tokio::task::spawn_local(async move {
        lua.load(r#"return rb_ctx:get("bus"):waterfall_checked("request/build", { model = "m" })"#).eval_async().await
    })
}

async fn next_hook_call(cr: &mut Reader) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg["method"] == methods::HOOK_CALL {
            return msg;
        }
    }
}

async fn next_hook_transport_error(disconnect: bool) {
    let _host_guard = HOST_LOCK.lock().await;
    let Rig { host, server, mut cr, mut cw, _dir } = rig_with_peer_hooks(None, true).await;
    let (peer, peer_server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(peer_server);
    let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
    let (pr, mut pw) = tokio::io::split(peer);
    let mut pr = BufReader::new(pr);
    let init = request(
        &mut pr,
        &mut pw,
        "init",
        methods::INITIALIZE,
        json!({"capabilities":{"hooks":true},"callbackTimeoutMs":if disconnect { 30_000 } else { 200 }}),
    )
    .await;
    assert!(init["error"].is_null(), "{init}");
    let sub = request(
        &mut pr,
        &mut pw,
        "sub",
        methods::HOOKS_SUBSCRIBE,
        json!({"hooks":[{"event":"request/build","mode":"waterfall"}]}),
    )
    .await;
    assert!(sub["error"].is_null(), "{sub}");

    let mut waterfall = start_request_build_waterfall(&host);
    let outer = tokio::select! {
        result = &mut waterfall => panic!("waterfall ended before the outer hook: {result:?}"),
        call = next_hook_call(&mut cr) => call,
    };
    assert_eq!(outer["method"], methods::HOOK_CALL, "{outer}");
    assert!(outer["params"]["nextId"].is_string(), "{outer}");
    rpc_send(
        &mut cw,
        json!({"jsonrpc":"2.0","id":"next","method":methods::HOOKS_NEXT,
            "params":{"nextId":outer["params"]["nextId"]}}),
    )
    .await;
    let inner = next_hook_call(&mut pr).await;
    assert_eq!(inner["method"], methods::HOOK_CALL, "{inner}");
    assert_eq!(inner["params"]["event"], "request/build", "{inner}");
    let peer = if disconnect {
        drop((pr, pw));
        None
    } else {
        // Keep the peer connected without answering until its callback deadline expires.
        Some((pr, pw))
    };
    let reply = loop {
        let msg = rpc_read(&mut cr).await;
        if msg["id"] == "next" {
            break msg;
        }
    };
    let expected = if disconnect { "disconnected" } else { "timed_out" };
    assert_eq!(reply["error"]["data"]["code"], expected, "{reply}");
    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":outer["id"],"result":{"value":{"model":"m"}}})).await;
    waterfall.await.unwrap().unwrap();
    drop(peer);
    tokio::time::timeout(Duration::from_secs(5), peer_task).await.unwrap().unwrap();
    finish(host, server).await;
}

#[tokio::test]
async fn rpc_hooks_next_reports_inner_remote_disconnect() {
    tokio::task::LocalSet::new().run_until(next_hook_transport_error(true)).await;
}

#[tokio::test]
async fn rpc_hooks_next_reports_inner_remote_timeout() {
    tokio::task::LocalSet::new().run_until(next_hook_transport_error(false)).await;
}

async fn next_hook_unstructured_error(rust_error: bool) {
    const SECRET: &str = "private exception detail: never sent to client";
    let _host_guard = HOST_LOCK.lock().await;
    let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
    let lua = host.lua();
    if rust_error {
        let failure = lua
            .create_function(|_, _: mlua::MultiValue| -> mlua::Result<mlua::Value> {
                Err(mlua::Error::external(std::io::Error::other(SECRET)))
            })
            .unwrap();
        lua.globals().set("next_rust_failure", failure).unwrap();
        // registered before the remote hook, which subscribes with prepend: the remote step runs
        // first and this one is the inner step its hooks.next reaches
        lua.load(r#"rb_ctx:on("request/build", function(_, next) next_rust_failure() return next() end)"#)
            .exec()
            .unwrap();
    } else {
        lua.globals().set("next_failure_secret", SECRET).unwrap();
    }
    let sub = request(
        &mut cr,
        &mut cw,
        "outer-sub",
        methods::HOOKS_SUBSCRIBE,
        json!({"hooks":[{"event":"request/build","mode":"waterfall","prepend":true}]}),
    )
    .await;
    let outer_id = sub["result"]["ids"][0].clone();
    assert!(outer_id.is_string(), "{sub}");
    let mut waterfall = start_request_build_waterfall(&host);
    let outer = tokio::select! {
        result = &mut waterfall => panic!("waterfall ended before the outer hook: {result:?}"),
        call = next_hook_call(&mut cr) => call,
    };
    assert_eq!(outer["method"], methods::HOOK_CALL, "{outer}");
    assert_eq!(outer["params"]["hook"], outer_id, "{outer}");
    assert!(outer["params"]["nextId"].is_string(), "{outer}");
    if !rust_error {
        // Exercise a Lua error value directly, without a Rust callback turning it into Value::Error.
        lua.globals().set("next_test_rpc", host.service_table("rpc").unwrap()).unwrap();
        lua.globals().set("next_test_id", outer["params"]["nextId"].as_str().unwrap()).unwrap();
        lua.load(
            r#"local found = false
            for _, slots in pairs(next_test_rpc.nexts) do
                local slot = slots[next_test_id]
                if slot then
                    slot.next = function() error(next_failure_secret, 0) end
                    found = true
                end
            end
            assert(found)"#,
        )
        .exec()
        .unwrap();
    }
    rpc_send(
        &mut cw,
        json!({"jsonrpc":"2.0","id":"next","method":methods::HOOKS_NEXT,
            "params":{"nextId":outer["params"]["nextId"]}}),
    )
    .await;
    let reply = loop {
        let msg = rpc_read(&mut cr).await;
        if msg["id"] == "next" {
            break msg;
        }
        if msg["method"] == methods::HOOK_CALL {
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"next":true}})).await;
        }
    };
    assert_eq!(reply["error"]["data"]["code"], "internal", "{reply}");
    assert!(!reply.to_string().contains(SECRET), "unstructured exception leaked: {reply}");
    assert!(!reply.to_string().contains("stack traceback"), "unstructured stack leaked: {reply}");
    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":outer["id"],"result":{"value":{"model":"m"}}})).await;
    waterfall.await.unwrap().unwrap();
    finish(host, server).await;
}

#[tokio::test]
async fn rpc_hooks_next_masks_unstructured_rust_error() {
    tokio::task::LocalSet::new().run_until(next_hook_unstructured_error(true)).await;
}

#[tokio::test]
async fn rpc_hooks_next_masks_unstructured_lua_error() {
    tokio::task::LocalSet::new().run_until(next_hook_unstructured_error(false)).await;
}

/// CK-2 audit B4 #1/#2: a protocol client reads `nextId` off a real `hook.call` frame and asks
/// `hooks.next` for the inner value of a real `request/build` (whose request carries a `cancel`
/// handle): the inner request arrives projected as JSON, the client answers with it, and the
/// request goes to the provider with the client's change.
#[tokio::test]
async fn rpc_request_build_hooks_next_reads_next_id_and_returns_the_projected_inner_request() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            host.lua()
                .load(
                    r#"
                    SENT = {}
                    rb_llm:register_provider({
                        name = "primary",
                        is_configured = function() return true end,
                        models = { { id = "m", context_window = 100000, max_output = 4096 } },
                        stream = function(req)
                            SENT[#SENT + 1] = tostring(req.system)
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok" } } }
                        end,
                    })
                    rb_llm:set_model("primary/m", { save = false })
                    "#,
                )
                .exec_async()
                .await
                .unwrap();
            let client = tokio::task::spawn_local(async move {
                loop {
                    let msg = read_until_eof(&mut cr).await.expect("EOF while the request runs");
                    if msg["method"] != methods::HOOK_CALL || msg["params"]["event"] != "request/build" {
                        continue;
                    }
                    let next_id = msg["params"]["nextId"].clone();
                    assert!(next_id.is_string(), "hook.call carries no nextId: {msg}");
                    let inner = request(&mut cr, &mut cw, "next", methods::HOOKS_NEXT, json!({"nextId": next_id})).await;
                    assert!(inner["error"].is_null(), "hooks.next: {inner}");
                    let mut req = inner["result"]["value"].clone();
                    assert!(req["model"].is_object(), "{inner}");
                    req["system"] = json!("via-next");
                    rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":req}})).await;
                    return (cr, cw);
                }
            });
            let result = host.prompt("hello", json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
            let sent: Vec<String> = host.lua().load("return SENT").eval().unwrap();
            assert_eq!(sent, vec!["via-next"]);
            let _keep = tokio::time::timeout(std::time::Duration::from_secs(30), client).await.unwrap().unwrap();
            finish(host, server).await;
        })
        .await;
}

/// CK-2 quick review #1: a continuation goes with whatever revokes the hook, not only a withdrawn
/// grant or publicity: the client unsubscribes the hook, or withdraws `capabilities.hooks`, while it
/// holds a `request/build` callback. Its `hooks.next` is then refused, the inner listener (which
/// adds a message, as the goal plugin does) does not run for it and nothing of it reaches the
/// client.
async fn hooks_next_after_the_client_revokes(revoke: &'static str, reply_value: bool, restore: bool) {
    const MARKER: &str = "inner-listener-marker-ck2q1";
    let _host_guard = HOST_LOCK.lock().await;
    let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
    let invalid = request(&mut cr, &mut cw, "invalid", methods::HOOKS_NEXT, json!({"nextId": "not-a-next-id"})).await;
    assert_eq!(invalid["error"]["data"]["code"], "invalid_arguments", "{invalid}");
    host.lua()
        .load(format!(
            r#"
            INNER_RAN = 0
            SENT_SYSTEMS = {{}}
            rb_ctx:on("request/build", function(req, next)
                INNER_RAN = INNER_RAN + 1
                req.messages[#req.messages + 1] = {{ role = "user", content = {{ {{ type = "text", text = "{MARKER}" }} }} }}
                return next(req)
            end)
            rb_llm:register_provider({{
                name = "primary",
                is_configured = function() return true end,
                models = {{ {{ id = "m", context_window = 100000, max_output = 4096 }} }},
                stream = function(req)
                    SENT_SYSTEMS[#SENT_SYSTEMS + 1] = tostring(req.system)
                    return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "ok" }} }} }}
                end,
            }})
            rb_llm:set_model("primary/m", {{ save = false }})
            "#
        ))
        .exec_async()
        .await
        .unwrap();
    // this test's hook runs first (`prepend`), the marker listener inside its step
    let sub = request(
        &mut cr,
        &mut cw,
        "sub",
        methods::HOOKS_SUBSCRIBE,
        json!({"hooks":[{"event":"request/build","mode":"waterfall","prepend":true}]}),
    )
    .await;
    let mine = sub["result"]["ids"][0].clone();
    assert!(mine.is_string(), "{sub}");
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let client = tokio::task::spawn_local(async move {
        let mut seen_tx = Some(seen_tx);
        while let Some(call) = read_until_eof(&mut cr).await {
            if call["method"] != methods::HOOK_CALL {
                continue;
            }
            let Some(seen) = seen_tx.take_if(|_| call["params"]["hook"] == mine) else {
                // the rig's own hook: pass on
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":call["id"],"result":{"next":true}})).await;
                continue;
            };
            assert!(!call.to_string().contains(MARKER), "the inner listener runs inside the client's step: {call}");
            let revoked = match revoke {
                "unsubscribe" => {
                    request(&mut cr, &mut cw, "revoke", methods::HOOKS_UNSUBSCRIBE, json!({"ids": [mine.clone()]}))
                        .await
                }
                _ => {
                    request(&mut cr, &mut cw, "revoke", methods::INITIALIZE, json!({"capabilities": {"hooks": false}}))
                        .await
                }
            };
            assert!(revoked["error"].is_null(), "{revoked}");
            let next =
                request(&mut cr, &mut cw, "next", methods::HOOKS_NEXT, json!({"nextId": call["params"]["nextId"]}))
                    .await;
            if restore {
                let restored =
                    request(&mut cr, &mut cw, "restore", methods::INITIALIZE, json!({"capabilities": {"hooks": true}}))
                        .await;
                assert!(restored["error"].is_null(), "{restored}");
            }
            let result = if reply_value {
                let mut value = call["params"]["args"][0].clone();
                value["system"] = json!("revoked-peer-rewrite");
                json!({"value": value})
            } else {
                json!({"next":true})
            };
            let _ = seen.send(next);
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":call["id"],"result":result})).await;
        }
    });
    // without capabilities.hooks the rig's own hook fails the checked waterfall: the turn's
    // outcome is not what this checks
    let _ = host.prompt("hello", json!({})).await.unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(30), seen_rx).await.unwrap().expect("no hook.call");
    // The original callback has now settled; sampling earlier misses a late `next` reply.
    let inner_ran: i64 = host.lua().load("return INNER_RAN").eval().unwrap();
    let sent: Vec<String> = host.lua().load("return SENT_SYSTEMS").eval().unwrap();
    assert!(!next.to_string().contains(MARKER), "{revoke}: the inner listener's message reached the client: {next}");
    assert_eq!(inner_ran, 0, "{revoke}: the inner chain ran for a revoked continuation");
    assert!(!sent.iter().any(|system| system == "revoked-peer-rewrite"), "{revoke}: {sent:?}");
    let why = if revoke == "unsubscribe" { "the hook was unsubscribed" } else { "withdrew capabilities.hooks" };
    let message = next["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains(why), "{revoke}: hooks.next was not refused as revoked: {next}");
    assert_eq!(next["error"]["data"]["code"], "denied", "{revoke}: {next}");
    client.abort();
    finish(host, server).await;
}

#[tokio::test]
async fn rpc_hooks_next_after_the_hook_is_unsubscribed_is_refused_without_the_inner_value() {
    tokio::task::LocalSet::new().run_until(hooks_next_after_the_client_revokes("unsubscribe", false, false)).await;
}

#[tokio::test]
async fn rpc_hooks_next_after_capabilities_hooks_is_withdrawn_is_refused_without_the_inner_value() {
    tokio::task::LocalSet::new().run_until(hooks_next_after_the_client_revokes("initialize", false, false)).await;
}

#[tokio::test]
async fn rpc_revoked_waterfall_reply_cannot_rewrite_after_capability_is_restored() {
    tokio::task::LocalSet::new().run_until(hooks_next_after_the_client_revokes("initialize", true, true)).await;
}

async fn granted_peer_provider_is_owned_by_connection(replace_first: bool) {
    let _host_guard = HOST_LOCK.lock().await;
    let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
    let allowed = request(
        &mut cr,
        &mut cw,
        "allow-providers",
        methods::OPTIONS_SET,
        json!({"values": {"peer": {"allow": ["providers.register", "provider-register:hostprov"]}}}),
    )
    .await;
    assert!(allowed["error"].is_null(), "{allowed}");
    let (peer, peer_server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(peer_server);
    let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
    let (pr, mut pw) = tokio::io::split(peer);
    let mut pr = BufReader::new(pr);
    let init =
        request(&mut pr, &mut pw, "init", methods::INITIALIZE, json!({"capabilities": {"providers": true}})).await;
    assert!(init["error"].is_null(), "{init}");
    host.lua().load("WEAK_PROVIDERS = setmetatable({}, {__mode='v'})").exec().unwrap();
    for (index, model) in ["m1", "m2"].into_iter().enumerate() {
        let reg = request(
            &mut pr,
            &mut pw,
            if index == 0 { "register" } else { "replace" },
            methods::PROVIDERS_REGISTER,
            json!({"name":"hostprov", "defaultModel":model, "replace":replace_first || index != 0,
                "models":[{"id":model,"name":"Host Model 1","contextWindow":128000,"maxOutput":4096}]}),
        )
        .await;
        assert!(reg["error"].is_null(), "granted peer provider registration: {reg}");
        let models = request(&mut cr, &mut cw, "models", methods::MODELS_LIST, json!({})).await;
        assert!(
            models["result"]["models"].as_array().unwrap().iter().any(|m| m["ref"] == format!("hostprov/{model}")),
            "provider model missing: {models}"
        );
        host.lua().load(format!("WEAK_PROVIDERS[{}] = rb_llm:provider('hostprov')", index + 1)).exec().unwrap();
    }
    drop((pr, pw));
    tokio::time::timeout(Duration::from_secs(10), peer_task).await.unwrap().unwrap();
    let models = request(&mut cr, &mut cw, "models-after", methods::MODELS_LIST, json!({})).await;
    assert!(
        !models["result"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["ref"].as_str().is_some_and(|r| r.starts_with("hostprov/"))),
        "the disconnected peer's provider remains: {models}"
    );
    host.lua().gc_collect().unwrap();
    host.lua().gc_collect().unwrap();
    let retained: bool = host.lua().load("return next(WEAK_PROVIDERS) ~= nil").eval().unwrap();
    assert!(!retained, "a disconnected peer's provider table is still retained");
    finish(host, server).await;
}

#[tokio::test]
async fn rpc_granted_peer_registers_and_replaces_a_provider_without_retaining_it() {
    tokio::task::LocalSet::new().run_until(granted_peer_provider_is_owned_by_connection(false)).await;
}

#[tokio::test]
async fn rpc_granted_peer_can_register_a_provider_with_replace_true() {
    tokio::task::LocalSet::new().run_until(granted_peer_provider_is_owned_by_connection(true)).await;
}

#[tokio::test]
async fn rpc_primary_provider_disconnect_does_not_retain_its_table() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            let init = request(&mut cr, &mut cw, "init-providers", methods::INITIALIZE,
                json!({"capabilities": {"hooks": true, "providers": true}})).await;
            assert!(init["error"].is_null(), "{init}");
            let effect_count = || -> i64 {
                host.lua().load("local rpc = rb_ctx:get('rpc'); for _, c in pairs(rpc.contexts) do return #c.fiber._disposables:values() end").eval().unwrap()
            };
            let before = effect_count();
            let reg = request(&mut cr, &mut cw, "register", methods::PROVIDERS_REGISTER,
                json!({"name":"hostprov", "defaultModel":"m1", "models":[{"id":"m1", "name":"Host Model 1",
                    "contextWindow":128000, "maxOutput":4096}]})).await;
            assert!(reg["error"].is_null(), "{reg}");
            host.lua().load("WEAK_PROVIDER = setmetatable({rb_llm:provider('hostprov')}, {__mode='v'}); assert(WEAK_PROVIDER[1] ~= nil, 'provider was not captured')").exec().unwrap();
            assert_eq!(effect_count(), before + 1, "provider effect does not belong to the connection");
            drop((cr, cw));
            tokio::time::timeout(Duration::from_secs(10), server).await.unwrap().unwrap();
            host.lua().gc_collect().unwrap();
            host.lua().gc_collect().unwrap();
            let retained: bool = host.lua().load("return WEAK_PROVIDER[1] ~= nil").eval().unwrap();
            assert!(!retained, "a disconnected primary's provider table is still retained");
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_revoked_voter_reply_stays_denied_after_capability_is_restored() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            let sub = request(
                &mut cr,
                &mut cw,
                "sub-voter",
                methods::HOOKS_SUBSCRIBE,
                json!({"hooks":[{"event":"tool/before", "mode":"policy"}]}),
            )
            .await;
            assert!(sub["error"].is_null(), "{sub}");
            let lua = host.lua().clone();
            let vote = tokio::task::spawn_local(async move {
                lua.load("return rb_ctx:get('policy'):decide('tool/before', { {} })").eval_async::<Table>().await
            });
            let call = next_hook_call(&mut cr).await;
            assert_eq!(call["params"]["mode"], "policy", "{call}");
            for (id, hooks) in [("revoke-voter", false), ("restore-voter", true)] {
                let response =
                    request(&mut cr, &mut cw, id, methods::INITIALIZE, json!({"capabilities":{"hooks":hooks}})).await;
                assert!(response["error"].is_null(), "{response}");
            }
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0", "id":call["id"],
                "result":{"value":{"decision":"allow"}}}),
            )
            .await;
            let decision = vote.await.unwrap().unwrap();
            assert_eq!(decision.get::<String>("decision").unwrap(), "deny", "revoked voter reply was accepted");
            finish(host, server).await;
        })
        .await;
}

#[tokio::test]
async fn rpc_cancelled_voter_does_not_leave_a_pending_slot() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            let sub = request(
                &mut cr,
                &mut cw,
                "sub-voter",
                methods::HOOKS_SUBSCRIBE,
                json!({"hooks":[{"event":"tool/before", "mode":"policy"}]}),
            )
            .await;
            assert!(sub["error"].is_null(), "{sub}");
            let lua = host.lua().clone();
            let vote = tokio::task::spawn_local(async move {
                lua.load("return rb_ctx:get('policy'):decide('tool/before', { {} })").eval_async::<Table>().await
            });
            let call = next_hook_call(&mut cr).await;
            assert_eq!(call["params"]["mode"], "policy", "{call}");
            vote.abort();
            let _ = vote.await;
            let remaining: i64 = host
                .lua()
                .load("local n = 0; for _, slots in pairs(rb_ctx:get('rpc').nexts) do for _ in pairs(slots) do n = n + 1 end end; return n")
                .eval()
                .unwrap();
            assert_eq!(remaining, 0, "cancelled voter left a pending slot");
            finish(host, server).await;
        })
        .await;
}

#[tokio::test]
async fn rpc_peer_waterfall_reply_stays_revoked_after_the_grant_is_restored() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig_with_peer_hooks(None, true).await;
            let (peer, peer_server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(peer_server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (pr, mut pw) = tokio::io::split(peer);
            let mut pr = BufReader::new(pr);
            let init =
                request(&mut pr, &mut pw, "init", methods::INITIALIZE, json!({"capabilities":{"hooks":true}})).await;
            assert!(init["error"].is_null(), "{init}");
            let sub = request(
                &mut pr,
                &mut pw,
                "sub",
                methods::HOOKS_SUBSCRIBE,
                json!({"hooks":[{"event":"request/build", "mode":"waterfall", "prepend":true}]}),
            )
            .await;
            assert!(sub["error"].is_null(), "{sub}");
            let waterfall = start_request_build_waterfall(&host);
            let call = next_hook_call(&mut pr).await;
            for (id, allow) in [("revoke", json!([])), ("restore", json!(["prompt", "hooks.subscribe"]))] {
                let response =
                    request(&mut cr, &mut cw, id, methods::OPTIONS_SET, json!({"values":{"peer":{"allow":allow}}}))
                        .await;
                assert!(response["error"].is_null(), "{response}");
            }
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0", "id":call["id"],
                "result":{"value":{"model":"revoked-peer-rewrite"}}}),
            )
            .await;
            let result = tokio::time::timeout(Duration::from_secs(10), waterfall).await.unwrap().unwrap();
            assert!(result.is_err(), "the revoked peer's waterfall reply was accepted: {result:?}");
            drop((pr, pw));
            tokio::time::timeout(Duration::from_secs(10), peer_task).await.unwrap().unwrap();
            finish(host, server).await;
        })
        .await;
}

/// CK-2 audit B4 #5: a rewrite point (`tool/rewrite`) has no inner value to hand out: `hooks.next`
/// on its step is refused with an error that says so, and passing on keeps the arguments.
#[tokio::test]
async fn rpc_rewrite_point_refuses_hooks_next() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            let sub = request(
                &mut cr,
                &mut cw,
                "sub",
                methods::HOOKS_SUBSCRIBE,
                json!({"hooks":[{"event":"tool/rewrite","mode":"waterfall"}]}),
            )
            .await;
            assert!(sub["error"].is_null(), "{sub}");
            let lua = host.lua().clone();
            let rewrite = tokio::task::spawn_local(async move {
                lua.load(
                    r#"local r = rb_ctx:get("policy"):rewrite("tool/rewrite", { name = "bash", arguments = { a = 1 } })
                    return mare.json.encode({ v = r.arguments, e = r.reason })"#,
                )
                .eval_async::<String>()
                .await
                .unwrap()
            });
            let call = loop {
                let msg = read_until_eof(&mut cr).await.expect("EOF");
                if msg["method"] == methods::HOOK_CALL && msg["params"]["event"] == "tool/rewrite" {
                    break msg;
                }
            };
            let next =
                request(&mut cr, &mut cw, "next", methods::HOOKS_NEXT, json!({"nextId": call["params"]["nextId"]}))
                    .await;
            assert_eq!(next["error"]["code"], json!(codes::INVALID_PARAMS), "{next}");
            let message = next["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("tool/rewrite") && message.contains("hooks.next"), "{next}");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":call["id"],"result":{"next":true}})).await;
            let out: serde_json::Value = serde_json::from_str(&rewrite.await.unwrap()).unwrap();
            assert!(out["e"].is_null(), "{out}");
            finish(host, server).await;
        })
        .await;
}

/// CK-2 audit B4 #3 (the design constraint), CK-2 quick review #4: a model tool's sandboxed work
/// (inside a real `mare.exec.run`, which binds the thread's exec_ctx) cannot register a policy
/// voter or rewriter, neither with the policy service nor through the `rpc` service's own methods;
/// each is refused as a permission refusal (`denied`), not by some other error.
#[tokio::test]
async fn restricted_context_cannot_register_a_voter_directly_or_through_the_rpc_service() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, _dir, .. } = rig(None).await;
            let lua = host.lua();
            lua.globals().set("rs_policy", host.service_table("policy").unwrap()).unwrap();
            lua.globals().set("rs_rpc", host.service_table("rpc").unwrap()).unwrap();
            let refused: Vec<String> = lua
                .load(
                    r#"
                    -- the rig's own (primary) connection: a live one, never revoked
                    local id = next(rs_rpc.contexts)
                    assert(id ~= nil, "no live RPC connection")
                    local out = {}
                    local sandboxed = { sandbox = { level = "read-only", network = true } }
                    assert(mare.exec.run(sandboxed, function()
                        for _, try in ipairs({
                            function() return rs_policy:voter("tool/before", function() return "allow" end) end,
                            function() return rs_policy:rewriter("tool/rewrite", function() end) end,
                            function() return rs_rpc:voter(id, "h", "tool/before") end,
                            function() return rs_rpc:hook(id, "h", "tool/rewrite", "waterfall") end,
                        }) do
                            local ok, err = pcall(try)
                            out[#out + 1] = ok and "registered" or tostring(err)
                        end
                        return true
                    end))
                    return out
                    "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(refused.len(), 4, "{refused:?}");
            for (i, why) in refused.iter().enumerate() {
                assert!(
                    why.starts_with("denied:") && why.contains("sandboxed"),
                    "#{i}: not the permission refusal: {why}"
                );
            }
            finish(host, server).await;
        })
        .await;
}
