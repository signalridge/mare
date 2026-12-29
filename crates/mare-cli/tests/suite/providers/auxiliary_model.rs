//! The reserved model refs of side tasks: `primary` (the caller's current model) and `auxiliary`
//! (the `llm` option `auxiliary_model`). `llm:resolve` and the side-task knobs behind it accept
//! them; everything that selects a conversation model refuses them.

use super::*;

const REFUSAL: &str = "`primary` and `auxiliary` name side-task models; use a model ref here";

/// Port of dsh packages/llm/auxiliary-model/tests/selection.spec.ts:427 (the primary model without
/// the optional service, the configured model once there is one), and :138 (an explicit route that
/// can't be served is not replaced by the primary model).
#[tokio::test]
async fn auxiliary_is_the_configured_model_or_the_current_one_when_unset() {
    local(async {
        for (auxiliary, expected) in [
            (None, "faux/echo faux/echo2"),
            (Some("faux/echo2"), "faux/echo2 faux/echo2"),
            (Some("ghost/m"), "nil nil"),
        ] {
            let env = TestEnv::new().await;
            let llm = auxiliary.map_or(json!({}), |m| json!({ "auxiliary_model": m }));
            let h = env
                .host()
                .faux(json!([]))
                .config(json!({ "model": "faux/echo", "plugins": { "llm": llm } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            let (primary, aux): (String, String) = eval(
                &h,
                r#"local L = C.cordis:get("llm")
                   local function ref(name) local m = L:resolve(name) return m and m.ref or "nil" end
                   local p, a = ref("primary"), ref("auxiliary")
                   L:set_model("faux/echo2", { save = false })
                   return p .. " " .. ref("primary"), a .. " " .. ref("auxiliary")"#,
            )
            .await;
            assert_eq!(primary, "faux/echo faux/echo2", "`primary` follows the current model");
            assert_eq!(aux, expected, "auxiliary_model = {auxiliary:?}");
            h.shutdown().await;
        }
    })
    .await
}

/// A `fallback_models` entry may name the auxiliary model.
#[tokio::test]
async fn auxiliary_answers_as_a_fallback_model() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "error": "model_not_found", "kind": "model_not_found" }, { "text": "from the fallback" }]))
            .config(json!({
                "model": "faux/echo", "fallback_models": ["primary", "auxiliary"],
                "plugins": { "llm": { "auxiliary_model": "faux/echo2", "retries": 0 } }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        let (model, from): (String, String) = eval(
            &h,
            r#"local r = C.cordis:get("llm"):stream({
                   messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
               }, function() end)
               return tostring(r.model_id), tostring(r.fallback_from)"#,
        )
        .await;
        assert_eq!((model.as_str(), from.as_str()), ("echo2", "faux/echo"));
        h.shutdown().await;
    })
    .await
}

/// `/model`, the setter behind ACP and RPC, `options.set` (dry run included), a snapshot's model
/// and a subagent's model select a conversation model: each refuses the reserved refs at once, and the
/// session model stays.
#[tokio::test]
async fn selecting_a_conversation_model_refuses_the_reserved_refs() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent", "agents"])
            .faux(json!([]))
            .config(json!({ "model": "faux/echo", "plugins": { "llm": { "auxiliary_model": "faux/echo2" } } }))
            .build()
            .await;
        expose(&h);
        h.prompt("hi", json!({})).await.unwrap();
        let (errors, current): (Vec<String>, String) = eval(
            &h,
            r#"local L, SUB = C.cordis:get("llm"), C.cordis:get("subagent")
               local out = {}
               local function refused(what, fn, ...)
                   local ok, err = pcall(fn, ...)
                   local code = type(err) == "table" and err.code or ""
                   out[#out + 1] = ("%s %s %s %s"):format(what, tostring(ok), code, type(err) == "table" and err.message or tostring(err))
               end
               for _, ref in ipairs({ "primary", "auxiliary" }) do
                   refused("set_model", L.set_model, L, ref)
                   refused("get_model", L.get_model, L, ref)
                   refused("subagent", SUB.start, SUB, { prompt = "x", model = ref })
                   refused("snapshot", S.snapshot, S, { session_id = S:info().session_id, model = ref })
               end
               return out, L:current().ref"#,
        )
        .await;
        assert_eq!(errors.len(), 8);
        for error in &errors {
            let code = if error.starts_with("set_model") || error.starts_with("get_model") {
                "false llm.unknown_model"
            } else {
                "false invalid_arguments"
            };
            assert!(error.contains(code) && error.contains(REFUSAL), "{error}");
        }
        assert_eq!(current, "faux/echo");

        // `/model auxiliary` reports the refusal instead of opening the picker filtered by the word
        let message: String = eval(
            &h,
            r#"local shown
               mare.ui.notify = function(msg) shown = tostring(msg) end
               pcall(function() return C.cordis:get("commands"):run("/model auxiliary") end)
               return tostring(shown)"#,
        )
        .await;
        assert!(message.contains(REFUSAL), "{message}");

        // a dry run judges as the write does
        let writes: Vec<String> = eval(
            &h,
            r#"local out = {}
               for _, validate_only in ipairs({ true, false }) do
                   local ok, err = pcall(function()
                       C.cordis:get("options"):set({ model = "auxiliary" }, { validate_only = validate_only })
                   end)
                   out[#out + 1] = tostring(ok) .. " " .. tostring(type(err) == "table" and err.message or err)
               end
               return out"#,
        )
        .await;
        assert_eq!(writes.len(), 2);
        assert!(writes.iter().all(|w| w.starts_with("false") && w.contains(REFUSAL)), "{writes:?}");
        assert_eq!(eval::<String>(&h, r#"return C.cordis:get("llm"):current().ref"#).await, "faux/echo");
        h.shutdown().await;
    })
    .await
}

/// The configured session model (`model`, `--model`) can't be a reserved ref: the prompt is refused
/// with the reason instead of going to the auxiliary or another model.
#[tokio::test]
async fn a_reserved_ref_as_the_session_model_refuses_the_prompt() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "text": "must not run" }]))
            .config(json!({ "model": "auxiliary", "plugins": { "llm": { "auxiliary_model": "faux/echo2" } } }))
            .no_session()
            .build()
            .await;
        let reply = h.prompt("hi", json!({})).await.unwrap();
        assert_eq!(reply["not_sent"], true, "{reply}");
        assert!(reply["error"]["message"].as_str().unwrap().contains(REFUSAL), "{reply}");
        h.shutdown().await;
    })
    .await
}

/// An alias named like a reserved ref could never be used: the configuration says so.
#[tokio::test]
async fn a_model_alias_cannot_take_a_reserved_name() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"mare.model { provider = "faux", id = "echo2", alias = "auxiliary" }"#,
        )
        .unwrap();
        // a config error is the expected outcome here, so not the builder's no-problems host
        let h = mare_host::Host::new(env.host().user_config(false).faux(json!([])).opts).await.unwrap();
        let error = h.config_error().expect("a reserved alias is a config error");
        assert!(error.contains(r#"alias "auxiliary" is reserved"#), "{error}");
        h.shutdown().await;
    })
    .await
}

/// `/doctor` says ahead of time that the auxiliary model is not usable.
#[tokio::test]
async fn doctor_warns_when_the_auxiliary_model_does_not_resolve() {
    local(async {
        for (auxiliary, ok) in [("faux/echo2", true), ("ghost/m", false)] {
            let env = TestEnv::new().await;
            let h = env
                .host()
                .faux(json!([]))
                .config(json!({ "plugins": { "llm": { "auxiliary_model": auxiliary } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            let check: String = eval(
                &h,
                r#"local checks = {}
                   C.cordis:get("bus"):emit("kernel/doctor", checks)
                   for _, c in ipairs(checks) do if c.name == "auxiliary model" then return mare.json.encode(c) end end"#,
            )
            .await;
            let check: Value = serde_json::from_str(&check).unwrap();
            assert_eq!((&check["ok"], &check["warn"]), (&json!(ok), &json!(!ok)), "{check}");
            assert!(check["detail"].as_str().unwrap().contains(auxiliary), "{check}");
            h.shutdown().await;
        }
    })
    .await
}
