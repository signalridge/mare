//! The `speed` parameter ("Fast") on a ChatGPT login: a model's `service_tiers` and
//! `default_service_tier` travel from `/codex/models` through the catalog to `llm` parameters,
//! the chosen tier goes out as `service_tier`, and the tier the server reports is kept in the
//! message's usage. The WebSocket case is in `openai_ws_continuation.rs`.

use super::*;

const TERRA: &str = "openai/gpt-6.1-terra";

/// One `/codex/models` entry; `tiers` are `(id, name)`.
fn listed(slug: &str, tiers: &[(&str, &str)], default_tier: Option<&str>) -> Value {
    let tiers: Vec<Value> =
        tiers.iter().map(|(id, name)| json!({ "id": id, "name": name, "description": "d" })).collect();
    json!({
        "slug": slug, "display_name": slug, "context_window": 400000, "visibility": "list",
        "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }],
        "service_tiers": tiers, "default_service_tier": default_tier,
    })
}

const FAST: &[(&str, &str)] = &[("priority", "Fast")];

/// A ChatGPT server listing `models` and answering every request with the `service_tier` echo of
/// `tiers`, in order (the last one repeats).
async fn chatgpt(models: Vec<Value>, tiers: &[Option<&str>]) -> MockServer {
    let server = MockServer::start().await;
    server.route("/codex/codex/models", vec![Resp::status(200, json!({ "models": models }).to_string())]);
    let reply = |tier: &Option<&str>| {
        Resp::sse(
            responses_event(json!({ "type": "response.output_item.done", "item": {
                "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "ok" }] } }))
                + &responses_event(json!({ "type": "response.completed", "response": {
                    "service_tier": tier, "usage": { "input_tokens": 5, "output_tokens": 2 } } })),
        )
    };
    server.route("/codex/codex/responses", tiers.iter().map(reply).collect());
    server
}

/// A host logged in to `server` with its catalog fetched; `RUN(line)` runs a slash command and
/// returns its text, a refused one its error.
async fn chatgpt_host(host: HostBuilder, server: &MockServer) -> Arc<Host> {
    let h = host
        .config(json!({
            "model": TERRA,
            "plugins": {
                "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                "provider-openai": { "codex_base_url": format!("{}/codex", server.base) },
            },
        }))
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    exec(
        &h,
        r#"
        mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = {
          type = "oauth", access = "tok", refresh = "ref", expires = 9999999999999, account_id = "acct" } }), { mode = 384 })
        LLM:refresh_catalog({ name = "openai", force = true })
        function RUN(line)
          local ok, a, b = pcall(function() return C.cordis:get("commands"):run(line) end)
          return ok and tostring(b) or tostring(type(a) == "table" and a.message or a)
        end
        function SPEED()
          local params = LLM:capabilities(LLM:current().ref).parameters
          for _, p in ipairs(params) do
            if p.parameter_id == "speed" then return table.concat(p.values, ",") .. "=" .. tostring(p.default) end
          end
          return "none"
        end"#,
    )
    .await;
    h
}

/// The `service_tier` of each Responses request so far.
fn sent(server: &MockServer) -> Vec<Value> {
    let reqs = server.requests();
    reqs.iter().filter(|r| r.path.ends_with("/responses")).map(|r| r.json()["service_tier"].clone()).collect()
}

async fn prompt(h: &Host) {
    let r = h.prompt("hi", json!({})).await.unwrap();
    assert_eq!(r["text"], "ok", "{r}");
}

/// The catalog carries a listed model's tiers to its parameters, for a model only the listing
/// knows and for a built-in one merged with its listing; `/fast` then switches the wire field.
#[tokio::test]
async fn fast_toggles_the_tier_of_a_model_that_lists_it() {
    local(async {
        let env = TestEnv::new().await;
        let models = vec![listed("gpt-listed-only", FAST, None), listed("gpt-6.1-terra", FAST, None)];
        let server = chatgpt(models, &[None]).await;
        let h = chatgpt_host(env.host().no_session(), &server).await;
        for model in ["openai/gpt-listed-only", TERRA] {
            let before = sent(&server).len();
            exec(&h, &format!("assert(LLM:set_model('{model}', {{ save = false }}))")).await;
            assert_eq!(eval::<String>(&h, "return SPEED()").await, "standard,priority=standard", "{model}");
            prompt(&h).await;
            for line in ["/fast on", "/fast off", "/fast", "/fast"] {
                exec(&h, &format!("RUN('{line}')")).await;
                prompt(&h).await;
            }
            let none = Value::Null;
            assert_eq!(
                sent(&server)[before..],
                [none.clone(), json!("priority"), none.clone(), json!("priority"), none]
            );
        }
        h.shutdown().await;
    })
    .await
}

/// The catalog's default tier applies until the user chooses; an explicit standard is a choice
/// and sends no field. Port of Codex `protocol/src/openai_models.rs:2630`
/// `service_tier_for_request_omits_explicit_default_tier`.
#[tokio::test]
async fn a_catalog_default_tier_applies_until_standard_is_chosen() {
    local(async {
        let env = TestEnv::new().await;
        let server = chatgpt(vec![listed("gpt-6.1-terra", FAST, Some("priority"))], &[None]).await;
        let h = chatgpt_host(env.host().no_session(), &server).await;
        prompt(&h).await;
        exec(&h, "RUN('/fast off')").await;
        prompt(&h).await;
        assert_eq!(sent(&server), [json!("priority"), Value::Null]);
        h.shutdown().await;
    })
    .await
}

/// A tier the model does not list is never sent, nor traded for another paid tier, and the user is
/// told once, also when the request names its effort; a model without tiers has no speed at all and `/fast` says so. Port of Codex
/// `protocol/src/openai_models.rs:2661` `service_tier_for_request_filters_unsupported_tiers`.
#[tokio::test]
async fn unlisted_tiers_are_not_sent() {
    local(async {
        let env = TestEnv::new().await;
        let models = vec![listed("gpt-6.1-terra", FAST, Some("priority")), listed("gpt-plain", &[], Some("priority"))];
        let server = chatgpt(models, &[None]).await;
        let pinned = json!({ "models": { TERRA: { "params": { "speed": "flex" } } } });
        let h = chatgpt_host(env.host().no_session().config(pinned), &server).await;
        exec(
            &h,
            r#"
            NOTICES = {}
            C.cordis:on("host/notice", function(n) NOTICES[#NOTICES + 1] = n.text end)
            local request = { messages = { { role = "user", content = "hi" } }, effort = "high" }
            assert(LLM:stream(request).stop_reason ~= "error")"#,
        )
        .await;
        prompt(&h).await;
        let told: String = eval(&h, "return table.concat(NOTICES, ';')").await;
        assert_eq!(
            told.matches("openai/gpt-6.1-terra doesn't support speed flex — using standard").count(),
            1,
            "{told}"
        );
        exec(&h, "assert(LLM:set_model('openai/gpt-plain', { save = false }))").await;
        assert_eq!(eval::<String>(&h, "return SPEED()").await, "none");
        let said: String = eval(&h, "return RUN('/fast on')").await;
        assert!(said.contains("openai/gpt-plain has no Fast speed") && said.contains("effort"), "{said}");
        prompt(&h).await;
        assert_eq!(sent(&server), [Value::Null, Value::Null, Value::Null]);
        h.shutdown().await;
    })
    .await
}

/// `/fast` is remembered for the model across a restart, `--session` is not; the tier a reply was
/// served at survives a resume. The echoes are normalized: `"fast"` is the `priority` tier (pi
/// `ai/test/openai-responses-compat.test.ts:495`), and ChatGPT's `"default"` echo of a tier
/// request means the requested tier (pi `ai/test/openai-codex-stream.test.ts:1377`).
#[tokio::test]
async fn the_choice_and_the_served_tier_survive_a_restart() {
    local(async {
        let env = TestEnv::new().await;
        let server =
            chatgpt(vec![listed("gpt-6.1-terra", FAST, None)], &[Some("default"), Some("fast"), Some("default")]).await;
        let h = chatgpt_host(env.host().user_config(false), &server).await;
        prompt(&h).await;
        exec(&h, "RUN('/fast on')").await;
        prompt(&h).await;
        prompt(&h).await;
        exec(&h, "RUN('/fast off --session')").await;
        prompt(&h).await;
        h.shutdown().await;

        let h = chatgpt_host(env.host().user_config(false).resume(), &server).await;
        prompt(&h).await;
        let (none, fast) = (Value::Null, json!("priority"));
        assert_eq!(sent(&server), [none.clone(), fast.clone(), fast.clone(), none, fast]);
        let served: String = eval(
            &h,
            r#"local out = {}
               for _, e in ipairs(S:entries()) do
                 local m = e.type == "message" and e.message or {}
                 if m.role == "assistant" then out[#out + 1] = tostring(m.usage.service_tier) end
               end
               return table.concat(out, ",")"#,
        )
        .await;
        assert_eq!(served, "default,priority,priority,default,priority");
        h.shutdown().await;
    })
    .await
}

/// A sub-agent on another model runs at its parent's speed when that model lists the tier, and at
/// the standard speed otherwise, whatever the model's own default. Port of Codex
/// `core/src/tools/handlers/multi_agents_tests.rs:597`
/// `spawn_agent_service_tier_inheritance_uses_root_preference_and_child_model`.
#[tokio::test]
async fn a_sub_agent_follows_its_parents_speed() {
    local(async {
        let env = TestEnv::new().await;
        let models = vec![
            listed("gpt-6.1-terra", FAST, None),
            listed("gpt-child-fast", FAST, Some("priority")),
            listed("gpt-child-turbo", &[("turbo", "Turbo")], Some("turbo")),
            listed("gpt-child-plain", &[], None),
        ];
        let server = chatgpt(models, &[None]).await;
        let h = chatgpt_host(env.host().no_session(), &server).await;
        exec(
            &h,
            r#"
            local function child(model, params)
              local a = mare.subagent.start({ prompt = "hi", model = model, params = params, no_session = true })
              local r = a:wait()
              assert(r.text == "ok", mare.json.encode(r))
            end
            RUN("/fast on")
            child("openai/gpt-child-fast")
            child("openai/gpt-child-turbo")
            child("openai/gpt-child-plain")
            RUN("/fast off")
            child("openai/gpt-child-fast")
            child("openai/gpt-child-fast", { speed = "priority" })"#,
        )
        .await;
        let (none, fast) = (Value::Null, json!("priority"));
        assert_eq!(sent(&server), [fast.clone(), none.clone(), none.clone(), none, fast]);
        h.shutdown().await;
    })
    .await
}

/// An API-key Responses server answering with `(service_tier, input_tokens, output_tokens)` in order.
async fn api_key_server(models: Vec<Value>, replies: &[(Option<&str>, u64, u64)]) -> MockServer {
    let server = MockServer::start().await;
    server.route("/v1/models", vec![Resp::status(200, json!({ "data": models }).to_string())]);
    let resps = replies
        .iter()
        .map(|(tier, inp, out)| {
            Resp::sse(
                responses_event(json!({ "type": "response.output_item.done", "item": {
                    "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "ok" }] } }))
                    + &responses_event(json!({ "type": "response.completed", "response": {
                        "service_tier": tier, "usage": { "input_tokens": inp, "output_tokens": out } } })),
            )
        })
        .collect();
    server.route("/v1/responses", resps);
    server
}

async fn api_key_host(host: HostBuilder, server: &MockServer, model: &str) -> Arc<Host> {
    let h = host
        .builtins(&["usage"])
        .config(json!({
            "model": model,
            "plugins": {
                "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                "provider-openai": { "base_url": format!("{}/v1", server.base), "transport": "http" },
            },
        }))
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    global(&h, "USAGE", h.service_table("usage").unwrap());
    exec(
        &h,
        r#"
        mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, openai = { type = "api_key", key = "sk-test" } }), { mode = 384 })
        function SPEED()
          local params = LLM:capabilities(LLM:current().ref).parameters
          for _, p in ipairs(params) do
            if p.parameter_id == "speed" then return table.concat(p.values, ",") .. "=" .. tostring(p.default) end
          end
          return "none"
        end"#,
    )
    .await;
    h
}

/// `env.config_dir().join("auth.json")` written before the host starts (mode `0600` on Unix).
fn write_auth_file(env: &TestEnv, value: Value) {
    let path = env.config_dir().join("auth.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// On an OpenAI API key, Flex is offered without catalog support on the closed OpenAI Flex list
/// (omitted on `gpt-4o`, `gpt-4.1`, `gpt-5.3-codex`, `gpt-6.2-sol`, `gpt-6.3-astra`), never
/// selected by default, and Priority stays unadvertised unless model metadata lists it (A-Q1).
/// Third-party `openai-responses` providers do not get Flex injected. Port of Codex
/// `protocol/src/openai_models.rs:2647` `service_tier_for_request_preserves_flex_without_catalog_support`.
#[tokio::test]
async fn api_key_offers_flex_without_catalog_and_keeps_priority_advertised_only() {
    local(async {
        let env = TestEnv::new().await;
        let server = api_key_server(vec![], &[(Some("default"), 10, 5)]).await;
        let h = api_key_host(
            env.host().no_session().config(json!({
                "providers": {
                    "custom-oai": {
                        "wire_api": "responses",
                        "base_url": format!("{}/v1", server.base),
                        "api_key": "sk-other",
                        "models": [{ "id": "gpt-6.1-terra", "name": "Custom Terra" }],
                    },
                },
            })),
            &server,
            TERRA,
        )
        .await;
        assert_eq!(eval::<String>(&h, "return SPEED()").await, "standard,flex=standard");
        prompt(&h).await;
        exec(&h, "assert(LLM:set_param('speed', 'flex', { save = false }) == 'flex')").await;
        prompt(&h).await;
        exec(&h, "assert(LLM:set_param('speed', 'priority', { save = false }) == 'standard')").await;
        prompt(&h).await;
        exec(&h, "assert(LLM:set_param('speed', 'standard', { save = false }) == 'standard')").await;
        prompt(&h).await;
        assert_eq!(sent(&server), [Value::Null, json!("flex"), Value::Null, Value::Null]);

        // Closed Flex list: gpt-6-luna / gpt-5.4 / gpt-5.5 support Flex; older and 6.2+ models do not.
        for model in ["openai/gpt-6-luna", "openai/gpt-5.4", "openai/gpt-5.5"] {
            exec(&h, &format!("assert(LLM:set_model('{model}', {{ save = false }}))")).await;
            assert_eq!(eval::<String>(&h, "return SPEED()").await, "standard,flex=standard", "{model}");
        }
        for model in [
            "openai/gpt-4o",
            "openai/gpt-4.1",
            "openai/gpt-5.3-codex",
            "openai/gpt-6.2-sol",
            "openai/gpt-6.3-astra",
            "custom-oai/gpt-6.1-terra",
        ] {
            exec(&h, &format!("assert(LLM:set_model('{model}', {{ save = false }}))")).await;
            assert_eq!(eval::<String>(&h, "return SPEED()").await, "none", "{model}");
        }
        h.shutdown().await;
    })
    .await
}

/// `mare_lib.usage_cost` multiplies estimated costs (including context-tier rates) by the matching
/// `model.service_tiers[].cost_scale`, leaves actual and subscription costs unchanged, and falls
/// back to 1x when absent, standard, or unmatched. `explain_params` marks tiers with
/// `cost_scale > 1` as costing more, and `provider-openai.service_tiers` fills missing
/// `cost_scale` values on advertised tiers without mutating its input.
#[tokio::test]
async fn usage_cost_multiplies_estimated_cost_by_service_tier_scale() {
    local(async {
        let env = TestEnv::new().await;
        let server = api_key_server(vec![], &[]).await;
        let h = api_key_host(env.host().no_session(), &server, TERRA).await;
        exec(
            &h,
            r#"
            local lib = require("mare_lib")
            local m = {
              cost = {
                input = 2, output = 10,
                tiers = { { size = 200000, input = 4, output = 15 } },
              },
              service_tiers = {
                { id = "flex", name = "Flex", cost_scale = 0.5 },
                { id = "priority", name = "Fast", cost_scale = 2 },
                { id = "free", name = "Free", cost_scale = 0 },
                { id = "unpriced", name = "Unpriced" },
              },
            }
            local function approx(a, b, label)
              assert(math.abs(a - b) < 1e-9, string.format("%s: expected %.9f, got %.9f", label, b, a))
            end
            local base = { input = 100000, output = 100000 } -- 0.2 + 1.0 = 1.2
            local c, src = lib.usage_cost(m, base, false)
            approx(c, 1.2, "absent")
            assert(src == "estimated")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "default" }, false)), 1.2, "default")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "standard" }, false)), 1.2, "standard")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "auto" }, false)), 1.2, "unmatched")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "unpriced" }, false)), 1.2, "unpriced")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "flex" }, false)), 0.6, "flex")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "priority" }, false)), 2.4, "priority")
            approx((lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "free" }, false)), 0.0, "free")
            -- Long context tier (4 + 15 => 1.2 + 1.5 = 2.7) * flex (0.5) = 1.35
            approx((lib.usage_cost(m, { input = 300000, output = 100000, service_tier = "flex" }, false)), 1.35, "long+flex")
            -- Actual provider cost and subscription are unaffected by service_tier.
            local ac, asrc = lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "priority", cost = 0.42 }, false)
            approx(ac, 0.42, "actual")
            assert(asrc == "actual")
            local sc, ssrc = lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "priority" }, true)
            assert(sc == 0 and ssrc == "subscription")
            local uc, usrc = lib.usage_cost(m, { input = 100000, output = 100000, service_tier = "priority", cost_unknown = true }, false)
            assert(uc == nil and usrc == "unknown")
            -- explain_params marks only options with cost_scale > 1.
            local exp = LLM:explain_params("openai/gpt-6.1-terra")
            for _, row in ipairs(exp.rows) do
              if row.param == "speed" then
                assert(not row.cost.flex, "flex must not be marked as costing more")
                assert(not row.cost.standard, "standard must not be marked as costing more")
              end
            end
            -- provider-openai.service_tiers fills sourced cost_scale values and respects the closed Flex list.
            local st = require("provider-openai.service_tiers")
            local orig = { { id = "priority", name = "Fast" } }
            local m54 = { id = "gpt-5.4-2026-03-01", provider = "openai", service_tiers = orig }
            st.enrich(m54, {}, function() end, "api_key")
            assert(orig[1].cost_scale == nil, "must not mutate input tier table")
            assert(m54.service_tiers[1].cost_scale == 2 and m54.service_tiers[2].id == "flex" and m54.service_tiers[2].cost_scale == 0.5)
            for _, case in ipairs({
              { "gpt-5.5", 2.5, true },
              { "gpt-5.5-2026-04-01", 2.5, true },
              { "gpt-4.1", 1.75, false },
              { "gpt-4.1-mini", 1.75, false },
              { "gpt-4o", 1.7, false },
              { "gpt-4o-mini", nil, false },
              { "gpt-5.3-codex", 2, false },
            }) do
              local m = { id = case[1], provider = "openai", service_tiers = { { id = "priority", name = "Fast" } } }
              st.enrich(m, {}, function() end, "api_key")
              assert(m.service_tiers[1].cost_scale == case[2], case[1] .. " scale: got " .. tostring(m.service_tiers[1].cost_scale))
              local has_flex = m.service_tiers[2] and m.service_tiers[2].id == "flex" or false
              assert(has_flex == case[3], case[1] .. " flex mismatch")
            end
            for _, mode in ipairs({ "chatgpt", false }) do
              local m = { id = "gpt-5.4", provider = "openai", service_tiers = orig }
              st.enrich(m, {}, function() end, mode or nil)
              assert(m.service_tiers == orig and orig[1].cost_scale == nil, "non-api_key must skip api-key enrichment")
            end"#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

/// On an API-key endpoint, `/usage` and `turn/completed` / `usage/changed` (headless cost) follow
/// the tier the response reports — including `"fast"` echoed for `"priority"` (pi
/// `packages/ai/test/openai-responses-compat.test.ts:491-500`), `gpt-5.5` at 2.5x, and a Flex
/// request served at `"default"` priced at 1x rather than 0.5x.
#[tokio::test]
async fn api_key_usage_and_headless_cost_follow_the_response_service_tier() {
    local(async {
        let env = TestEnv::new().await;
        // 100k in + 100k out:
        // gpt-6.1-terra (enriched Flex, no override): base 1*0.1 + 5*0.1 = 0.60
        //   flex->flex (0.5x) = 0.30, flex->default (1x) = 0.60
        // gpt-5.4 (advertised Priority): base 2.5*0.1 + 15*0.1 = 1.75
        //   priority->fast (2x) = 3.50
        // gpt-5.5 (advertised Priority): base 5*0.1 + 30*0.1 = 3.50
        //   priority->priority (2.5x) = 8.75
        // total = 13.15
        let replies = [
            (Some("flex"), 100_000, 100_000),
            (Some("default"), 100_000, 100_000),
            (Some("fast"), 100_000, 100_000),
            (Some("priority"), 100_000, 100_000),
        ];
        let models = vec![json!({ "id": "gpt-6.1-terra" }), json!({ "id": "gpt-5.4" }), json!({ "id": "gpt-5.5" })];
        let server = api_key_server(models, &replies).await;
        let h = api_key_host(
            env.host().no_session().config(json!({
                "models": {
                    "openai/gpt-5.4": {
                        "service_tiers": [
                            { "id": "flex", "name": "Flex", "cost_scale": 0.5 },
                            { "id": "priority", "name": "Fast", "cost_scale": 2 },
                        ],
                    },
                    "openai/gpt-5.5": {
                        "service_tiers": [
                            { "id": "priority", "name": "Fast", "cost_scale": 2.5 },
                        ],
                    },
                },
            })),
            &server,
            TERRA,
        )
        .await;
        exec(
            &h,
            r#"
            LLM:refresh_catalog({ name = "openai", force = true })
            END_COSTS = {}
            CHANGED_COST = nil
            C.cordis:on("turn/completed", function(ev)
              END_COSTS[#END_COSTS + 1] = ev.usage and ev.usage.cost
            end)
            C.cordis:on("usage/changed", function(ev)
              CHANGED_COST = ev.cost
            end)
            local exp = LLM:explain_params("openai/gpt-5.4")
            local found_speed = false
            for _, row in ipairs(exp.rows) do
              if row.param == "speed" then
                found_speed = true
                assert(row.cost.priority == true, "priority must be marked as costing more")
                assert(not row.cost.flex, "flex must not be marked as costing more")
              end
            end
            assert(found_speed, "missing speed row")"#,
        )
        .await;
        exec(&h, "assert(LLM:set_param('speed', 'flex', { save = false }) == 'flex')").await;
        prompt(&h).await;
        prompt(&h).await;
        exec(&h, "assert(LLM:set_model('openai/gpt-5.4', { save = false }))").await;
        exec(&h, "assert(LLM:set_param('speed', 'priority', { save = false }) == 'priority')").await;
        prompt(&h).await;
        exec(&h, "assert(LLM:set_model('openai/gpt-5.5', { save = false }))").await;
        exec(&h, "assert(LLM:set_param('speed', 'priority', { save = false }) == 'priority')").await;
        prompt(&h).await;
        let (end_costs, changed_cost, total_cost, cost_text): (Vec<f64>, f64, f64, String) =
            eval(&h, "return END_COSTS, CHANGED_COST, USAGE:totals().cost, USAGE:cost_text()").await;
        let expected = [0.30, 0.60, 3.50, 8.75];
        assert_eq!(end_costs.len(), expected.len(), "{end_costs:?}");
        for (got, exp) in end_costs.iter().zip(expected) {
            assert!((got - exp).abs() < 1e-6, "expected {exp}, got {got} in {end_costs:?}");
        }
        assert!((total_cost - 13.15).abs() < 1e-6, "expected total 13.15, got {total_cost}");
        assert!((changed_cost - 13.15).abs() < 1e-6, "expected usage/changed 13.15, got {changed_cost}");
        assert_eq!(cost_text, "$13.1500");
        h.shutdown().await;
    })
    .await
}

/// With an OAuth credential present in `auth.json` before the host starts and no cached listing,
/// `openai/gpt-6.1-terra` exposes no `speed` parameter at start or after a turn. With a ChatGPT
/// listing that advertises only Fast (`priority`), it exposes exactly `standard,priority` with no
/// API `cost_scale`.
#[tokio::test]
async fn oauth_start_never_offers_flex_or_api_cost_scale() {
    local(async {
        let oauth = json!({
            "version": 1,
            "openai-codex": {
                "type": "oauth",
                "access": "tok",
                "refresh": "ref",
                "expires": 9999999999999u64,
                "account_id": "acct",
            },
        });

        // Case 1: no cached listing — no speed param immediately at start or after a turn.
        let speed_of = |h: &Arc<Host>| {
            let h = Arc::clone(h);
            async move {
                eval::<String>(
                    &h,
                    r#"local params = LLM:capabilities("openai/gpt-6.1-terra").parameters
                       for _, p in ipairs(params) do
                         if p.parameter_id == "speed" then return table.concat(p.values, ",") .. "=" .. tostring(p.default) end
                       end
                       return "none""#,
                )
                .await
            }
        };
        {
            let env1 = TestEnv::new().await;
            write_auth_file(&env1, oauth.clone());
            let server1 = chatgpt(vec![], &[None]).await;
            let h1 = env1
                .host()
                .no_session()
                .config(json!({
                    "model": TERRA,
                    "plugins": {
                        "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                        "provider-openai": { "codex_base_url": format!("{}/codex", server1.base) },
                    },
                }))
                .build_exposed()
                .await;
            global(&h1, "LLM", h1.service_table("llm").unwrap());
            assert_eq!(speed_of(&h1).await, "none", "OAuth without listing must not offer Flex at start");
            prompt(&h1).await;
            assert_eq!(speed_of(&h1).await, "none", "OAuth without listing must not offer Flex after a turn");
            assert_eq!(sent(&server1), [Value::Null]);
            h1.shutdown().await;
        }

        // Case 2: ChatGPT listing with only Fast -> exactly standard,priority and no API cost_scale.
        let env2 = TestEnv::new().await;
        write_auth_file(&env2, oauth);
        let server2 = chatgpt(vec![listed("gpt-6.1-terra", FAST, None)], &[None]).await;
        let h2 = env2
            .host()
            .no_session()
            .config(json!({
                "model": TERRA,
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                    "provider-openai": { "codex_base_url": format!("{}/codex", server2.base) },
                },
            }))
            .build_exposed()
            .await;
        global(&h2, "LLM", h2.service_table("llm").unwrap());
        exec(&h2, r#"LLM:refresh_catalog({ name = "openai", force = true })"#).await;
        assert_eq!(speed_of(&h2).await, "standard,priority=standard");
        let has_scale: bool =
            eval(&h2, r#"return LLM:resolve("openai/gpt-6.1-terra").service_tiers[1].cost_scale ~= nil"#).await;
        assert!(!has_scale, "ChatGPT listing must not receive API cost_scale");
        h2.shutdown().await;
    })
    .await
}

/// When `refresh_catalog` is the first call to discover `auth_mode`, a fresh `models.dev` reply
/// in that same refresh still updates static seed models (no short-circuit skipping it).
#[tokio::test]
async fn first_refresh_applies_fresh_models_dev_to_static_seeds() {
    local(async {
        let env = TestEnv::new().await;
        write_auth_file(&env, json!({ "version": 1, "openai": { "type": "api_key", "key": "sk-test" } }));
        let server = api_key_server(vec![], &[]).await;
        let fresh_md = json!({
            "openai": {
                "npm": "@ai-sdk/openai",
                "models": {
                    "gpt-6.1-terra": {
                        "name": "Fresh Terra",
                        "cost": { "input": 9, "output": 19 },
                    },
                },
            },
        });
        server.route("/models.dev.json", vec![Resp::status(200, fresh_md.to_string())]);
        let h = env
            .host()
            .no_session()
            .config(json!({
                "model": TERRA,
                "plugins": {
                    "llm": {
                        "catalog_refresh_ms": 0,
                        "models_dev_url": format!("{}/models.dev.json", server.base),
                    },
                    "provider-openai": { "base_url": format!("{}/v1", server.base), "transport": "http" },
                },
            }))
            .build_exposed()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        // Calling refresh_models before capabilities/resolve ensures this refresh is the first
        // to discover auth_mode == "api_key" (so md_static_changed is true).
        let (input_cost, name, speed): (f64, String, String) = eval(
            &h,
            r#"LLM:refresh_models("openai", { force = true })
               local m = assert(LLM:resolve("openai/gpt-6.1-terra"))
               local sp = "none"
               for _, p in ipairs(LLM:capabilities(m.ref).parameters) do
                 if p.parameter_id == "speed" then sp = table.concat(p.values, ",") .. "=" .. tostring(p.default) end
               end
               return m.cost.input, m.name, sp"#,
        )
        .await;
        assert!((input_cost - 9.0).abs() < 1e-9, "expected fresh models.dev input cost 9, got {input_cost}");
        assert_eq!(name, "Fresh Terra");
        assert_eq!(speed, "standard,flex=standard");
        h.shutdown().await;
    })
    .await
}

/// Logging in from an API key to ChatGPT OAuth and logging back out updates `speed` immediately
/// for models already cached in the running process, while keeping bundled metadata for built-in
/// seeds missing from a stale disk `models.dev.json` cache.
#[tokio::test]
async fn login_and_logout_switch_speed_offer_in_running_process() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "sk-env");
        let cache_dir = env.home.path().join("state/models-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(
            cache_dir.join("models.dev.json"),
            json!({
                "fetched_at": 9999999999_i64,
                "providers": {
                    "openai": {
                        "gpt-6.2-sol": {
                            "name": "Disk Sol",
                            "reasoning": true,
                            "limit": { "input": 111111, "output": 22222 },
                            "cost": { "input": 0.1, "output": 0.2 },
                        },
                    },
                },
            })
            .to_string(),
        )
        .unwrap();
        let server = api_key_server(vec![], &[]).await;
        let h = env
            .host()
            .no_session()
            .config(json!({
                "model": TERRA,
                "plugins": {
                    "llm": { "catalog_refresh_ms": 0, "retry_base_ms": 1 },
                    "provider-openai": {
                        "base_url": format!("{}/v1", server.base),
                        "codex_base_url": format!("{}/codex", server.base),
                        "transport": "http",
                    },
                },
            }))
            .build_exposed()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"function STATE()
                 local m = assert(LLM:resolve("openai/gpt-6.1-terra"))
                 local sp = "none"
                 for _, p in ipairs(LLM:capabilities(m.ref).parameters) do
                   if p.parameter_id == "speed" then sp = table.concat(p.values, ",") .. "=" .. tostring(p.default) end
                 end
                 return sp, m.cost and m.cost.input or -1, m.cost and m.cost.output or -1, m.context_window
               end"#,
        )
        .await;
        let check = |h: &Arc<Host>, want_speed: &str| {
            let h = Arc::clone(h);
            let want_speed = want_speed.to_string();
            async move {
                let (sp, inp, out, win): (String, f64, f64, i64) = eval(&h, "return STATE()").await;
                assert_eq!(sp, want_speed);
                assert!((inp - 1.0).abs() < 1e-9, "expected bundled input cost 1.0, got {inp}");
                assert!((out - 5.0).abs() < 1e-9, "expected bundled output cost 5.0, got {out}");
                assert_eq!(win, 922_000, "expected bundled context_window 922000, got {win}");
            }
        };
        check(&h, "standard,flex=standard").await;

        // Switch API key -> ChatGPT OAuth in the running process.
        exec(
            &h,
            r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = {
                 type = "oauth", access = "tok", refresh = "ref", expires = 9999999999999, account_id = "acct" } }), { mode = 384 })
               C.cordis:emit("llm/login", { provider = "openai" })"#,
        )
        .await;
        check(&h, "none").await;

        // Log back out of ChatGPT OAuth -> OPENAI_API_KEY env is active again.
        exec(
            &h,
            r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1 }), { mode = 384 })
               C.cordis:emit("llm/logout", { provider = "openai" })"#,
        )
        .await;
        check(&h, "standard,flex=standard").await;
        h.shutdown().await;
    })
    .await
}
