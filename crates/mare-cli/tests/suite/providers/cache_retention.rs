//! Prompt cache retention tier (`PROV-CACHE`: "none" | "short" | "long") tests.
//! References:
//! - dsh: `packages/llm/llm-pi-ai/src/config.ts:171,369`, `src/adapter.ts:159`
//! - pi-mono: `packages/ai/src/types.ts:252`, `src/api/anthropic-messages.ts:82-106,237`,
//!   `src/api/openai-responses.ts:81-142,361-373`, `src/api/openai-completions.ts:792-824,1068-1088,1643`,
//!   `test/openai-responses-prompt-cache.test.ts:56-71`, `test/openai-completions-prompt-cache.test.ts:115-243`,
//!   `test/openai-responses-chatgpt-sign-in.test.ts:34-75`.

use super::*;

#[tokio::test]
async fn anthropic_cache_retention_tiers_and_precedence() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse")); 8]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "cache_retention": "short",
                "plugins": {
                    "provider-anthropic": { "cache_retention": "long" }
                },
                "models": {
                    "anthropic/claude-sonnet-4-5": { "cache_retention": "short" },
                    "anthropic/claude-haiku-4-5": { "supports_long_cache_retention": false }
                }
            }),
        )
        .await;

        exec(
            &h,
            r#"
            local m55 = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
            local m45 = assert(LLM:resolve(nil, "anthropic/claude-sonnet-4-5"))
            local mhk = assert(LLM:resolve(nil, "anthropic/claude-haiku-4-5"))
            local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }

            -- 1. Plugin config "long" -> cache_control.ttl = "1h"
            LLM:stream(nil, { model = m55, system = "S", messages = msgs }, function() end)
            -- 2. Model override "short" beats plugin "long" -> no ttl
            LLM:stream(nil, { model = m45, system = "S", messages = msgs }, function() end)
            -- 3. Per-request "long" beats model "short" -> ttl = "1h"
            LLM:stream(nil, { model = m45, system = "S", messages = msgs, cache_retention = "long" }, function() end)
            -- 4. Per-request "none" omits cache_control
            LLM:stream(nil, { model = m55, system = "S", messages = msgs, cache_retention = "none" }, function() end)
            -- 5. Legacy req.cache = false beats req.cache_retention = "long"
            LLM:stream(nil, { model = m55, system = "S", messages = msgs, cache = false, cache_retention = "long" }, function() end)
            -- 6. Legacy req.cache = "read" omits cache_control even with "long"
            LLM:stream(nil, { model = m55, system = "S", messages = msgs, cache = "read", cache_retention = "long" }, function() end)
            -- 7. supports_long_cache_retention = false omits ttl even with "long"
            LLM:stream(nil, { model = mhk, system = "S", messages = msgs, cache_retention = "long" }, function() end)
            "#,
        )
        .await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 7);

        let b0 = reqs[0].json();
        assert_eq!(b0["system"][0]["cache_control"], json!({ "type": "ephemeral", "ttl": "1h" }));
        assert_eq!(b0["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral", "ttl": "1h" }));

        let b1 = reqs[1].json();
        assert_eq!(b1["system"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(b1["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral" }));

        let b2 = reqs[2].json();
        assert_eq!(b2["system"][0]["cache_control"], json!({ "type": "ephemeral", "ttl": "1h" }));

        let b3 = reqs[3].json();
        assert!(b3["system"][0].get("cache_control").is_none());
        assert!(b3["messages"][0]["content"][0].get("cache_control").is_none());

        let b4 = reqs[4].json();
        assert!(b4["system"][0].get("cache_control").is_none());
        assert!(b4["messages"][0]["content"][0].get("cache_control").is_none());

        let b5 = reqs[5].json();
        assert!(b5["system"][0].get("cache_control").is_none());
        assert!(b5["messages"][0]["content"][0].get("cache_control").is_none());

        let b6 = reqs[6].json();
        assert_eq!(b6["system"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(b6["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral" }));

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_responses_cache_retention_tiers_and_caps() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MYRESP_KEY", "test-myresp");
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(responses_text("ok")); 6]);
        server.route("/myresp", vec![Resp::sse(responses_text("ok")); 2]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "myresp": {
                        "wire_api": "responses",
                        "base_url": format!("{}/myresp", server.base),
                        "api_key_env": "MYRESP_KEY",
                        "supports_long_cache_retention": false
                    }
                }
            }),
        )
        .await;

        exec(
            &h,
            r#"
            local oa = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
            local other = assert(LLM:resolve(nil, "myresp/some-model"))
            local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }

            -- 1. Default ("short"): sends prompt_cache_key, omits prompt_cache_retention
            LLM:stream(nil, { model = oa, system = "S", session_id = "sess-1", messages = msgs }, function() end)
            -- 2. "long": sends prompt_cache_key AND prompt_cache_retention = "24h"
            LLM:stream(nil, { model = oa, system = "S", session_id = "sess-2", messages = msgs, cache_retention = "long" }, function() end)
            -- 3. "none": omits both prompt_cache_key and prompt_cache_retention
            LLM:stream(nil, { model = oa, system = "S", session_id = "sess-3", messages = msgs, cache_retention = "none" }, function() end)
            -- 4. req.cache = "read" with "long": keeps prompt_cache_key, omits prompt_cache_retention
            LLM:stream(nil, { model = oa, system = "S", session_id = "sess-4", messages = msgs, cache = "read", cache_retention = "long" }, function() end)
            -- 5. Provider with supports_long_cache_retention = false omits prompt_cache_retention
            LLM:stream(nil, { model = other, system = "S", session_id = "sess-5", messages = msgs, cache_retention = "long" }, function() end)
            "#,
        )
        .await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 5);

        let b0 = reqs[0].json();
        assert_eq!(b0["prompt_cache_key"], "sess-1");
        assert!(b0.get("prompt_cache_retention").is_none());

        let b1 = reqs[1].json();
        assert_eq!(b1["prompt_cache_key"], "sess-2");
        assert_eq!(b1["prompt_cache_retention"], "24h");

        let b2 = reqs[2].json();
        assert!(b2.get("prompt_cache_key").is_none());
        assert!(b2.get("prompt_cache_retention").is_none());

        let b3 = reqs[3].json();
        assert_eq!(b3["prompt_cache_key"], "sess-4");
        assert!(b3.get("prompt_cache_retention").is_none());

        let b4 = reqs[4].json();
        assert_eq!(b4["prompt_cache_key"], "sess-5");
        assert!(b4.get("prompt_cache_retention").is_none());

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_compat_cache_retention_and_openrouter_anthropic() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENROUTER_API_KEY", "test-or");
        env.set_var("OA_COMPAT_KEY", "test-oac");
        let server = MockServer::start().await;
        let sse = compat_events(&[compat_text("ok"), compat_stop()]);
        server.route("/compat", vec![Resp::sse(sse.clone()); 2]);
        server.route("/openrouter", vec![Resp::sse(sse.clone()); 4]);
        server.route("/oa-compat", vec![Resp::sse(sse.clone()); 3]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "provider-openai-compat": {
                        "endpoints": {
                            "openrouter": { "base_url": format!("{}/openrouter", server.base) }
                        }
                    }
                },
                "providers": {
                    "oac": {
                        "wire_api": "chat",
                        "base_url": format!("{}/oa-compat", server.base),
                        "api_key_env": "OA_COMPAT_KEY",
                        "supports_prompt_cache_key": true,
                        "supports_long_cache_retention": true
                    }
                }
            }),
        )
        .await;

        exec(
            &h,
            r#"
            local ds = assert(LLM:resolve(nil, "deepseek/deepseek-reasoner"))
            local or_anth = assert(LLM:resolve(nil, "openrouter/anthropic/claude-sonnet-4-5"))
            local oac = assert(LLM:resolve(nil, "oac/gpt-4o"))
            local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }

            -- 1. DeepSeek default ("short"): no prompt_cache_key / prompt_cache_retention
            LLM:stream(nil, { model = ds, system = "S", session_id = "sess-ds", messages = msgs }, function() end)
            -- 2. Custom chat provider with supports_prompt_cache_key + "short": sends prompt_cache_key only
            LLM:stream(nil, { model = oac, system = "S", session_id = "sess-oac1", messages = msgs, cache_retention = "short" }, function() end)
            -- 3. Custom chat provider with supports_long_cache_retention + "long": sends both
            LLM:stream(nil, { model = oac, system = "S", session_id = "sess-oac2", messages = msgs, cache_retention = "long" }, function() end)
            -- 4. Custom chat provider with "none": omits both
            LLM:stream(nil, { model = oac, system = "S", session_id = "sess-oac3", messages = msgs, cache_retention = "none" }, function() end)
            -- 5. OpenRouter anthropic/* with "short": adds cache_control { type = "ephemeral" }
            LLM:stream(nil, { model = or_anth, system = "S", session_id = "sess-or1", messages = msgs, cache_retention = "short" }, function() end)
            -- 6. OpenRouter anthropic/* with "long": adds cache_control { type = "ephemeral", ttl = "1h" }
            LLM:stream(nil, { model = or_anth, system = "S", session_id = "sess-or2", messages = msgs, cache_retention = "long" }, function() end)
            -- 7. OpenRouter anthropic/* with "none": omits cache_control
            LLM:stream(nil, { model = or_anth, system = "S", session_id = "sess-or3", messages = msgs, cache_retention = "none" }, function() end)
            "#,
        )
        .await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 7);

        let b0 = reqs[0].json();
        assert!(b0.get("prompt_cache_key").is_none());
        assert!(b0.get("prompt_cache_retention").is_none());

        let b1 = reqs[1].json();
        assert_eq!(b1["prompt_cache_key"], "sess-oac1");
        assert!(b1.get("prompt_cache_retention").is_none());

        let b2 = reqs[2].json();
        assert_eq!(b2["prompt_cache_key"], "sess-oac2");
        assert_eq!(b2["prompt_cache_retention"], "24h");

        let b3 = reqs[3].json();
        assert!(b3.get("prompt_cache_key").is_none());
        assert!(b3.get("prompt_cache_retention").is_none());

        let b4 = reqs[4].json();
        assert_eq!(b4["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(b4["messages"][1]["content"][0]["cache_control"], json!({ "type": "ephemeral" }));

        let b5 = reqs[5].json();
        assert_eq!(b5["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral", "ttl": "1h" }));
        assert_eq!(b5["messages"][1]["content"][0]["cache_control"], json!({ "type": "ephemeral", "ttl": "1h" }));

        let b6 = reqs[6].json();
        assert_eq!(b6["messages"][0]["content"], json!("S"));
        assert_eq!(b6["messages"][1]["content"], json!("hi"));

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn invalid_cache_retention_is_rejected() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        let v: mlua::Value = h
            .lua()
            .load(
                r#"
            local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
            return LLM:stream(nil, {
                model = m,
                system = "S",
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                cache_retention = "forever",
            }, function() end)
            "#,
            )
            .into_function()
            .unwrap()
            .call_async(())
            .await
            .unwrap();
        let res = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();

        assert_eq!(res["stop_reason"], "error");
        let err = res["error"].as_str().unwrap_or("");
        assert!(err.contains("cache_retention"), "unexpected error: {err}");
        assert_eq!(server.requests().len(), 0, "invalid cache_retention must not send HTTP request");

        h.shutdown().await;
    })
    .await
}
