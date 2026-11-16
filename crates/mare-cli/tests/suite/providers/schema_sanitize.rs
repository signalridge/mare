//! Provider-dialect JSON schema sanitization for tool declarations and `output_schema`.
//! Reference tests:
//! - magpie internal/gateway/deepseek_schema_test.go:15-58
//! - magpie internal/gateway/kimi_schema_test.go:26-79
//! - magpie internal/gateway/grok_schema_test.go:11-78
//! - magpie internal/gateway/oneof_schema_test.go:19-64
//! - magpie internal/gateway/gemini_schema_test.go:27-80
//! - vercel/ai packages/google/src/sanitize-response-json-schema.test.ts:5-65
//! - vercel/ai packages/anthropic/src/sanitize-json-schema.test.ts:5-80
//! - vercel/ai packages/openai/src/normalize-openai-json-schema.test.ts:9-76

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
async fn schema_sanitize_unit_dialects_and_immutability() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let out = lua_call(
            &h,
            r#"
local S = require("llm.schema_sanitize")

-- 1. DeepSeek \0 pattern escaping (magpie deepseek_schema_test.go:15-58)
assert(S.unicode_null_escape("^[^\\0]*$") == "^[^\\u0000]*$")
assert(S.unicode_null_escape("\\\\0") == "\\\\0")
assert(S.unicode_null_escape("\\01") == "\\01")
assert(S.unicode_null_escape("\\u0000") == "\\u0000")
assert(S.unicode_null_escape("\\\\\\0") == "\\\\\\u0000")

local ds_in = {
    type = "object",
    properties = {
        content = { type = "string", pattern = "^[^\\0]*$", default = { pattern = "\\0" } },
    },
    const = { pattern = "\\0" },
}
local ds_out = S.sanitize(ds_in, "deepseek", "https://api.deepseek.com/v1", "deepseek-chat")
assert(ds_out.properties.content.pattern == "^[^\\u0000]*$")
assert(ds_out.properties.content.default.pattern == "\\0", "default data must not be rewritten")
assert(ds_out.const.pattern == "\\0", "const data must not be rewritten")
assert(ds_in.properties.content.pattern == "^[^\\0]*$", "input schema must not be mutated")

-- 2. Kimi untyped enum / const + $defs + null union (magpie kimi_schema_test.go:26-79)
local kimi_in = {
    type = "object",
    properties = {
        kinds = { anyOf = { { type = "array", items = { enum = { "text", "icon" } } }, { type = "null" } } },
        level = { enum = { 1, 2, 3 } },
        scale = { enum = { 1, 1.5 } },
        on = { const = true },
        mixed = { enum = { "a", 1 } },
        maybe = { enum = { "a", mare.json.null } },
    },
    ["$defs"] = {
        mode = { enum = { "fast", "slow" } },
    },
}
local kimi_out = S.sanitize(kimi_in, "kimi-for-coding", "https://api.kimi.com/coding/v1", "kimi-k2.5")
assert(kimi_out.properties.kinds.anyOf[1].items.type == "string")
assert(kimi_out.properties.level.type == "integer")
assert(kimi_out.properties.scale.type == "number")
assert(kimi_out.properties.on.type == "boolean")
assert(kimi_out.properties.mixed.type == nil, "mixed enum types must remain untyped")
assert(kimi_out.properties.maybe.type[1] == "string" and kimi_out.properties.maybe.type[2] == "null")
assert(kimi_out["$defs"].mode.type == "string")
assert(kimi_in.properties.level.type == nil, "kimi input must not be mutated")

-- 3. Grok Rust regex character-class escaping (magpie grok_schema_test.go:11-29)
assert(S.ecma_class_for_rust("^[^\\s[\\]]+$") == "^[^\\s\\[\\]]+$")
assert(S.ecma_class_for_rust("[[:alpha:]]") == "[\\[:alpha:]]")
assert(S.ecma_class_for_rust("[a&&b]") == "[a&\\&b]")
assert(S.ecma_class_for_rust("[+--]") == "[+-\\-]")
assert(S.ecma_class_for_rust("[~~]") == "[~\\~]")
assert(S.ecma_class_for_rust("a&&b--c~~d\\[x") == "a&&b--c~~d\\[x")

-- 4. OpenRouter/xgrammar oneOf -> anyOf, leaving property named 'oneOf' intact (magpie oneof_schema_test.go:19-64)
local or_in = {
    type = "object",
    properties = {
        oneOf = { type = "string" },
        change = { oneOf = { { type = "object" }, { type = "null" } } },
    },
}
local or_out = S.sanitize(or_in, "openrouter", "https://openrouter.ai/api/v1", "anthropic/claude-sonnet")
assert(or_out.properties.oneOf.type == "string", "property named oneOf must remain intact")
assert(or_out.properties.change.oneOf == nil and type(or_out.properties.change.anyOf) == "table")
assert(or_in.properties.change.oneOf ~= nil, "openrouter input must not be mutated")

-- 5. Google/Vertex missing type inference + const -> enum (magpie gemini_schema_test.go + vercel google test)
local g_in = {
    type = "object",
    properties = {
        scope = { const = "global" },
        target = { anyOf = { { description = "box", properties = { x = { minimum = 0 } } }, { type = "null" } } },
    },
    ["$defs"] = {
        tag = { const = "v1" },
    },
}
local g_out = S.sanitize(g_in, "google", "https://generativelanguage.googleapis.com/v1beta", "gemini-2.5-flash")
assert(g_out.properties.scope.type == "string")
assert(g_out.properties.scope.const == nil and g_out.properties.scope.enum[1] == "global")
assert(g_out["$defs"].tag.const == nil and g_out["$defs"].tag.enum[1] == "v1")
assert(g_out.properties.target.anyOf[1].type == "object")
assert(g_out.properties.target.anyOf[1].properties.x.type == "number")
assert(g_out.properties.target.type == "object")
assert(g_in.properties.scope.const == "global", "google input must not be mutated")

-- 6. Anthropic output_schema constraint stripping (vercel anthropic sanitize-json-schema.test.ts:5-66)
local a_in = {
    type = "object",
    properties = {
        n = { type = "number", minimum = 1, maximum = 60 },
        s = { type = "string", description = "slug", minLength = 1, pattern = "^[a-z]+$", format = "regex" },
    },
}
local a_out = S.sanitize(a_in, "anthropic", "https://api.anthropic.com", "claude-sonnet-5-5", { route = "anthropic", output_schema = true })
assert(a_out.additionalProperties == false)
assert(a_out.properties.n.minimum == nil and a_out.properties.n.maximum == nil)
assert(a_out.properties.n.description:find("minimum: 1", 1, true))
assert(a_out.properties.s.minLength == nil and a_out.properties.s.pattern == nil and a_out.properties.s.format == nil)
assert(a_out.properties.s.description:find("slug", 1, true) and a_out.properties.s.description:find("pattern: ^[a-z]+$", 1, true))

-- 7. OpenAI strict output_schema propertyNames + additionalProperties (vercel openai normalize-openai-json-schema.test.ts:9-76)
local o_in = {
    type = "object",
    properties = {
        vars = { type = "object", propertyNames = { type = "string", pattern = "^[A-Z]+$" } },
    },
}
local o_out = S.sanitize(o_in, "openai", "https://api.openai.com/v1", "gpt-6.1-terra", { output_schema = true, strict = true })
assert(o_out.additionalProperties == false)
assert(o_out.properties.vars.additionalProperties == false)
assert(o_out.properties.vars.propertyNames == nil)
assert(o_in.properties.vars.propertyNames ~= nil, "openai input must not be mutated")

return { ok = true }
"#,
            json!([]),
        )
        .await;
        assert_eq!(out["ok"], json!(true));
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wire_sanitizes_tool_and_output_schemas_per_provider() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        for (prefix, sse) in [
            ("/compat", "openai-compat.sse"),
            ("/google", "google.sse"),
            ("/anthropic", "anthropic.sse"),
            ("/openai", "openai-responses.sse"),
        ] {
            server.route(
                prefix,
                (0..5).map(|_| Resp::sse(fixture(sse))).collect(),
            );
        }
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "provider-openai-compat": {
                        "endpoints": {
                            "grok": {
                                "base_url": format!("{}/compat", server.base),
                                "api_key": "k",
                                "models": { "grok-4.6": { "name": "Grok" } }
                            },
                            "kimi": {
                                "base_url": format!("{}/compat", server.base),
                                "api_key": "k",
                                "models": { "kimi-k2.5": { "name": "Kimi" } }
                            },
                            "openrouter": {
                                "base_url": format!("{}/compat", server.base),
                                "api_key": "k",
                                "models": { "or-m": { "name": "OR" } }
                            }
                        }
                    }
                }
            }),
        )
        .await;

        let lua_probe = r#"
local model_ref, tool_schema, out_schema = ...
local m = assert(LLM:resolve(nil, model_ref), "unknown model " .. model_ref)
local req = {
    model = m,
    system = "sys",
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
    tools = { { name = "probe_tool", description = "probe", parameters = tool_schema } },
    output_schema = out_schema,
}
local msg, err = LLM:stream(nil, req, function() end)
assert(not err, tostring(err))
assert(msg and not msg.error, "stream error for " .. model_ref .. ": " .. tostring(msg and msg.error))
return {
    orig_tool_pattern = tool_schema.properties and tool_schema.properties.p and tool_schema.properties.p.pattern,
    orig_out_const = out_schema and out_schema.properties and out_schema.properties.k and out_schema.properties.k.const,
}
"#;

        // 1. DeepSeek: \0 -> \u0000 in both tool and output_schema
        let res = lua_call(
            &h,
            lua_probe,
            json!([
                "deepseek/deepseek-reasoner",
                { "type": "object", "properties": { "p": { "type": "string", "pattern": "^[^\\0]*$" } } },
                { "type": "object", "properties": { "p": { "type": "string", "pattern": "^[a-z]+$" } } }
            ]),
        )
        .await;
        assert_eq!(res["orig_tool_pattern"], json!("^[^\\0]*$"));
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(body["tools"][0]["function"]["parameters"]["properties"]["p"]["pattern"], json!("^[^\\u0000]*$"));
        assert_eq!(body["response_format"]["json_schema"]["schema"]["properties"]["p"]["pattern"], json!("^[a-z]+$"));

        // 2. Grok: Rust regex escaping inside character class
        lua_call(
            &h,
            lua_probe,
            json!([
                "grok/grok-4.6",
                { "type": "object", "properties": { "p": { "type": "string", "pattern": "^[^\\s[\\]]+$" } } },
                { "type": "object", "properties": { "p": { "type": "string", "pattern": "[a&&b]" } } }
            ]),
        )
        .await;
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(body["tools"][0]["function"]["parameters"]["properties"]["p"]["pattern"], json!("^[^\\s\\[\\]]+$"));
        assert_eq!(body["response_format"]["json_schema"]["schema"]["properties"]["p"]["pattern"], json!("[a&\\&b]"));

        // 3. Kimi: untyped enum gets inferred type
        lua_call(
            &h,
            lua_probe,
            json!([
                "kimi/kimi-k2.5",
                { "type": "object", "properties": { "mode": { "enum": ["a", "b"] } } },
                { "type": "object", "properties": { "lvl": { "enum": [1, 2] } } }
            ]),
        )
        .await;
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        assert_eq!(body["tools"][0]["function"]["parameters"]["properties"]["mode"]["type"], json!("string"));
        assert_eq!(body["response_format"]["json_schema"]["schema"]["properties"]["lvl"]["type"], json!("integer"));

        // 4. OpenRouter: oneOf -> anyOf while property named 'oneOf' stays intact
        lua_call(
            &h,
            lua_probe,
            json!([
                "openrouter/or-m",
                { "type": "object", "properties": { "oneOf": { "type": "string" }, "v": { "oneOf": [{ "type": "string" }, { "type": "null" }] } } },
                { "type": "object", "properties": { "v": { "oneOf": [{ "type": "integer" }, { "type": "null" }] } } }
            ]),
        )
        .await;
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        let tp = &body["tools"][0]["function"]["parameters"]["properties"];
        assert_eq!(tp["oneOf"]["type"], json!("string"));
        assert!(tp["v"].get("oneOf").is_none() && tp["v"]["anyOf"].is_array());
        let os = &body["response_format"]["json_schema"]["schema"]["properties"]["v"];
        assert!(os.get("oneOf").is_none() && os["anyOf"].is_array());

        // 5. Google/Vertex: missing type inferred and const -> enum
        let res = lua_call(
            &h,
            lua_probe,
            json!([
                "google/gemini-2.5-flash",
                { "type": "object", "properties": { "k": { "const": "ok" }, "n": { "minimum": 1 } } },
                { "type": "object", "properties": { "k": { "const": "done" } } }
            ]),
        )
        .await;
        assert_eq!(res["orig_out_const"], json!("done"));
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        let gp = &body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["properties"];
        assert_eq!(gp["k"]["type"], json!("string"));
        assert_eq!(gp["k"]["enum"], json!(["ok"]));
        assert!(gp["k"].get("const").is_none());
        assert_eq!(gp["n"]["type"], json!("number"));
        let gos = &body["generationConfig"]["responseJsonSchema"]["properties"]["k"];
        assert_eq!(gos["type"], json!("string"));
        assert_eq!(gos["enum"], json!(["done"]));

        // 6. Anthropic: output_schema strips unsupported constraints & sets additionalProperties: false
        lua_call(
            &h,
            lua_probe,
            json!([
                "anthropic/claude-sonnet-5-5",
                { "type": "object", "properties": { "x": { "type": "string" } } },
                { "type": "object", "properties": { "n": { "type": "number", "minimum": 1 } } }
            ]),
        )
        .await;
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        let aos = &body["output_config"]["format"]["schema"];
        assert_eq!(aos["additionalProperties"], json!(false));
        assert!(aos["properties"]["n"].get("minimum").is_none());

        // 7. OpenAI strict: output_schema strips propertyNames & sets additionalProperties: false
        lua_call(
            &h,
            lua_probe,
            json!([
                "openai/gpt-6.1-terra",
                { "type": "object", "properties": { "x": { "type": "string" } } },
                { "type": "object", "properties": { "m": { "type": "object", "propertyNames": { "type": "string" } } } }
            ]),
        )
        .await;
        let body: Value = serde_json::from_str(&server.requests().pop().unwrap().body).unwrap();
        let oos = &body["text"]["format"]["schema"];
        assert_eq!(oos["additionalProperties"], json!(false));
        assert_eq!(oos["properties"]["m"]["additionalProperties"], json!(false));
        assert!(oos["properties"]["m"].get("propertyNames").is_none());

        h.shutdown().await;
    })
    .await;
}
