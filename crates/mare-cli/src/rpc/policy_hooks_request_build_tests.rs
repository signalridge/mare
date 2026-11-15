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
            "plugins": { "permissions": { "enabled": false } }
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
                    let msg = rpc_read(&mut cr).await;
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
            let (hooks, events, _cr, _cw) = tokio::time::timeout(std::time::Duration::from_secs(30), client).await.unwrap().unwrap();
            assert_eq!(hooks, vec!["primary", "fallback"]);
            assert_eq!(
                events,
                vec![r#"request/prepare:"primary""#, r#"request/build:"primary""#, r#"request/build:"fallback""#],
            );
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
                    loop {
                        let msg = rpc_read(&mut cr).await;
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
