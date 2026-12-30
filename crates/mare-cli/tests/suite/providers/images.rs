//! `llm:generate_image`, `llm:image_providers`, and OpenAI's Images API implementation
//! (`/images/generations`, `/images/edits`, and ChatGPT `/codex/images/*`).
//!
//! Reference tests ported from Codex:
//! - `codex-rs/codex-api/src/endpoint/images.rs:244` `generate_posts_typed_request_and_parses_image_response`
//! - `codex-rs/codex-api/src/endpoint/images.rs:376` `edit_posts_typed_request_and_parses_image_response`
//! - `codex-rs/codex-api/src/endpoint/images.rs:424` `image_response_requires_image_data`
//! - `codex-rs/ext/image-generation/src/tests.rs:56` `test_usage_limit_failure_without_an_exhausted_window_reset`

use super::*;
use std::time::Duration;

async fn eval_json(h: &Host, code: &str) -> Value {
    let v: mlua::Value = eval(h, code).await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

fn image_response_json(b64: &str, output_format: Option<&str>, usage: Option<Value>) -> String {
    let mut obj = json!({
        "created": 1778832973u64,
        "background": "opaque",
        "data": [{ "b64_json": b64 }],
        "size": "1024x1536",
    });
    if let Some(fmt) = output_format {
        obj["output_format"] = json!(fmt);
    }
    if let Some(u) = usage {
        obj["usage"] = u;
    }
    obj.to_string()
}

fn sample_usage() -> Value {
    json!({
        "input_tokens": 1474,
        "input_tokens_details": {
            "image_tokens": 1457,
            "text_tokens": 17,
        },
        "output_tokens": 1372,
        "output_tokens_details": {
            "image_tokens": 1372,
            "text_tokens": 0,
        },
        "total_tokens": 2846,
    })
}

async fn api_key_host(env: &mut TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    env.set_var("OPENAI_API_KEY", "sentinel-openai-key-xyz987");
    let h = env
        .host()
        .builtins(&["usage"])
        .config(json!({
            "model": "openai/gpt-6.1-terra",
            "plugins": {
                "provider-openai": {
                    "base_url": format!("{}/openai", server.base),
                    "codex_base_url": format!("{}/codex", server.base),
                    "auth_base_url": format!("{}/auth", server.base),
                },
            },
        }))
        .config(extra)
        .no_session()
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    global(&h, "USAGE", h.service_table("usage").unwrap());
    h
}

async fn chatgpt_image_host(env: &mut TestEnv, server: &MockServer) -> Arc<Host> {
    let h = env
        .host()
        .builtins(&["usage"])
        .config(json!({
            "model": "openai/gpt-6.1-terra",
            "plugins": {
                "provider-openai": {
                    "base_url": format!("{}/openai", server.base),
                    "codex_base_url": format!("{}/codex", server.base),
                    "auth_base_url": format!("{}/auth", server.base),
                },
            },
        }))
        .no_session()
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    global(&h, "USAGE", h.service_table("usage").unwrap());
    exec(
        &h,
        r#"mare.fs.write(mare.paths.auth, mare.json.encode({
            version = 1,
            ["openai-codex"] = {
                type = "oauth",
                access = "sentinel-oauth-access-abc123",
                refresh = "sentinel-oauth-refresh-def456",
                expires = 9999999999999,
                account_id = "acct-img-1",
            },
        }), { mode = 384 })"#,
    )
    .await;
    h
}

fn attach_usage_spy(h: &Host) -> String {
    let _ = h;
    r#"
    USAGE_EVENTS = {}
    C.cordis:on("llm/usage", function(ev)
        USAGE_EVENTS[#USAGE_EVENTS + 1] = ev
    end)
    "#
    .to_string()
}

/// Port of Codex `codex-api/src/endpoint/images.rs:244`
/// `generate_posts_typed_request_and_parses_image_response`.
#[tokio::test]
async fn api_key_generate_posts_request_and_parses_response() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai/images/generations",
            vec![
                Resp::status(200, image_response_json("REDACT_PNG", Some("png"), Some(sample_usage()))),
                Resp::status(200, image_response_json("REDACT_WEBP", Some("webp"), Some(sample_usage()))),
            ],
        );
        let h = api_key_host(&mut env, &server, json!({})).await;
        exec(&h, &attach_usage_spy(&h)).await;

        let res = eval_json(
            &h,
            r#"
            local r, err, kind = LLM:generate_image({
                op = "generate",
                prompt = "a red fox in a field",
                background = "opaque",
                model = "gpt-image-1.5",
                quality = "medium",
                size = "1024x1536",
            })
            assert(r ~= nil, tostring(err) .. " (" .. tostring(kind) .. ")")
            return { result = r, usage_events = USAGE_EVENTS, providers = LLM:image_providers() }
            "#,
        )
        .await;

        assert_eq!(res["providers"], json!(["openai"]));
        assert_eq!(
            res["result"],
            json!({
                "provider": "openai",
                "model": "gpt-image-1.5",
                "images": [{ "data": "REDACT_PNG", "mime": "image/png" }],
            })
        );
        let usage_events = res["usage_events"].as_array().unwrap();
        assert_eq!(usage_events.len(), 1, "{usage_events:?}");
        assert_eq!(usage_events[0]["purpose"], "image");
        assert_eq!(usage_events[0]["provider_id"], "openai");
        assert_eq!(usage_events[0]["model_ref"], "openai/gpt-image-1.5");
        assert_eq!(usage_events[0]["usage"]["cost_unknown"], true);
        assert!(usage_events[0]["usage"].get("service_tier").is_none_or(Value::is_null));
        assert!(usage_events[0].get("subscription").is_none_or(Value::is_null));

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/openai/images/generations");
        assert_eq!(reqs[0].header("authorization"), Some("Bearer sentinel-openai-key-xyz987"));
        assert_eq!(
            reqs[0].json(),
            json!({
                "prompt": "a red fox in a field",
                "background": "opaque",
                "model": "gpt-image-1.5",
                "quality": "medium",
                "size": "1024x1536",
            })
        );

        // Default model/quality/size + webp output_format.
        let r2 = eval_json(
            &h,
            r#"
            local r, err = LLM:generate_image({ op = "generate", prompt = "a blue heron" })
            assert(r ~= nil, tostring(err))
            return r
            "#,
        )
        .await;
        assert_eq!(r2["model"], "gpt-image-2");
        assert_eq!(r2["images"], json!([{ "data": "REDACT_WEBP", "mime": "image/webp" }]));
        let req2 = &server.requests()[1];
        assert_eq!(
            req2.json(),
            json!({
                "prompt": "a blue heron",
                "model": "gpt-image-2",
                "quality": "auto",
                "size": "auto",
            })
        );
        h.shutdown().await;
    })
    .await
}

/// Port of Codex `codex-api/src/endpoint/images.rs:376`
/// `edit_posts_typed_request_and_parses_image_response`.
#[tokio::test]
async fn api_key_edit_posts_inline_data_url_images() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai/images/edits",
            vec![Resp::status(200, image_response_json("EDITED_PNG", Some("png"), Some(sample_usage())))],
        );
        let h = api_key_host(&mut env, &server, json!({})).await;

        let res = eval_json(
            &h,
            r#"
            local bad1, err1, kind1 = LLM:generate_image({ op = "edit", prompt = "add hat", images = {} })
            local bad2, err2, kind2 = LLM:generate_image({
                op = "generate",
                prompt = "fox",
                images = { { data = "Zm9v", mime = "image/png" } },
            })
            local r, err, kind = LLM:generate_image({
                op = "edit",
                prompt = "add a red hat",
                model = "gpt-image-1.5",
                images = {
                    { data = "Zm9v", mime = "image/png" },
                    { data = "YmFy", mime = "image/jpeg" },
                },
            })
            assert(r ~= nil, tostring(err) .. " (" .. tostring(kind) .. ")")
            return {
                bad1 = bad1, kind1 = kind1, err1 = err1,
                bad2 = bad2, kind2 = kind2, err2 = err2,
                result = r,
            }
            "#,
        )
        .await;

        assert!(res["bad1"].is_null());
        assert_eq!(res["kind1"], "invalid");
        assert!(res["bad2"].is_null());
        assert_eq!(res["kind2"], "invalid");
        assert_eq!(res["result"]["images"], json!([{ "data": "EDITED_PNG", "mime": "image/png" }]));

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/openai/images/edits");
        assert_eq!(
            reqs[0].json(),
            json!({
                "images": [
                    { "image_url": "data:image/png;base64,Zm9v" },
                    { "image_url": "data:image/jpeg;base64,YmFy" },
                ],
                "prompt": "add a red hat",
                "model": "gpt-image-1.5",
                "quality": "auto",
                "size": "auto",
            })
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn custom_providers_openai_base_url_applies_to_images() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "custom-base-key-12345");
        let server = MockServer::start().await;
        server.route(
            "/custom-gw/images/generations",
            vec![Resp::status(200, image_response_json("GW_PNG", Some("png"), None))],
        );
        let h = env
            .host()
            .builtins(&["usage"])
            .config(json!({
                "model": "openai/gpt-6.1-terra",
                "providers": {
                    "openai": { "base_url": format!("{}/custom-gw", server.base) },
                },
            }))
            .no_session()
            .build()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());

        let r = eval_json(
            &h,
            r#"
            local r, err = LLM:generate_image({ op = "generate", prompt = "mountain" })
            assert(r ~= nil, tostring(err))
            return r
            "#,
        )
        .await;
        assert_eq!(r["images"], json!([{ "data": "GW_PNG", "mime": "image/png" }]));
        assert_eq!(server.requests()[0].path, "/custom-gw/images/generations");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn chatgpt_login_posts_to_codex_images_with_account_header_and_subscription_usage() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/codex/codex/images/generations",
            vec![Resp::status(200, image_response_json("CODEX_PNG", Some("png"), Some(sample_usage())))],
        );
        let h = chatgpt_image_host(&mut env, &server).await;
        exec(&h, &attach_usage_spy(&h)).await;

        let res = eval_json(
            &h,
            r#"
            local r, err, kind = LLM:generate_image({ op = "generate", prompt = "a lighthouse" })
            assert(r ~= nil, tostring(err) .. " (" .. tostring(kind) .. ")")
            return {
                result = r,
                usage_events = USAGE_EVENTS,
                cost_text = USAGE:cost_text(),
                totals = USAGE:totals(),
            }
            "#,
        )
        .await;

        assert_eq!(res["result"]["images"], json!([{ "data": "CODEX_PNG", "mime": "image/png" }]));
        let uev = &res["usage_events"].as_array().unwrap()[0];
        assert_eq!(uev["purpose"], "image");
        assert_eq!(uev["subscription"], true);
        assert!(uev["usage"].get("service_tier").is_none_or(Value::is_null));
        assert_eq!(res["totals"]["subscription_requests"], 1);
        assert_eq!(res["cost_text"], "subscription, not billed");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/codex/codex/images/generations");
        assert_eq!(reqs[0].header("authorization"), Some("Bearer sentinel-oauth-access-abc123"));
        assert_eq!(reqs[0].header("chatgpt-account-id"), Some("acct-img-1"));
        assert_eq!(reqs[0].header("originator"), Some("mare"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn chatgpt_401_refreshes_once_and_never_retries_when_token_unchanged() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/codex/codex/images/generations",
            vec![
                Resp::status(401, json!({ "error": { "message": "expired token" } }).to_string()),
                Resp::status(200, image_response_json("AFTER_REFRESH", Some("png"), None)),
                Resp::status(401, json!({ "error": { "message": "still unauthorized" } }).to_string()),
            ],
        );
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(
                    200,
                    json!({
                        "access_token": "sentinel-oauth-access-fresh999",
                        "refresh_token": "sentinel-oauth-refresh-fresh999",
                        "expires_in": 3600,
                    })
                    .to_string(),
                ),
                Resp::status(401, json!({ "error": "invalid_grant", "error_description": "revoked" }).to_string()),
            ],
        );
        let h = chatgpt_image_host(&mut env, &server).await;

        let ok_res = eval_json(
            &h,
            r#"
            local r, err = LLM:generate_image({ op = "generate", prompt = "retry after 401" })
            assert(r ~= nil, tostring(err))
            return r
            "#,
        )
        .await;
        assert_eq!(ok_res["images"], json!([{ "data": "AFTER_REFRESH", "mime": "image/png" }]));
        let img_reqs: Vec<_> = server.requests().into_iter().filter(|r| r.path.contains("/images/")).collect();
        assert_eq!(img_reqs.len(), 2);
        assert_eq!(img_reqs[0].header("authorization"), Some("Bearer sentinel-oauth-access-abc123"));
        assert_eq!(img_reqs[1].header("authorization"), Some("Bearer sentinel-oauth-access-fresh999"));

        let fail_res = eval_json(
            &h,
            r#"
            local r, err, kind = LLM:generate_image({ op = "generate", prompt = "no retry on failed refresh" })
            return { ok = r ~= nil, err = err, kind = kind }
            "#,
        )
        .await;
        assert_eq!(fail_res["ok"], false);
        assert_eq!(fail_res["kind"], "auth");
        let err_s = fail_res["err"].as_str().unwrap();
        assert!(err_s.contains("still unauthorized"), "{err_s}");
        assert!(!err_s.contains("sentinel-oauth-access-fresh999"), "{err_s}");
        let img_reqs_after: Vec<_> = server.requests().into_iter().filter(|r| r.path.contains("/images/")).collect();
        assert_eq!(img_reqs_after.len(), 3, "failed refresh must not send a duplicate request");
        h.shutdown().await;
    })
    .await
}

/// Port of Codex `ext/image-generation/src/tests.rs:56`
/// `test_usage_limit_failure_without_an_exhausted_window_reset`.
/// Also verifies non-idempotent 4xx/5xx/429 send exactly one request and never leak bearer tokens
/// or base64 payloads into errors or `provider/request` events.
#[tokio::test]
async fn errors_tell_truth_do_not_retry_and_redact_secrets_and_base64() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let base64_secret = "UE5HX0VURVJOQUxfUEFZTE9BRF9TRUNSRVQ=";
        server.route(
            "/openai/images/generations",
            vec![
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "message": format!("bad prompt with echoed sentinel-openai-key-xyz987 and data:image/png;base64,{base64_secret}"),
                            "type": "invalid_request_error",
                        }
                    })
                    .to_string(),
                ),
                Resp::status(
                    429,
                    json!({
                        "error": {
                            "type": "usage_limit_reached",
                            "code": "usage_limit_reached",
                            "plan_type": "plus",
                            "message": "You have reached your image generation limit.",
                        }
                    })
                    .to_string(),
                ),
                Resp::status(500, json!({ "error": { "message": "internal boom" } }).to_string()),
            ],
        );
        server.route(
            "/openai/images/edits",
            vec![Resp::status(
                400,
                json!({
                    "error": {
                        "message": "bad image data:image/png;base64,AAAA is too large"
                    }
                })
                .to_string(),
            )],
        );
        let h = api_key_host(&mut env, &server, json!({})).await;
        exec(
            &h,
            r#"
            SEEN_WIRE_EVENTS = {}
            C.cordis:on("provider/request", function(wire, next)
                SEEN_WIRE_EVENTS[#SEEN_WIRE_EVENTS + 1] = mare.json.encode(wire)
                return next(wire)
            end)
            "#,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local _, e400, k400 = LLM:generate_image({ op = "generate", prompt = "bad" })
            local _, e429, k429 = LLM:generate_image({ op = "generate", prompt = "limit" })
            local _, e500, k500 = LLM:generate_image({ op = "generate", prompt = "boom" })
            local _, eedit, kedit = LLM:generate_image({
                op = "edit",
                prompt = "edit bad",
                images = { { data = "UE5HX0VURVJOQUxfUEFZTE9BRF9TRUNSRVQ=", mime = "image/png" } },
            })
            return {
                e400 = e400, k400 = k400,
                e429 = e429, k429 = k429,
                e500 = e500, k500 = k500,
                eedit = eedit, kedit = kedit,
                wire_events = SEEN_WIRE_EVENTS,
            }
            "#,
        )
        .await;

        assert_eq!(res["k400"], "invalid");
        let e400 = res["e400"].as_str().unwrap();
        assert!(e400.contains("bad prompt"), "{e400}");
        assert!(!e400.contains("sentinel-openai-key-xyz987"), "token leaked: {e400}");
        assert!(!e400.contains(base64_secret), "base64 leaked: {e400}");

        assert_eq!(res["k429"], "usage_limit");
        assert!(res["e429"].as_str().unwrap().contains("usage limit reached"), "{res}");

        assert_eq!(res["k500"], "server");
        assert!(res["e500"].as_str().unwrap().contains("internal boom"), "{res}");

        assert_eq!(res["kedit"], "invalid");
        let eedit = res["eedit"].as_str().unwrap();
        assert!(
            eedit.contains("bad image [image omitted] is too large"),
            "surrounding message must be preserved: {eedit}"
        );
        assert!(!eedit.contains("AAAA"), "edit base64 leaked in error: {eedit}");

        for ev in res["wire_events"].as_array().unwrap() {
            let s = ev.as_str().unwrap();
            assert!(!s.contains(base64_secret), "base64 leaked into provider/request event");
        }

        // Exactly 4 requests total: 400, 429, 500, edit 400 (no retries on any of them).
        assert_eq!(server.requests().len(), 4);
        h.shutdown().await;
    })
    .await
}

/// Port of Codex `codex-api/src/endpoint/images.rs:424` `image_response_requires_image_data`,
/// plus bounded response body refusal.
#[tokio::test]
async fn missing_image_data_and_oversized_response_are_rejected() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let oversized = "x".repeat(48 * 1024 * 1024 + 1024);
        server.route(
            "/openai/images/generations",
            vec![Resp::status(200, json!({ "created": 1778832973u64 }).to_string()), Resp::status(200, oversized)],
        );
        let h = api_key_host(&mut env, &server, json!({})).await;

        let res = eval_json(
            &h,
            r#"
            local r1, e1, k1 = LLM:generate_image({ op = "generate", prompt = "missing data" })
            local r2, e2, k2 = LLM:generate_image({ op = "generate", prompt = "too big" })
            return { r1 = r1, e1 = e1, k1 = k1, r2 = r2, e2 = e2, k2 = k2 }
            "#,
        )
        .await;

        assert!(res["r1"].is_null());
        assert_eq!(res["k1"], "malformed_response");
        assert!(res["e1"].as_str().unwrap().contains("no image data"), "{res}");

        assert!(res["r2"].is_null());
        assert_eq!(res["k2"], "payload_too_large");
        assert!(res["e2"].as_str().unwrap().contains("exceeded maximum size"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancel_aborts_immediately_without_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let release = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/openai/images/generations",
            vec![Resp::status(200, image_response_json("LATE", Some("png"), None)).hold(release.clone())],
        );
        let h = api_key_host(&mut env, &server, json!({})).await;

        let started = std::time::Instant::now();
        let res = eval_json(
            &h,
            r#"
            local pre = mare.task.token()
            pre:cancel()
            local r0, e0, k0 = LLM:generate_image({ op = "generate", prompt = "pre", cancel = pre })

            local tok = mare.task.token()
            mare.task.spawn(function()
                mare.task.sleep(80)
                tok:cancel()
            end)
            local r1, e1, k1 = LLM:generate_image({ op = "generate", prompt = "inflight", cancel = tok })
            return { r0 = r0, e0 = e0, k0 = k0, r1 = r1, e1 = e1, k1 = k1 }
            "#,
        )
        .await;
        release.notify_waiters();

        assert!(started.elapsed() < Duration::from_secs(5), "cancel took too long: {:?}", started.elapsed());
        assert!(res["r0"].is_null());
        assert_eq!(res["k0"], "cancelled");
        assert!(res["r1"].is_null());
        assert_eq!(res["k1"], "cancelled");
        assert_eq!(server.requests().len(), 1, "pre-cancelled sends 0, inflight sends 1 without retry");
        h.shutdown().await;
    })
    .await
}

/// Cost regression: an API-key image call while the active chat model is priced must leave session
/// `/usage` cost unknown, never pricing image tokens at the chat model's rates.
#[tokio::test]
async fn api_key_image_cost_is_unknown_never_priced_as_chat_model() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let mut usage_with_tier = sample_usage();
        usage_with_tier["service_tier"] = json!("priority");
        server.route(
            "/openai/images/generations",
            vec![
                Resp::status(200, image_response_json("IMG1", Some("png"), Some(usage_with_tier))),
                Resp::status(200, image_response_json("IMG2", Some("png"), None)),
            ],
        );
        let h = api_key_host(
            &mut env,
            &server,
            json!({
                "models": {
                    "openai/gpt-6.1-terra": {
                        "cost": { "input": 10.0, "output": 30.0 },
                        "service_tiers": [
                            { "id": "priority", "name": "Fast", "cost_scale": 2 },
                        ],
                    },
                },
            }),
        )
        .await;
        exec(&h, &attach_usage_spy(&h)).await;

        let res = eval_json(
            &h,
            r#"
            -- Select Fast (service_tier = "priority") for the session; image calls must ignore it.
            local selected, serr = LLM:set_param("speed", "priority", { save = false })
            assert(selected == "priority", tostring(selected) .. ": " .. tostring(serr))

            -- Also pass the priced chat model id so this fails if cost_unknown is omitted.
            local r1, e1 = LLM:generate_image({ op = "generate", prompt = "first", model = "gpt-6.1-terra" })
            assert(r1 ~= nil, tostring(e1))
            local t1 = table.copy(USAGE:totals())
            local c1 = USAGE:cost_text()

            local r2, e2 = LLM:generate_image({ op = "generate", prompt = "second" })
            assert(r2 ~= nil, tostring(e2))
            local t2 = table.copy(USAGE:totals())
            local c2 = USAGE:cost_text()
            return { t1 = t1, c1 = c1, t2 = t2, c2 = c2, usage_events = USAGE_EVENTS }
            "#,
        )
        .await;

        let reqs = server.requests();
        assert!(reqs[0].json().get("service_tier").is_none_or(Value::is_null), "request leaked service_tier");
        assert!(reqs[1].json().get("service_tier").is_none_or(Value::is_null), "request leaked service_tier");
        let uev0 = &res["usage_events"].as_array().unwrap()[0];
        assert!(uev0["usage"].get("service_tier").is_none_or(Value::is_null), "usage leaked service_tier: {uev0}");

        assert_eq!(res["t1"]["cost"], 0);
        assert_eq!(res["t1"]["cost_unknown"], true);
        assert_eq!(res["c1"], "unknown");
        assert_eq!(res["t1"]["input"], 1474);
        assert_eq!(res["t1"]["output"], 1372);
        assert_eq!(res["t1"]["side_requests"], 1);

        assert_eq!(res["t2"]["cost"], 0);
        assert_eq!(res["t2"]["cost_unknown"], true);
        assert_eq!(res["c2"], "unknown");
        assert_eq!(res["t2"]["side_requests"], 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn registration_contract_and_unconfigured_provider() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "");
        let h = env.host().builtins(&["usage"]).config(json!({})).no_session().build_exposed().await;
        global(&h, "LLM", h.service_table("llm").unwrap());

        let res = eval_json(
            &h,
            r#"
            -- Unconfigured OpenAI is excluded from image_providers() and reports truthful auth error.
            local initial = LLM:image_providers()
            local r_unconf, e_unconf, k_unconf = LLM:generate_image({
                provider = "openai", op = "generate", prompt = "fox",
            })

            -- Non-function images field is rejected by validate (returns nil, reason and does not register).
            local bad_disp, bad_err = LLM:register_provider({ provider = "bad-img", images = "nope" })
            local bad_registered = LLM:provider("bad-img") ~= nil

            -- Provider without images returns images_unsupported.
            LLM:register_provider({ provider = "no-img", stream = function() end })
            local r_no, e_no, k_no = LLM:generate_image({
                provider = "no-img", op = "generate", prompt = "fox",
            })

            -- Provider declaring function images registers and runs through provider_accessor.
            local got_usage = {}
            C.cordis:on("llm/usage", function(ev)
                got_usage[#got_usage + 1] = ev
            end)
            LLM:register_provider({
                provider = "stub-img",
                images = function(req)
                    return {
                        images = { { data = "U1RVQg==", mime = "image/png" } },
                        model = req.model or "stub-model",
                        usage = { input = 10, output = 20, cost_unknown = true },
                    }
                end,
            })
            local after = LLM:image_providers()
            local r_stub, e_stub = LLM:generate_image({
                provider = "stub-img", op = "generate", prompt = "owl",
            })
            assert(r_stub ~= nil, tostring(e_stub))

            return {
                initial = initial,
                r_unconf = r_unconf, e_unconf = e_unconf, k_unconf = k_unconf,
                bad_disp = bad_disp, bad_err = tostring(bad_err), bad_registered = bad_registered,
                r_no = r_no, e_no = e_no, k_no = k_no,
                after = after,
                r_stub = r_stub,
                got_usage = got_usage,
            }
            "#,
        )
        .await;

        assert_eq!(res["initial"], json!([]));
        assert!(res["r_unconf"].is_null());
        assert_eq!(res["k_unconf"], "auth");
        assert!(res["e_unconf"].as_str().unwrap().contains("not configured"), "{res}");

        assert!(res["bad_disp"].is_null());
        assert_eq!(res["bad_registered"], false);
        assert!(res["bad_err"].as_str().unwrap().contains("images"), "{res}");

        assert!(res["r_no"].is_null());
        assert_eq!(res["k_no"], "images_unsupported");
        assert!(res["e_no"].as_str().unwrap().contains("does not support image generation"), "{res}");

        assert_eq!(res["after"], json!(["stub-img"]));
        assert_eq!(
            res["r_stub"],
            json!({
                "provider": "stub-img",
                "model": "stub-model",
                "images": [{ "data": "U1RVQg==", "mime": "image/png" }],
            })
        );
        assert_eq!(res["got_usage"].as_array().unwrap().len(), 1);
        assert_eq!(res["got_usage"][0]["purpose"], "image");
        assert_eq!(res["got_usage"][0]["model_ref"], "stub-img/stub-model");
        h.shutdown().await;
    })
    .await
}
