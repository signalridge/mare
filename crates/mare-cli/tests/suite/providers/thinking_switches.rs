//! Provider thinking switches, Anthropic display/beta headers, and Messages `disabled` retry.

use super::*;

async fn lua_call(h: &Host, code: &str, args: Value) -> Value {
    let f = h.lua().load(code).into_function().unwrap();
    let mut mv = mlua::MultiValue::new();
    if let Value::Array(items) = args {
        for item in items {
            mv.push_back(mare_shared::lua::json_to_lua(h.lua(), &item).unwrap());
        }
    }
    let v: mlua::Value = f.call_async(mv).await.unwrap();
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

#[tokio::test]
async fn openai_compat_thinking_formats_and_budget_fields() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let sse = Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]));
        server.route("/compat", (0..20).map(|_| sse.clone()).collect());
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "ds_chat": {
                        "wire": "openai-chat",
                        "dialect": "deepseek",
                        "supports_reasoning_effort": true,
                        "base_url": format!("{}/compat", server.base),
                        "api_key": "k",
                        "models": [
                            { "model_id": "deepseek-flash", "reasoning": true, "efforts": ["off", "low", "high", "max"] },
                            { "model_id": "deepseek-plain", "reasoning": false },
                            { "model_id": "deepseek-always-think", "reasoning": true, "efforts": ["high"] }
                        ]
                    },
                    "zai": {
                        "base_url": format!("{}/compat", server.base),
                        "dialect": "zai",
                        "api_key": "k",
                        "models": [{ "model_id": "glm-5", "reasoning": true, "efforts": ["off", "low", "high"] }]
                    },
                    "qwen_ep": {
                        "base_url": format!("{}/compat", server.base),
                        "api_key": "k",
                        "reasoning_format": "qwen",
                        "reasoning_budget_field": "thinking_token_budget",
                        "models": [{ "model_id": "qwen3-thinking", "reasoning": true, "efforts": ["off", "low", "high"] }]
                    },
                    "qwen_tpl": {
                        "base_url": format!("{}/compat", server.base),
                        "api_key": "k",
                        "reasoning_format": "qwen-chat-template",
                        "models": [{ "model_id": "qwen3-vllm", "reasoning": true, "efforts": ["off", "high"] }]
                    },
                    "together": {
                        "base_url": format!("{}/compat", server.base),
                        "dialect": "together",
                        "api_key": "k",
                        "models": [{ "model_id": "r1", "reasoning": true, "efforts": ["off", "high"] }]
                    }
                }
            }),
        )
        .await;

        let probe = r#"
local model_ref, effort = ...
local m = assert(LLM:resolve(model_ref), "unknown model " .. model_ref)
local msg = LLM:stream({
    model = m,
    system = "sys",
    effort = effort,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end)
assert(msg and not msg.error, tostring(msg and msg.error))
"#;

        // 1. DeepSeek chat dialect reasoning model: enabled + reasoning_effort on low/high/max,
        // disabled on off; non-reasoning model sends none.
        lua_call(&h, probe, json!(["ds_chat/deepseek-flash", "high"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "enabled" }));
        assert_eq!(b["reasoning_effort"], json!("high"));

        lua_call(&h, probe, json!(["ds_chat/deepseek-flash", "max"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "enabled" }));
        assert_eq!(b["reasoning_effort"], json!("max"));

        lua_call(&h, probe, json!(["ds_chat/deepseek-flash", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "disabled" }));
        assert!(b.get("reasoning_effort").is_none());

        lua_call(&h, probe, json!(["ds_chat/deepseek-plain", "high"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert!(b.get("thinking").is_none());

        // 2. z.ai: enabled + clear_thinking=false on, disabled off
        lua_call(&h, probe, json!(["zai/glm-5", "high"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "enabled", "clear_thinking": false }));

        lua_call(&h, probe, json!(["zai/glm-5", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "disabled" }));

        // 3. Qwen + thinking_budget_field
        lua_call(&h, probe, json!(["qwen_ep/qwen3-thinking", "low"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["enable_thinking"], json!(true));
        assert_eq!(b["thinking_token_budget"], json!(2048));

        lua_call(&h, probe, json!(["qwen_ep/qwen3-thinking", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["enable_thinking"], json!(false));
        assert!(b.get("thinking_token_budget").is_none());

        // 4. Qwen chat-template
        lua_call(&h, probe, json!(["qwen_tpl/qwen3-vllm", "high"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(
            b["chat_template_kwargs"],
            json!({ "enable_thinking": true, "preserve_thinking": true })
        );

        lua_call(&h, probe, json!(["qwen_tpl/qwen3-vllm", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(
            b["chat_template_kwargs"],
            json!({ "enable_thinking": false, "preserve_thinking": true })
        );

        // 5. Together
        lua_call(&h, probe, json!(["together/r1", "high"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["reasoning"], json!({ "enabled": true }));

        lua_call(&h, probe, json!(["together/r1", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["reasoning"], json!({ "enabled": false }));

        // 6. Session-level effort selection (LLM:set_model + LLM:set_effort):
        //    - deepseek-always-think only declares efforts={"high"} (always-on thinking),
        //      so session effort="off" clamps to "high" -> thinking.type="enabled".
        //    - zai/glm-5 declares "off", so session effort="off" sends thinking.type="disabled".
        let session_probe = r#"
local model_ref, effort = ...
LLM:set_model(model_ref, { save = false })
LLM:restore_selection({ effort = effort })
local m = assert(LLM:resolve(model_ref))
local msg = LLM:stream({
    model = m,
    system = "sys",
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end)
assert(msg and not msg.error, tostring(msg and msg.error))
"#;
        lua_call(&h, session_probe, json!(["ds_chat/deepseek-always-think", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "enabled" }));

        lua_call(&h, session_probe, json!(["zai/glm-5", "off"])).await;
        let b: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(b["thinking"], json!({ "type": "disabled" }));

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn anthropic_display_betas_and_disabled_retry() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::status(
                    400,
                    r#"{"error":{"type":"invalid_request_error","message":"\"thinking.type.disabled\" is not supported for this model."}}"#,
                ),
                Resp::sse(fixture("anthropic-text.sse")),
                Resp::status(
                    400,
                    r#"{"error":{"type":"invalid_request_error","message":"send \"thinking\": {\"type\": \"between_tools\"} instead of {\"type\": \"disabled\"}"}}"#,
                ),
                Resp::sse(fixture("anthropic-text.sse")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                // a budget-thinking (non-adaptive) Claude model; no such model is a built-in seed any more
                "models": { "anthropic/claude-sonnet-4-5": { "reasoning": true, "context_window": 200000, "max_output": 64000, "efforts": ["off", "minimal", "low", "medium", "high", "xhigh"] } },
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;

        let probe = r#"
local model_ref, effort, with_tools = ...
local m = assert(LLM:resolve(model_ref))
local tools = with_tools and {
    { name = "echo", description = "echo", parameters = { type = "object", properties = { s = { type = "string" } } } }
} or nil
local msg = LLM:stream({
    model = m,
    system = "sys",
    effort = effort,
    tools = tools,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end)
assert(msg and not msg.error, tostring(msg and msg.error))
"#;

        // 1. Adaptive 5.x model: thinking.display = "summarized"
        lua_call(&h, probe, json!(["anthropic/claude-sonnet-5-5", "high", false])).await;
        let req = server.requests().pop().unwrap();
        let body = req.json();
        assert_eq!(body["thinking"], json!({ "type": "adaptive", "display": "summarized" }));
        assert_eq!(body["output_config"]["effort"], json!("high"));

        // 2. Non-adaptive 4.5 model with thinking + tools: display + interleaved + fine-grained betas
        lua_call(&h, probe, json!(["anthropic/claude-sonnet-4-5", "high", true])).await;
        let req = server.requests().pop().unwrap();
        let body = req.json();
        assert_eq!(body["thinking"]["type"], json!("enabled"));
        assert_eq!(body["thinking"]["display"], json!("summarized"));
        let beta = req.header("anthropic-beta").unwrap_or("");
        assert!(beta.contains("interleaved-thinking-2025-05-14"), "beta: {beta}");
        assert!(beta.contains("fine-grained-tool-streaming-2025-05-14"), "beta: {beta}");

        // 3. Non-adaptive with effort="off" + tools: fine-grained beta only, no interleaved beta
        lua_call(&h, probe, json!(["anthropic/claude-sonnet-4-5", "off", true])).await;
        let req = server.requests().pop().unwrap();
        let beta = req.header("anthropic-beta").unwrap_or("");
        assert!(!beta.contains("interleaved-thinking-2025-05-14"), "beta: {beta}");
        assert!(beta.contains("fine-grained-tool-streaming-2025-05-14"), "beta: {beta}");

        // 4. Compatible Messages endpoint rejecting thinking={type="disabled"} retries cleanly
        expose(&h);
        exec(
            &h,
            r#"
            C.cordis:on("provider/request", function(wire, next)
                wire.body.thinking = { type = "disabled" }
                return next()
            end)
            "#,
        )
        .await;
        lua_call(&h, probe, json!(["anthropic/claude-sonnet-5-5", "off", false])).await;
        let reqs = server.requests();
        let retried_strip = reqs[reqs.len() - 1].json();
        assert!(retried_strip.get("thinking").is_none(), "stripped retry body: {retried_strip}");

        lua_call(&h, probe, json!(["anthropic/claude-sonnet-5-5", "off", false])).await;
        let reqs = server.requests();
        let retried_between = reqs[reqs.len() - 1].json();
        assert_eq!(retried_between["thinking"], json!({ "type": "between_tools" }));

        h.shutdown().await;
    })
    .await;
}

/// Issue #191: dynamically discovered Gemini 3+ models from Google `/models` must select
/// `thinkingLevel` rather than falling back to `thinkingBudget` because `reasoning_level` was
/// omitted by `decode_google_models`.
#[tokio::test]
async fn dynamically_discovered_gemini_3_model_uses_thinking_level() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google/models/gemini-3-flash-preview:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-3.1-pro-preview:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-3.8-flash:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route("/google/models/gemini-4-carbon:streamGenerateContent", vec![Resp::sse(fixture("google.sse"))]);
        server.route(
            "/google/models/gemini-4-neon:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route("/google/models/gemini-3.6-flash:streamGenerateContent", vec![Resp::sse(fixture("google.sse"))]);
        server.route(
            "/google/models/gemini-3.7-flash:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-4-argon:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-4-hydrogen:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse")), Resp::sse(fixture("google.sse"))],
        );
        server
            .route("/google/models/gemini-unknown-named:streamGenerateContent", vec![Resp::sse(fixture("google.sse"))]);
        server.route(
            "/google/models/gemini-4-unknown-preview:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-4-custom-efforts:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models/gemini-3-budget-override:streamGenerateContent",
            vec![Resp::sse(fixture("google.sse"))],
        );
        server.route(
            "/google/models",
            vec![Resp::status(
                200,
                json!({
                    "models": [
                        {
                            "name": "models/gemini-3-flash-preview",
                            "displayName": "Gemini 3 Flash Preview",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-3.1-pro-preview",
                            "displayName": "Gemini 3.1 Pro Preview",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-3.6-flash",
                            "displayName": "Gemini 3.6 Flash",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-3.7-flash",
                            "displayName": "Gemini 3.7 Flash",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-3.8-flash",
                            "displayName": "Gemini 3.8 Flash",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-argon",
                            "displayName": "Gemini 4 Argon",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-carbon",
                            "displayName": "Gemini 4 Carbon",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-neon",
                            "displayName": "Gemini 4 Neon",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-hydrogen",
                            "displayName": "Gemini 4 Hydrogen",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": false,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-unknown-named",
                            "displayName": "Gemini Unknown Named",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-unknown-preview",
                            "displayName": "Gemini 4 Unknown Preview",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-4-custom-efforts",
                            "displayName": "Gemini 4 Custom Efforts",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-3-budget-override",
                            "displayName": "Gemini 3 Budget Override",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "thinking": true,
                            "supportedGenerationMethods": ["generateContent"]
                        }
                    ]
                })
                .to_string(),
            )],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": {
                    "google/gemini-3-budget-override": {
                        "reasoning": true,
                        "reasoning_level": false
                    },
                    "google/gemini-4-custom-efforts": {
                        "reasoning": true,
                        "efforts": ["minimal", "low", "medium", "high", "xhigh"]
                    }
                },
                "plugins": {
                    "llm": { "catalog_refresh_ms": 1, "models_dev": false }
                }
            }),
        )
        .await;

        lua_call(
            &h,
            r#"
LLM:refresh_catalog({ force = true })
local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }

-- 0. Parameterized check of exact advertised effort ladders across discovered Gemini families.
local expected_efforts = {
    { "google/gemini-3-flash-preview", { "minimal", "low", "medium", "high" } },
    { "google/gemini-3.6-flash", { "minimal", "low", "medium", "high" } },
    { "google/gemini-3.7-flash", { "low", "medium", "high" } },
    { "google/gemini-3.8-flash", { "low", "medium", "high" } },
    { "google/gemini-3.1-pro-preview", { "low", "medium", "high" } },
    { "google/gemini-4-argon", { "low", "medium", "high" } },
    { "google/gemini-4-carbon", { "low", "medium", "high" } },
    { "google/gemini-4-neon", { "low", "medium", "high", "xhigh" } },
    { "google/gemini-4-hydrogen", { "low", "medium", "high", "xhigh" } },
    { "google/gemini-unknown-named", { "low", "high" } },
    { "google/gemini-4-unknown-preview", { "low", "high" } },
    { "google/gemini-4-custom-efforts", { "minimal", "low", "medium", "high", "xhigh" } },
}
for _, row in ipairs(expected_efforts) do
    local ref, want = row[1], row[2]
    local m = assert(LLM:resolve(ref), "missing " .. ref)
    assert(m.reasoning == true, ref .. " must have reasoning=true")
    if ref ~= "google/gemini-4-custom-efforts" then
        assert(m.reasoning_level == true, ref .. " must have reasoning_level=true")
    end
    local got = m.efforts or {}
    assert(
        table.concat(got, ",") == table.concat(want, ","),
        ref .. " efforts mismatch: got=[" .. table.concat(got, ",") .. "] want=[" .. table.concat(want, ",") .. "]"
    )
end

-- The public setter validates; mirror `/effort` by clamping to the selected model first.
local function set_model_effort(model, requested)
    LLM:set_effort(LLM:clamp_effort(model, requested) or requested, { save = false })
end

-- 1. Real model #1: Gemini 3 Flash supports minimal..high (clamps xhigh -> high).
local g3_flash = assert(LLM:resolve("google/gemini-3-flash-preview"), "discovered gemini-3-flash-preview missing")
local msg = LLM:stream({ model = g3_flash, system = "sys", effort = "high", messages = msgs }, function() end)
assert(msg and not msg.error, tostring(msg and msg.error))
LLM:set_model("google/gemini-3-flash-preview", { save = false })
set_model_effort(g3_flash, "minimal")
assert(LLM:stream({ model = g3_flash, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g3_flash, "xhigh")
assert(LLM:stream({ model = g3_flash, system = "sys", messages = msgs }, function() end).error == nil)

-- 2. Real model #2: Gemini 3.1 Pro supports low/medium/high (clamps minimal -> low, xhigh -> high).
local g31_pro = assert(LLM:resolve("google/gemini-3.1-pro-preview"), "discovered gemini-3.1-pro-preview missing")
LLM:set_model("google/gemini-3.1-pro-preview", { save = false })
set_model_effort(g31_pro, "minimal")
assert(LLM:stream({ model = g31_pro, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g31_pro, "xhigh")
assert(LLM:stream({ model = g31_pro, system = "sys", messages = msgs }, function() end).error == nil)

-- 2a. gemini-3.6-flash keeps minimal; gemini-3.7-flash drops minimal (low/medium/high only).
local g36_flash = assert(LLM:resolve("google/gemini-3.6-flash"), "discovered gemini-3.6-flash missing")
LLM:set_model("google/gemini-3.6-flash", { save = false })
set_model_effort(g36_flash, "minimal")
assert(LLM:stream({ model = g36_flash, system = "sys", messages = msgs }, function() end).error == nil)

local g37_flash = assert(LLM:resolve("google/gemini-3.7-flash"), "discovered gemini-3.7-flash missing")
LLM:set_model("google/gemini-3.7-flash", { save = false })
set_model_effort(g37_flash, "minimal")
assert(LLM:stream({ model = g37_flash, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g37_flash, "xhigh")
assert(LLM:stream({ model = g37_flash, system = "sys", messages = msgs }, function() end).error == nil)

-- 2b. gemini-3.8-flash supports low/medium/high only (must NOT advertise/send minimal or xhigh).
local g38_flash = assert(LLM:resolve("google/gemini-3.8-flash"), "discovered gemini-3.8-flash missing")
LLM:set_model("google/gemini-3.8-flash", { save = false })
set_model_effort(g38_flash, "minimal")
assert(LLM:stream({ model = g38_flash, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g38_flash, "xhigh")
assert(LLM:stream({ model = g38_flash, system = "sys", messages = msgs }, function() end).error == nil)

-- 2c. gemini-4-argon supports low/medium/high (preserves medium, clamps minimal -> low and xhigh -> high).
local g4_argon = assert(LLM:resolve("google/gemini-4-argon"), "discovered gemini-4-argon missing")
LLM:set_model("google/gemini-4-argon", { save = false })
set_model_effort(g4_argon, "medium")
assert(LLM:stream({ model = g4_argon, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g4_argon, "minimal")
assert(LLM:stream({ model = g4_argon, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g4_argon, "xhigh")
assert(LLM:stream({ model = g4_argon, system = "sys", messages = msgs }, function() end).error == nil)

-- 3. gemini-4-carbon supports low/medium/high only (must NOT advertise/send xhigh).
local g4_carbon = assert(LLM:resolve("google/gemini-4-carbon"), "discovered gemini-4-carbon missing")
LLM:set_model("google/gemini-4-carbon", { save = false })
set_model_effort(g4_carbon, "xhigh")
assert(LLM:stream({ model = g4_carbon, system = "sys", messages = msgs }, function() end).error == nil)

-- 3b. gemini-4-neon and gemini-4-hydrogen support low/medium/high/xhigh (must allow xhigh, clamp minimal -> low).
local g4_neon = assert(LLM:resolve("google/gemini-4-neon"), "discovered gemini-4-neon missing")
LLM:set_model("google/gemini-4-neon", { save = false })
set_model_effort(g4_neon, "xhigh")
assert(LLM:stream({ model = g4_neon, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g4_neon, "minimal")
assert(LLM:stream({ model = g4_neon, system = "sys", messages = msgs }, function() end).error == nil)

local g4_hydro = assert(LLM:resolve("google/gemini-4-hydrogen"), "discovered gemini-4-hydrogen missing")
LLM:set_model("google/gemini-4-hydrogen", { save = false })
set_model_effort(g4_hydro, "xhigh")
assert(LLM:stream({ model = g4_hydro, system = "sys", messages = msgs }, function() end).error == nil)
set_model_effort(g4_hydro, "minimal")
assert(LLM:stream({ model = g4_hydro, system = "sys", messages = msgs }, function() end).error == nil)

-- 3c. An unseeded Gemini named without a version (as gemini-helium) still takes thinkingLevel.
local named = assert(LLM:resolve("google/gemini-unknown-named"), "discovered gemini-unknown-named missing")
LLM:set_model("google/gemini-unknown-named", { save = false })
set_model_effort(named, "high")
assert(LLM:stream({ model = named, system = "sys", messages = msgs }, function() end).error == nil)

-- 4. Unknown Gemini 4 model falls back conservatively to low/high (clamps xhigh -> high).
local g4_unk = assert(LLM:resolve("google/gemini-4-unknown-preview"), "discovered gemini-4-unknown-preview missing")
LLM:set_model("google/gemini-4-unknown-preview", { save = false })
set_model_effort(g4_unk, "xhigh")
assert(LLM:stream({ model = g4_unk, system = "sys", messages = msgs }, function() end).error == nil)

-- 5. Explicit `efforts` override in mare.model permits xhigh on a custom/future model.
local g4_custom = assert(LLM:resolve("google/gemini-4-custom-efforts"), "discovered gemini-4-custom-efforts missing")
LLM:set_model("google/gemini-4-custom-efforts", { save = false })
set_model_effort(g4_custom, "xhigh")
assert(LLM:stream({ model = g4_custom, system = "sys", messages = msgs }, function() end).error == nil)

-- 6. Explicit model override `reasoning_level = false` forces thinkingBudget even on gemini-3*.
local ov = assert(LLM:resolve("google/gemini-3-budget-override"), "discovered gemini-3-budget-override missing")
local msg_ov = LLM:stream({ model = ov, system = "sys", effort = "high", messages = msgs }, function() end)
assert(msg_ov and not msg_ov.error, tostring(msg_ov and msg_ov.error))
"#,
            json!([]),
        )
        .await;

        let reqs = server.requests();
        let g3_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-3-flash-preview:streamGenerateContent")).collect();
        assert_eq!(g3_reqs.len(), 3, "expected 3 requests for gemini-3-flash-preview");
        let tc = &g3_reqs[0].json()["generationConfig"]["thinkingConfig"];
        assert!(
            tc.get("thinkingLevel").is_some() && tc.get("thinkingBudget").is_none(),
            "dynamically discovered Gemini 3 model received thinkingBudget instead of thinkingLevel: {tc}"
        );
        assert_eq!(tc["thinkingLevel"], json!("high"));
        assert_eq!(
            g3_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("minimal"),
            "Gemini 3 Flash should support minimal"
        );
        assert_eq!(
            g3_reqs[2].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "Gemini 3 Flash should clamp unsupported xhigh to high"
        );

        let g31_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-3.1-pro-preview:streamGenerateContent")).collect();
        assert_eq!(g31_reqs.len(), 2, "expected 2 requests for gemini-3.1-pro-preview");
        assert_eq!(
            g31_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "Gemini 3.1 Pro should clamp minimal to low"
        );
        assert_eq!(
            g31_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "Gemini 3.1 Pro should clamp xhigh to high"
        );

        let g36_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-3.6-flash:streamGenerateContent"))
            .expect("generateContent request for gemini-3.6-flash");
        assert_eq!(
            g36_req.json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("minimal"),
            "gemini-3.6-flash should keep minimal support"
        );

        let g37_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-3.7-flash:streamGenerateContent")).collect();
        assert_eq!(g37_reqs.len(), 2, "expected 2 requests for gemini-3.7-flash");
        assert_eq!(
            g37_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "gemini-3.7-flash must clamp unsupported minimal to low"
        );
        assert_eq!(
            g37_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "gemini-3.7-flash must clamp unsupported xhigh to high"
        );

        let g38_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-3.8-flash:streamGenerateContent")).collect();
        assert_eq!(g38_reqs.len(), 2, "expected 2 requests for gemini-3.8-flash");
        assert_eq!(
            g38_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "gemini-3.8-flash must clamp unsupported minimal to low"
        );
        assert_eq!(
            g38_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "gemini-3.8-flash must clamp unsupported xhigh to high"
        );

        let argon_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-4-argon:streamGenerateContent")).collect();
        assert_eq!(argon_reqs.len(), 3, "expected 3 requests for gemini-4-argon");
        assert_eq!(
            argon_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("medium"),
            "gemini-4-argon must support medium"
        );
        assert_eq!(
            argon_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "gemini-4-argon must clamp unsupported minimal to low"
        );
        assert_eq!(
            argon_reqs[2].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "gemini-4-argon must clamp unsupported xhigh to high"
        );

        let carbon_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-4-carbon:streamGenerateContent"))
            .expect("generateContent request for gemini-4-carbon");
        assert_eq!(
            carbon_req.json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "gemini-4-carbon must clamp xhigh to high instead of sending unsupported xhigh"
        );

        let neon_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-4-neon:streamGenerateContent")).collect();
        assert_eq!(neon_reqs.len(), 2, "expected 2 requests for gemini-4-neon");
        assert_eq!(
            neon_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("xhigh"),
            "gemini-4-neon must support xhigh instead of clamping to high"
        );
        assert_eq!(
            neon_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "gemini-4-neon must clamp unsupported minimal to low"
        );

        let hydro_reqs: Vec<_> =
            reqs.iter().filter(|r| r.path.contains("gemini-4-hydrogen:streamGenerateContent")).collect();
        assert_eq!(hydro_reqs.len(), 2, "expected 2 requests for gemini-4-hydrogen");
        assert_eq!(
            hydro_reqs[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("xhigh"),
            "gemini-4-hydrogen must support xhigh instead of clamping to high"
        );
        assert_eq!(
            hydro_reqs[1].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("low"),
            "gemini-4-hydrogen must clamp unsupported minimal to low"
        );

        let named_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-unknown-named:streamGenerateContent"))
            .expect("generateContent request for gemini-unknown-named");
        let named_tc = &named_req.json()["generationConfig"]["thinkingConfig"];
        assert!(
            named_tc["thinkingLevel"] == json!("high") && named_tc.get("thinkingBudget").is_none(),
            "a Gemini with no version in its id must take thinkingLevel, not thinkingBudget: {named_tc}"
        );

        let unk_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-4-unknown-preview:streamGenerateContent"))
            .expect("generateContent request for gemini-4-unknown-preview");
        assert_eq!(
            unk_req.json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("high"),
            "unknown Gemini 4 model must fall back conservatively and clamp xhigh to high"
        );

        let custom_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-4-custom-efforts:streamGenerateContent"))
            .expect("generateContent request for gemini-4-custom-efforts");
        assert_eq!(
            custom_req.json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            json!("xhigh"),
            "explicit efforts override must allow xhigh"
        );

        let ov_req = reqs
            .iter()
            .find(|r| r.path.contains("gemini-3-budget-override:streamGenerateContent"))
            .expect("generateContent request for gemini-3-budget-override");
        let ov_tc = &ov_req.json()["generationConfig"]["thinkingConfig"];
        assert!(
            ov_tc.get("thinkingBudget").is_some() && ov_tc.get("thinkingLevel").is_none(),
            "explicit reasoning_level=false override must force thinkingBudget: {ov_tc}"
        );
        h.shutdown().await;
    })
    .await;
}

/// Issue #270: Prior-model reasoning must never be converted into assistant text when
/// switching models, providers, or routes; compatible same-model replay stays intact.
#[tokio::test]
async fn repro_270_prior_model_reasoning_not_leaked_into_assistant_text_after_model_switch() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        server.route("/compat", vec![Resp::sse(compat_events(&[compat_text("same-ok"), compat_stop()]))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "deepseek": { "wire": "openai-chat", "base_url": format!("{}/compat", server.base) }
                },
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;

        let out_json: String = eval(
            &h,
            r#"
            local ant = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
            local ds = assert(LLM:resolve("deepseek/deepseek-flash"))
            local oa = assert(LLM:resolve("openai/gpt-6.1-terra"))
            local history = {
                { role = "user", content = { { type = "text", text = "check file" } } },
                {
                    role = "assistant",
                    provider_id = "deepseek",
                    model_id = "deepseek-flash",
                    content = {
                        { type = "reasoning", text = "PRIVATE_PRIOR_REASONING_SENTINEL" },
                        { type = "text", text = "Visible answer." },
                        { type = "tool_call", id = "c_1", name = "read", arguments = { path = "a.txt" } },
                    },
                },
                { role = "tool_result", tool_call_id = "c_1", tool_name = "read", content = { { type = "text", text = "ok" } } },
                { role = "user", content = { { type = "text", text = "continue" } } },
            }
            local tools = { { name = "read", description = "read", parameters = { type = "object" } } }
            local m_sw = LLM:stream({ model = ant, system = "S", messages = history, tools = tools }, function() end)
            assert(m_sw and not m_sw.error, tostring(m_sw and m_sw.error))
            local m_same = LLM:stream({ model = ds, system = "S", messages = history, tools = tools }, function() end)
            assert(m_same and not m_same.error, tostring(m_same and m_same.error))
            local transformed_oa = LLM:transform_messages(history, oa, tools)
            return mare.json.encode({ transformed_oa = transformed_oa })
            "#,
        )
        .await;
        h.shutdown().await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let switched_body = &reqs[0].body;
        assert!(
            !switched_body.contains("PRIVATE_PRIOR_REASONING_SENTINEL"),
            "prior-model reasoning was converted into assistant text in switched-model request: {switched_body}"
        );
        assert!(
            switched_body.contains("Visible answer."),
            "visible assistant text must be preserved after model switch: {switched_body}"
        );
        assert!(
            switched_body.contains("c_1"),
            "supported tool call history must be preserved after model switch: {switched_body}"
        );

        let same_body = reqs[1].json();
        let same_asst = same_body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("same-model assistant turn");
        assert_eq!(
            same_asst["reasoning_content"], "PRIVATE_PRIOR_REASONING_SENTINEL",
            "compatible same-model request must retain native reasoning replay: {same_asst}"
        );

        let parsed: Value = serde_json::from_str(&out_json).unwrap();
        let oa_s = parsed["transformed_oa"].to_string();
        assert!(
            !oa_s.contains("PRIVATE_PRIOR_REASONING_SENTINEL"),
            "cross-model transform_messages must drop incompatible reasoning: {oa_s}"
        );
        assert!(oa_s.contains("Visible answer."), "cross-model transform_messages must keep visible text: {oa_s}");
    })
    .await;
}
