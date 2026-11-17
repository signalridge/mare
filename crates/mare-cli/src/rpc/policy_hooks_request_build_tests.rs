//! `request/build` through RPC host hooks on the real agent path: primary and fallback requests,
//! model descriptions with functional parameter rules, numeric re-encoding by the hook client,
//! fail-closed conversion (checked waterfall), and the RPC event stream (`events.subscribe`).
use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

type Reader = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

struct Rig {
    host: Arc<Host>,
    server: tokio::task::JoinHandle<()>,
    cr: Reader,
    cw: Writer,
    _dir: tempfile::TempDir,
}

/// A host with `primary/m` → `fallback/m`, an RPC client with `capabilities.hooks` subscribed to
/// `request/build` (waterfall), and optionally an RPC event subscription.
async fn rig(events: Option<serde_json::Value>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({
            "model": "primary/m",
            "fallback_models": ["fallback/m"],
            "plugins": { "permissions": { "enabled": false } },
            // a restricted peer: may prompt, nothing else
            "peer": { "allow": ["prompt"] }
        }),
        load_init: false,
        project_trusted: false,
        args: json!({"no_session":true}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let server = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);
    let mut call = async |id: i64, method: &str, params: serde_json::Value, cr: &mut Reader| {
        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
        loop {
            let msg = rpc_read(cr).await;
            if msg["id"] == id {
                assert!(msg["error"].is_null(), "{method}: {msg}");
                break;
            }
        }
    };
    call(1, "initialize", json!({"capabilities":{"hooks":true}}), &mut cr).await;
    call(
        2,
        "hooks.subscribe",
        json!({"hooks":[{"event":"request/build","mode":"waterfall","priority":10000}]}),
        &mut cr,
    )
    .await;
    if let Some(filter) = events {
        call(3, "events.subscribe", filter, &mut cr).await;
    }
    let lua = host.lua();
    lua.globals().set("rb_ctx", mare_kernel::root_ctx(&host.kernel).unwrap()).unwrap();
    lua.globals().set("rb_llm", host.service_table("llm").unwrap()).unwrap();
    Rig { host, server, cr, cw, _dir: dir }
}

/// A background client's read: no deadline (the test bounds the request), `None` at EOF.
async fn read_until_eof(cr: &mut Reader) -> Option<serde_json::Value> {
    let mut line = String::new();
    (cr.read_line(&mut line).await.unwrap() > 0).then(|| serde_json::from_str(&line).unwrap())
}

/// Send `state.get` and read until its reply; `stream.failed`, EOF or a timeout fail the test.
async fn stream_intact_through_reply(cr: &mut Reader, cw: &mut Writer) {
    rpc_send(cw, json!({"jsonrpc":"2.0","id":"barrier","method":methods::STATE_GET,"params":{}})).await;
    let read = async {
        loop {
            let mut line = String::new();
            let n = cr.read_line(&mut line).await.unwrap();
            assert!(n > 0, "EOF before the barrier reply: the event stream was closed");
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_ne!(msg["method"], methods::STREAM_FAILED, "{msg}");
            if msg["id"] == "barrier" {
                assert!(msg["error"].is_null(), "{msg}");
                return;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), read).await.expect("no barrier reply");
}

async fn finish(host: Arc<Host>, server: tokio::task::JoinHandle<()>) {
    server.abort();
    let _ = server.await;
    host.shutdown().await;
}

/// Models with functional parameter rules (`wire`, `options[*].wire`, bool maps) and a float
/// cost reach the RPC hook as JSON; a hook client that re-encodes `1.0` as `1` (JavaScript
/// `JSON.parse`/`JSON.stringify`) still gets the original model back, the provider sees its
/// functions, and the `events.subscribe` stream delivers both builds without failing.
#[tokio::test]
async fn rpc_request_build_preserves_model_functional_rules_and_streams_events() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } =
                rig(Some(json!({"include": ["request/prepare", "request/build"]}))).await;
            host.lua()
                .load(
                    r#"
                    SEEN = {}
                    rb_llm:register_provider(rb_ctx, {
                        name = "primary",
                        is_configured = function() return true end,
                        models = { {
                            id = "m", context_window = 100000, max_output = 4096,
                            cost = { input = 1.0 },
                            extra_array = mare.json.array(),
                            params = {
                                custom = { default = true, wire = { responses = function(req) req.test = true end } },
                                mode = {
                                    type = "enum", default = "fast",
                                    options = mare.json.array({
                                        { value = "fast", wire = { chat = function(req) req.fast = true end } },
                                        "deep",
                                    }),
                                },
                                flag = {
                                    type = "bool", default = true,
                                    wire = { responses = {
                                        [true] = function(req) req.flag = true end,
                                        [false] = { ["flag"] = false },
                                    } },
                                },
                            },
                        } },
                        stream = function(req)
                            assert(type(req.model.params.custom.wire.responses) == "function")
                            assert(type(req.model.params.mode.options[1].wire.chat) == "function")
                            assert(type(req.model.params.flag.wire.responses[true]) == "function")
                            assert(mare.json.encode(req.model.extra_array) == "[]")
                            SEEN[#SEEN + 1] = "primary:" .. tostring(req.system)
                            error({ message = "quota exhausted", kind = "quota", retryable = false })
                        end,
                    })
                    rb_llm:register_provider(rb_ctx, {
                        name = "fallback",
                        is_configured = function() return true end,
                        models = { {
                            id = "m", context_window = 100000, max_output = 4096,
                            cost = { input = 2.0 },
                            params = { rule = { default = "on", wire = { chat = function(req) req.fallback = true end } } },
                        } },
                        stream = function(req)
                            assert(type(req.model.params.rule.wire.chat) == "function")
                            SEEN[#SEEN + 1] = "fallback:" .. tostring(req.system)
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok" } } }
                        end,
                    })
                    rb_llm:set_model(nil, "primary/m", { save = false })
                    "#,
                )
                .exec()
                .unwrap();

            let client = tokio::task::spawn_local(async move {
                let (mut hooks, mut events) = (Vec::new(), Vec::new());
                while hooks.len() < 2 || events.iter().filter(|e: &&String| e.starts_with("request/build")).count() < 2 {
                    let msg = read_until_eof(&mut cr).await.expect("EOF while the request runs");
                    assert_ne!(msg["method"], methods::STREAM_FAILED, "{msg}");
                    if msg["method"] == methods::HOOK_CALL && msg["params"]["event"] == "request/build" {
                        let mut req = msg["params"]["args"][0].clone();
                        let provider = req["model"]["provider"].as_str().unwrap().to_string();
                        // what a JavaScript client sends back for an untouched 1.0 / 2.0
                        let cost = req["model"]["cost"]["input"].as_f64().unwrap();
                        assert!(req["model"]["cost"]["input"].is_f64(), "{req}");
                        req["model"]["cost"]["input"] = json!(cost as i64);
                        req["system"] = json!(format!("rpc-edited-{provider}"));
                        hooks.push(provider);
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":req}})).await;
                    } else if msg["method"] == methods::EVENT {
                        let data = &msg["params"]["data"];
                        assert!(data["model"]["params"].is_object(), "{msg}");
                        events.push(format!("{}:{}", msg["params"]["type"].as_str().unwrap(), data["model"]["provider"]));
                    }
                }
                // keep the connection open: EOF on the client would cancel the running turn
                (hooks, events, cr, cw)
            });

            let result = host.prompt("hello", json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
            assert_eq!(result["text"], "ok", "{result}");
            let seen: Vec<String> = host.lua().load("return SEEN").eval().unwrap();
            assert_eq!(seen, vec!["primary:rpc-edited-primary", "fallback:rpc-edited-fallback"]);
            assert!(host.kernel.problems().is_empty(), "{:?}", host.kernel.problems());
            let (hooks, events, mut cr, mut cw) =
                tokio::time::timeout(std::time::Duration::from_secs(30), client).await.unwrap().unwrap();
            assert_eq!(hooks, vec!["primary", "fallback"]);
            assert_eq!(
                events,
                vec![r#"request/prepare:"primary""#, r#"request/build:"primary""#, r#"request/build:"fallback""#],
            );
            // Barrier: every reply waits until the events queued before it are delivered
            // (`flush_events`), and a failed stream sends `stream.failed` and never this reply.
            // So everything the finished request queued (agent/end included) is read up to here.
            stream_intact_through_reply(&mut cr, &mut cw).await;
            finish(host, server).await;
        })
        .await;
}

/// A `request/build` value the RPC hook cannot receive (here a non-JSON field added by an earlier
/// in-process listener, as a peer's too-deep `output_schema` would cause) stops the request: no
/// provider call on the primary path, and no fallback call after a fallback-worthy failure.
#[tokio::test]
async fn rpc_request_build_conversion_failure_stops_primary_and_fallback_requests() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            for broken in ["primary", "fallback"] {
                let rig = rig(None).await;
                rig.host.lua().globals().set("BROKEN", broken).unwrap();
                rig.host
                    .lua()
                    .load(
                        r#"
                        SENT = {}
                        for _, name in ipairs({ "primary", "fallback" }) do
                            rb_llm:register_provider(rb_ctx, {
                                name = name,
                                is_configured = function() return true end,
                                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                                stream = function()
                                    SENT[#SENT + 1] = name
                                    if name == "primary" then
                                        error({ message = "quota exhausted", kind = "quota", retryable = false })
                                    end
                                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "sent" } } }
                                end,
                            })
                        end
                        rb_ctx:on("request/build", function(req)
                            if req.model.provider == BROKEN then
                                req.not_json = function() end
                            end
                            return req
                        end, { priority = 20000 })
                        rb_llm:set_model(nil, "primary/m", { save = false })
                        "#,
                    )
                    .exec()
                    .unwrap();
                let Rig { host, server, mut cr, mut cw, _dir } = rig;
                // answers every hook call unchanged; a call never sent never gets answered
                let client = tokio::task::spawn_local(async move {
                    while let Some(msg) = read_until_eof(&mut cr).await {
                        if msg["method"] == methods::HOOK_CALL {
                            let value = msg["params"]["args"][0].clone();
                            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":value}})).await;
                        }
                    }
                });
                let result = host.prompt("hello", json!({})).await.unwrap();
                client.abort();
                let error = result["error"].as_str().unwrap_or_default();
                assert!(error.contains("request/build") && error.contains("conversion failed"), "{broken}: {result}");
                let sent: Vec<String> = host.lua().load("return SENT").eval().unwrap();
                let expected: Vec<&str> = if broken == "primary" { vec![] } else { vec!["primary"] };
                assert_eq!(sent, expected, "{broken}: {result}");
                let _ = client.await;
                finish(host, server).await;
            }
        })
        .await;
}

/// terra API1 review, reproduced on the real RPC path: a restricted peer submits a valid
/// `outputSchema` whose deepest value sits at depth 64 (63 nested objects under `default`).
/// It compiles on its own, but inside the `request/build` value it is at depth 65, so the
/// primary's RPC hook cannot receive it. The request stops there: no hook call, and neither the
/// primary nor the fallback provider is asked.
#[tokio::test]
async fn peer_deep_output_schema_stops_request_build_without_provider_requests() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            host.lua()
                .load(
                    r#"
                    SENT = {}
                    for _, name in ipairs({ "primary", "fallback" }) do
                        rb_llm:register_provider(rb_ctx, {
                            name = name,
                            is_configured = function() return true end,
                            models = { { id = "m", context_window = 100000, max_output = 4096 } },
                            stream = function()
                                SENT[#SENT + 1] = name
                                error({ message = "quota exhausted", kind = "quota", retryable = false })
                            end,
                        })
                    end
                    rb_llm:set_model(nil, "primary/m", { save = false })
                    "#,
                )
                .exec()
                .unwrap();
            let hook_calls = std::rc::Rc::new(std::cell::Cell::new(0));
            let calls = hook_calls.clone();
            let primary = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        calls.set(calls.get() + 1);
                        let value = msg["params"]["args"][0].clone();
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":value}})).await;
                    }
                }
            });

            let mut deepest = json!(1);
            for _ in 0..63 {
                deepest = json!({ "a": deepest });
            }
            let schema = json!({ "type": "object", "default": deepest });
            let lua = host.lua();
            let compiled = mare_shared::lua::json_to_lua(lua, &schema).unwrap();
            mare_shared::lua::strict_lua_to_json(lua, compiled.clone()).expect("depth 64 on its own is valid JSON");
            let in_request = lua.create_table().unwrap();
            in_request.set("output_schema", compiled).unwrap();
            assert!(mare_shared::lua::strict_lua_to_json(lua, mlua::Value::Table(in_request)).is_err());

            let (client, peer_server) = tokio::io::duplex(1 << 20);
            let (sr, sw) = tokio::io::split(peer_server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (pr, mut pw) = tokio::io::split(client);
            let mut pr = BufReader::new(pr);
            rpc_send(&mut pw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
            while rpc_read(&mut pr).await["id"] != 1 {}
            rpc_send(
                &mut pw,
                json!({"jsonrpc":"2.0","id":2,"method":"prompt",
                       "params":{"text":"go","wait":true,"outputSchema":schema}}),
            )
            .await;
            let reply = tokio::time::timeout(std::time::Duration::from_secs(60), async {
                loop {
                    let msg = read_until_eof(&mut pr).await.expect("EOF before the prompt reply");
                    if msg["id"] == 2 {
                        return msg;
                    }
                }
            })
            .await
            .expect("no prompt reply");
            let text = reply.to_string();
            assert!(!text.contains("invalid outputSchema"), "the schema itself is valid: {reply}");
            assert!(text.contains("request/build") && text.contains("conversion failed"), "{reply}");
            let sent: Vec<String> = lua.load("return SENT").eval().unwrap();
            assert!(sent.is_empty(), "provider requests were sent: {sent:?}");

            assert_eq!(hook_calls.get(), 0, "the primary's hook received the request");
            primary.abort();
            let _ = primary.await;
            drop((pr, pw));
            peer_task.abort();
            let _ = peer_task.await;
            finish(host, server).await;
        })
        .await;
}

/// rev-base p2 must-fix 1: a plugin's own checked waterfall over a model table (function-valued
/// parameter rules) through an RPC hook. Returned as is, the next listener and the caller get the
/// original table, functions included; changed, the waterfall fails instead of passing on a model
/// that silently lost its functions.
#[tokio::test]
async fn rpc_waterfall_over_a_model_table_round_trips_or_fails() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"hooks.subscribe",
                       "params":{"hooks":[{"event":"probe/model","mode":"waterfall"}]}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 9 {}
            let change = std::rc::Rc::new(std::cell::Cell::new(false));
            let rename = change.clone();
            let client = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        let mut value = msg["params"]["args"][0].clone();
                        if rename.get() {
                            value["name"] = json!("renamed");
                        }
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":value}})).await;
                    }
                }
            });
            // a listener after the RPC hook sees what the hook handed on
            host.lua()
                .load(
                    r#"NEXT_SAW = nil
                    rb_ctx:on("probe/model", function(m)
                        NEXT_SAW = type(m.params.custom.wire.responses) == "function"
                    end, { priority = -10 })"#,
                )
                .exec()
                .unwrap();
            let run = r#"
                NEXT_SAW = nil
                local M = { id = "m", provider = "p", name = "M",
                    params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } }
                local ok, out = pcall(rb_ctx.waterfall_checked, rb_ctx, "probe/model", M)
                if not ok then return "error: " .. tostring(out) end
                return (out == M and type(out.params.custom.wire.responses) == "function") and "same" or "changed"
            "#;
            let same: String = host.lua().load(run).eval_async().await.unwrap();
            assert_eq!(same, "same", "returned as is: the original model");
            let next: Option<bool> = host.lua().load("return NEXT_SAW").eval().unwrap();
            assert_eq!(next, Some(true), "the next listener got the original table, functions included");
            change.set(true);
            let changed: String = host.lua().load(run).eval_async().await.unwrap();
            assert!(changed.starts_with("error:") && changed.contains("functions"), "{changed}");
            client.abort();
            finish(host, server).await;
        })
        .await;
}

/// api1c-r1 P1: a policy vote is not a replacement value. With a current model whose parameter
/// rules hold functions, an RPC `request/ready` hook voting `{"decision":"allow"}` lets the request
/// go: the vote is not required to carry the model back.
#[tokio::test]
async fn rpc_policy_vote_allows_a_request_whose_model_rules_hold_functions() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"hooks.subscribe",
                       "params":{"hooks":[{"event":"request/ready","mode":"policy"}]}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 9 {}
            host.lua()
                .load(
                    r#"
                    rb_llm:register_provider(rb_ctx, {
                        name = "primary",
                        is_configured = function() return true end,
                        models = { { id = "m", context_window = 100000, max_output = 4096,
                            params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } } },
                        stream = function()
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "sent" } } }
                        end,
                    })
                    rb_llm:set_model(nil, "primary/m", { save = false })
                    "#,
                )
                .exec()
                .unwrap();
            let votes = std::rc::Rc::new(std::cell::Cell::new(0));
            let counted = votes.clone();
            let client = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        // the rig's request/build waterfall gets its argument back unchanged
                        let answer = if msg["params"]["event"] == "request/ready" {
                            counted.set(counted.get() + 1);
                            json!({"decision":"allow"})
                        } else {
                            msg["params"]["args"][0].clone()
                        };
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":answer}})).await;
                    }
                }
            });
            let result = host.prompt("hello", json!({})).await.unwrap();
            assert!(result["error"].is_null(), "{result}");
            assert_eq!(result["text"], "sent", "{result}");
            assert!(votes.get() > 0, "the RPC policy hook voted");
            client.abort();
            finish(host, server).await;
        })
        .await;
}

/// An out-of-process policy voter on request/ready is asked before the provider request and its
/// deny stops the turn (it was registered but never asked when the host's decision folded only the
/// engine's listeners — the remote voter was bypassed).
#[tokio::test]
async fn rpc_policy_voter_on_request_ready_is_asked_and_its_deny_stops_the_turn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"hooks.subscribe",
                       "params":{"hooks":[{"event":"request/ready","mode":"policy"}]}}),
            )
            .await;
            while rpc_read(&mut cr).await["id"] != 9 {}
            let streamed = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = streamed.clone();
            let streamed_fn = host
                .lua()
                .create_function(move |_, ()| {
                    flag.set(true);
                    Ok(())
                })
                .unwrap();
            host.lua().globals().set("STREAMED", streamed_fn).unwrap();
            host.lua()
                .load(
                    r#"
                    rb_llm:register_provider(rb_ctx, {
                        name = "primary",
                        is_configured = function() return true end,
                        models = { { id = "m", context_window = 100000, max_output = 4096 } },
                        stream = function()
                            STREAMED()
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "sent" } } }
                        end,
                    })
                    rb_llm:set_model(nil, "primary/m", { save = false })
                    "#,
                )
                .exec()
                .unwrap();
            let votes = std::rc::Rc::new(std::cell::Cell::new(0));
            let counted = votes.clone();
            let client = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        let answer = if msg["params"]["event"] == "request/ready" {
                            assert_eq!(msg["params"]["mode"], "policy", "{msg}");
                            counted.set(counted.get() + 1);
                            json!({"decision":"deny","reason":"remote says no"})
                        } else {
                            msg["params"]["args"][0].clone()
                        };
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":answer}})).await;
                    }
                }
            });
            let result = host.prompt("hello", json!({})).await.unwrap();
            assert!(votes.get() > 0, "the remote voter on request/ready was not asked: {result}");
            assert!(!streamed.get(), "the provider request went out despite the deny: {result}");
            assert!(result["error"].to_string().contains("remote says no"), "{result}");
            client.abort();
            finish(host, server).await;
        })
        .await;
}

/// A policy subscription to something that is not a decision point is a parameter error naming
/// the points (not an internal error).
#[tokio::test]
async fn rpc_policy_subscription_to_an_unknown_point_is_invalid_params() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":9,"method":"hooks.subscribe",
                       "params":{"hooks":[{"event":"custom/not-a-point","mode":"policy"}]}}),
            )
            .await;
            let reply = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 9 {
                    break msg;
                }
            };
            assert_eq!(reply["error"]["code"], json!(codes::INVALID_PARAMS), "{reply}");
            let message = reply["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("not a policy decision point") && message.contains("request/ready"), "{reply}");
            finish(host, server).await;
        })
        .await;
}

/// api1c-r2: a bail result is its own value, not a replacement of the argument. A plugin's
/// `ctx:bail("probe/check", { model = <rules with functions> })` with an RPC hook answering `true`
/// gets `true` back; the model-restoration check applies only to what the producer dispatched as a
/// waterfall (a client subscribing in bail mode to a waterfall does not escape it).
#[tokio::test]
async fn rpc_bail_result_is_not_measured_against_the_argument() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            for (id, event) in [(9, "probe/check"), (10, "probe/model")] {
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":id,"method":"hooks.subscribe",
                           "params":{"hooks":[{"event":event,"mode":"bail"}]}}),
                )
                .await;
                while rpc_read(&mut cr).await["id"] != id {}
            }
            let client = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        let answer = match msg["params"]["event"].as_str() {
                            Some("probe/check") => json!(true),
                            // a changed model answered to a waterfall, under a bail subscription
                            _ => {
                                let mut m = msg["params"]["args"][0].clone();
                                m["name"] = json!("renamed");
                                m
                            }
                        };
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":answer}})).await;
                    }
                }
            });
            let out: String = host
                .lua()
                .load(
                    r#"
                    local M = { id = "m", provider = "p", name = "M",
                        params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } }
                    local r = rb_ctx:bail("probe/check", { model = M })
                    local ok, e = pcall(rb_ctx.waterfall_checked, rb_ctx, "probe/model", M)
                    return tostring(r) .. "|" .. (ok and "accepted" or ("refused: " .. tostring(e)))
                    "#,
                )
                .eval_async()
                .await
                .unwrap();
            let (bail, waterfall) = out.split_once('|').unwrap();
            assert_eq!(bail, "true", "the bail result itself");
            assert!(waterfall.starts_with("refused") && waterfall.contains("functions"), "{waterfall}");
            client.abort();
            finish(host, server).await;
        })
        .await;
}

/// b2a-1530 terra API1c 必修: a plain or checked emit inside a waterfall listener does not
/// inherit the outer waterfall's replacement semantics (its listeners' answers are ignored),
/// while a waterfall nested the same way is still restore-checked.
#[tokio::test]
async fn rpc_nested_checked_emit_does_not_inherit_the_outer_waterfall() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            for (id, event) in [(9, "probe/inner"), (10, "probe/inner_wf"), (11, "probe/inner_emit")] {
                rpc_send(
                    &mut cw,
                    json!({"jsonrpc":"2.0","id":id,"method":"hooks.subscribe",
                           "params":{"hooks":[{"event":event,"mode":"bail"}]}}),
                )
                .await;
                while rpc_read(&mut cr).await["id"] != id {}
            }
            let client = tokio::task::spawn_local(async move {
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        let answer = match msg["params"]["event"].as_str() {
                            Some("probe/inner_wf") => {
                                let mut m = msg["params"]["args"][0].clone();
                                m["name"] = json!("renamed");
                                m
                            }
                            _ => json!(true),
                        };
                        rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":msg["id"],"result":{"value":answer}})).await;
                    }
                }
            });
            let out: String = host
                .lua()
                .load(
                    r#"
                    local M = { id = "m", provider = "p", name = "M",
                        params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } }
                    local seen = {}
                    rb_ctx:on("probe/outer", function(v)
                        local ok, e = pcall(rb_ctx.emit_checked, rb_ctx, "probe/inner", { model = M })
                        seen[#seen + 1] = ok and "checked ok" or ("checked failed: " .. tostring(e))
                        rb_ctx:emit("probe/inner_emit", M)
                        local wok, we = pcall(rb_ctx.waterfall_checked, rb_ctx, "probe/inner_wf", M)
                        seen[#seen + 1] = wok and "inner waterfall accepted" or ("inner waterfall refused: " .. tostring(we))
                        return v
                    end)
                    rb_ctx:waterfall("probe/outer", 1)
                    return table.concat(seen, "|")
                    "#,
                )
                .eval_async()
                .await
                .unwrap();
            let (checked, inner) = out.split_once('|').unwrap_or((&out, ""));
            assert_eq!(checked, "checked ok", "{out}");
            assert!(inner.starts_with("inner waterfall refused") && inner.contains("functions"), "{out}");
            client.abort();
            finish(host, server).await;
        })
        .await;
}
