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
