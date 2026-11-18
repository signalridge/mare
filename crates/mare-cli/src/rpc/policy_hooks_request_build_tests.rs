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
    rig_with_peer_hooks(events, false).await
}

async fn rig_with_peer_hooks(events: Option<serde_json::Value>, peer_hooks: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({
            "model": "primary/m",
            "fallback_models": ["fallback/m"],
            "plugins": { "permissions": { "enabled": false } },
            "peer": { "allow": if peer_hooks { vec!["prompt", "hooks.subscribe"] } else { vec!["prompt"] } },
            "public_events": if peer_hooks { vec!["request/build"] } else { vec![] },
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
    lua.globals().set("rb_ctx", host.kernel.host_ctx().unwrap()).unwrap();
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
                    rb_llm:register_provider({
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
                    rb_llm:register_provider({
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
                    rb_llm:set_model("primary/m", { save = false })
                    "#,
                )
                .exec_async().await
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
                            rb_llm:register_provider({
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
                        rb_ctx:on("request/build", function(req, next)
                            if req.model.provider == BROKEN then
                                req.not_json = function() end
                            end
                            return next(req)
                        end, { prepend = true })
                        rb_llm:set_model("primary/m", { save = false })
                        "#,
                    )
                    .exec_async().await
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
                        rb_llm:register_provider({
                            name = name,
                            is_configured = function() return true end,
                            models = { { id = "m", context_window = 100000, max_output = 4096 } },
                            stream = function()
                                SENT[#SENT + 1] = name
                                error({ message = "quota exhausted", kind = "quota", retryable = false })
                            end,
                        })
                    end
                    rb_llm:set_model("primary/m", { save = false })
                    "#,
                )
                .exec_async()
                .await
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

/// rev-base p2 must-fix 1: a checked waterfall over a model table (function-valued parameter
/// rules) through an RPC hook (request/build, the protocol's remote waterfall). Returned as is, the next listener and the caller get the
/// original table, functions included; changed, the waterfall fails instead of passing on a model
/// that silently lost its functions. The client follows the CK-3 remote waterfall protocol
/// (mare_kernel/plugins/rpc.lua:13): a rewrite asks `hooks.next` for the inner value first.
#[tokio::test]
async fn rpc_waterfall_over_a_model_table_round_trips_or_fails() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let Rig { host, server, mut cr, mut cw, _dir } = rig(None).await;
            // the rig's remote request/build waterfall (A3: the protocol's remote waterfall). A
            // remote rewrite first asks for the inner value with `hooks.next { nextId }` (the later
            // listeners run then), and answers `{ value }`; a bare `{ value }` would short-circuit
            // (mare_kernel/plugins/rpc.lua:13). The answer is the inner value after a JSON round
            // trip, renamed when `change` is set.
            let change = std::rc::Rc::new(std::cell::Cell::new(false));
            let rename = change.clone();
            let client = tokio::task::spawn_local(async move {
                let mut asked = 0u64;
                while let Some(msg) = read_until_eof(&mut cr).await {
                    if msg["method"] == methods::HOOK_CALL {
                        let next_id = msg["params"]["nextId"]
                            .as_str()
                            .unwrap_or_else(|| panic!("a waterfall step has a nextId: {msg}"))
                            .to_owned();
                        asked += 1;
                        let ask = format!("next-{asked}");
                        rpc_send(
                            &mut cw,
                            json!({"jsonrpc":"2.0","id":ask,"method":methods::HOOKS_NEXT,"params":{"nextId":next_id}}),
                        )
                        .await;
                        let mut inner = None;
                        while let Some(reply) = read_until_eof(&mut cr).await {
                            if reply["id"] == json!(ask) {
                                inner = Some(reply["result"]["value"].clone());
                                break;
                            }
                        }
                        let mut value = inner.expect("hooks.next answered");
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
                    rb_ctx:on("request/build", function(m, next)
                        NEXT_SAW = type(m.params.custom.wire.responses) == "function"
                        return next(m)
                    end)"#,
                )
                .exec()
                .unwrap();
            let run = r#"
                NEXT_SAW = nil
                local M = { id = "m", provider = "p", name = "M",
                    params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } }
                local ok, out = pcall(function() return rb_ctx:get("bus"):waterfall_checked("request/build", M) end)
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
                    rb_llm:register_provider({
                        name = "primary",
                        is_configured = function() return true end,
                        models = { { id = "m", context_window = 100000, max_output = 4096,
                            params = { custom = { default = true, wire = { responses = function(r) r.x = true end } } } } },
                        stream = function()
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "sent" } } }
                        end,
                    })
                    rb_llm:set_model("primary/m", { save = false })
                    "#,
                )
                .exec_async().await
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
                    rb_llm:register_provider({
                        name = "primary",
                        is_configured = function() return true end,
                        models = { { id = "m", context_window = 100000, max_output = 4096 } },
                        stream = function()
                            STREAMED()
                            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "sent" } } }
                        end,
                    })
                    rb_llm:set_model("primary/m", { save = false })
                    "#,
                )
                .exec_async().await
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
