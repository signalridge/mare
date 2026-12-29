use super::*;

#[tokio::test]
async fn switching_models_converts_the_history_without_touching_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "models": { "anthropic/claude-sonnet-5-5": { "input": ["text"] } } })).await;
        let (unchanged, n): (bool, i64) = eval(
            &h,
            r#"
local m = assert(LLM:resolve("anthropic/claude-sonnet-5-5"))
local long_id = "fc_" .. string.rep("x", 70) .. "|rs_1"
local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider_id = "openai", model_id = "gpt-6.1-terra", content = {
      { type = "reasoning", text = "Earlier reasoning.", native = { ["openai-responses"] = { item = { type = "reasoning", encrypted_content = "enc-openai" } } } },
      { type = "tool_call", id = long_id, name = "read", arguments = { path = "a" } },
      { type = "tool_call", id = "call_2", name = "apply_patch", arguments = { input = "*** Begin Patch" } } } },
  { role = "tool_result", tool_call_id = long_id, tool_name = "read", content = { { type = "text", text = "A" } } },
  { role = "tool_result", tool_call_id = "call_2", tool_name = "apply_patch", content = { { type = "text", text = "applied" } } },
  { role = "user", content = { { type = "text", text = "go on" } } },
}
local before = mare.json.encode(history)
LLM:stream({ model = m, messages = history,
  tools = { { name = "read", description = "r", parameters = { type = "object", properties = {} } } } }, function() end)
return mare.json.encode(history) == before, #history
"#,
        )
        .await;
        assert!(unchanged, "the caller's (session's) history must not be rewritten");
        assert_eq!(n, 5);
        let body = server.requests().pop().unwrap().json();
        let text = body.to_string();
        assert!(!text.contains("Earlier reasoning."), "other model's reasoning is dropped: {text}");
        assert!(!text.contains("enc-openai"), "never another provider's signature");
        assert!(text.contains("[image /tmp/shot.png (image/png) omitted: model does not support images]"), "images → labelled paths when unsupported");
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

/// Model catalogue: a provider that lists models gets its cached list at registration
/// (no request on the startup path); after ui/ready a stale cache is refreshed in the background,
/// new models are added and the cache rewritten; the static table's entries are never replaced.
#[tokio::test]
async fn model_catalogue_reads_the_disk_cache_and_refreshes_in_the_background() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let dir = env.home.path().join("state/models-cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("deepseek.json"),
            scoped_models_cache_for_env(
                "DEEPSEEK_API_KEY",
                "test-deepseek",
                &[&format!("{}/compat", server.base)],
                1,
                json!([{"id": "cached-1"}]),
            ),
        )
        .unwrap();
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{"object":"list","data":[{"id":"deepseek-flash","context_length":1},{"id":"listed-2","context_length":65536}]}"#,
            )],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        expose(&h);
        // Trigger non-blocking disk-cache hydration via resolve and wait for it to populate.
        let _: bool = eval(&h, "return LLM:resolve('deepseek/cached-1') ~= nil").await;
        wait_until(10, "the cached list from disk", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "local m = LLM:resolve('deepseek/cached-1'); return m ~= nil and m.listed == true").await }
        })
        .await;
        assert_eq!(server.count("/compat/models"), 0, "no listing request on the startup path");
        exec(&h, "C.cordis:get('bus'):emit('ui/ready')").await;
        wait_until(10, "the refreshed model", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "local m = LLM:resolve('deepseek/listed-2'); return m ~= nil and m.listed == true").await }
        })
        .await;
        let (ctx_listed, ctx_static, name_static): (i64, i64, String) = eval(
            &h,
            r#"local l, s = LLM:resolve('deepseek/listed-2'), LLM:resolve('deepseek/deepseek-flash')
               return l.context_window, s.context_window, s.name"#,
        )
        .await;
        assert_eq!(ctx_listed, 65536);
        assert_eq!(
            (ctx_static, name_static.as_str()),
            (1_048_576, "DeepSeek V4.1 Flash 1214"),
            "sub-2048 server context_length is treated as unknown and does not overwrite valid catalog window"
        );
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
                      "slug": "gpt-6-nova",
                      "display_name": "GPT-6-Nova",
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
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "sub-tok", refresh = "sub-ref", expires = 9999999999999, account_id = "acct-sub" }
}), { mode = 384 })
local out = LLM:refresh_catalog({ name = "openai", force = true })
assert(type(out.openai) == "number" and out.openai >= 2, "expected added models, got: " .. tostring(out.openai))
"#,
        )
        .await;

        let (static_ctx, static_name, static_listed): (i64, String, Option<bool>) = eval(
            &h,
            r#"local s = assert(LLM:resolve("openai/gpt-6.1-terra"))
               return s.context_window, s.name, s.listed"#,
        )
        .await;
        assert_eq!((static_ctx, static_name.as_str(), static_listed), (922000, "GPT-6.1 Terra", None));

        let (astra_ctx, nova_name, astra_listed, astra_efforts, astra_verb, astra_edit, astra_trunc, astra_inp): (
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
            r#"local a = assert(LLM:resolve("openai/gpt-6-nova"))
               return a.context_window, a.name, a.listed == true, table.concat(a.efforts or {}, ","), a.verbosity, a.edit_tool, a.truncation.limit, table.concat(a.input or {}, ",")"#,
        )
        .await;
        assert_eq!(astra_ctx, 272000);
        assert_eq!(nova_name, "GPT-6-Nova");
        assert!(astra_listed);
        assert_eq!(astra_efforts, "off,low,xhigh");
        assert_eq!(astra_verb, "low");
        assert_eq!(astra_edit, "apply_patch");
        assert_eq!(astra_trunc, 10000);
        assert_eq!(astra_inp, "text,image");

        let (hidden_ok, hidden_flag, hidden_in_picker, none_in_picker, none_unlisted): (bool, bool, bool, bool, bool) = eval(
            &h,
            r#"local h = LLM:resolve("openai/gpt-6-hidden")
               local hidden_picker, none_picker = false, false
               for _, m in ipairs(LLM:models()) do
                   if m.id == "gpt-6-hidden" then hidden_picker = true end
                   if m.id == "gpt-6-none" then none_picker = true end
               end
               local n = LLM:resolve("openai/gpt-6-none")
               return h ~= nil, h and h.hidden == true, hidden_picker, none_picker, n == nil"#,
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
        assert!(cache.contains("gpt-6-nova"), "cache must record discovered model: {cache}");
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
            // Legacy unscoped cache without `scopes` must be ignored; seed real scoped cache via initial 200.
            std::fs::write(dir.join("openai.json"), r#"{"fetched_at": 1, "models": [{"id": "legacy-unscoped"}]}"#).unwrap();

            let server = MockServer::start().await;
            let base = server.base.clone();
            server.route(
                "/auth/oauth/token",
                vec![Resp::status(
                    200,
                    r#"{"access_token":"fresh-secret-tok","refresh_token":"fresh-secret-ref","expires_in":3600}"#,
                )],
            );
            server.route(
                "/codex/codex/models",
                vec![
                    Resp::status(200, r#"{"models":[{"slug":"cached-codex","visibility":"list"}]}"#),
                    Resp::status(500, r#"{"error":"backend down"}"#),
                ],
            );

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

            let (err_msg, has_cached, pruned_by_cache, legacy_ignored): (String, bool, bool, bool) = eval(
                &h,
                r#"
local legacy_ignored = LLM:resolve("openai/legacy-unscoped") == nil
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "stale-secret-tok", refresh = "old-secret-ref", expires = 0, account_id = "acct-secret-1" }
}), { mode = 384 })
LLM:refresh_catalog({ name = "openai", force = true })
local out = LLM:refresh_catalog({ name = "openai", force = true })
return tostring(out.openai), LLM:resolve("openai/cached-codex") ~= nil, LLM:resolve("openai/gpt-6.1-terra") == nil, legacy_ignored
"#,
            )
            .await;

            assert!(legacy_ignored, "unscoped models-cache JSON must not be loaded");

            assert!(err_msg.contains("HTTP 500"), "unexpected error: {err_msg}");
            for secret in ["fresh-secret-tok", "fresh-secret-ref", "stale-secret-tok", "old-secret-ref", "acct-secret-1"] {
                assert!(!err_msg.contains(secret), "error leaked credential {secret}: {err_msg}");
            }
            assert!(has_cached, "cached model must survive failed refresh");
            assert!(pruned_by_cache, "non-empty cached live listing must prune omitted built-in seed");

            let req = server.requests().into_iter().find(|r| r.path.starts_with("/codex/codex/models")).unwrap();
            assert_eq!(req.header("authorization"), Some("Bearer fresh-secret-tok"), "must refresh expired OAuth token");
            let cache = std::fs::read_to_string(dir.join("openai.json")).unwrap();
            assert!(cache.contains("cached-codex"), "cache must not be wiped on error: {cache}");
            std::fs::remove_file(dir.join("openai.json")).unwrap();
            let restored_after_clear: bool =
                eval(&h, r#"LLM:invalidate_catalog("openai"); return LLM:resolve("openai/gpt-6.1-terra") ~= nil"#).await;
            assert!(restored_after_clear, "static seed must be restored once cache is cleared");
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
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "tok-never-sent", refresh = "ref-never-sent", expires = 9999999999999, account_id = "acct-never" }
}), { mode = 384 })
local out = LLM:refresh_catalog({ name = "openai", force = true })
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
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "proxy-tok", refresh = "proxy-ref", expires = 9999999999999, account_id = "acct-proxy" }
}), { mode = 384 })
local out = LLM:refresh_catalog({ name = "openai", force = true })
assert(type(out.openai) == "number" and out.openai >= 2, tostring(out.openai))
assert(LLM:resolve("openai/gpt-6-stale") ~= nil, "stale model initially listed")
LLM:set_model("openai/gpt-6-ultra", { save = false })
local def_eff = LLM:effort()
local opts = LLM:effort_options() or {}
local found_ultra = false
for _, o in ipairs(opts) do if o == "ultra" then found_ultra = true end end
LLM:set_effort("ultra")
return def_eff, LLM:effort(), found_ultra
"#,
        )
        .await;
        assert_eq!(default_eff, "low", "default_reasoning_level=low must map to effort default");
        assert_eq!(active_eff, "ultra", "set_effort(ultra) must succeed");
        assert!(has_ultra_opt, "effort_options must include ultra");

        let stop_reason: String = eval(
            &h,
            r#"
local m = assert(LLM:resolve("openai/gpt-6-ultra"))
local msg = LLM:stream({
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
LLM:refresh_catalog({ name = "openai", force = true })
local stale_in_picker = false
for _, m in ipairs(LLM:models()) do
  if m.id == "gpt-6-stale" then stale_in_picker = true end
end
local r_stale = LLM:resolve("openai/gpt-6-stale")
local stale_present = stale_in_picker or (r_stale ~= nil and r_stale.listed == true)
local out2 = LLM:refresh_catalog({ name = "openai", force = true })
local r_ultra = LLM:resolve("openai/gpt-6-ultra")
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
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "expired-tok", refresh = "old-ref", expires = 0, account_id = "acct-proxy" }
}), { mode = 384 })
local out = LLM:refresh_catalog({ name = "openai", force = true })
return assert(tonumber(out.openai), tostring(out.openai)), LLM:resolve("openai/gpt-6-proxied") ~= nil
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
        expose(&h);
        let err_msg: String = eval(
            &h,
            &format!(
                r#"
mare.fs.write(mare.paths.auth, mare.json.encode({{ version = 1,
  ["openai-codex"] = {{ type = "oauth", access = "secret-hook-tok", refresh = "secret-hook-ref", expires = 9999999999999, account_id = "acct-hook" }}
}}), {{ mode = 384 }})
C.cordis:on("provider/request", function(w, next)
  w.url = {:?} .. "/codex/models"
  return next()
end)
local out = LLM:refresh_catalog({{ name = "openai", force = true }})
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
async fn declared_aliases_and_model_defaults_work_through_provider_declarations() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        global(&h, "T", h.service_table("tools").unwrap());

        let (sonnet, opus, haiku, custom_alias, oa_mode, adhoc_gpt_mode, custom_patch_mode, gpt_rules_ok): (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            bool,
        ) = eval(
            &h,
            r#"
LLM:register_provider({
  provider = "decl-prov",
  is_configured = function() return true end,
  aliases = { fast_decl = "alpha-1", family_decl = { family = "beta" } },
  model_defaults = {
    ["*"] = { edit_tool = "replace" },
    ["*patch*"] = { edit_tool = "apply_patch" },
  },
  models = {
    { model_id = "alpha-1", name = "Alpha 1" },
    { model_id = "alpha-patch-2", name = "Alpha Patch 2" },
    { model_id = "beta-1", name = "Beta 1" },
    { model_id = "beta-3", name = "Beta 3" },
  },
})
local s = assert(LLM:alias_target("sonnet"))
local o = assert(LLM:alias_target("opus"))
local hk = assert(LLM:alias_target("haiku"))
local ca = assert(LLM:alias_target("fast_decl")) .. "|" .. assert(LLM:alias_target("family_decl"))
local oa_m = T:edit_mode(assert(LLM:resolve("openai/gpt-6.1-terra")))
local adhoc_gpt = { id = "gpt-5.5", provider = "openai", ref = "openai/gpt-5.5" }
local adhoc_m = T:edit_mode(adhoc_gpt)
local patch_model = assert(LLM:resolve("decl-prov/alpha-patch-2"))
local custom_m = T:edit_mode(patch_model)
assert(T:edit_mode(assert(LLM:resolve("decl-prov/alpha-1"))) == "replace")
local ctx_svc = C.cordis:get("context")
local p_gpt = ctx_svc:system_prompt(adhoc_gpt)
local p_patch = ctx_svc:system_prompt(patch_model)
local rules_ok = p_gpt:find("<gpt_rules>", 1, true) ~= nil
  and p_patch:find("<gpt_rules>", 1, true) == nil
  and LLM:model_default({ id = "gpt-5", provider = "deepseek" }, "gpt_rules") == true
  and LLM:model_default(patch_model, "gpt_rules") == nil
return s, o, hk, ca, oa_m, adhoc_m, custom_m, rules_ok
"#,
        )
        .await;

        assert_eq!(sonnet, "anthropic/claude-sonnet-5-6");
        assert_eq!(opus, "anthropic/claude-opus-5-6");
        assert_eq!(haiku, "anthropic/claude-haiku-5-5");
        assert_eq!(custom_alias, "decl-prov/alpha-1|decl-prov/beta-3");
        assert_eq!(oa_mode, "apply_patch");
        assert_eq!(adhoc_gpt_mode, "apply_patch");
        assert_eq!(custom_patch_mode, "apply_patch");
        assert!(gpt_rules_ok, "gpt_rules must be scoped to GPT/Codex models, not all apply_patch models");

        h.shutdown().await;
    })
    .await
}

fn strip_lua_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_str: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = in_str {
            out.push(bytes[i] as char);
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if bytes[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            in_str = Some(bytes[i]);
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            // Check for long bracket comment --[=*[
            if i + 2 < bytes.len() && bytes[i + 2] == b'[' {
                let mut eqs = 0;
                let mut j = i + 3;
                while j < bytes.len() && bytes[j] == b'=' {
                    eqs += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'[' {
                    let close = format!("]{}]", "=".repeat(eqs));
                    if let Some(end_rel) = src[j + 1..].find(&close) {
                        i = j + 1 + end_rel + close.len();
                        out.push(' ');
                        continue;
                    }
                }
            }
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn extract_lua_strings(line: &str) -> Vec<String> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' {
            let quote = b[i];
            i += 1;
            let mut s = String::new();
            while i < b.len() && b[i] != quote {
                if b[i] == b'\\' && i + 1 < b.len() {
                    s.push(b[i + 1] as char);
                    i += 2;
                    continue;
                }
                s.push(b[i] as char);
                i += 1;
            }
            if i < b.len() && b[i] == quote {
                out.push(s);
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
}

fn extract_lua_field_list(src: &str, field: &str) -> Vec<String> {
    let stripped = strip_lua_comments(src);
    let mut out = Vec::new();
    let needle = field.to_string();
    let bytes = stripped.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(pos) = stripped[i..].find(&needle) else { break };
        let start = i + pos;
        let prev_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let mut j = start + needle.len();
        let next_ok = j >= bytes.len() || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
        if prev_ok && next_ok {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'{' {
                    let mut depth = 0usize;
                    let body_start = j + 1;
                    while j < bytes.len() {
                        match bytes[j] {
                            b'{' => depth += 1,
                            b'}' => {
                                depth -= 1;
                                if depth == 0 {
                                    out.extend(extract_lua_strings(&stripped[body_start..j]));
                                    j += 1;
                                    break;
                                }
                            }
                            b'"' | b'\'' => {
                                let q = bytes[j];
                                j += 1;
                                while j < bytes.len() && bytes[j] != q {
                                    if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                        j += 2;
                                    } else {
                                        j += 1;
                                    }
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }
        i = start + needle.len();
    }
    out
}

/// Extract top-level keys from a Lua table literal `local <table_name> = { key = ..., ["k-2"] = ... }`.
fn extract_lua_table_keys(src: &str, table_name: &str) -> Vec<String> {
    let stripped = strip_lua_comments(src);
    let bytes = stripped.as_bytes();
    let needle = table_name.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        let Some(pos) = stripped[i..].find(table_name) else {
            break;
        };
        let start = i + pos;
        let prev_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let mut j = start + needle.len();
        let next_ok = j >= bytes.len() || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
        if prev_ok && next_ok {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'{' {
                    let mut depth = 0usize;
                    while j < bytes.len() {
                        match bytes[j] {
                            b'{' => {
                                depth += 1;
                                j += 1;
                            }
                            b'}' => {
                                depth -= 1;
                                j += 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            b'"' | b'\'' => {
                                let q = bytes[j];
                                j += 1;
                                while j < bytes.len() && bytes[j] != q {
                                    if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                        j += 2;
                                    } else {
                                        j += 1;
                                    }
                                }
                                if j < bytes.len() {
                                    j += 1;
                                }
                            }
                            _ if depth == 1 => {
                                if bytes[j] == b'[' {
                                    let k_start = j + 1;
                                    while j < bytes.len() && bytes[j] != b']' {
                                        j += 1;
                                    }
                                    if j < bytes.len() {
                                        for lit in extract_lua_strings(&stripped[k_start..j]) {
                                            out.push(lit);
                                        }
                                        j += 1;
                                    }
                                } else if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
                                    let k_start = j;
                                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                                        j += 1;
                                    }
                                    let ident = &stripped[k_start..j];
                                    let mut k = j;
                                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                                        k += 1;
                                    }
                                    if k < bytes.len() && bytes[k] == b'=' && bytes.get(k + 1) != Some(&b'=') {
                                        out.push(ident.to_string());
                                    }
                                } else {
                                    j += 1;
                                }
                            }
                            _ => {
                                j += 1;
                            }
                        }
                    }
                    i = j;
                    continue;
                }
            }
        }
        i = start + needle.len();
    }
    out
}

/// Derive the banned vendor/plugin vocabulary directly from built-in plugin definitions:
/// declared `providers` + built-in `provider-*` plugin names + model-family extras (`gpt`,
/// `codex`, `gemini`), minus declared `wires` and route names (`chat`, `responses`, `anthropic`,
/// `google`).
fn derived_vendor_vocab(plugins_root: &std::path::Path) -> std::collections::BTreeSet<String> {
    let mut providers = std::collections::BTreeSet::new();
    let mut wires = std::collections::BTreeSet::new();
    let mut provider_plugins = std::collections::BTreeSet::new();
    for ent in std::fs::read_dir(plugins_root).unwrap() {
        let path = ent.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("lua") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem.starts_with("provider-") {
            provider_plugins.insert(stem.to_string());
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for p in extract_lua_field_list(&src, "providers") {
            providers.insert(p);
        }
        for p in extract_lua_table_keys(&src, "PRESETS") {
            providers.insert(p);
        }
        for w in extract_lua_field_list(&src, "wires") {
            wires.insert(w);
        }
    }
    for route in ["chat", "responses", "anthropic", "google"] {
        wires.insert(route.to_string());
    }
    let mut vocab = std::collections::BTreeSet::new();
    for p in providers {
        if !wires.contains(&p) {
            vocab.insert(p);
        }
    }
    for plug in provider_plugins {
        vocab.insert(plug);
    }
    for family in ["gpt", "codex", "gemini"] {
        vocab.insert(family.to_string());
    }
    vocab
}

fn find_vendor_branches(lua_src: &str, vocab: &std::collections::BTreeSet<String>) -> Vec<(usize, String)> {
    let stripped = strip_lua_comments(lua_src);
    let mut hits = Vec::new();
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains("@ai-sdk/") || trimmed.contains("PROTOCOL =") {
            continue;
        }
        let literals = extract_lua_strings(line);
        let matched = literals.iter().any(|lit| vocab.contains(lit) || lit == "provider-");
        if matched {
            hits.push((idx + 1, trimmed.to_string()));
        }
    }
    hits
}

/// no hardcoded vendor-name or provider-plugin literals in `llm` or `tools` outside provider
/// plugins (branches, lookups, and table/array literals alike), with a derived vocabulary and
/// an empty allowlist.
#[test]
fn no_vendor_name_branches_outside_provider_plugins() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../mare-plugin/preset/plugins");
    let vocab = derived_vendor_vocab(&root);
    assert!(
        vocab.contains("openai") && vocab.contains("deepseek") && vocab.contains("provider-openai-compat"),
        "{vocab:?}"
    );
    assert!(!vocab.contains("openai-chat") && !vocab.contains("anthropic") && !vocab.contains("google"), "{vocab:?}");

    // Self-test: synthetic vendor branches and table/array literals must be caught.
    for sample in [
        "if model.provider == \"openai\" then return \"apply_patch\" end",
        "if id:find(\"gpt\", 1, true) then return true end",
        "if plugin == \"provider-openai-compat\" then return true end",
        "local builtin = { \"deepseek\", \"kimi\", \"openrouter\" }",
        "local other = { [\"opencode-go\"] = true }",
        "local guess = \"provider-\" .. name",
        "local list = { \"provider-anthropic\", \"provider-google\" }",
    ] {
        assert!(!find_vendor_branches(sample, &vocab).is_empty(), "lint self-test failed to catch: {sample}");
    }
    assert!(
        find_vendor_branches(
            "-- model.provider == \"openai\"\nlocal x = model.edit_tool\nlocal r = { anthropic = \"anthropic\", wire = \"openai-chat\" }",
            &vocab,
        )
        .is_empty(),
        "comments, generic field reads, route names, and declared wire names must not trigger"
    );

    let mut files = vec![root.join("llm.lua"), root.join("tools.lua")];
    for dir_name in ["lua/llm", "lua/tools"] {
        let dir = root.join(dir_name);
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for ent in std::fs::read_dir(&d).unwrap() {
                let path = ent.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("lua") {
                    files.push(path);
                }
            }
        }
    }
    for ent in std::fs::read_dir(&root).unwrap() {
        let path = ent.unwrap().path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with("tools-")
            && name.ends_with(".lua")
        {
            files.push(path);
        }
    }
    files.sort();

    let allowlist: &[(&str, &str)] = &[];

    let mut seen_allowed = std::collections::HashSet::new();
    let mut unexpected = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        let src = std::fs::read_to_string(&path).unwrap();
        let hits = find_vendor_branches(&src, &vocab);
        if let Some((_, _reason)) = allowlist.iter().find(|(p, _)| *p == rel) {
            assert!(!hits.is_empty(), "stale V10 allowlist entry {rel}: no vendor branches remain");
            seen_allowed.insert(rel);
            continue;
        }
        for (line_no, snippet) in hits {
            unexpected.push(format!("{rel}:{line_no}: {snippet}"));
        }
    }
    assert!(
        unexpected.is_empty(),
        "unexpected vendor-name literals outside provider plugins:\n{}",
        unexpected.join("\n")
    );
    assert_eq!(seen_allowed.len(), allowlist.len(), "allowlist check mismatch");

    // Also scan `mare_lib.lua`, its internal parts (`mare_lib/internal/*.lua`) and
    // `mare_lib/schema_sanitize.lua`: they may inspect dialect ids and model families, but must
    // never branch on provider names (`provider == ...`, `provider_id`) or reference `provider-*`
    // plugins.
    let mut mare_lib_files = vec!["lua/mare_lib.lua".to_string(), "lua/mare_lib/schema_sanitize.lua".to_string()];
    let mut internal: Vec<String> = std::fs::read_dir(root.join("lua/mare_lib/internal"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.file_name().to_str().filter(|n| n.ends_with(".lua")).map(|n| format!("lua/mare_lib/internal/{n}"))
        })
        .collect();
    internal.sort();
    assert!(!internal.is_empty(), "mare_lib/internal/*.lua not found");
    mare_lib_files.extend(internal);
    let mut mare_lib_hits = Vec::new();
    for rel in &mare_lib_files {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        let stripped = strip_lua_comments(&src);
        for (idx, line) in stripped.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lits = extract_lua_strings(line);
            let has_plugin_lit = lits.iter().any(|lit| lit == "provider-" || lit.starts_with("provider-"));
            let has_provider_branch = trimmed.contains("provider_id")
                || (trimmed.contains("provider ==") && lits.iter().any(|lit| vocab.contains(lit)))
                || (trimmed.contains("provider ~=") && lits.iter().any(|lit| vocab.contains(lit)));
            if has_plugin_lit || has_provider_branch {
                mare_lib_hits.push(format!("{rel}:{}: {trimmed}", idx + 1));
            }
        }
    }
    assert!(
        mare_lib_hits.is_empty(),
        "mare_lib must use dialect ids (not provider names or provider-* plugins):\n{}",
        mare_lib_hits.join("\n")
    );
}

/// No built-in provider plugin (`provider-*.lua` and its `lua/provider-*/*.lua` modules) may
/// name another provider plugin's declared providers (excluding declared wires and route names).
#[test]
fn provider_plugins_name_no_other_plugins_providers() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../mare-plugin/preset/plugins");
    let mut wires_and_routes: std::collections::BTreeSet<String> =
        ["chat", "responses", "anthropic", "google"].into_iter().map(String::from).collect();
    let mut plugin_owners: Vec<(String, std::collections::BTreeSet<String>)> = Vec::new();
    let mut all_providers = std::collections::BTreeSet::new();

    for ent in std::fs::read_dir(&root).unwrap() {
        let path = ent.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("lua") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        if !stem.starts_with("provider-") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for w in extract_lua_field_list(&src, "wires") {
            wires_and_routes.insert(w);
        }
        let mut owned: std::collections::BTreeSet<String> =
            extract_lua_field_list(&src, "providers").into_iter().collect();
        // Also collect preset keys if the plugin derives `providers` from top-level `PRESETS`.
        for p in extract_lua_table_keys(&src, "PRESETS") {
            owned.insert(p);
        }
        if let Some(stem_short) = stem.strip_prefix("provider-")
            && owned.is_empty()
        {
            owned.insert(stem_short.to_string());
        }
        for p in &owned {
            all_providers.insert(p.clone());
        }
        plugin_owners.push((stem, owned));
    }
    plugin_owners.sort_by(|a, b| a.0.cmp(&b.0));

    let mut violations = Vec::new();
    for (plugin, owned) in &plugin_owners {
        let mut forbidden = std::collections::BTreeSet::new();
        for p in &all_providers {
            if !owned.contains(p) && !wires_and_routes.contains(p) {
                forbidden.insert(p.clone());
            }
        }
        let mut files = vec![root.join(format!("{plugin}.lua"))];
        let sub = root.join("lua").join(plugin);
        if sub.is_dir() {
            let mut stack = vec![sub];
            while let Some(d) = stack.pop() {
                for ent in std::fs::read_dir(&d).unwrap() {
                    let path = ent.unwrap().path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if path.extension().and_then(|e| e.to_str()) == Some("lua") {
                        files.push(path);
                    }
                }
            }
        }
        files.sort();
        for path in files {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            let src = std::fs::read_to_string(&path).unwrap();
            let stripped = strip_lua_comments(&src);
            for (idx, line) in stripped.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let lits = extract_lua_strings(line);
                if let Some(bad) = lits.iter().find(|lit| forbidden.contains(lit.as_str())) {
                    violations.push(format!("{rel}:{}: references foreign provider `{bad}`: {trimmed}", idx + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "provider plugins must not name other plugins' providers:\n{}",
        violations.join("\n")
    );
}

/// Providers declare `catalog()` instead of custom HTTP list_models loops; `llm` executes
/// one shared `MareHttp` GET with `same-origin` redirect protection and `provider/request`, and
/// effective config changes invalidate cached in-memory catalog entries.
#[tokio::test]
async fn declarative_provider_catalog_uses_shared_fetch_and_invalidates_on_config_change() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/decl-a/models", vec![Resp::status(200, r#"{"data":[{"id":"decl-model-a","name":"Decl A"}]}"#)]);
        server.route("/decl-b/models", vec![Resp::status(200, r#"{"data":[{"id":"decl-model-b","name":"Decl B"}]}"#)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "catalog_refresh_ms": 86400000 }
                }
            }),
        )
        .await;
        expose(&h);
        let base = server.base.clone();
        let (builtins_use_catalog, has_a, req_hook_saw_a, has_b_after_cfg, a_gone_after_cfg): (
            bool,
            bool,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            &format!(
                r#"
local builtins_use_catalog = true
for _, pname in ipairs({{ "openai", "anthropic", "google", "opencode-go", "deepseek" }}) do
  local p = assert(LLM:provider(pname))
  if type(p.catalog) ~= "function" then
    builtins_use_catalog = false
  end
end

local hook_urls = {{}}
C.cordis:on("provider/request", function(w, next)
  hook_urls[#hook_urls + 1] = w.url
  return next(w)
end)

local base = "{base}/decl-a"
local cred = "k-decl"
LLM:register_provider({{
  provider = "decl-prov",
  route = "chat",
  stream = function() error("unused") end,
  is_configured = function() return true end,
  catalog_target = function() return {{ url = base .. "/models" }} end,
  catalog_scope = function() return "decl:" .. mare.crypto.sha256(cred) end,
  catalog = function(for_fetch)
    return {{
      label = "decl-prov GET /models",
      url = base .. "/models",
      auth = "bearer",
      key = for_fetch and cred or nil,
      decode = function(raw)
        local items = require("mare_lib").decode_models_envelope(raw, "data", "id", "decl-prov GET /models")
        local out = {{}}
        for _, m in ipairs(items) do out[#out + 1] = {{ id = m.id, name = m.name }} end
        return out
      end,
    }}
  end,
}})

LLM:refresh_catalog({{ name = "decl-prov", force = true }})
local ma = LLM:resolve("decl-prov/decl-model-a")
local has_a = ma ~= nil and ma.listed == true
local saw_a = (#hook_urls == 1 and hook_urls[1] == "{base}/decl-a/models")

base = "{base}/decl-b"
LLM:refresh_catalog({{ name = "decl-prov" }})
local mb = LLM:resolve("decl-prov/decl-model-b")
local ma_after = LLM:resolve("decl-prov/decl-model-a")
local has_b = mb ~= nil and mb.listed == true
local a_gone = (ma_after == nil or ma_after.listed ~= true)
return builtins_use_catalog, has_a, saw_a, has_b, a_gone
"#
            ),
        )
        .await;
        assert!(builtins_use_catalog, "all built-in providers must declare provider.catalog()");
        assert!(has_a && req_hook_saw_a, "declarative catalog() must fetch through shared provider/request pipeline");
        assert!(
            has_b_after_cfg && a_gone_after_cfg,
            "effective catalog target change must invalidate memory cache and fetch new URL"
        );
        h.shutdown().await;
    })
    .await
}

/// Live `GET /models` is authoritative over static preset seeds (which act as offline fallback):
/// - HTTP failure keeps static seeds visible.
/// - Non-empty live `/models` shows only live models (merging static metadata for matching IDs,
///   pruning omitted static seeds unless pinned by user overrides).
/// - When live `/models` omits `default_model`, `LLM:current()` picks a live model rather than
///   synthesizing the omitted static default.
/// - Logout restores offline static seeds.
#[tokio::test]
async fn live_models_endpoint_is_authoritative_over_static_seeds_with_offline_fallback() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "");
        env.set_var("ANTHROPIC_API_KEY", "");
        env.set_var("GEMINI_API_KEY", "");
        env.set_var("GOOGLE_API_KEY", "");
        env.set_var("OPENCODE_API_KEY", "");
        env.set_var("MOONSHOT_API_KEY", "");
        env.set_var("KIMI_API_KEY", "");
        env.set_var("OPENROUTER_API_KEY", "");
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![
                Resp::status(500, r#"{"error":"offline"}"#),
                Resp::status(200, r#"{"object":"list","data":[{"id":"deepseek-flash"},{"id":"deepseek-v5-live"}]}"#),
                Resp::status(200, r#"{"object":"list","data":[]}"#),
                Resp::status(200, r#"{"object":"list","data":[{"id":"deepseek-v5-only"},{"id":"deepseek-a-second"}]}"#),
            ],
        );
        server.route("/myproxy/models", vec![Resp::status(200, r#"{"object":"list","data":[{"id":"server-only"}]}"#)]);
        let h = env
            .host()
            .no_session()
            .config(json!({
                "model": "",
                "providers": {
                    "deepseek": {
                        "base_url": format!("{}/compat", server.base),
                    },
                    "myproxy": {
                        "base_url": format!("{}/myproxy", server.base),
                        "api_key": "sk-myproxy-1",
                        "models": [{
                            "model_id": "custom-pinned",
                            "name": "Custom Pinned",
                            "context_window": 64000,
                            "max_output": 8192,
                            "reasoning": true,
                            "efforts": ["low", "high"],
                            "cost": { "input": 1, "output": 2 }
                        }]
                    }
                },
                "plugins": {
                    "provider-faux": { "enabled": false },
                    "llm": { "catalog_refresh_ms": 0 }
                }
            }))
            .build()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());

        let out_json: String = eval(
            &h,
            r#"
            local function ids_of(prov)
                local ids = {}
                for _, m in ipairs(LLM:models()) do
                    if m.provider == prov then ids[#ids + 1] = m.id end
                end
                table.sort(ids)
                return ids
            end

            -- 1. Offline / HTTP 500: built-in seeds remain as offline fallback.
            mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
                deepseek = { type = "api_key", key = "sk-ds-test-1" }
            }), { mode = 384 })
            LLM:refresh_catalog({ name = "deepseek", force = true })
            local offline_ids = ids_of("deepseek")

            -- 2. Live GET /models succeeds: live list is authoritative; omitted built-in seeds are
            -- pruned while matching static entries retain curated metadata.
            LLM:refresh_catalog({ name = "deepseek", force = true })
            local live_ids = ids_of("deepseek")
            local flash = assert(LLM:resolve("deepseek/deepseek-flash"))

            -- 3. Empty 200 GET /models restores built-in seeds as offline fallback.
            LLM:refresh_catalog({ name = "deepseek", force = true })
            local empty_ids = ids_of("deepseek")

            -- 4. Live GET /models omits static default_model: LLM:current() picks a live model.
            mare.config.model = nil
            LLM:refresh_catalog({ name = "deepseek", force = true })
            local only_ids = ids_of("deepseek")
            local cur = LLM:current()

            -- 5. Logout clears live entries and restores built-in seeds as offline fallback.
            LLM:logout("deepseek")
            local after_logout_ids = ids_of("deepseek")

            -- 6. User-declared `providers.<name>.models` entries are NEVER pruned by live /models.
            LLM:refresh_catalog({ name = "myproxy", force = true })
            local proxy_ids = ids_of("myproxy")
            local pinned = assert(LLM:resolve("myproxy/custom-pinned"))

            return mare.json.encode({
                offline_ids = offline_ids,
                live_ids = live_ids,
                empty_ids = empty_ids,
                flash_name = flash.name,
                flash_ctx = flash.context_window,
                only_ids = only_ids,
                current_ref = cur and cur.ref or nil,
                after_logout_ids = after_logout_ids,
                proxy_ids = proxy_ids,
                pinned_ctx = pinned.context_window,
                pinned_out = pinned.max_output,
                pinned_efforts = pinned.efforts,
                pinned_cost = pinned.cost,
            })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(
            v["offline_ids"],
            json!(["deepseek-flash", "deepseek-v4-pro"]),
            "offline refresh must keep built-in seeds: {v}"
        );
        assert_eq!(
            v["live_ids"],
            json!(["deepseek-flash", "deepseek-v5-live"]),
            "live GET /models must prune omitted built-in seeds: {v}"
        );
        assert_eq!(
            v["empty_ids"],
            json!(["deepseek-flash", "deepseek-v4-pro"]),
            "empty 200 GET /models must restore built-in seeds as fallback: {v}"
        );
        assert_eq!(
            v["flash_name"], "DeepSeek V4.1 Flash 1214",
            "curated static + bundled models.dev metadata must merge: {v}"
        );
        assert_eq!(v["flash_ctx"], 1_048_576, "{v}");
        assert_eq!(v["only_ids"], json!(["deepseek-a-second", "deepseek-v5-only"]), "{v}");
        assert_eq!(
            v["current_ref"], "deepseek/deepseek-v5-only",
            "LLM:current() auto-default must fall back to the first live-listed model when static default_model was pruned: {v}"
        );
        assert_eq!(
            v["after_logout_ids"],
            json!(["deepseek-flash", "deepseek-v4-pro"]),
            "logout must restore built-in seeds as offline fallback: {v}"
        );
        assert_eq!(
            v["proxy_ids"],
            json!(["custom-pinned", "server-only"]),
            "user providers.<name>.models must not be pruned by live GET /models: {v}"
        );
        assert_eq!(v["pinned_ctx"], 64_000, "{v}");
        assert_eq!(v["pinned_out"], 8192, "{v}");
        assert_eq!(v["pinned_efforts"], json!(["low", "high"]), "{v}");
        assert_eq!(v["pinned_cost"], json!({ "input": 1, "output": 2 }), "{v}");

        h.shutdown().await;
    })
    .await;
}

/// P3: generic Kimi `/models` listing parser
/// parses both flat (`supports_dynamic_tools`, `supports_thinking_type`, `think_efforts`) and
/// nested (`tools.dynamic_load`, `reasoning.type`, `reasoning.effort`, `modalities.input`) forms
/// and tolerates malformed field types without failing.
#[tokio::test]
async fn fetch_kimi_code_facts_parses_dynamic_tools_efforts_and_modalities() {
    local(async {
        let fixture_body = fixture("kimi-code-cn-models-2026-10-31.json");
        let nested_body = r#"{"data":[
            {"id":"nested","reasoning":{"type":"only","effort":{"valid":["off","low","high"],"default":"low"}},"tools":{"dynamic_load":true},"modalities":{"input":["text","image"]}},
            {"id":"both","supports_thinking_type":"both","supports_dynamic_tools":false,"reasoning":{"type":"both"},"tools":{"dynamic_load":false}},
            {"id":"odd","supports_thinking_type":7,"supports_dynamic_tools":"yes","think_efforts":"max","reasoning":"only","tools":[1]},
            {"id":"glm-5","context_length":200000}
        ]}"#;

        let mut env = TestEnv::new().await;
        env.set_var("KIMI_API_KEY", "test-kimi-code");
        let server = MockServer::start().await;
        server.route(
            "/kimi-code/models",
            vec![Resp::status(200, fixture_body), Resp::status(200, nested_body)],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "kimi-code": { "base_url": format!("{}/kimi-code", server.base) }
                },
                "plugins": { "llm": { "catalog_refresh_ms": 0 } }
            }),
        )
        .await;

        // 1. Real 2026-10-31 Kimi Code CN /models fixture (6 models).
        let snap1: String = eval(
            &h,
            r#"
            LLM:refresh_catalog({ name = "kimi-code", force = true })
            local out = {}
            -- one by one: models.dev's deprecated status hides k3 and k3-256k from LLM:models()
            for _, id in ipairs({ "kimi-for-coding", "kimi-for-coding-highspeed", "k3", "k3-256k", "k3.1-pro", "k3.1-pro-highspeed" }) do
              local m = LLM:resolve("kimi-code/" .. id)
              if m then
                out[m.id] = {
                  name = m.name,
                  context_window = m.context_window,
                  reasoning = m.reasoning == true,
                  tool_update = m.tool_update or mare.json.null,
                  efforts = m.efforts and mare.json.array(m.efforts) or mare.json.null,
                  default_effort = m.default_effort or mare.json.null,
                  images = m.images == true,
                }
              end
            end
            return mare.json.encode(out)
            "#,
        )
        .await;
        let m1: Value = serde_json::from_str(&snap1).unwrap();
        assert_eq!(m1.as_object().unwrap().len(), 6, "all 6 Kimi Code fixture models must load: {m1}");
        for (id, want_dyn, want_def, want_ctx) in [
            ("kimi-for-coding", Some("addition_only"), Some("max"), 1_048_576),
            ("kimi-for-coding-highspeed", None, None, 262_144),
            ("k3", Some("addition_only"), Some("high"), 1_048_576),
            ("k3-256k", Some("addition_only"), Some("high"), 262_144),
            ("k3.1-pro", Some("addition_only"), Some("high"), 1_048_576),
            ("k3.1-pro-highspeed", Some("addition_only"), Some("high"), 1_048_576),
        ] {
            let row = &m1[id];
            assert_eq!(row["reasoning"], true, "{id}: {row}");
            assert_eq!(row["context_window"], want_ctx, "{id}: {row}");
            assert_eq!(row["images"], true, "{id}: {row}");
            assert_eq!(row["tool_update"].as_str(), want_dyn, "{id}: {row}");
            assert_eq!(row["default_effort"].as_str(), want_def, "{id}: {row}");
            if want_def.is_some() {
                assert_eq!(row["efforts"], json!(["low", "high", "max"]), "{id}: {row}");
            } else {
                assert!(row["efforts"].is_null(), "{id} has no think_efforts: {row}");
            }
        }

        // 2. Nested / both / malformed-odd / plain glm-5 fixture.
        let snap2: String = eval(
            &h,
            r#"
            LLM:refresh_catalog({ name = "kimi-code", force = true })
            local out = {}
            for _, m in ipairs(LLM:models()) do
              if m.provider == "kimi-code" then
                out[m.id] = {
                  context_window = m.context_window,
                  reasoning = m.reasoning == true,
                  tool_update = m.tool_update or mare.json.null,
                  efforts = m.efforts and mare.json.array(m.efforts) or mare.json.null,
                  default_effort = m.default_effort or mare.json.null,
                  images = m.images == true,
                }
              end
            end
            return mare.json.encode(out)
            "#,
        )
        .await;
        let m2: Value = serde_json::from_str(&snap2).unwrap();
        assert_eq!(m2["nested"]["tool_update"], "addition_only", "{m2}");
        assert_eq!(m2["nested"]["default_effort"], "low", "{m2}");
        assert_eq!(
            m2["nested"]["efforts"],
            json!(["low", "high"]),
            "reasoning.type=only must strip 'off' from efforts: {m2}"
        );
        assert_eq!(m2["nested"]["images"], true, "{m2}");
        assert_eq!(m2["both"]["tool_update"], Value::Null, "{m2}");
        assert_eq!(m2["both"]["reasoning"], true, "{m2}");
        assert_eq!(m2["odd"]["tool_update"], Value::Null, "malformed types must be ignored: {m2}");
        assert_eq!(m2["odd"]["default_effort"], Value::Null, "malformed types must be ignored: {m2}");
        assert_eq!(m2["glm-5"]["context_window"], 200_000, "{m2}");
        assert_eq!(m2["glm-5"]["tool_update"], Value::Null, "{m2}");
        h.shutdown().await;
    })
    .await;
}

/// F3 + P1 + P2: bundled trimmed `models.dev` snapshot hydrates slim seeds offline (preferring
/// `limit.input` over `limit.context` when `<= limit.context` and ignoring windows `< 2048`),
/// user disk `models.dev.json` takes precedence when valid, and corrupt disk cache falls back
/// cleanly to the bundled snapshot.
#[tokio::test]
async fn bundled_models_dev_snapshot_hydrates_seeds_prefers_limit_input_and_respects_disk_cache() {
    local(async {
        let server = MockServer::start().await;

        // 1. Offline bundled snapshot hydrates slim seeds (`gpt-6.2-sol` gets 922000 from limit.input).
        let mut env1 = TestEnv::new().await;
        let h1 = provider_host(&mut env1, &server, json!({})).await;
        let (sol_ctx, sol_out, sol_name, sol_src_ctx, terra_ctx, terra_src_ctx): (
            i64,
            i64,
            String,
            String,
            i64,
            String,
        ) = eval(
            &h1,
            r#"
            local sol = assert(LLM:resolve("openai/gpt-6.2-sol"))
            local sol_src = assert(LLM:model_sources("openai/gpt-6.2-sol"))
            local terra = assert(LLM:resolve("openai/gpt-6.1-terra"))
            local terra_src = assert(LLM:model_sources("openai/gpt-6.1-terra"))
            return sol.context_window, sol.max_output, sol.name, tostring(sol_src.context_window),
              terra.context_window, tostring(terra_src.context_window)
            "#,
        )
        .await;
        assert_eq!(sol_ctx, 922_000, "P1: gpt-6.2-sol must prefer limit.input (922000) over limit.context (1050000)");
        assert_eq!(sol_out, 128_000);
        assert_eq!(sol_name, "GPT-6.2 Sol");
        assert_eq!(sol_src_ctx, "models_dev");
        assert_eq!(terra_ctx, 922_000, "a seed without a window takes the snapshot's limit.input");
        assert_eq!(terra_src_ctx, "models_dev");
        h1.shutdown().await;
        drop(env1);

        // 2. Valid disk models.dev.json overrides bundled snapshot; sub-2048 limit.input is ignored.
        let mut env2 = TestEnv::new().await;
        let cache_dir = env2.home.path().join("state/models-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(
            cache_dir.join("models.dev.json"),
            json!({
                "fetched_at": 9999999999_i64,
                "providers": {
                    "openai": {
                        "gpt-6.2-sol": {
                            "name": "Disk Override Sol",
                            "reasoning": true,
                            "limit": { "context": 600000, "input": 550000, "output": 64000 }
                        },
                        "gpt-6.2-astra": {
                            "name": "Disk Tiny Input Astra",
                            "reasoning": true,
                            "limit": { "context": 400000, "input": 512, "output": 32000 }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let h2 = provider_host(&mut env2, &server, json!({})).await;
        let (disk_sol_name, disk_sol_ctx, disk_astra_ctx): (String, i64, i64) = eval(
            &h2,
            r#"
            -- Trigger lazy disk hydration (apply() never reads models-cache/models.dev.json).
            LLM:prepare_request({ model = assert(LLM:resolve("openai/gpt-6.2-sol")) })
            local sol = assert(LLM:resolve("openai/gpt-6.2-sol"))
            local astra = assert(LLM:resolve("openai/gpt-6.2-astra"))
            return sol.name, sol.context_window, astra.context_window
            "#,
        )
        .await;
        assert_eq!(disk_sol_name, "Disk Override Sol");
        assert_eq!(disk_sol_ctx, 550_000, "disk models.dev.json must override bundled snapshot and prefer limit.input");
        assert_eq!(disk_astra_ctx, 400_000, "sub-2048 limit.input must be ignored and fall back to limit.context");
        h2.shutdown().await;
        drop(env2);

        // 3. Corrupt disk models.dev.json falls back cleanly to the bundled snapshot.
        let mut env3 = TestEnv::new().await;
        let cache_dir3 = env3.home.path().join("state/models-cache");
        std::fs::create_dir_all(&cache_dir3).unwrap();
        std::fs::write(cache_dir3.join("models.dev.json"), "{corrupt json").unwrap();
        let h3 = provider_host(&mut env3, &server, json!({})).await;
        let (fb_name, fb_ctx): (String, i64) =
            eval(&h3, r#"local sol = assert(LLM:resolve("openai/gpt-6.2-sol")); return sol.name, sol.context_window"#)
                .await;
        assert_eq!(fb_name, "GPT-6.2 Sol");
        assert_eq!(fb_ctx, 922_000, "corrupt disk models.dev.json must fall back to bundled snapshot");

        // 4. Generic read_resource API reads built-in .gz assets, rejects path traversal, and returns nil when missing.
        let (has_mdev, missing_nil, trav_ok, no_legacy): (bool, bool, bool, bool) = eval(
            &h3,
            r#"
            local raw = mare.plugins.read_resource("models_dev.json.gz")
            local dec = type(raw) == "string" and mare.json.decode(raw) or nil
            local missing = mare.plugins.read_resource("no-such-asset.json")
            local ok_trav = pcall(mare.plugins.read_resource, "../NEWS.md")
            return type(dec) == "table" and type(dec.providers) == "table",
                missing == nil,
                ok_trav,
                mare.plugins.bundled_models_dev == nil
            "#,
        )
        .await;
        assert!(has_mdev, "mare.plugins.read_resource must read built-in models_dev.json.gz");
        assert!(missing_nil, "mare.plugins.read_resource must return nil for unknown resource");
        assert!(!trav_ok, "mare.plugins.read_resource must reject path traversal");
        assert!(no_legacy, "dedicated mare.plugins.bundled_models_dev binding must be removed");
        h3.shutdown().await;
    })
    .await;
}

/// Issue #86: models.dev `reasoning_options` -> `efforts` (with verified toggle-off scoped strictly
/// to declaring providers and family-kin inheritance), provider-local normalised metadata lookup
/// (metadata only, never model resolution), missing-provider refetch + failure backoff, and hidden
/// signals (`status=deprecated`, `type!=chat`, `tool_call=false`).
#[tokio::test]
async fn models_dev_reasoning_options_normalised_lookup_hidden_signals_and_missing_refetch() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;

        // Dated models.dev-style fixture exercising every rule:
        // - verified-toggle provider (`deepseek`) vs non-verified provider (`other-prov`)
        // - `none` -> `off` mapping
        // - family-kin inheritance (new model without reasoning_options borrows from newest kin <= release_date;
        //   budgeted model does not borrow; newer kin after release_date is ignored)
        // - normalised lookup: exact, bare after `/`, same-model key (dots/p/date suffix)
        // - a provider absent from models.dev gets only its defaults (no cross-provider borrowing)
        // - hidden signals: deprecated, non-chat type, tool_call=false (overridable by live listing hidden=false)
        let mdev_payload = json!({
            "deepseek": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "ds-toggled": {
                        "name": "DeepSeek Toggled",
                        "family": "ds-fam",
                        "release_date": "2026-09-01",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "toggle" },
                            { "type": "effort", "values": ["low", "high", "max"] }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "ds-new-kin": {
                        "name": "DeepSeek New Kin",
                        "family": "ds-fam",
                        "release_date": "2026-10-15",
                        "reasoning": true,
                        "limit": { "context": 256000, "output": 32768 }
                    },
                    "ds-future-kin": {
                        "name": "DeepSeek Future Kin",
                        "family": "ds-fam",
                        "release_date": "2026-11-30",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["minimal", "xhigh"] }
                        ],
                        "limit": { "context": 256000, "output": 32768 }
                    },
                    "ds-budgeted": {
                        "name": "DeepSeek Budgeted",
                        "family": "ds-fam",
                        "release_date": "2026-10-20",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "budget_tokens", "min": 1024, "max": 32768 }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "ds-none-mapped": {
                        "name": "DeepSeek None Mapped",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["none", "low", "high", "null"] }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "ds-live-wins": {
                        "name": "DeepSeek Live Wins",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "high", "max"] }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "deepseek-v4.1": {
                        "name": "DeepSeek V4.1 Canonical",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "high"] }
                        ],
                        "limit": { "context": 262144, "output": 32768 },
                        "modalities": { "input": ["text", "image"] }
                    },
                    "ds-deprecated": {
                        "name": "Old Model",
                        "status": "deprecated",
                        "type": "chat",
                        "tool_call": true,
                        "limit": { "context": 64000, "output": 8192 }
                    },
                    "ds-embed": {
                        "name": "Embed Model",
                        "type": "embedding",
                        "limit": { "context": 32000, "output": 4096 }
                    },
                    "ds-no-tools": {
                        "name": "No Tool Model",
                        "type": "chat",
                        "tool_call": false,
                        "limit": { "context": 64000, "output": 8192 }
                    },
                    "shared-unknown-model": {
                        "name": "Shared Majority",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "toggle" },
                            { "type": "effort", "values": ["low", "high"] }
                        ],
                        "limit": { "context": 200000, "output": 32000 },
                        "modalities": { "input": ["text", "image"] }
                    }
                }
            },
            "other-prov": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "other-toggled": {
                        "name": "Other Toggled",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "toggle" },
                            { "type": "effort", "values": ["low", "high", "max"] }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "other-live-wins": {
                        "name": "Other Live Wins",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "high", "max"] }
                        ],
                        "limit": { "context": 128000, "output": 16384 }
                    },
                    "shared-unknown-model": {
                        "name": "Shared Majority",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "high"] }
                        ],
                        "limit": { "context": 200000, "output": 32000 },
                        "modalities": { "input": ["text", "image"] }
                    }
                }
            },
            "third-prov": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "kept-visible": {
                        "name": "Kept Visible",
                        "status": "deprecated",
                        "limit": { "context": 64000, "output": 8192 }
                    },
                    "vendor/shared-unknown-model": {
                        "name": "Minority Name",
                        "reasoning": false,
                        "limit": { "context": 64000, "output": 8192 },
                        "modalities": { "input": ["text"] }
                    }
                }
            },
            "google": {
                "npm": "@ai-sdk/google",
                "models": {
                    "gemini-flash-latest": {
                        "name": "Gemini Flash Latest (Google)",
                        "limit": { "context": 1048576, "output": 65536 }
                    }
                }
            },
            "openrouter": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "gemini-flash-latest": {
                        "name": "Gemini Flash Latest (OpenRouter)",
                        "limit": { "context": 1048576, "output": 943718 }
                    }
                }
            },
            "late-prov": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "late-one": {
                        "name": "Late Provider Model",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "medium", "high"] }
                        ],
                        "limit": { "context": 300000, "output": 32768 }
                    },
                    "late-visible": {
                        "name": "Late Deprecated Overridden",
                        "status": "deprecated",
                        "limit": { "context": 128000, "output": 16384 }
                    }
                }
            }
        });

        server.route(
            "/models-dev.json",
            vec![
                Resp::status(200, mdev_payload.to_string()),
                Resp::status(500, r#"{"error":"temporary failure"}"#),
                Resp::status(200, mdev_payload.to_string()),
            ],
        );
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                json!({
                    "data": [
                        { "id": "ds-toggled" },
                        { "id": "ds-new-kin" },
                        { "id": "ds-budgeted" },
                        { "id": "ds-none-mapped" },
                        { "id": "ds-live-wins", "think_efforts": { "valid_efforts": ["medium"] } },
                        { "id": "gateway/ds-none-mapped" },
                        { "id": "deepseek-v4p1-260910" },
                        { "id": "ds-deprecated" },
                        { "id": "ds-embed" },
                        { "id": "ds-no-tools" }
                    ]
                })
                .to_string(),
            )],
        );
        server.route(
            "/other/models",
            vec![Resp::status(
                200,
                json!({
                    "data": [
                        { "id": "other-toggled" },
                        { "id": "other-live-wins", "think_efforts": { "valid_efforts": ["medium"] } }
                    ]
                })
                .to_string(),
            )],
        );
        server.route(
            "/relay/models",
            vec![Resp::status(
                200,
                json!({
                    "data": [
                        { "id": "org/shared-unknown-model-20260801" },
                        { "id": "gemini-flash-latest" }
                    ]
                })
                .to_string(),
            )],
        );
        server.route(
            "/late/models",
            vec![
                Resp::status(200, json!({ "data": [{ "id": "late-one" }] }).to_string()),
                Resp::status(200, json!({ "data": [{ "id": "late-one" }] }).to_string()),
                Resp::status(200, json!({ "data": [{ "id": "late-one" }] }).to_string()),
            ],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "other-prov": {
                        "wire": "openai-chat",
                        "base_url": format!("{}/other", server.base),
                        "api_key": "sk-other",
                        "models_dev": "other-prov"
                    },
                    "third-prov": {
                        "wire": "openai-chat",
                        "base_url": format!("{}/other", server.base),
                        "api_key": "sk-third",
                        "models_dev": "third-prov",
                        "list_models": false,
                        "models": [{ "model_id": "kept-visible", "hidden": false }]
                    },
                    "relay-prov": {
                        "wire": "openai-chat",
                        "base_url": format!("{}/relay", server.base),
                        "api_key": "sk-relay",
                        "models_dev": "absent-from-mdev"
                    }
                },
                "plugins": {
                    "llm": {
                        "catalog_refresh_ms": 86400000,
                        "models_dev_url": format!("{}/models-dev.json", server.base)
                    }
                }
            }),
        )
        .await;

        let out_json: String = eval(
            &h,
            r#"
            local function info(ref)
              local m = LLM:resolve(ref)
              local s = m and LLM:model_sources(ref) or nil
              return {
                found = m ~= nil,
                name = m and m.name or nil,
                ctx = m and m.context_window or nil,
                out = m and m.max_output or nil,
                reasoning = m and m.reasoning or nil,
                efforts = m and m.efforts and mare.json.array(m.efforts) or nil,
                hidden = m and m.hidden == true or false,
                images = m and m.images == true or false,
                src_efforts = s and s.efforts or nil,
                src_hidden = s and s.hidden or nil,
              }
            end

            -- 0. Offline bundled-snapshot check (before any live /models refresh): exact IDs resolve,
            -- while misspelled/normalised variants (`gpt-5_2`, `gpt-5-2`) must stay unresolved.
            local offline_exact = info("openai/gpt-5.2")
            local offline_typo_us = info("openai/gpt-5_2")
            local offline_typo_dash = info("openai/gpt-5-2")

            -- 1. Refresh deepseek, other-prov, relay-prov (triggers initial models.dev fetch).
            LLM:refresh_catalog({ name = "deepseek", force = true })
            LLM:refresh_catalog({ name = "other-prov" })
            LLM:refresh_catalog({ name = "relay-prov" })

            -- Verify that metadata normalisation NEVER turns an unlisted alias into a resolved catalog model.
            local unlisted_alias = info("deepseek/deepseek-v4.1")

            -- Verify a seed that sets hidden = false stays visible although models.dev marks it deprecated.
            local kept_visible = info("third-prov/kept-visible")

            -- Verify backoff math (2m -> 4m -> 8m -> 16m -> 32m -> 60m -> 60m) and that an unknown
            -- provider gets no cross-provider metadata while provider-local lookup still works.
            local mdev = require("llm.mdev")
            local seq = {}
            local cur = 0
            for i = 1, 7 do
              cur = mdev.next_retry_ms(cur)
              seq[i] = cur
            end
            local vote_md = {
              providers = {
                prov_a = {
                  ["ns1/vote-model"] = { name = "Alias A", reasoning = true, limit = { context = 128000, output = 16384 } },
                  ["ns2/vote-model"] = { name = "Alias A", reasoning = true, limit = { context = 128000, output = 16384 } },
                  ["ns3/vote-model"] = { name = "Alias A", reasoning = true, limit = { context = 128000, output = 16384 } },
                  ["ns1/conflict-model"] = { limit = { context = 128000, output = 16384 } },
                  ["ns2/conflict-model"] = { limit = { context = 64000, output = 16384 } },
                },
                prov_b = {
                  ["vote-model"] = { name = "Consensus B", reasoning = false, limit = { context = 32000, output = 8192 } },
                  ["conflict-model"] = { limit = { context = 32000, output = 4096 } },
                },
                prov_c = {
                  ["vote-model"] = { name = "Consensus B", reasoning = false, limit = { context = 32000, output = 8192 } },
                },
              },
            }
            local vote_entry = mdev.lookup(vote_md, "absent", "vote-model")
            local conflict_entry = mdev.lookup(vote_md, "absent", "conflict-model")
            local local_entry = mdev.lookup(vote_md, "prov_a", "ns2/vote-model")

            return mare.json.encode({
              ds_toggled = info("deepseek/ds-toggled"),
              ds_new_kin = info("deepseek/ds-new-kin"),
              ds_budgeted = info("deepseek/ds-budgeted"),
              ds_none_mapped = info("deepseek/ds-none-mapped"),
              other_live_wins = info("other-prov/other-live-wins"),
              ds_bare_slash = info("deepseek/gateway/ds-none-mapped"),
              ds_same_model = info("deepseek/deepseek-v4p1-260910"),
              ds_deprecated = info("deepseek/ds-deprecated"),
              ds_embed = info("deepseek/ds-embed"),
              ds_no_tools = info("deepseek/ds-no-tools"),
              other_toggled = info("other-prov/other-toggled"),
              relay_unknown = info("relay-prov/org/shared-unknown-model-20260801"),
              relay_gemini = info("relay-prov/gemini-flash-latest"),
              unlisted_alias = unlisted_alias,
              offline_exact = offline_exact,
              offline_typo_us = offline_typo_us,
              offline_typo_dash = offline_typo_dash,
              kept_visible = kept_visible,
              backoff_seq = mare.json.array(seq),
              vote_found = vote_entry ~= nil,
              conflict_found = conflict_entry ~= nil,
              local_ctx = local_entry and local_entry.limit and local_entry.limit.context or nil,
            })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&out_json).unwrap();

        // Part 1: reasoning_options -> efforts, verified toggle-off scoped to declaring provider, family kin.
        assert_eq!(
            v["ds_toggled"]["efforts"],
            json!(["off", "low", "high", "max"]),
            "verified toggle-off provider (deepseek) must prepend 'off': {v}"
        );
        assert_eq!(v["ds_toggled"]["src_efforts"], "models_dev");
        assert_eq!(
            v["other_toggled"]["efforts"],
            json!(["low", "high", "max"]),
            "unverified provider must NOT prepend 'off' from toggle: {v}"
        );
        assert_eq!(
            v["ds_new_kin"]["efforts"],
            json!(["off", "low", "high", "max"]),
            "new same-family model must borrow from newest kin released on or before its release_date (ignoring future kin): {v}"
        );
        assert!(
            v["ds_budgeted"]["efforts"].is_null(),
            "budgeted model must not borrow family effort levels: {v}"
        );
        assert_eq!(
            v["ds_none_mapped"]["efforts"],
            json!(["off", "low", "high"]),
            "'none' must map to 'off' and 'null' must be filtered: {v}"
        );
        assert_eq!(
            v["other_live_wins"]["efforts"],
            json!(["medium"]),
            "live listing efforts must still win over models.dev reasoning_options: {v}"
        );
        assert_eq!(v["other_live_wins"]["src_efforts"], "server");

        // Part 2: provider-local normalised metadata lookup (bare after '/', same-model key).
        assert_eq!(v["ds_bare_slash"]["efforts"], json!(["off", "low", "high"]));
        assert_eq!(v["ds_same_model"]["name"], "DeepSeek V4.1 Canonical");
        assert_eq!(v["ds_same_model"]["ctx"], 262_144);
        assert_eq!(v["ds_same_model"]["efforts"], json!(["low", "high"]));
        assert_eq!(v["ds_same_model"]["images"], true);
        assert_eq!(
            v["relay_unknown"]["name"], "org/shared-unknown-model-20260801",
            "unknown model must keep its listed id as name, not borrow another provider's name: {v}"
        );
        assert_eq!(v["relay_unknown"]["ctx"], 1_000_000);
        assert_eq!(v["relay_unknown"]["out"], 16_384);
        assert!(v["relay_unknown"]["reasoning"].is_null(), "unknown model must not borrow reasoning: {v}");
        assert_eq!(v["relay_unknown"]["images"], false);
        assert!(
            v["relay_unknown"]["efforts"].is_null(),
            "unknown model must not borrow another provider's effort ladder: {v}"
        );
        assert_eq!(
            v["relay_gemini"]["name"], "gemini-flash-latest",
            "a gateway model keeps its listed id as name: {v}"
        );
        assert_eq!(v["relay_gemini"]["ctx"], 1_000_000);
        assert_eq!(v["relay_gemini"]["out"], 16_384);
        assert_ne!(
            v["relay_gemini"]["out"], 943_718,
            "gemini-flash-latest must never inherit OpenRouter's 943,718 output limit: {v}"
        );
        assert!(
            v["relay_gemini"]["efforts"].is_null(),
            "a gateway model must not inherit another provider's effort ladder: {v}"
        );
        assert_eq!(
            v["unlisted_alias"]["found"], false,
            "normalised metadata lookup must NEVER turn an unlisted alias into a resolved model: {v}"
        );
        assert_eq!(
            v["offline_exact"]["found"], true,
            "exact provider/id in bundled models.dev must still resolve offline: {v}"
        );
        assert_eq!(
            v["offline_typo_us"]["found"], false,
            "offline misspelled id (`gpt-5_2`) must NOT resolve via normalised metadata lookup: {v}"
        );
        assert_eq!(
            v["offline_typo_dash"]["found"], false,
            "offline misspelled id (`gpt-5-2`) must NOT resolve via normalised metadata lookup: {v}"
        );
        assert_eq!(
            v["vote_found"], false,
            "a provider absent from models.dev must not borrow another provider's metadata: {v}"
        );
        assert_eq!(
            v["conflict_found"], false,
            "a provider absent from models.dev must not borrow even when other providers agree: {v}"
        );
        assert_eq!(v["local_ctx"], 128_000, "provider-local exact lookup must still resolve: {v}");

        // Part 4: hidden signals + explicit seed hidden=false override.
        assert_eq!(v["ds_deprecated"]["hidden"], true);
        assert_eq!(v["ds_deprecated"]["src_hidden"], "models_dev");
        assert_eq!(v["ds_embed"]["hidden"], true);
        assert_eq!(v["ds_no_tools"]["hidden"], true);
        assert_eq!(
            v["kept_visible"]["hidden"], false,
            "seed declaring hidden=false must stay visible despite models.dev deprecated status: {v}"
        );

        // Part 3: backoff sequence + missing-provider refetch ignoring 24h TTL + backoff suppressing immediate retry.
        assert_eq!(
            v["backoff_seq"],
            json!([120_000, 240_000, 480_000, 960_000, 1_920_000, 3_600_000, 3_600_000])
        );
        let fetches_before = server.count("/models-dev.json");
        assert_eq!(fetches_before, 1, "initial refresh should have fetched models.dev once");

        let late_json: String = eval(
            &h,
            &format!(
                r#"
                -- Register a new provider whose models_dev id (`late-prov`) was NOT in the trimmed disk cache
                -- (fetched seconds ago, well within the 24h TTL).
                LLM:register_provider({{
                  provider = "late-prov",
                  wire = "openai-chat",
                  route = "chat",
                  models_dev = "late-prov",
                  stream = function() error("unused") end,
                  is_configured = function() return true end,
                  catalog = function()
                    return {{
                      label = "late-prov GET /models",
                      url = "{base}/late/models",
                      auth = "bearer",
                      key = "sk-late",
                      decode = function(raw)
                        local items = require("mare_lib").decode_models_envelope(raw, "data", "id", "late")
                        local out = {{}}
                        for _, m in ipairs(items) do out[#out + 1] = {{ id = m.id }} end
                        out[#out + 1] = {{ id = "late-visible", hidden = false }}
                        return out
                      end,
                    }}
                  end,
                }})
                -- First refresh: missing provider triggers immediate models.dev refetch -> mock returns HTTP 500 -> backoff starts.
                LLM:refresh_models("late-prov")
                local after_fail = LLM:resolve("late-prov/late-one")
                -- Second immediate refresh (non-force): must NOT hit models.dev again due to 2-min backoff.
                LLM:refresh_models("late-prov")
                -- Third refresh with force=true: bypasses backoff, mock returns HTTP 200 -> late-one gets enriched.
                LLM:refresh_models("late-prov", {{ force = true }})
                local after_ok = LLM:resolve("late-prov/late-one")
                local after_vis = LLM:resolve("late-prov/late-visible")
                return mare.json.encode({{
                  fail_ctx = after_fail and after_fail.context_window or nil,
                  ok_name = after_ok and after_ok.name or nil,
                  ok_ctx = after_ok and after_ok.context_window or nil,
                  ok_efforts = after_ok and after_ok.efforts and mare.json.array(after_ok.efforts) or nil,
                  vis_hidden = after_vis and after_vis.hidden == true or false,
                  vis_name = after_vis and after_vis.name or nil,
                }})
                "#,
                base = server.base
            ),
        )
        .await;
        let late_v: Value = serde_json::from_str(&late_json).unwrap();
        assert_eq!(
            server.count("/models-dev.json"),
            3,
            "expected 3 models.dev fetches total (initial + missing-provider 500 + forced recovery; immediate retry blocked by backoff)"
        );
        assert_eq!(late_v["fail_ctx"], 1_000_000, "on 500 failure, model falls back to default context");
        assert_eq!(late_v["ok_name"], "Late Provider Model");
        assert_eq!(late_v["ok_ctx"], 300_000);
        assert_eq!(late_v["ok_efforts"], json!(["low", "medium", "high"]));
        assert_eq!(late_v["vis_name"], "Late Deprecated Overridden");
        assert_eq!(
            late_v["vis_hidden"], false,
            "live listing hidden=false must override models.dev status=deprecated: {late_v}"
        );

        h.shutdown().await;
    })
    .await;
}
