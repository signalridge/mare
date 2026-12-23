//! Context windows from a provider's model list: ChatGPT's `max_context_window` as default and
//! bound, and which listed window replaces a measured seed window.

use super::*;

/// The ChatGPT list's `max_context_window` is the most the backend takes for a model: by default a
/// model uses it (Codex `openai_models.rs` max_context_window: the most a config override may raise
/// the window to; magpie `fallback.go` roomIn reports requests past 500K accepted), no window
/// exceeds it, a user `context_window` included (Codex `model_info.rs` with_config_overrides), and
/// a model listed with only a maximum uses it (Codex `openai_models.rs` resolved_context_window); a
/// measured listed window replaces a built-in seed's (Codex replaces its bundled list with the
/// remote one), an unmeasured one (API-key `/models`) only a seed window that was not measured.
#[tokio::test]
async fn codex_models_max_context_window_bounds_the_window() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/codex/codex/models",
            vec![Resp::status(
                200,
                r#"{"models":[
                    {"slug":"gpt-6-luna","visibility":"list","context_window":272000,"max_context_window":872000},
                    {"slug":"gpt-6.1-sol","visibility":"list","context_window":272000,"max_context_window":872000},
                    {"slug":"gpt-6.2-sol","visibility":"list","context_window":272000,"max_context_window":872000},
                    {"slug":"gpt-wide","visibility":"list","context_window":272000,"max_context_window":872000},
                    {"slug":"gpt-flat","visibility":"list","context_window":272000,"max_context_window":272000},
                    {"slug":"gpt-max-only","visibility":"list","max_context_window":600000},
                    {"slug":"gpt-6.1-terra","visibility":"list","context_window":500000}
                ]}"#,
            )],
        );
        server.route(
            "/openai/models",
            vec![Resp::status(200, r#"{"object":"list","data":[{"id":"gpt-6.1-terra","context_window":300000}]}"#)],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": {
                    "openai/gpt-6.1-sol": { "context_window": 2000000 },
                    "openai/gpt-6.2-sol": { "context_window": 400000 }
                },
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai": { "codex_base_url": format!("{}/codex", server.base) }
                }
            }),
        )
        .await;
        let windows: Vec<i64> = eval(
            &h,
            r#"
LLM:refresh_catalog({ name = "openai", force = true })
local out = { assert(LLM:resolve("openai/gpt-6.1-terra")).context_window }
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "tok-1", refresh = "ref-1", expires = 9999999999999, account_id = "acct-1" }
}), { mode = 384 })
LLM:refresh_catalog({ name = "openai", force = true })
for _, id in ipairs({ "gpt-6-luna", "gpt-6.1-sol", "gpt-6.2-sol", "gpt-wide", "gpt-flat", "gpt-max-only", "gpt-6.1-terra" }) do
  out[#out + 1] = assert(LLM:resolve("openai/" .. id)).context_window
end
return out
"#,
        )
        .await;
        assert_eq!(
            windows,
            vec![300000, 872000, 872000, 400000, 872000, 272000, 600000, 500000],
            "API-key list: terra (listed over the unmeasured seed); ChatGPT list: luna (full), 6.1-sol (user window clamped), \
             6.2-sol (user window), wide (full), flat, max-only, terra (listed over the seed)"
        );
        h.shutdown().await;
    })
    .await
}

/// A seed window marked `context_window_measured` (here a plugin's `LLM:register_provider` seed)
/// reports `measured` provenance and is the offline fallback: an unmeasured listed window (an
/// API-key `/models` list) leaves it, a measured listed window replaces it and reports `server`
/// (llm/window.lua merge_listed; Codex replaces its bundled list with the remote one).
#[tokio::test]
async fn measured_seed_window_yields_only_to_a_measured_listing() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        let rows: Vec<String> = eval(
            &h,
            r#"
LISTING = {}
LLM:register_provider({
  provider = "measured-prov",
  route = "chat",
  stream = function() error("unused") end,
  is_configured = function() return true end,
  models = { { model_id = "m", context_window = 400000, max_output = 4096, context_window_measured = true } },
  catalog_target = function() return { url = "mem://measured-prov" } end,
  catalog_scope = function() return "static" end,
  list_models = function() return LISTING end,
})
local out = {}
local function row()
  local m = assert(LLM:resolve("measured-prov/m"))
  out[#out + 1] = m.context_window .. " " .. tostring(assert(LLM:model_sources("measured-prov/m")).context_window)
end
row()
LISTING = { { id = "m", context_window = 300000 } }
LLM:refresh_models("measured-prov")
row()
LISTING = { { id = "m", context_window = 250000, context_window_measured = true } }
LLM:refresh_models("measured-prov")
row()
return out
"#,
        )
        .await;
        assert_eq!(
            rows,
            ["400000 measured", "400000 measured", "250000 server"],
            "seed; unmeasured listing (seed kept); measured listing (replaces the seed)"
        );
        h.shutdown().await;
    })
    .await
}
