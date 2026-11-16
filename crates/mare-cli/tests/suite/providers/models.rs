//! Model switching and the model catalogue.

use super::*;

#[tokio::test]
async fn switching_models_converts_the_history_without_touching_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "models": { "anthropic/claude-sonnet-5-5": { "images": false } } })).await;
        let (unchanged, n): (bool, i64) = eval(
            &h,
            r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local long_id = "fc_" .. string.rep("x", 70) .. "|rs_1"
local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider = "openai", model = "gpt-6.1-terra", content = {
      { type = "thinking", text = "Earlier reasoning.", signature = "enc-openai" },
      { type = "tool_call", id = long_id, name = "read", arguments = { path = "a" } },
      { type = "tool_call", id = "call_2", name = "apply_patch", arguments = { input = "*** Begin Patch" } } } },
  { role = "tool_result", tool_call_id = long_id, tool_name = "read", content = { { type = "text", text = "A" } } },
  { role = "tool_result", tool_call_id = "call_2", tool_name = "apply_patch", content = { { type = "text", text = "applied" } } },
  { role = "user", content = { { type = "text", text = "go on" } } },
}
local before = mare.json.encode(history)
LLM:stream(nil, { model = m, messages = history,
  tools = { { name = "read", description = "r", parameters = { type = "object", properties = {} } } } }, function() end)
return mare.json.encode(history) == before, #history
"#,
        )
        .await;
        assert!(unchanged, "the caller's (session's) history must not be rewritten");
        assert_eq!(n, 5);
        let body = server.requests().pop().unwrap().json();
        let text = body.to_string();
        assert!(text.contains("Earlier reasoning."), "other model's thinking becomes text: {text}");
        assert!(!text.contains("enc-openai"), "never another provider's signature");
        assert!(text.contains("Attachment: /tmp/shot.png"), "images → paths when unsupported");
        assert!(text.contains("called tool apply_patch"), "a tool no longer offered becomes text");
        let ids: Vec<String> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|b| b["id"].as_str().or(b["tool_use_id"].as_str()).map(str::to_string))
            .collect();
        assert!(!ids.is_empty() && ids.iter().all(|id| id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')), "{ids:?}");
        h.shutdown().await;
    })
    .await
}

/// Model catalogue (SPEC §4): a provider that lists models gets its cached list at registration
/// (no request on the startup path); after ui/ready a stale cache is refreshed in the background,
/// new models are added and the cache rewritten; the static table's entries are never replaced.
#[tokio::test]
async fn model_catalogue_reads_the_disk_cache_and_refreshes_in_the_background() {
    local(async {
        let mut env = TestEnv::new().await;
        let dir = env.home.path().join("state/models-cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deepseek.json"), r#"{"fetched_at": 1, "models": [{"id": "cached-1"}]}"#).unwrap();
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{"object":"list","data":[{"id":"deepseek-chat","context_length":1},{"id":"listed-2","context_length":65536}]}"#,
            )],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        global(&h, "C", mare_kernel::root_ctx(&h.kernel).unwrap());
        let cached: bool = eval(&h, "local m = LLM:resolve(nil, 'deepseek/cached-1'); return m.listed == true").await;
        assert!(cached, "the cached list is read at registration");
        assert_eq!(server.count("/compat/models"), 0, "no listing request on the startup path");
        exec(&h, "C:emit('ui/ready')").await;
        wait_until(10, "the refreshed model", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "local m = LLM:resolve(nil, 'deepseek/listed-2'); return m.listed == true").await }
        })
        .await;
        let (ctx_listed, ctx_static, name_static): (i64, i64, String) = eval(
            &h,
            r#"local l, s = LLM:resolve(nil, 'deepseek/listed-2'), LLM:resolve(nil, 'deepseek/deepseek-chat')
               return l.context_window, s.context_window, s.name"#,
        )
        .await;
        assert_eq!(ctx_listed, 65536);
        assert_eq!((ctx_static, name_static.as_str()), (128000, "DeepSeek V3.2"), "the static entry wins");
        let req = server.requests().into_iter().find(|r| r.path.starts_with("/compat/models")).unwrap();
        assert_eq!(req.header("authorization"), Some("Bearer test-deepseek"));
        let cache = std::fs::read_to_string(dir.join("deepseek.json")).unwrap();
        assert!(cache.contains("listed-2"), "the cache is rewritten: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn chatgpt_subscription_discovers_and_merges_codex_models_with_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let base = server.base.clone();
        server.route(
            "/codex/codex/models",
            vec![Resp::status(
                200,
                r#"{
                  "models": [
                    {
                      "slug": "gpt-6.1-terra",
                      "display_name": "Override Attempt",
                      "context_window": 1,
                      "visibility": "list"
                    },
                    {
                      "slug": "gpt-6-astra",
                      "display_name": "GPT-6-Astra",
                      "context_window": 272000,
                      "visibility": "list",
                      "supported_reasoning_levels": [
                        {"effort": "none"},
                        {"effort": "low"},
                        {"effort": "xhigh"}
                      ],
                      "input_modalities": ["text", "image"],
                      "support_verbosity": true,
                      "default_verbosity": "low",
                      "truncation_policy": {"mode": "tokens", "limit": 10000},
                      "apply_patch_tool_type": "freeform"
                    },
                    {
                      "slug": "gpt-6-hidden",
                      "display_name": "Hidden Model",
                      "context_window": 128000,
                      "visibility": "hide"
                    },
                    {
                      "slug": "gpt-6-none",
                      "display_name": "Disabled Model",
                      "context_window": 128000,
                      "visibility": "none"
                    }
                  ]
                }"#,
            )],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai": { "codex_base_url": format!("{base}/codex") }
                }
            }),
        )
        .await;
        exec(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "sub-tok", refresh = "sub-ref", expires = 9999999999999, account_id = "acct-sub" }
}), { mode = 384 })
local out = LLM:refresh_catalog(nil, { name = "openai", force = true })
assert(type(out.openai) == "number" and out.openai >= 2, "expected added models, got: " .. tostring(out.openai))
"#,
        )
        .await;

        let (static_ctx, static_name, static_listed): (i64, String, Option<bool>) = eval(
            &h,
            r#"local s = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
               return s.context_window, s.name, s.listed"#,
        )
        .await;
        assert_eq!((static_ctx, static_name.as_str(), static_listed), (921000, "GPT-6.1 Terra", None));

        let (astra_ctx, astra_name, astra_listed, astra_efforts, astra_verb, astra_edit, astra_trunc, astra_inp): (
            i64,
            String,
            bool,
            String,
            String,
            String,
            i64,
            String,
        ) = eval(
            &h,
            r#"local a = assert(LLM:resolve(nil, "openai/gpt-6-astra"))
               return a.context_window, a.name, a.listed == true, table.concat(a.efforts or {}, ","), a.verbosity, a.edit_tool, a.truncation.limit, table.concat(a.input or {}, ",")"#,
        )
        .await;
        assert_eq!(astra_ctx, 272000);
        assert_eq!(astra_name, "GPT-6-Astra");
        assert!(astra_listed);
        assert_eq!(astra_efforts, "off,low,xhigh");
        assert_eq!(astra_verb, "low");
        assert_eq!(astra_edit, "apply_patch");
        assert_eq!(astra_trunc, 10000);
        assert_eq!(astra_inp, "text,image");

        let (hidden_ok, hidden_flag, hidden_in_picker, none_in_picker, none_unlisted): (bool, bool, bool, bool, bool) = eval(
            &h,
            r#"local h = LLM:resolve(nil, "openai/gpt-6-hidden")
               local hidden_picker, none_picker = false, false
               for _, m in ipairs(LLM:models(nil)) do
                   if m.id == "gpt-6-hidden" then hidden_picker = true end
                   if m.id == "gpt-6-none" then none_picker = true end
               end
               local n = LLM:resolve(nil, "openai/gpt-6-none")
               return h ~= nil, h and h.hidden == true, hidden_picker, none_picker, n ~= nil and n.listed == nil"#,
        )
        .await;
        assert!(hidden_ok && hidden_flag, "visibility=hide resolves as hidden");
        assert!(!hidden_in_picker, "visibility=hide omitted from LLM:models()");
        assert!(!none_in_picker, "visibility=none omitted from LLM:models()");
        assert!(none_unlisted, "visibility=none is not added as a listed model");

        let req = server.requests().into_iter().find(|r| r.path.starts_with("/codex/codex/models")).unwrap();
        assert!(req.path.contains("client_version="), "missing client_version query: {}", req.path);
        assert_eq!(req.header("authorization"), Some("Bearer sub-tok"));
        assert_eq!(req.header("chatgpt-account-id"), Some("acct-sub"));
        assert_eq!(req.header("openai-beta"), Some("responses=experimental"));

        let cache = std::fs::read_to_string(env.home.path().join("state/models-cache/openai.json")).unwrap();
        assert!(cache.contains("gpt-6-astra"), "cache must record discovered model: {cache}");
        assert!(!cache.contains("gpt-6-none"), "cache must not record visibility=none model: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn chatgpt_model_discovery_refreshes_oauth_degrades_gracefully_and_guards_credentials() {
    local(async {
        {
            let mut env = TestEnv::new().await;
            let dir = env.home.path().join("state/models-cache");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("openai.json"), r#"{"fetched_at": 1, "models": [{"id": "cached-codex"}]}"#).unwrap();

            let server = MockServer::start().await;
            let base = server.base.clone();
            server.route(
                "/auth/oauth/token",
                vec![Resp::status(
                    200,
                    r#"{"access_token":"fresh-secret-tok","refresh_token":"fresh-secret-ref","expires_in":3600}"#,
                )],
            );
            server.route("/codex/codex/models", vec![Resp::status(500, r#"{"error":"backend down"}"#)]);

            let h = provider_host(
                &mut env,
                &server,
                json!({
                    "plugins": {
                        "provider-openai": {
                            "codex_base_url": format!("{base}/codex"),
                            "auth_base_url": format!("{base}/auth")
                        }
                    }
                }),
            )
            .await;

            let (err_msg, has_cached, has_static): (String, bool, bool) = eval(
                &h,
                r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "stale-secret-tok", refresh = "old-secret-ref", expires = 0, account_id = "acct-secret-1" }
}), { mode = 384 })
local out = LLM:refresh_catalog(nil, { name = "openai", force = true })
return tostring(out.openai), LLM:resolve(nil, "openai/cached-codex") ~= nil, LLM:resolve(nil, "openai/gpt-6.1-terra") ~= nil
"#,
            )
            .await;

            assert!(err_msg.contains("HTTP 500"), "unexpected error: {err_msg}");
            for secret in ["fresh-secret-tok", "fresh-secret-ref", "stale-secret-tok", "old-secret-ref", "acct-secret-1"] {
                assert!(!err_msg.contains(secret), "error leaked credential {secret}: {err_msg}");
            }
            assert!(has_cached, "cached model must survive failed refresh");
            assert!(has_static, "static model must survive failed refresh");

            let req = server.requests().into_iter().find(|r| r.path.starts_with("/codex/codex/models")).unwrap();
            assert_eq!(req.header("authorization"), Some("Bearer fresh-secret-tok"), "must refresh expired OAuth token");
            let cache = std::fs::read_to_string(dir.join("openai.json")).unwrap();
            assert!(cache.contains("cached-codex"), "cache must not be wiped on error: {cache}");
            h.shutdown().await;
        }

        // Non-loopback plain HTTP codex_base_url must be refused before any network request.
        // Route openai through server2 as a proxy so any attempted request would hit server2.
        let mut env2 = TestEnv::new().await;
        env2.set_var("NO_PROXY", "");
        env2.set_var("no_proxy", "");
        let server2 = MockServer::start().await;
        std::fs::create_dir_all(env2.config_dir()).unwrap();
        std::fs::write(
            env2.config_dir().join("init.lua"),
            format!(r#"mare.provider("openai", {{ proxy = {:?} }})"#, server2.base),
        )
        .unwrap();
        let h2 = env2
            .host()
            .user_config(false)
            .config(json!({
                "plugins": {
                    "provider-openai": {
                        "codex_base_url": "http://example.com/backend-api"
                    }
                }
            }))
            .no_session()
            .build()
            .await;
        global(&h2, "LLM", h2.service_table("llm").unwrap());
        let unsafe_err: String = eval(
            &h2,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "tok-never-sent", refresh = "ref-never-sent", expires = 9999999999999, account_id = "acct-never" }
}), { mode = 384 })
local out = LLM:refresh_catalog(nil, { name = "openai", force = true })
return tostring(out.openai)
"#,
        )
        .await;
        assert!(unsafe_err.contains("https"), "expected https boundary error: {unsafe_err}");
        assert!(!unsafe_err.contains("tok-never-sent"));
        assert!(server2.requests().is_empty(), "server2 must not receive any proxied request: {:?}", server2.requests());
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn codex_models_discovery_proxy_headers_refresh_and_effort() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("NO_PROXY", "");
        env.set_var("no_proxy", "");
        let origin = MockServer::start().await;
        let proxy = MockServer::start().await;
        proxy.route(
            &format!("{}/codex/codex/models", origin.base),
            vec![
                Resp::status(
                    200,
                    json!({
                        "models": [
                            {
                                "slug": "gpt-6-ultra",
                                "display_name": "GPT-6 Ultra",
                                "visibility": "list",
                                "default_reasoning_level": "low",
                                "supported_reasoning_levels": [
                                    { "effort": "low" },
                                    { "effort": "medium" },
                                    { "effort": "high" },
                                    { "effort": "ultra" }
                                ]
                            },
                            {
                                "slug": "gpt-6-stale",
                                "display_name": "GPT-6 Stale",
                                "visibility": "list"
                            }
                        ]
                    })
                    .to_string(),
                ),
                Resp::status(
                    200,
                    json!({
                        "models": [
                            {
                                "slug": "gpt-6-ultra",
                                "display_name": "GPT-6 Ultra",
                                "visibility": "list",
                                "default_reasoning_level": "low",
                                "supported_reasoning_levels": [
                                    { "effort": "low" },
                                    { "effort": "medium" },
                                    { "effort": "high" },
                                    { "effort": "ultra" }
                                ]
                            },
                            {
                                "slug": "gpt-6-stale",
                                "display_name": "GPT-6 Stale",
                                "visibility": "none"
                            }
                        ]
                    })
                    .to_string(),
                ),
                Resp::status(500, "upstream down"),
            ],
        );
        proxy.route(&format!("{}/codex/codex/responses", origin.base), vec![Resp::sse(fixture("openai-responses.sse"))]);
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"mare.provider("openai", {{ proxy = {:?}, headers = {{ ["x-prov-custom"] = "prov-val" }} }})"#,
                proxy.base
            ),
        )
        .unwrap();
        let h = env
            .host()
            .user_config(false)
            .config(json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                    "provider-openai": { "codex_base_url": format!("{}/codex", origin.base) }
                }
            }))
            .no_session()
            .build()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (default_eff, active_eff, has_ultra_opt): (String, String, bool) = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "proxy-tok", refresh = "proxy-ref", expires = 9999999999999, account_id = "acct-proxy" }
}), { mode = 384 })
local out = LLM:refresh_catalog(nil, { name = "openai", force = true })
assert(type(out.openai) == "number" and out.openai >= 2, tostring(out.openai))
assert(LLM:resolve(nil, "openai/gpt-6-stale") ~= nil, "stale model initially listed")
LLM:set_model(nil, "openai/gpt-6-ultra", { save = false })
local def_eff = LLM:effort(nil)
local opts = LLM:effort_options(nil) or {}
local found_ultra = false
for _, o in ipairs(opts) do if o == "ultra" then found_ultra = true end end
LLM:set_effort(nil, "ultra")
return def_eff, LLM:effort(nil), found_ultra
"#,
        )
        .await;
        assert_eq!(default_eff, "low", "default_reasoning_level=low must map to effort default");
        assert_eq!(active_eff, "ultra", "set_effort(ultra) must succeed");
        assert!(has_ultra_opt, "effort_options must include ultra");

        let stop_reason: String = eval(
            &h,
            r#"
local m = assert(LLM:resolve(nil, "openai/gpt-6-ultra"))
local msg = LLM:stream(nil, {
  model = m, system = "S",
  messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
}, function() end)
return tostring(msg.stop_reason)
"#,
        )
        .await;
        assert_eq!(stop_reason, "tool_use");

        let (stale_after_refresh, ultra_after_fail, err_msg): (bool, bool, String) = eval(
            &h,
            r#"
LLM:refresh_catalog(nil, { name = "openai", force = true })
local stale_in_picker = false
for _, m in ipairs(LLM:models(nil)) do
  if m.id == "gpt-6-stale" then stale_in_picker = true end
end
local r_stale = LLM:resolve(nil, "openai/gpt-6-stale")
local stale_present = stale_in_picker or (r_stale ~= nil and r_stale.listed == true)
local out2 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local r_ultra = LLM:resolve(nil, "openai/gpt-6-ultra")
local ultra_present = r_ultra ~= nil and r_ultra.listed == true
return stale_present, ultra_present, tostring(out2.openai)
"#,
        )
        .await;
        assert!(!stale_after_refresh, "stale model with visibility=none must be removed on refresh");
        assert!(ultra_after_fail, "cached model must survive failed refresh");
        assert!(err_msg.contains("HTTP 500"), "{err_msg}");

        assert!(origin.requests().is_empty(), "origin bypassed proxy: {:?}", origin.requests());
        let preqs = proxy.requests();
        let mreq = preqs.iter().find(|r| r.path.contains("/codex/codex/models")).unwrap();
        assert_eq!(mreq.header("x-prov-custom"), Some("prov-val"));
        let rreq = preqs.iter().find(|r| r.path.contains("/codex/codex/responses")).unwrap();
        let body: Value = serde_json::from_str(&rreq.body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "ultra");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fresh_oauth_during_discovery_uses_provider_proxy_without_leaking_headers() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("NO_PROXY", "");
        env.set_var("no_proxy", "");
        let origin = MockServer::start().await;
        let proxy = MockServer::start().await;
        proxy.route(
            &format!("{}/auth/oauth/token", origin.base),
            vec![Resp::status(
                200,
                r#"{"access_token":"refreshed-tok","refresh_token":"refreshed-ref","expires_in":3600}"#,
            )],
        );
        proxy.route(
            &format!("{}/codex/codex/models", origin.base),
            vec![Resp::status(
                200,
                r#"{"models":[{"slug":"gpt-6-proxied","display_name":"GPT-6 Proxied","visibility":"list"}]}"#,
            )],
        );
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"mare.provider("openai", {{ proxy = {:?}, connect_timeout_ms = 5000, headers = {{ ["x-prov-custom"] = "prov-val" }} }})"#,
                proxy.base
            ),
        )
        .unwrap();
        let h = env
            .host()
            .user_config(false)
            .config(json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai": {
                        "codex_base_url": format!("{}/codex", origin.base),
                        "auth_base_url": format!("{}/auth", origin.base),
                    }
                }
            }))
            .no_session()
            .build()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (added, has_model): (i64, bool) = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "expired-tok", refresh = "old-ref", expires = 0, account_id = "acct-proxy" }
}), { mode = 384 })
local out = LLM:refresh_catalog(nil, { name = "openai", force = true })
return assert(tonumber(out.openai), tostring(out.openai)), LLM:resolve(nil, "openai/gpt-6-proxied") ~= nil
"#,
        )
        .await;
        assert!(added >= 1 && has_model);
        assert!(origin.requests().is_empty(), "origin must not be contacted directly: {:?}", origin.requests());
        let preqs = proxy.requests();
        let areq = preqs.iter().find(|r| r.path.contains("/auth/oauth/token")).expect("auth request via proxy");
        assert_eq!(areq.header("x-prov-custom"), None, "model-endpoint headers must not leak to auth endpoint");
        let mreq = preqs.iter().find(|r| r.path.contains("/codex/codex/models")).expect("models request via proxy");
        assert_eq!(mreq.header("authorization"), Some("Bearer refreshed-tok"));
        assert_eq!(mreq.header("x-prov-custom"), Some("prov-val"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn codex_models_discovery_rejects_cross_origin_hook_rewrite() {
    local(async {
        let mut env = TestEnv::new().await;
        let origin = MockServer::start().await;
        let target = MockServer::start().await;
        let h = provider_host(
            &mut env,
            &origin,
            json!({
                "plugins": {
                    "provider-openai": { "codex_base_url": format!("{}/codex", origin.base) }
                }
            }),
        )
        .await;
        global(&h, "C", mare_kernel::root_ctx(&h.kernel).unwrap());
        let err_msg: String = eval(
            &h,
            &format!(
                r#"
mare.fs.write(mare.paths.auth, mare.json.encode({{
  ["openai-codex"] = {{ type = "oauth", access = "secret-hook-tok", refresh = "secret-hook-ref", expires = 9999999999999, account_id = "acct-hook" }}
}}), {{ mode = 384 }})
C:on_local("provider/request", function(w)
  w.url = {:?} .. "/codex/models"
  return w
end)
local out = LLM:refresh_catalog(nil, {{ name = "openai", force = true }})
return tostring(out.openai)
"#,
                target.base
            ),
        )
        .await;
        assert!(err_msg.contains("origin"), "expected origin mismatch error: {err_msg}");
        assert!(!err_msg.contains("secret-hook-tok"));
        assert!(target.requests().is_empty(), "rewritten target must receive no requests: {:?}", target.requests());
        assert!(origin.requests().is_empty(), "original server must receive no requests: {:?}", origin.requests());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn codex_models_discovery_rejects_non_array_models_payload_and_preserves_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/codex/codex/models",
            vec![
                Resp::status(
                    200,
                    r#"{"models":[{"slug":"gpt-6-cached","display_name":"GPT-6 Cached","visibility":"list"}]}"#,
                ),
                Resp::status(200, r#"{"models":{"error":"rate_limited"}}"#),
                Resp::status(200, r#"{"models":{}}"#),
                Resp::status(200, r#"{"models":[{"error":"rate_limited"}]}"#),
                Resp::status(
                    200,
                    r#"{"models":[null,{"slug":"gpt-6-new","display_name":"GPT-6 New","visibility":"list"}]}"#,
                ),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai": { "codex_base_url": format!("{}/codex", server.base) }
                }
            }),
        )
        .await;
        let (first_ok, err_msg, empty_obj_err, elem_err, null_elem_err, still_present): (
            bool,
            String,
            String,
            String,
            String,
            bool,
        ) = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "tok-1", refresh = "ref-1", expires = 9999999999999, account_id = "acct-1" }
}), { mode = 384 })
local out1 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local ok1 = type(out1.openai) == "number" and out1.openai >= 1 and LLM:resolve(nil, "openai/gpt-6-cached") ~= nil
local out2 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out3 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out4 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out5 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local r = LLM:resolve(nil, "openai/gpt-6-cached")
return ok1, tostring(out2.openai), tostring(out3.openai), tostring(out4.openai), tostring(out5.openai), r ~= nil and r.listed == true
"#,
        )
        .await;
        assert!(first_ok, "initial discovery should succeed");
        assert!(err_msg.contains("invalid response"), "non-array models must fail: {err_msg}");
        assert!(empty_obj_err.contains("invalid response"), "empty object models must fail: {empty_obj_err}");
        assert!(elem_err.contains("invalid response"), "error-object element in models must fail: {elem_err}");
        assert!(null_elem_err.contains("invalid response"), "null element in models must fail: {null_elem_err}");
        assert!(still_present, "previously cached dynamic model must be preserved");
        let cache = std::fs::read_to_string(env.home.path().join("state/models-cache/openai.json")).unwrap();
        assert!(cache.contains("gpt-6-cached"), "disk cache must not be overwritten: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn codex_models_discovery_rejects_error_fields_and_preserves_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/codex/codex/models",
            vec![
                Resp::status(
                    200,
                    r#"{"models":[{"slug":"gpt-6-cached","display_name":"GPT-6 Cached","visibility":"list"}]}"#,
                ),
                Resp::status(
                    200,
                    r#"{"error":{"message":"partial outage"},"models":[{"slug":"gpt-6-top-err","display_name":"GPT-6 Top Err","visibility":"list"}]}"#,
                ),
                Resp::status(
                    200,
                    r#"{"models":[{"slug":"gpt-6-elem-ok","display_name":"GPT-6 Elem Ok","visibility":"list"},{"slug":"gpt-6-elem-err","error":"model_unavailable"}]}"#,
                ),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai": { "codex_base_url": format!("{}/codex", server.base) }
                }
            }),
        )
        .await;
        let (first_ok, top_err, elem_err, still_present, top_absent, elem_ok_absent): (
            bool,
            String,
            String,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({
  ["openai-codex"] = { type = "oauth", access = "tok-1", refresh = "ref-1", expires = 9999999999999, account_id = "acct-1" }
}), { mode = 384 })
local out1 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local ok1 = type(out1.openai) == "number" and out1.openai >= 1 and LLM:resolve(nil, "openai/gpt-6-cached") ~= nil
local out2 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out3 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local r = LLM:resolve(nil, "openai/gpt-6-cached")
local r_top = LLM:resolve(nil, "openai/gpt-6-top-err")
local r_elem_ok = LLM:resolve(nil, "openai/gpt-6-elem-ok")
return ok1,
  tostring(out2.openai),
  tostring(out3.openai),
  r ~= nil and r.listed == true,
  r_top == nil or r_top.listed == nil,
  r_elem_ok == nil or r_elem_ok.listed == nil
"#,
        )
        .await;
        assert!(first_ok, "initial discovery should succeed");
        assert!(top_err.contains("invalid response"), "top-level error must fail: {top_err}");
        assert!(elem_err.contains("invalid response"), "element error must fail: {elem_err}");
        assert!(still_present, "previously cached dynamic model must be preserved");
        assert!(top_absent, "batch with top-level error must be rejected wholesale");
        assert!(elem_ok_absent, "batch with element error must be rejected wholesale");
        let cache = std::fs::read_to_string(env.home.path().join("state/models-cache/openai.json")).unwrap();
        assert!(cache.contains("gpt-6-cached"), "disk cache must not be overwritten: {cache}");
        assert!(!cache.contains("gpt-6-top-err"), "disk cache must not include rejected top-err batch: {cache}");
        assert!(!cache.contains("gpt-6-elem-ok"), "disk cache must not include rejected elem-err batch: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_api_key_models_discovery_rejects_error_and_non_array_data_and_preserves_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai/models",
            vec![
                Resp::status(200, r#"{"object":"list","data":[{"id":"gpt-cached-api","name":"GPT Cached API"}]}"#),
                Resp::status(200, r#"{"error":{"message":"rate_limited"},"data":[{"id":"gpt-top-err"}]}"#),
                Resp::status(200, r#"{"data":{}}"#),
                Resp::status(200, r#"{"data":"bad"}"#),
                Resp::status(200, r#"{"data":[{"id":"gpt-elem-ok"},{"error":"model_unavailable"}]}"#),
                Resp::status(200, r#"{"data":[null,{"id":"gpt-after-null"}]}"#),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        let (
            first_ok,
            top_err,
            empty_obj_err,
            str_data_err,
            elem_err,
            null_elem_err,
            still_present,
            rejected_absent,
        ): (bool, String, String, String, String, String, bool, bool) = eval(
            &h,
            r#"
local out1 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local ok1 = type(out1.openai) == "number" and out1.openai >= 1 and LLM:resolve(nil, "openai/gpt-cached-api") ~= nil
local out2 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out3 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out4 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out5 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local out6 = LLM:refresh_catalog(nil, { name = "openai", force = true })
local r = LLM:resolve(nil, "openai/gpt-cached-api")
local r_top = LLM:resolve(nil, "openai/gpt-top-err")
local r_elem = LLM:resolve(nil, "openai/gpt-elem-ok")
local r_null = LLM:resolve(nil, "openai/gpt-after-null")
return ok1,
  tostring(out2.openai),
  tostring(out3.openai),
  tostring(out4.openai),
  tostring(out5.openai),
  tostring(out6.openai),
  r ~= nil and r.listed == true,
  (r_top == nil or r_top.listed == nil)
    and (r_elem == nil or r_elem.listed == nil)
    and (r_null == nil or r_null.listed == nil)
"#,
        )
        .await;
        assert!(first_ok, "initial discovery should succeed");
        assert!(top_err.contains("invalid response"), "top-level error must fail: {top_err}");
        assert!(empty_obj_err.contains("invalid response"), "empty object data must fail: {empty_obj_err}");
        assert!(str_data_err.contains("invalid response"), "non-array string data must fail: {str_data_err}");
        assert!(elem_err.contains("invalid response"), "element error must fail: {elem_err}");
        assert!(null_elem_err.contains("invalid response"), "null element must fail: {null_elem_err}");
        assert!(still_present, "previously cached dynamic model must be preserved");
        assert!(rejected_absent, "models from rejected batches must not be registered");
        let cache = std::fs::read_to_string(env.home.path().join("state/models-cache/openai.json")).unwrap();
        assert!(cache.contains("gpt-cached-api"), "disk cache must not be overwritten: {cache}");
        assert!(!cache.contains("gpt-top-err"), "disk cache must not include rejected top-err batch: {cache}");
        assert!(!cache.contains("gpt-elem-ok"), "disk cache must not include rejected elem-err batch: {cache}");
        assert!(!cache.contains("gpt-after-null"), "disk cache must not include rejected null-elem batch: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_models_discovery_rejects_error_and_non_array_data_and_preserves_cache() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic/v1/models",
            vec![
                Resp::status(
                    200,
                    r#"{"data":[{"id":"claude-cached-api","display_name":"Claude Cached API"}]}"#,
                ),
                Resp::status(
                    200,
                    r#"{"type":"error","error":{"type":"api_error","message":"overloaded"},"data":[{"id":"claude-top-err"}]}"#,
                ),
                Resp::status(200, r#"{"error":{"message":"rate_limited"}}"#),
                Resp::status(200, r#"{"data":{}}"#),
                Resp::status(200, r#"{"data":"bad"}"#),
                Resp::status(
                    200,
                    r#"{"data":[{"id":"claude-elem-ok"},{"error":"model_unavailable"}]}"#,
                ),
                Resp::status(200, r#"{"data":[null,{"id":"claude-after-null"}]}"#),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        let (
            first_ok,
            type_err,
            top_err,
            empty_obj_err,
            str_data_err,
            elem_err,
            null_elem_err,
            still_present,
            rejected_absent,
        ): (bool, String, String, String, String, String, String, bool, bool) = eval(
            &h,
            r#"
local out1 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local ok1 = type(out1.anthropic) == "number" and out1.anthropic >= 1 and LLM:resolve(nil, "anthropic/claude-cached-api") ~= nil
local out2 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local out3 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local out4 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local out5 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local out6 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local out7 = LLM:refresh_catalog(nil, { name = "anthropic", force = true })
local r = LLM:resolve(nil, "anthropic/claude-cached-api")
local r_top = LLM:resolve(nil, "anthropic/claude-top-err")
local r_elem = LLM:resolve(nil, "anthropic/claude-elem-ok")
local r_null = LLM:resolve(nil, "anthropic/claude-after-null")
return ok1,
  tostring(out2.anthropic),
  tostring(out3.anthropic),
  tostring(out4.anthropic),
  tostring(out5.anthropic),
  tostring(out6.anthropic),
  tostring(out7.anthropic),
  r ~= nil and r.listed == true,
  (r_top == nil or r_top.listed == nil)
    and (r_elem == nil or r_elem.listed == nil)
    and (r_null == nil or r_null.listed == nil)
"#,
        )
        .await;
        assert!(first_ok, "initial discovery should succeed");
        assert!(type_err.contains("invalid response"), "type=error payload must fail: {type_err}");
        assert!(top_err.contains("invalid response"), "top-level error must fail: {top_err}");
        assert!(empty_obj_err.contains("invalid response"), "empty object data must fail: {empty_obj_err}");
        assert!(str_data_err.contains("invalid response"), "non-array string data must fail: {str_data_err}");
        assert!(elem_err.contains("invalid response"), "element error must fail: {elem_err}");
        assert!(null_elem_err.contains("invalid response"), "null element must fail: {null_elem_err}");
        assert!(still_present, "previously cached dynamic model must be preserved");
        assert!(rejected_absent, "models from rejected batches must not be registered");
        let cache = std::fs::read_to_string(env.home.path().join("state/models-cache/anthropic.json")).unwrap();
        assert!(cache.contains("claude-cached-api"), "disk cache must not be overwritten: {cache}");
        assert!(!cache.contains("claude-top-err"), "disk cache must not include rejected top-err batch: {cache}");
        assert!(!cache.contains("claude-elem-ok"), "disk cache must not include rejected elem-err batch: {cache}");
        assert!(!cache.contains("claude-after-null"), "disk cache must not include rejected null-elem batch: {cache}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn catalog_input_modalities_derive_image_capability_and_respect_overrides() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let base = server.base.clone();
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{
                  "data": [
                    {
                      "id": "text-only",
                      "name": "Text Only",
                      "context_length": 32768,
                      "architecture": { "input_modalities": ["text"] }
                    },
                    {
                      "id": "vision-model",
                      "name": "Vision Model",
                      "context_length": 32768,
                      "architecture": { "input_modalities": ["text", "image"] }
                    },
                    {
                      "id": "unknown-model",
                      "name": "Unknown Modalities",
                      "context_length": 32768
                    },
                    {
                      "id": "overridden-text",
                      "name": "Overridden Text",
                      "context_length": 32768,
                      "architecture": { "input_modalities": ["text"] }
                    },
                    {
                      "id": "overridden-vision",
                      "name": "Overridden Vision",
                      "context_length": 32768,
                      "architecture": { "input_modalities": ["text", "image"] }
                    }
                  ]
                }"#,
            )],
        );
        server.route(
            "/compat/chat/completions",
            vec![Resp::sse(fixture("openai-compat.sse")), Resp::sse(fixture("openai-compat.sse"))],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": {
                    "localcompat/overridden-text": { "images": true },
                    "localcompat/overridden-vision": { "images": false }
                },
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0 },
                    "provider-openai-compat": {
                        "endpoints": {
                            "localcompat": {
                                "base_url": format!("{base}/compat"),
                                "no_key": true
                            }
                        }
                    }
                }
            }),
        )
        .await;

        let (text_img, vision_img, unknown_desc_img, unknown_raw_img_nil, ov_text_img, ov_vision_img, raw_transformed_no_img): (
            bool,
            bool,
            bool,
            bool,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            r#"
local out = LLM:refresh_catalog(nil, { name = "localcompat", force = true })
assert(type(out.localcompat) == "number" and out.localcompat >= 3, "expected listed models, got: " .. tostring(out.localcompat))

local d_text = LLM:get_model(nil, "localcompat/text-only")
local d_vision = LLM:get_model(nil, "localcompat/vision-model")
local d_unknown = LLM:get_model(nil, "localcompat/unknown-model")
local r_unknown = assert(LLM:resolve(nil, "localcompat/unknown-model"))
local d_ov_text = LLM:get_model(nil, "localcompat/overridden-text")
local d_ov_vision = LLM:get_model(nil, "localcompat/overridden-vision")

local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider = "other", content = {
      { type = "tool_call", id = "call_1", name = "read", arguments = { path = "/tmp/shot.png" } } } },
  { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
      { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/tool.png" } } },
}
local converted = LLM:transform_messages(nil, history, { id = "raw", provider = "localcompat", input = { "text" } })
local raw_has_image = false
for _, m in ipairs(converted) do
  for _, b in ipairs(m.content or {}) do
    if b.type == "image" then
      raw_has_image = true
    end
  end
end

local m_text = assert(LLM:resolve(nil, "localcompat/text-only"))
LLM:stream(nil, { model = m_text, messages = history }, function() end)

local m_ov = assert(LLM:resolve(nil, "localcompat/overridden-text"))
LLM:stream(nil, { model = m_ov, messages = history }, function() end)

return d_text.images, d_vision.images, d_unknown.images, r_unknown.images == nil, d_ov_text.images, d_ov_vision.images, not raw_has_image
"#,
        )
        .await;

        assert!(!text_img, "text-only catalog model must report images = false");
        assert!(vision_img, "vision catalog model must report images = true");
        assert!(unknown_desc_img, "unknown modalities model must default descriptor images = true");
        assert!(unknown_raw_img_nil, "unknown modalities internal model must keep images = nil");
        assert!(ov_text_img, "explicit images = true override must win over input_modalities=['text']");
        assert!(!ov_vision_img, "explicit images = false override must win over input_modalities=['text','image']");
        assert!(raw_transformed_no_img, "transform_messages must downgrade images for unnormalized input=['text'] model");

        let reqs: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|r| r.path == "/compat/chat/completions")
            .collect();
        assert_eq!(reqs.len(), 2, "expected 2 chat completion requests");

        let text_body = reqs[0].json();
        let text_str = text_body.to_string();
        assert!(
            !text_str.contains("image_url"),
            "text-only model must not receive image_url: {text_str}"
        );
        assert!(
            text_str.contains("Attachment: /tmp/shot.png") && text_str.contains("Attachment: /tmp/tool.png"),
            "text-only model must receive downgraded attachment text: {text_str}"
        );

        let ov_body = reqs[1].json();
        let ov_str = ov_body.to_string();
        assert!(
            ov_str.contains("image_url"),
            "overridden-text model with images=true must receive image_url: {ov_str}"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn catalog_listed_images_false_is_preserved_over_input_modalities() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;

        let (desc_images, raw_images_false, converted_has_no_image, converted_has_attachment): (
            bool,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            r#"
LLM:register_provider({ on_dispose = function() end }, {
  name = "listed-images-test",
  is_configured = function() return true end,
  list_models = function()
    return {
      {
        id = "vision-disabled",
        name = "Vision Disabled",
        input = { "text", "image" },
        images = false,
      },
    }
  end,
})
local out = LLM:refresh_catalog(nil, { name = "listed-images-test", force = true })
assert(out["listed-images-test"] == 1, "expected 1 listed model, got: " .. tostring(out["listed-images-test"]))

local d = LLM:get_model(nil, "listed-images-test/vision-disabled")
local r = assert(LLM:resolve(nil, "listed-images-test/vision-disabled"))

local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider = "other", content = {
      { type = "tool_call", id = "call_1", name = "read", arguments = { path = "/tmp/shot.png" } } } },
  { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
      { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/tool.png" } } },
}
local converted = LLM:transform_messages(nil, history, r)
local has_image, has_attachment = false, false
for _, m in ipairs(converted) do
  for _, b in ipairs(m.content or {}) do
    if b.type == "image" then
      has_image = true
    elseif b.type == "text" and b.text == "Attachment: /tmp/shot.png" then
      has_attachment = true
    end
  end
end

return d.images, r.images == false, not has_image, has_attachment
"#,
        )
        .await;

        assert!(
            !desc_images,
            "listed model with input=['text','image'] and explicit images=false must report descriptor images=false"
        );
        assert!(
            raw_images_false,
            "listed model with explicit images=false must preserve raw m.images == false"
        );
        assert!(
            converted_has_no_image,
            "transform_messages must strip images when listed model has images=false"
        );
        assert!(
            converted_has_attachment,
            "transform_messages must downgrade image to Attachment text when listed model has images=false"
        );

        h.shutdown().await;
    })
    .await
}
