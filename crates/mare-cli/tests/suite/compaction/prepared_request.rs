use super::*;

/// A switched route must use a compatible summary.
#[tokio::test]
async fn cross_provider_fallback_never_calls_openai_remote_compaction() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let base = super::stages::overhead(&env).await;
        let cfg = json!({ "model": "openai/gpt-6.1-terra", "fallback_models": ["cmpfb/one"], "plugins": {
            "llm": { "retries": 0, "overloaded_retries": 0 },
            "compact": { "threshold_tokens": base + 5000, "keep_recent_tokens": 1, "recent_user_tokens": 0 }
        } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        let (offloads, reason): (i64, String) = eval(&h, r#"
            local offloads = 0
            local d = {
                ctx = {llm = {
                    current = function() return {ref = 'openai/gpt-6.1-terra'} end,
                    compact_remote = function() return nil, 'unavailable', 'server' end,
                }},
                cfg = {remote = true},
                S = {prepared = {model = {ref = 'cmpfb/one'}}, token = {is_cancelled = function() return false end}},
                tokens = function() return 1 end, estimate = function() return 1 end,
                threshold = function() return 100 end,
                offload_plan = function() offloads = offloads + 1; return {}, 0, 0 end,
                stage_impl = {}, prompts = {}, cut = {}, commit = {},
                messages = function() return {
                    {role = 'user', content = {{type = 'image', mime = 'image/png', data = 'UE5H'}}},
                    {role = 'assistant', content = {{type = 'text', text = 'answer'}}},
                } end,
            }
            require('compact.stages.remote')(d)
            local _, why = d.stage_impl.remote({})
            return offloads, tostring(why)
        "#).await;
        assert_eq!(offloads, 0, "cross-model rejection must precede even image offloading");
        assert!(reason.contains("text summary"), "{reason}");
        exec(&h, &long_history(8)).await;
        exec(&h, r###"
            REMOTE_CALLS, FALLBACK_REQUEST, AUTO_COMPACTED, FALLBACK_EFFORT = 0, nil, 0, nil
            C.cordis:on('compact/completed', function(ev)
                if ev.reason == 'auto' and ev.status == 'completed' then AUTO_COMPACTED = AUTO_COMPACTED + 1 end
            end)
            C.cordis:on('request/build', function(req, next)
                if req.model.ref == 'cmpfb/one' then
                    req.system = req.system .. string.rep('x', 10200)
                    req.effort = 'max'
                end
                return next()
            end)
            L:provider('openai').stream = function(req, sink)
                if req.purpose == 'compact' then
                    return {role = 'assistant', stop_reason = 'stop', content = {{type = 'text', text = '## Summary\nPORTABLE-SUMMARY'}}}
                end
                error({message = 'quota', kind = 'quota', retryable = false})
            end
            L.compact_remote = function()
                REMOTE_CALLS = REMOTE_CALLS + 1
                return nil, 'remote should not run for another provider', 'server'
            end
            L:register_provider({provider = 'cmpfb', is_configured = function() return true end,
                models = {{model_id = 'one', context_window = 100000, max_output = 4096, reasoning = true, efforts = {'low', 'medium', 'high'}}},
                stream = function(req, sink)
                    FALLBACK_REQUEST = mare.json.encode(req.messages)
                    FALLBACK_EFFORT = req.effort
                    sink({type = 'text_delta', delta = 'done'})
                    return {role = 'assistant', stop_reason = 'stop', content = {{type = 'text', text = 'done'}}}
                end})
        "###).await;
        let (direct, expected, error): (String, String, String) = eval(&h, r#"
            local res = L:stream({model = L:current(), effort = 'max',
                messages = {{role = 'user', content = {{type = 'text', text = 'direct'}}}}}, function() end)
            return tostring(FALLBACK_EFFORT), tostring(L:clamp_effort(L:resolve('cmpfb/one'), 'max')), tostring(res.error or '')
        "#).await;
        assert!(error.is_empty(), "direct llm fallback failed: {error}");
        assert!(expected != "nil" && expected != "max", "fallback must support a lower effort: {expected}");
        assert_eq!(direct, expected, "direct llm calls must also clamp fallback effort");
        let result = h.prompt("CURRENT", json!({})).await.unwrap();
        let (remote, compacted, fallback, effort, expected): (i64, i64, String, String, String) =
            eval(&h, "return REMOTE_CALLS, AUTO_COMPACTED, FALLBACK_REQUEST or '', tostring(FALLBACK_EFFORT), tostring(L:clamp_effort(L:resolve('cmpfb/one'), 'max'))").await;
        assert_eq!(remote, 0, "OpenAI opaque compaction cannot run for a different fallback model: {result}");
        assert!(result["error"].is_null(), "{result}");
        assert_eq!(compacted, 1, "fallback must use portable local compaction");
        assert!(fallback.contains("PORTABLE-SUMMARY"), "{fallback}");
        assert!(expected != "nil" && expected != "max", "the fallback must define a lower supported effort: {expected}");
        assert_eq!(effort, expected, "fallback effort must be clamped before preparing its overlay");
        h.shutdown().await;
    }).await
}

/// Pressure includes system instructions admitted after the stored history was assembled.
#[tokio::test]
async fn request_build_additions_trigger_compaction_once_and_reach_provider() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": base + 2700, "keep_recent_tokens": 1,
            "recent_user_tokens": 0, "stages": ["remote", "local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(4)).await;
        exec(
            &h,
            r###"
            BUILDS, COMPACTED, SENT, BREAKDOWN, REMOTE_MATCH = 0, 0, nil, nil, false
            C.cordis:on("compact/before", function()
                local ok, result = pcall(K.measure, K, { by_source = true })
                BREAKDOWN = ok and type(result) == "table" and type(result.tools) == "number"
            end)
            C.cordis:on("compact/completed", function(ev)
                if ev.status == "completed" then COMPACTED = COMPACTED + 1 end
            end)
            C.cordis:on("request/build", function(req, next)
                BUILDS = BUILDS + 1
                req.system = req.system .. "\nSYSTEM-HOOK " .. string.rep("system-extra ", 350)
                req.messages[#req.messages + 1] = { role = "user", content = {
                    { type = "text", text = "EXTRA-HOOK " .. string.rep("message-extra ", 200) } } }
                EXPECTED_SYSTEM, EXPECTED_TOOLS = req.system, mare.json.encode(req.tools)
                return next()
            end)
            L.supports_remote_compact = function() return true end
            L.compact_remote = function(_, req)
                REMOTE_MATCH = req.system == EXPECTED_SYSTEM and mare.json.encode(req.tools) == EXPECTED_TOOLS
                return nil, "remote unavailable", "server"
            end
            local provider = L:provider("faux")
            provider.stream = function(req, sink)
                if req.purpose == "compact" then
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "## Summary\nPREPARED-SUMMARY" } } }
                end
                SENT = mare.json.encode({ system = req.system, messages = req.messages })
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
        "###,
        )
        .await;
        let res = h.prompt("CURRENT-INPUT", json!({})).await.unwrap();
        let (builds, compacted, sent): (i64, i64, String) = eval(&h, "return BUILDS, COMPACTED, SENT or ''").await;
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(compacted, 1, "prepared request additions should trigger compaction");
        assert!(
            eval::<bool>(&h, "return BREAKDOWN == true").await,
            "by-source measurement must work during compaction"
        );
        assert!(
            eval::<bool>(&h, "return REMOTE_MATCH == true").await,
            "remote compaction must reuse the prepared system and tools"
        );
        assert_eq!(builds, 1, "request/build has side effects and must run once");
        let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
        assert!(sent["system"].as_str().unwrap().contains("SYSTEM-HOOK"));
        let messages = sent["messages"].to_string();
        assert!(messages.contains("PREPARED-SUMMARY") && messages.contains("EXTRA-HOOK"), "{messages}");
        assert!(!messages.contains("OLD-1"), "the provider must receive compacted history: {messages}");
        assert!(
            messages.find("CURRENT-INPUT") < messages.find("EXTRA-HOOK"),
            "injected message must remain after the history"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn each_prepared_input_contributes_once_to_pressure() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        for mode in ["none", "half", "system", "message", "tools", "schema"] {
            let cfg = json!({ "plugins": { "compact": {
                "threshold_tokens": base + 3500, "keep_recent_tokens": 1,
                "recent_user_tokens": 0, "stages": ["local"]
            } } });
            let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "MODE", mode);
            exec(&h, &long_history(4)).await;
            exec(&h, r###"
                BUILDS, COMPACTED, SENT = 0, 0, nil
                C.cordis:on("compact/completed", function(ev)
                    if ev.status == "completed" then COMPACTED = COMPACTED + 1 end
                end)
                C.cordis:on("request/build", function(req, next)
                    BUILDS = BUILDS + 1
                    local marker = "HOOK-" .. MODE .. " " .. string.rep("x", MODE == "half" and 5000 or 10200)
                    if MODE == "system" or MODE == "half" then req.system = req.system .. marker end
                    if MODE == "message" then req.messages[#req.messages + 1] = { role = "user", content = { { type = "text", text = marker } } } end
                    if MODE == "tools" then req.tools[1].description = marker end
                    if MODE == "schema" then req.output_schema = { type = "object", description = marker } end
                    return next()
                end)
                L:provider("faux").stream = function(req, sink)
                    if req.purpose == "compact" then
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "## Summary\nSUMMARY" } } }
                    end
                    SENT = mare.json.encode({ system = req.system, messages = req.messages, tools = req.tools, output_schema = req.output_schema })
                    sink({ type = "text_delta", delta = "done" })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end
            "###).await;
            let res = h.prompt("CURRENT", json!({})).await.unwrap();
            let (builds, compacted, sent): (i64, i64, String) = eval(&h, "return BUILDS, COMPACTED, SENT or ''").await;
            assert!(res["error"].is_null(), "{mode}: {res}");
            let want = i64::from(!matches!(mode, "none" | "half"));
            assert_eq!(compacted, want, "{mode}: prepared input pressure");
            assert_eq!(builds, 1, "{mode}: build hook must run once");
            if mode != "none" {
                assert!(sent.contains(&format!("HOOK-{mode}")), "{mode}: provider lost injected content");
            }
            if want == 1 {
                assert!(sent.contains("SUMMARY"), "{mode}: provider must receive the summary");
            }
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn rewritten_or_ambiguous_history_is_sent_without_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        for mode in ["rewrite", "reorder", "delete", "duplicate", "transform"] {
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([]))
                .config(json!({ "plugins": { "compact": {
                "threshold_tokens": base + 3000, "keep_recent_tokens": 1, "stages": ["local"]
            } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "MODE", mode);
            exec(&h, &long_history(4)).await;
            exec(
                &h,
                r#"
                BUILDS, COMPACTED, DIAGNOSTIC, EXPECTED, SENT = 0, 0, false, nil, nil
                C.cordis:on("compact/started", function() COMPACTED = COMPACTED + 1 end)
                C.cordis:on("host/notice", function(ev)
                    if tostring(ev.text):find("cannot be mapped uniquely", 1, true) then DIAGNOSTIC = true end
                end)
                C.cordis:on("context/transform", function(data, ev)
                    if MODE == "transform" then data.messages[1].content[1].text = "TRANSFORMED" end
                    return ev.next(data)
                end)
                C.cordis:on("request/build", function(req, next)
                    BUILDS = BUILDS + 1
                    local messages = req.messages
                    if MODE == "rewrite" then messages[1].content[1].text = "REWRITTEN" end
                    if MODE == "reorder" then messages[1], messages[2] = messages[2], messages[1] end
                    if MODE == "delete" then table.remove(messages, 1) end
                    if MODE == "duplicate" then
                        local copy = require("mare_lib").copy_deep(messages)
                        for _, message in ipairs(copy) do messages[#messages + 1] = message end
                    end
                    req.system = req.system .. string.rep("x", 12000)
                    local expected = require("mare_lib").copy_deep(messages)
                    for _, m in ipairs(expected) do m.turn_id = nil end
                    EXPECTED = mare.json.encode(expected)
                    return next()
                end)
                L:provider("faux").stream = function(req, sink)
                    SENT = mare.json.encode(req.messages)
                    sink({ type = "text_delta", delta = "done" })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end
            "#,
            )
            .await;
            let res = h.prompt("CURRENT", json!({})).await.unwrap();
            let (builds, compacted, diagnostic, equal, preserved): (i64, i64, bool, bool, bool) = eval(
                &h,
                r#"return BUILDS, COMPACTED, DIAGNOSTIC, EXPECTED == SENT,
                    A:list_messages().data[1].content[1].text:find("OLD-1", 1, true) ~= nil"#,
            )
            .await;
            assert!(res["error"].is_null(), "{mode}: {res}");
            assert_eq!((builds, compacted), (1, 0), "{mode}");
            assert!(
                diagnostic && equal && preserved,
                "{mode}: preserve both the request and persisted history (diagnostic={diagnostic}, equal={equal}, preserved={preserved})"
            );
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn prepared_compaction_rejects_history_changed_after_admission() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(json!({ "plugins": { "compact": {
            "threshold_tokens": base + 2700, "keep_recent_tokens": 1,
            "recent_user_tokens": 0, "stages": ["local"]
        } } })).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, &long_history(4)).await;
        exec(&h, r###"
            BUILDS, COMMITS, SENT = 0, 0, nil
            C.cordis:on("request/build", function(req, next)
                BUILDS = BUILDS + 1
                req.system = req.system .. string.rep("system-extra ", 350)
                req.messages[#req.messages + 1] = { role = "user", content = {
                    { type = "text", text = "EXTRA " .. string.rep("message-extra ", 200) } } }
                return next()
            end)
            C.cordis:on("compact/before", function()
                local messages = A:list_messages().data
                messages[1].content[1].text = "CONCURRENT-EDIT"
                A:set_messages(messages)
            end)
            C.cordis:on("compact/completed", function(ev) if ev.changed then COMMITS = COMMITS + 1 end end)
            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "## Summary\nSTALE-SUMMARY" } } }
                end
                SENT = mare.json.encode(req.messages)
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
        "###).await;
        let result = h.prompt("CURRENT", json!({})).await.unwrap();
        assert!(result["error"].is_null(), "{result}");
        let (builds, commits, history, sent): (i64, i64, String, String) = eval(&h,
            "return BUILDS, COMMITS, mare.json.encode(A:list_messages().data), SENT or ''").await;
        assert_eq!((builds, commits), (1, 0), "a stale compaction must not commit");
        assert!(history.contains("CONCURRENT-EDIT") && !history.contains("STALE-SUMMARY"));
        assert!(sent.contains("OLD-1") && !sent.contains("CONCURRENT-EDIT"), "keep the original prepared request");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancelling_prepared_compaction_does_not_publish_a_partial_summary() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({ "plugins": { "compact": {
            "threshold_tokens": base + 2700, "keep_recent_tokens": 1,
            "recent_user_tokens": 0, "stages": ["local"]
        } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(4)).await;
        exec(
            &h,
            r#"
            BUILDS, SUMMARIES, CANCELLED, CHANGED, SENT = 0, 0, false, false, nil
            C.cordis:on("request/build", function(req, next)
                BUILDS = BUILDS + 1
                req.system = req.system .. string.rep("system-extra ", 350)
                req.messages[#req.messages + 1] = { role = "user", content = {
                    { type = "text", text = "EXTRA " .. string.rep("message-extra ", 200) } } }
                return next()
            end)
            C.cordis:on("compact/before", function() K:cancel() end)
            C.cordis:on("compact/completed", function(ev) CANCELLED, CHANGED = ev.cancelled == true, ev.changed end)
            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then SUMMARIES = SUMMARIES + 1 end
                SENT = mare.json.encode(req.messages)
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
        "#,
        )
        .await;
        let result = h.prompt("CURRENT", json!({})).await.unwrap();
        assert!(result["error"].is_null(), "{result}");
        let (builds, summaries, cancelled, changed, sent): (i64, i64, bool, bool, String) =
            eval(&h, "return BUILDS, SUMMARIES, CANCELLED, CHANGED, SENT or ''").await;
        assert_eq!((builds, summaries, cancelled, changed), (1, 0, true, false));
        assert!(sent.contains("OLD-1") && sent.contains("EXTRA"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fallback_requests_rebuild_once_and_share_only_committed_history() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let cfg = json!({ "fallback_models": ["cmpfb/one", "cmpfb/two"], "plugins": {
            "llm": { "retries": 0, "overloaded_retries": 0 },
            "compact": { "threshold_tokens": base + 3500, "keep_recent_tokens": 1,
                         "recent_user_tokens": 0, "stages": ["local"] }
        } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, &long_history(4)).await;
        exec(&h, r###"
            BUILDS, MAPS, REQUESTS, COMPACTED, SUMMARY_REQUEST = {}, {}, {}, 0, nil
            local apply = L.apply_params
            L.apply_params = function(self, req, ...)
                MAPS[req.model.ref] = (MAPS[req.model.ref] or 0) + 1
                return apply(self, req, ...)
            end
            C.cordis:on("compact/completed", function(ev)
                if ev.reason == "auto" and ev.status == "completed" then COMPACTED = COMPACTED + 1 end
            end)
            C.cordis:on("request/build", function(req, next)
                local ref = req.model.ref
                BUILDS[ref] = (BUILDS[ref] or 0) + 1
                if ref == "faux/echo" then req.system = req.system .. " PRIMARY-MARK" end
                if ref == "cmpfb/one" then req.system = req.system .. " FALLBACK-ONE " .. string.rep("x", 10200) end
                if ref == "cmpfb/two" then req.system = req.system .. " FALLBACK-TWO" end
                return next()
            end)
            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then
                    SUMMARY_REQUEST = mare.json.encode({ system = req.system, messages = req.messages })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "## Summary\nFALLBACK-SUMMARY" } } }
                end
                REQUESTS[req.model.ref] = mare.json.encode({ system = req.system, messages = req.messages })
                error({ message = "quota", kind = "quota", retryable = false })
            end
            L:register_provider({ provider = "cmpfb", is_configured = function() return true end,
                models = { { model_id = "one", context_window = 100000, max_output = 4096 },
                           { model_id = "two", context_window = 100000, max_output = 4096 } },
                stream = function(req, sink)
                    REQUESTS[req.model.ref] = mare.json.encode({ system = req.system, messages = req.messages })
                    if req.model.id == "one" then error({ message = "quota", kind = "quota", retryable = false }) end
                    sink({ type = "text_delta", delta = "done" })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end })
        "###).await;
        let res = h.prompt("CURRENT", json!({})).await.unwrap();
        let (primary, one, two, compacted, maps, first, second, summary): (i64, i64, i64, i64, String, String, String, String) = eval(
            &h, r#"return BUILDS["faux/echo"] or 0, BUILDS["cmpfb/one"] or 0, BUILDS["cmpfb/two"] or 0,
                COMPACTED, (MAPS["faux/echo"] or 0) .. "," .. (MAPS["cmpfb/one"] or 0) .. "," .. (MAPS["cmpfb/two"] or 0),
                REQUESTS["cmpfb/one"] or "", REQUESTS["cmpfb/two"] or "", SUMMARY_REQUEST or """#,
        ).await;
        assert!(res["error"].is_null(), "{res}");
        assert_eq!((primary, one, two, compacted), (1, 1, 1, 1));
        assert_eq!(maps, "1,1,1", "each model resolves its overlay once");
        assert!(first.contains("PRIMARY-MARK") && first.contains("FALLBACK-ONE") && first.contains("FALLBACK-SUMMARY"));
        assert!(second.contains("PRIMARY-MARK") && second.contains("FALLBACK-TWO") && second.contains("FALLBACK-SUMMARY"));
        assert!(!second.contains("FALLBACK-ONE"), "fallback-only injection must not enter the shared baseline");
        assert!(!summary.contains("<analysis>"), "summary request must not ask for an analysis scratchpad");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn network_retry_reuses_the_prepared_request_and_build_hook() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(json!({ "plugins": {
            "llm": { "retries": 1, "retry_base_ms": 1 }, "compact": { "auto": false }
        } })).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"
            BUILDS, MAPS, REQUESTS = 0, 0, {}
            local apply = L.apply_params
            L.apply_params = function(self, ...) MAPS = MAPS + 1 return apply(self, ...) end
            C.cordis:on("request/build", function(req, next) BUILDS = BUILDS + 1 return next() end)
            L:provider("faux").stream = function(req, sink)
                REQUESTS[#REQUESTS + 1] = mare.json.encode({ system = req.system, messages = req.messages, tools = req.tools })
                if #REQUESTS == 1 then error({ message = "temporary", kind = "server", retryable = true }) end
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
        "#).await;
        let res = h.prompt("CURRENT", json!({})).await.unwrap();
        let (builds, maps, attempts, identical): (i64, i64, i64, bool) = eval(&h, "return BUILDS, MAPS, #REQUESTS, REQUESTS[1] == REQUESTS[2]").await;
        assert!(res["error"].is_null(), "{res}");
        assert_eq!((builds, maps, attempts, identical), (1, 1, 2, true));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn default_headroom_keeps_a_full_64k_output_reserve_with_a_128k_window() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (threshold, err): (Option<i64>, String) = eval(
            &h,
            r#"
            local threshold, err = K:threshold({ ref = "test/default-budget", context_window = 128000, max_output = 64000 })
            return threshold, tostring(err or "")
        "#,
        )
        .await;
        assert_eq!(
            threshold,
            Some(51200),
            "default budget must retain the full 64k output reserve with continuous 20% headroom (128000 - 64000 - 12800): {err}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn default_headroom_scales_for_small_windows_while_keeping_explicit_and_impossible_errors() {
    local(async {
        let env = TestEnv::new().await;
        // Only a user `models` max_output stays above half the window (llm/window.lua finalize).
        let cfg = json!({
            "models": {
                "small/impossible-msg": { "max_output": 4096 },
                "small/impossible-1": { "max_output": 4096 },
            },
            "plugins": {
                "compact": {
                    "model_thresholds": {
                        "small/override": { "headroom_tokens": 2048 },
                        "small/too-large": { "headroom_tokens": 32768 },
                    }
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());

        let result_json: String = eval(
            &h,
            r#"
            local out = {}
            local sent = 0
            L:register_provider({
                provider = "small",
                is_configured = function() return true end,
                models = {
                    { model_id = "w32k", context_window = 32000, max_output = 4096 },
                    { model_id = "w32768", context_window = 32768, max_output = 4096 },
                    { model_id = "w36865", context_window = 36865, max_output = 4096 },
                    { model_id = "override", context_window = 32768, max_output = 4096 },
                    { model_id = "too-large", context_window = 32768, max_output = 4096 },
                    { model_id = "impossible-msg", context_window = 4096, max_output = 4096 },
                    { model_id = "impossible-1", context_window = 4097, max_output = 4096 },
                },
                stream = function(_, sink)
                    sent = sent + 1
                    sink({ type = "text_delta", delta = "ok" })
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ok" } } }
                end,
            })

            local function prepare_err(ref)
                local msg = { { role = "user", content = { { type = "text", text = "hi" } } } }
                local ok, err = pcall(K.prepare_request, K, {
                    model = L:resolve(ref),
                    messages = msg,
                    system = "",
                    tools = {},
                }, msg)
                return ok, tostring(err or "")
            end

            local t32k = K:threshold(L:resolve("small/w32k"))
            local t32768 = K:threshold(L:resolve("small/w32768"))
            local t36865 = K:threshold(L:resolve("small/w36865"))
            local tovr = K:threshold(L:resolve("small/override"))
            local tbad = K:threshold(L:resolve("small/too-large"))
            local timsg = K:threshold(L:resolve("small/impossible-msg"))
            local ti1 = K:threshold(L:resolve("small/impossible-1"))
            local ok_bad, ebad = prepare_err("small/too-large")
            local ok_imsg, eimsg = prepare_err("small/impossible-msg")
            local ok_i1, ei1 = prepare_err("small/impossible-1")

            out.t32k = t32k
            out.t32768 = t32768
            out.t36865 = t36865
            out.tovr = tovr
            out.tbad_nil = tbad == nil and not ok_bad
            out.ebad = ebad
            out.timsg_nil = timsg == nil and not ok_imsg
            out.eimsg = eimsg
            out.ti1_nil = ti1 == nil and not ok_i1
            out.ei1 = ei1

            -- First real request on a 32k model and a window==headroom (32768) model must succeed.
            assert(L:set_model("small/w32k"))
            local r1 = K:prepare_request({
                model = L:current(),
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                system = "",
                tools = {},
            }, { { role = "user", content = { { type = "text", text = "hi" } } } })
            out.req_32k_ok = type(r1) == "table" and r1.compacted == false

            assert(L:set_model("small/w32768"))
            local r2 = K:prepare_request({
                model = L:current(),
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                system = "",
                tools = {},
            }, { { role = "user", content = { { type = "text", text = "hi" } } } })
            out.req_32768_ok = type(r2) == "table" and r2.compacted == false

            return mare.json.encode(out)
        "#,
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(v["t32k"], json!(22324), "{v}");
        assert_eq!(v["t32768"], json!(22938), "{v}");
        assert_eq!(v["t36865"], json!(26216), "{v}");
        assert_eq!(v["tovr"], json!(26624), "{v}");
        assert_eq!(v["tbad_nil"], json!(true), "{v}");
        assert!(v["ebad"].as_str().unwrap_or("").contains("no pressure budget"), "{v}");
        assert_eq!(v["timsg_nil"], json!(true), "{v}");
        assert!(v["eimsg"].as_str().unwrap_or("").contains("no message budget"), "{v}");
        assert_eq!(v["ti1_nil"], json!(true), "{v}");
        assert!(v["ei1"].as_str().unwrap_or("").contains("no pressure budget"), "{v}");
        assert_eq!(v["req_32k_ok"], json!(true), "{v}");
        assert_eq!(v["req_32768_ok"], json!(true), "{v}");

        // End-to-end prompt on the 32768-window model with default config must reach the provider.
        let prompt_res = h.prompt("hello small window", json!({})).await.unwrap();
        assert!(prompt_res["error"].is_null(), "small-window prompt must succeed: {prompt_res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn budgets_honor_output_cap_and_reject_nonfinite_values() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({ "plugins": { "compact": {
            "threshold_ratio": 1, "headroom_tokens": 10000, "stages": ["local"]
        } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (threshold, explicit, fallback, invalid, empty_tools): (i64, i64, i64, bool, i64) = eval(
            &h,
            r#"
            local model = { ref = "test/big", context_window = 300000, max_output = 64000 }
            local threshold = K:threshold(model)
            A:set_messages({ { role = "user", content = { { type = "text", text = "history" } } } })
            local history = A:list_messages().data
            local observed
            C.cordis:on("compact/before", function(ev) observed = ev.threshold return true end)
            K:prepare_request({ model = model, max_tokens = 80000, system = string.rep("x", 900000),
                messages = history, tools = {} }, history)
            local cfg = { threshold_ratio = 1, headroom_tokens = 10000, model_thresholds = {} }
            local metrics = require("compact.measure").create(C, cfg, { svc = {} })
            local fallback = assert(metrics.budgets({ ref = "test/default", context_window = 100000 })).pressure
            local invalid = true
            for _, value in ipairs({ 0/0, math.huge, -1, 1.5, "bad" }) do
                local b = metrics.budgets(model, value)
                invalid = invalid and b == nil
            end
            for _, name in ipairs({ "threshold_ratio", "threshold_tokens", "headroom_tokens", "summary_max_tokens" }) do
                local old = cfg[name]
                cfg[name] = 0/0
                invalid = invalid and not metrics.validate_config()
                cfg[name] = old
            end
            for _, value in ipairs({ 0, -1, 1.5, math.huge }) do
                cfg.summary_max_tokens = value
                invalid = invalid and not metrics.validate_config()
            end
            cfg.summary_max_tokens = nil
            for _, name in ipairs({ "ratio", "tokens", "headroom_tokens" }) do
                cfg.model_thresholds = { ["test/big"] = { [name] = 0/0 } }
                invalid = invalid and not metrics.validate_config()
            end
            local empty_tools = metrics.request_tokens({system = '', tools = {}, messages = mare.json.array()})
            return threshold, observed, fallback, invalid, empty_tools
        "#,
        )
        .await;
        assert_eq!(threshold, 226000);
        assert_eq!(explicit, 210000, "request max_tokens overrides the model reserve");
        assert_eq!(fallback, 73616, "missing output limit uses the 16384 catalog default");
        assert_eq!(empty_tools, 0, "an empty tools list adds no token overhead");
        assert!(invalid, "NaN, infinity, fractional and invalid caps or thresholds must be rejected");
        h.shutdown().await;
    })
    .await
}

/// Rejects requests with no remaining budget.
#[tokio::test]
async fn prepared_request_rejects_exhausted_pressure_and_unserializable_messages() {
    local(async {
        for mode in ["budget", "unserializable"] {
            let env = TestEnv::new().await;
            let mut builder = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session();
            if mode == "budget" {
                builder = builder.config(json!({ "plugins": { "compact": { "headroom_tokens": 32768 } } }));
            }
            let h = builder.build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "MODE", mode);
            if mode == "unserializable" {
                let (ok, error): (bool, String) = eval(
                    &h,
                    r#"
                    A:set_messages({{role = 'user', content = {{type = 'text', text = 'history'}}}})
                    local history = C.cordis:get('agent'):messages()
                    local messages = require('mare_lib').copy_deep(history)
                    messages[1].unsupported = function() end
                    local ok, err = pcall(K.prepare_request, K,
                        {model = L:current(), messages = messages, system = '', tools = {}}, history)
                    return ok, tostring(err)
                "#,
                )
                .await;
                assert!(!ok, "strict message validation must reject an unserializable field: {error}");
            }
            exec(
                &h,
                r#"
                SENT = 0
                C.cordis:on('request/build', function(req, next)
                    if MODE == 'budget' then req.max_tokens = req.model.context_window - 32768
                    else req.messages[1].unsupported = function() end end
                    return next()
                end)
                L:provider('faux').stream = function() SENT = SENT + 1; error('provider must not run') end
            "#,
            )
            .await;
            let result = h.prompt("input", json!({})).await.unwrap();
            assert!(!result["error"].is_null(), "{mode}: invalid request must fail: {result}");
            if mode == "budget" {
                assert!(result["error"]["message"].as_str().unwrap_or("").contains("pressure budget"), "{result}");
            }
            assert_eq!(eval::<i64>(&h, "return SENT").await, 0, "{mode}: provider must not be called");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn long_history_can_be_matched_rebuilt_and_measured_without_stack_expansion() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({ "watchdog_ms": 60000 }))
            .no_session()
            .build()
            .await;
        let (count, first, last, tokens, found): (i64, String, String, i64, i64) = eval(
            &h,
            r#"
            local lib = require("mare_lib")
            -- Edge cases: empty array vs object, object with integer key vs array, key-count mismatch, cycles.
            assert(not lib.equal_values(mare.json.array(), {}), "[] must not equal {}")
            assert(not lib.equal_values(mare.json.array({ "a" }), { [1] = "a" }), "array must not equal object")
            assert(not lib.equal_values({ x = 1 }, { x = 1, y = 2 }), "different key counts must not equal")
            assert(not lib.equal_values({ x = 1 }, { y = 1 }), "different keys must not equal")
            local ca, cb = {}, {}
            ca.self, cb.self = ca, cb
            assert(lib.equal_values(ca, cb), "matching cyclic tables must compare equal")
            local history = mare.json.array()
            for i = 1, 120001 do
                history[i] = { role = "user", content = { { type = "text", text = tostring(i) } } }
            end
            mare.task.sleep(1)
            local request = lib.copy_deep(history)
            mare.task.sleep(1)
            local found = lib.find_history(request, history)
            mare.task.sleep(1)
            local rebuilt = lib.replace_history(request, found, #history, history)
            mare.task.sleep(1)
            return #rebuilt, rebuilt[1].content[1].text, rebuilt[#rebuilt].content[1].text,
                lib.estimate_messages(rebuilt), found
        "#,
        )
        .await;
        assert_eq!((count, first.as_str(), last.as_str(), found), (120001, "1", "120001", 1));
        assert!(tokens > 120001);
        h.shutdown().await;
    })
    .await
}

/// Verify compact plugin config schema defaults (40k / 20k / 8192 / 4096 / 1024, plus
/// headroom, backoff, and retain_ratio) without overriding them.
#[tokio::test]
async fn compact_default_config_values_match_spec() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().builtins(&["compact"]).no_session();
        b.opts.load_init = true;
        let h = b.build().await;
        let vals: (i64, i64, i64, i64, i64, i64, i64, i64, f64) = eval(
            &h,
            r#"local keys = {
                 "plugins.compact.prune_protect_tokens",
                 "plugins.compact.prune_min_saving_tokens",
                 "plugins.compact.prune_tool_result_chars",
                 "plugins.compact.prune_head_chars",
                 "plugins.compact.prune_tail_chars",
                 "plugins.compact.headroom_tokens",
                 "plugins.compact.failure_backoff_ms",
                 "plugins.compact.failure_backoff_max_ms",
                 "plugins.compact.retain_ratio",
               }
               local d = mare.config_describe(keys)
               return d[keys[1]].default, d[keys[2]].default, d[keys[3]].default,
                      d[keys[4]].default, d[keys[5]].default, d[keys[6]].default,
                      d[keys[7]].default, d[keys[8]].default, d[keys[9]].default"#,
        )
        .await;
        assert_eq!(vals.0, 40_000, "prune_protect_tokens default");
        assert_eq!(vals.1, 20_000, "prune_min_saving_tokens default");
        assert_eq!(vals.2, 8_192, "prune_tool_result_chars default");
        assert_eq!(vals.3, 4_096, "prune_head_chars default");
        assert_eq!(vals.4, 1_024, "prune_tail_chars default");
        assert_eq!(vals.5, 32_768, "headroom_tokens default");
        assert_eq!(vals.6, 30_000, "failure_backoff_ms default");
        assert_eq!(vals.7, 600_000, "failure_backoff_max_ms default");
        assert!((vals.8 - 0.16).abs() < 1e-9, "retain_ratio default: {}", vals.8);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn default_headroom_scales_continuously_without_a_cliff_and_preserves_explicit_overrides() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "model_thresholds": {
                        "explicit/cliff-above": { "headroom_tokens": 32768 },
                        "explicit/m64k": { "headroom_tokens": 32768 },
                    }
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        global(&h, "K", h.service_table("compact").unwrap());

        let result_json: String = eval(
            &h,
            r#"
            local budget = require("compact.budget")
            local default_cfg = {
                threshold_ratio = 0.8,
                headroom_tokens = 32768,
                model_thresholds = {},
            }
            local function compute_default(window, max_output)
                return assert(budget.compute(default_cfg, {
                    ref = "test/m-" .. window .. "-" .. max_output,
                    context_window = window,
                    max_output = max_output,
                }, nil, false))
            end

            -- Old cliff boundary: message 40960 vs 40961 (with 16384 output reserve).
            local b40960 = compute_default(57344, 16384)
            local b40961 = compute_default(57345, 16384)

            -- 64k-class (64k window / 16k output -> 48k message) vs 32k-class (32k window / 4k output).
            local b32k = compute_default(32768, 4096)
            local b64k = compute_default(64000, 16000)

            -- Cap boundary where 0.2 * message meets 32768 (message = 163840).
            local bcap_below = compute_default(180223, 16384)
            local bcap_at = compute_default(180224, 16384)
            local bcap_above = compute_default(180225, 16384)

            -- Explicit global headroom_tokens = 32768 keeps the exact 32768 reserve without scaling.
            local b_explicit_global_64k = assert(budget.compute(default_cfg, {
                ref = "test/explicit-global-64k",
                context_window = 64000,
                max_output = 16000,
            }, nil, true))
            local b_explicit_global_128k = assert(budget.compute(default_cfg, {
                ref = "test/explicit-global-128k",
                context_window = 128000,
                max_output = 64000,
            }, nil, true))

            -- Live service thresholds match continuous scaling and preserve explicit overrides.
            local t40960 = K:threshold({ ref = "test/w40960", context_window = 57344, max_output = 16384 })
            local t40961 = K:threshold({ ref = "test/w40961", context_window = 57345, max_output = 16384 })
            local t32k = K:threshold({ ref = "test/w32k", context_window = 32768, max_output = 4096 })
            local t64k = K:threshold({ ref = "test/w64k", context_window = 64000, max_output = 16000 })
            local t_explicit_40961 = K:threshold({ ref = "explicit/cliff-above", context_window = 57345, max_output = 16384 })
            local t_explicit_64k = K:threshold({ ref = "explicit/m64k", context_window = 64000, max_output = 16000 })

            return mare.json.encode({
                b40960 = b40960,
                b40961 = b40961,
                b32k = b32k,
                b64k = b64k,
                bcap_below = bcap_below,
                bcap_at = bcap_at,
                bcap_above = bcap_above,
                b_explicit_global_64k = b_explicit_global_64k,
                b_explicit_global_128k = b_explicit_global_128k,
                t40960 = t40960,
                t40961 = t40961,
                t32k = t32k,
                t64k = t64k,
                t_explicit_40961 = t_explicit_40961,
                t_explicit_64k = t_explicit_64k,
            })
        "#,
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(v["b40960"]["headroom"], json!(8192), "{v}");
        assert_eq!(v["b40960"]["pressure"], json!(32768), "{v}");
        assert_eq!(v["b40961"]["headroom"], json!(8192), "{v}");
        assert_eq!(v["b40961"]["pressure"], json!(32769), "no cliff at message 40961: {v}");
        assert_eq!(v["b32k"]["pressure"], json!(22938), "{v}");
        assert_eq!(v["b64k"]["headroom"], json!(9600), "{v}");
        assert_eq!(v["b64k"]["pressure"], json!(38400), "64k model must not compact earlier than 32k: {v}");
        assert!(
            v["t64k"].as_i64().unwrap() > v["t32k"].as_i64().unwrap(),
            "64k model threshold must exceed 32k model threshold: {v}"
        );
        assert_eq!(v["t40960"], json!(32768), "{v}");
        assert_eq!(v["t40961"], json!(32769), "{v}");
        assert_eq!(v["bcap_below"]["headroom"], json!(32767), "{v}");
        assert_eq!(v["bcap_below"]["pressure"], json!(131072), "{v}");
        assert_eq!(v["bcap_at"]["headroom"], json!(32768), "{v}");
        assert_eq!(v["bcap_at"]["pressure"], json!(131072), "{v}");
        assert_eq!(v["bcap_above"]["headroom"], json!(32768), "{v}");
        assert_eq!(v["bcap_above"]["pressure"], json!(131073), "{v}");
        assert_eq!(v["b_explicit_global_64k"]["pressure"], json!(15232), "explicit global headroom must stay exact: {v}");
        assert_eq!(v["b_explicit_global_128k"]["pressure"], json!(31232), "explicit global headroom must stay exact: {v}");
        assert_eq!(v["t_explicit_40961"], json!(8193), "explicit per-model headroom must remain exact: {v}");
        assert_eq!(v["t_explicit_64k"], json!(15232), "explicit per-model headroom must remain exact: {v}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn local_auto_compaction_reuses_prepared_system_and_tools_without_rebuilding() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": base + 2700,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "stages": ["local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, &long_history(8)).await;
        exec(
            &h,
            r###"
            COMPACTING = false
            REBUILT_SYSTEM, REBUILT_TOOLS = 0, 0
            SUMMARY_SYSTEM, SUMMARY_TOOLS = nil, nil
            SENT_SYSTEM, SENT_TOOLS = nil, nil
            COMPACTED = 0

            local ctx_svc = C.cordis:get("context")
            local orig_system_prompt = ctx_svc.system_prompt
            ctx_svc.system_prompt = function(self, ...)
                if COMPACTING then REBUILT_SYSTEM = REBUILT_SYSTEM + 1 end
                return orig_system_prompt(self, ...)
            end

            local tools_svc = C.cordis:get("tools")
            local orig_definitions = tools_svc.definitions
            tools_svc.definitions = function(self, ...)
                if COMPACTING then REBUILT_TOOLS = REBUILT_TOOLS + 1 end
                return orig_definitions(self, ...)
            end

            C.cordis:on("compact/before", function() COMPACTING = true end)
            C.cordis:on("compact/completed", function(ev)
                COMPACTING = false
                if ev.status == "completed" then COMPACTED = COMPACTED + 1 end
            end)

            C.cordis:on("request/build", function(req, next)
                req.system = req.system .. "\nLOCAL-HOOK-SYSTEM " .. string.rep("sys-extra ", 350)
                if #req.tools > 1 then
                    table.remove(req.tools)
                end
                if #req.tools > 0 then
                    req.tools[1].description = "LOCAL-HOOK-TOOL-DESC"
                end
                req.tools[#req.tools + 1] = { type = "hosted", name = "local_hook_hosted_tool" }
                return next()
            end)

            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then
                    SUMMARY_SYSTEM = req.system
                    SUMMARY_TOOLS = mare.json.encode(req.tools)
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "## Summary\nLOCAL-PREPARED-SUMMARY" } } }
                end
                SENT_SYSTEM = req.system
                SENT_TOOLS = mare.json.encode(req.tools)
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
        "###,
        )
        .await;
        let res = h.prompt("CURRENT-INPUT", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let (compacted, rebuilt_sys, rebuilt_tools, sys_eq, tools_eq, sum_sys, sum_tools): (
            i64,
            i64,
            i64,
            bool,
            bool,
            String,
            String,
        ) = eval(
            &h,
            r#"return COMPACTED, REBUILT_SYSTEM, REBUILT_TOOLS,
                SUMMARY_SYSTEM == SENT_SYSTEM, SUMMARY_TOOLS == SENT_TOOLS,
                SUMMARY_SYSTEM or "", SUMMARY_TOOLS or """#,
        )
        .await;
        assert_eq!(compacted, 1, "local auto compaction must run");
        assert!(sys_eq, "local summary must reuse prepared request system prompt; summary_system={sum_sys}");
        assert!(tools_eq, "local summary must reuse prepared request tools; summary_tools={sum_tools}");
        assert_eq!(rebuilt_sys, 0, "local summary must not call context:system_prompt() when S.prepared matches");
        assert_eq!(rebuilt_tools, 0, "local summary must not call tools:definitions() when S.prepared matches");

        // Also verify `fits_budget` reuses `S.prepared` when the model matches and falls back to
        // rebuilding for a different model ref (e.g. a separate configured `summary_model`).
        let (same_fits, same_rebuilt, other_fits, other_rebuilt): (bool, i64, bool, i64) = eval(
            &h,
            r#"
            local rebuilt = 0
            local prepared_sys = string.rep("p", 4000)
            local S = {
                prepared = {
                    model = { ref = "faux/echo" },
                    system = prepared_sys,
                    tools = { { type = "hosted", name = "prepared_only" } },
                },
                svc = {
                    context = {
                        system_prompt = function()
                            rebuilt = rebuilt + 1
                            return "tiny"
                        end,
                    },
                    tools = {
                        definitions = function()
                            rebuilt = rebuilt + 1
                            return {}
                        end,
                    },
                },
            }
            local Z = require("compact.stages.summarize")({
                ctx = {},
                cfg = {},
                S = S,
                tokens = mare.text.tokens,
                msg_tokens = require("mare_lib").message_tokens,
                estimate = require("mare_lib").estimate_messages,
                budgets = function() return { window = 500, headroom = 100 } end,
                prompts = { SYSTEM = "sys" },
            })
            local units = { { { role = "user", content = { { type = "text", text = "hi" } } } } }
            local same_fits = Z.fits_budget({ ref = "faux/echo", max_output = 100 }, {}, units, "sum")
            local same_rebuilt = rebuilt
            local other_fits = Z.fits_budget({ ref = "faux/other", max_output = 100 }, {}, units, "sum")
            local other_rebuilt = rebuilt
            return same_fits, same_rebuilt, other_fits, other_rebuilt
        "#,
        )
        .await;
        assert!(!same_fits, "fits_budget must account for the oversized prepared system prompt");
        assert_eq!(same_rebuilt, 0, "fits_budget must not rebuild system/tools when S.prepared matches");
        assert!(other_fits, "fits_budget must rebuild for a different summary model ref");
        assert_eq!(other_rebuilt, 2, "fits_budget must rebuild system and tools for a non-matching model");
        h.shutdown().await;
    })
    .await
}

/// #715: Local compaction preflight must select dropped/trimmed units in linear time O(N)
/// while preserving identical retained suffix, dropped units, trimming, and tool-pairing checks.
#[tokio::test]
async fn summarize_preflight_scales_linearly_with_identical_retained_suffix() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        expose(&h);
        let report_json: String = eval(
            &h,
            r###"
            local lib = require("mare_lib")
            local function run_case(n_pairs)
                local msg_token_calls = 0
                local captured_req
                local real_msg_tokens = lib.message_tokens
                local function counted_msg_tokens(m)
                    msg_token_calls = msg_token_calls + 1
                    return real_msg_tokens(m)
                end
                local function counted_estimate(msgs)
                    local n = 0
                    for _, m in ipairs(msgs) do
                        n = n + counted_msg_tokens(m)
                    end
                    return n
                end
                local Z = require("compact.stages.summarize")({
                    ctx = {
                        bus = {
                            waterfall = function(_, _, v) return v end,
                        },
                        llm = {
                            current = function() return { ref = "faux/echo", max_output = 100 } end,
                            complete = function(_, req)
                                captured_req = req
                                return {
                                    stop_reason = "stop",
                                    content = { { type = "text", text = "## Goal\nCompleted the work cleanly across modules." } },
                                }
                            end,
                            text_of = function(_, res) return res.content[1].text end,
                        },
                    },
                    cfg = { summary_max_tokens = 100 },
                    S = { svc = {} },
                    tokens = mare.text.tokens,
                    msg_tokens = counted_msg_tokens,
                    estimate = counted_estimate,
                    budgets = function() return { window = 2600, headroom = 100 } end,
                    prompts = { SYSTEM = "sys" },
                })
                local big_err = string.rep("E", 2600)
                local units = {}
                for i = 1, n_pairs do
                    local cid = "call-" .. i
                    units[#units + 1] = {
                        { role = "user", content = { { type = "text", text = "turn " .. i .. " ask" } } },
                    }
                    units[#units + 1] = {
                        {
                            role = "assistant",
                            content = {
                                { type = "tool_call", id = cid, name = "bash", arguments = { command = "echo " .. i } },
                            },
                        },
                        {
                            role = "tool_result",
                            tool_call_id = cid,
                            is_error = true,
                            content = { { type = "text", text = big_err } },
                        },
                    }
                end
                local t0 = mare.task.now()
                local summary, dropped = Z.summarize({}, units, "## Goal\nsummarize")
                local elapsed_ms = mare.task.now() - t0
                assert(type(summary) == "string" and summary:find("Completed the work", 1, true), tostring(dropped))

                -- Verify tool pairing and trimming in retained request messages
                local seen_calls, seen_results, trimmed_count = {}, {}, 0
                for _, m in ipairs(captured_req.messages) do
                    if m.role == "assistant" then
                        for _, b in ipairs(m.content or {}) do
                            if b.type == "tool_call" then
                                seen_calls[b.id] = true
                            end
                        end
                    elseif m.role == "tool_result" then
                        seen_results[m.tool_call_id] = true
                        for _, b in ipairs(m.content or {}) do
                            if b.type == "text" and b.text:find("characters omitted", 1, true) then
                                trimmed_count = trimmed_count + 1
                            end
                        end
                    end
                end
                for id in pairs(seen_calls) do
                    assert(seen_results[id], "missing result for retained call " .. id)
                end
                for id in pairs(seen_results) do
                    assert(seen_calls[id], "orphan result in retained messages " .. id)
                end
                assert(trimmed_count > 0, "expected trimmed tool results")

                -- Verify invalid_history still fails immediately without dropping
                local bad_units = {
                    { { role = "assistant", content = { { type = "tool_call", id = "orphan", name = "ls", arguments = {} } } } },
                    { { role = "user", content = { { type = "text", text = string.rep("x", 12000) } } } },
                }
                local bad_s, _, bad_kind = Z.summarize({}, bad_units, "## Goal\nsummarize")
                assert(bad_s == nil and bad_kind == "invalid_history", tostring(bad_kind))

                local total_msgs = n_pairs * 3
                return {
                    n_units = #units,
                    total_msgs = total_msgs,
                    dropped_units = #dropped,
                    retained_msgs = #captured_req.messages,
                    msg_token_calls = msg_token_calls,
                    calls_per_msg = msg_token_calls / total_msgs,
                    elapsed_ms = elapsed_ms,
                }
            end

            local small = run_case(100) -- 200 units, 300 msgs
            local large = run_case(800) -- 1600 units, 2400 msgs
            return mare.json.encode({ small = small, large = large })
        "###,
        )
        .await;
        eprintln!("[bench #715] {report_json}");
        let v: serde_json::Value = serde_json::from_str(&report_json).unwrap();
        let small = &v["small"];
        let large = &v["large"];
        assert_eq!(small["retained_msgs"], large["retained_msgs"], "same budget retains identical tail: {report_json}");
        let calls_per_msg = large["calls_per_msg"].as_f64().unwrap();
        assert!(
            calls_per_msg <= 12.0,
            "preflight must scale linearly (<= 12 msg_token calls/msg, got {calls_per_msg:.1}): {report_json}"
        );
        h.shutdown().await;
    })
    .await
}

/// #715 edge parity: prefix drops (`start > 1`) followed by `invalid_history`,
/// combined `trim_result` + `strip_images` ordering, and duplicate/cross-unit tool_call IDs.
#[tokio::test]
async fn summarize_preflight_handles_prefix_drop_invalid_history_and_image_trim_parity() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        let out_json: String = eval(
            &h,
            r###"
            local lib = require("mare_lib")
            local function make_summarizer(fail_first_with_image, budget_window)
                local captured_reqs = {}
                local captured_err
                local attempt = 0
                local Z = require("compact.stages.summarize")({
                    ctx = {
                        bus = {
                            waterfall = function(_, event, v)
                                if event == "compact/summary-error" and type(v) == "table" then
                                    captured_err = v
                                end
                                return v
                            end,
                        },
                        llm = {
                            current = function() return { ref = "faux/echo", max_output = 100 } end,
                            complete = function(_, req)
                                attempt = attempt + 1
                                captured_reqs[#captured_reqs + 1] = req
                                if fail_first_with_image and attempt == 1 then
                                    return {
                                        stop_reason = "error",
                                        error = "image limit exceeded",
                                        error_kind = "image_limit",
                                    }
                                end
                                return {
                                    stop_reason = "stop",
                                    content = { { type = "text", text = "## Goal\nSummary ok." } },
                                }
                            end,
                            text_of = function(_, res) return res.content[1].text end,
                        },
                    },
                    cfg = { summary_max_tokens = 100 },
                    S = { svc = {} },
                    tokens = mare.text.tokens,
                    msg_tokens = lib.message_tokens,
                    estimate = function(msgs)
                        local n = 0
                        for _, m in ipairs(msgs) do n = n + lib.message_tokens(m) end
                        return n
                    end,
                    budgets = function() return { window = budget_window, headroom = 100 } end,
                    prompts = { SYSTEM = "sys" },
                })
                return Z, captured_reqs, function() return captured_err end
            end

            -- 1. Dropping Unit 1 (start = 2 > 1) makes Unit 2's reused "dup-orphan" tool_call invalid.
            --    Unit 1 must drop before invalid_history_error() runs (otherwise ipairs(units[2]) gets nil).
            local Z1, _, get_err1 = make_summarizer(false, 2200)
            local prefix_units = {
                {
                    { role = "assistant", content = { { type = "tool_call", id = "dup-orphan", name = "ls", arguments = { pad = string.rep("A", 12000) } } } },
                    { role = "tool_result", tool_call_id = "dup-orphan", content = { { type = "text", text = "ok-1" } } },
                },
                {
                    { role = "assistant", content = { { type = "tool_call", id = "dup-orphan", name = "ls", arguments = {} } } },
                    { role = "user", content = { { type = "text", text = "small-tail" } } },
                },
            }
            local s1, err1, kind1 = Z1.summarize({}, prefix_units, "## Goal\nsummarize")
            assert(s1 == nil and kind1 == "invalid_history", tostring(kind1))
            assert(err1 == "summary request has a tool call without a result: dup-orphan", tostring(err1))
            local ev1 = get_err1()
            assert(ev1 ~= nil and ev1.kind == "invalid_history" and ev1.error == err1)

            -- 2. tool_result with BOTH image block AND >2000-char text: trim_result runs BEFORE strip_images
            --    so both "[... N characters omitted ...]" AND "[image omitted during compaction]" are preserved.
            local Z2, reqs2 = make_summarizer(true, 2600)
            local img_trim_units = {
                { { role = "user", content = { { type = "text", text = string.rep("P", 12000) } } } },
                {
                    { role = "assistant", content = { { type = "tool_call", id = "c-img", name = "read", arguments = {} } } },
                    {
                        role = "tool_result",
                        tool_call_id = "c-img",
                        is_error = true,
                        content = {
                            { type = "image", media_type = "image/png", data = "AAA=" },
                            { type = "text", text = string.rep("T", 12000) },
                        },
                    },
                },
            }
            local s2, _, err2 = Z2.summarize({}, img_trim_units, "## Goal\nsummarize")
            assert(type(s2) == "string", tostring(err2))
            local final_req = reqs2[#reqs2]
            local saw_omitted_chars, saw_omitted_img = false, false
            for _, m in ipairs(final_req.messages) do
                if m.role == "tool_result" then
                    for _, b in ipairs(m.content or {}) do
                        if b.type == "text" then
                            if b.text:find("characters omitted", 1, true) then saw_omitted_chars = true end
                            if b.text:find("[image omitted during compaction]", 1, true) then saw_omitted_img = true end
                        end
                    end
                end
            end
            assert(saw_omitted_chars and saw_omitted_img, "expected both trim and stripped image markers")

            -- 3. Duplicate tool_call IDs + cross-unit call->result: dropping unit 1 drops its call/result
            --    (and expires any later-unit result owned by unit 1) while retaining unit 2's latest pair.
            local Z3, reqs3 = make_summarizer(false, 2500)
            local dup_units = {
                {
                    { role = "assistant", content = { { type = "tool_call", id = "dup-id", name = "ls", arguments = { p = string.rep("D", 12000) } }, { type = "tool_call", id = "cross-id", name = "ls", arguments = {} } } },
                    { role = "tool_result", tool_call_id = "dup-id", content = { { type = "text", text = "dropped dup 1" } } },
                },
                {
                    { role = "tool_result", tool_call_id = "cross-id", content = { { type = "text", text = "cross unit result" } } },
                    { role = "assistant", content = { { type = "tool_call", id = "dup-id", name = "ls", arguments = { p = 2 } } } },
                    { role = "tool_result", tool_call_id = "dup-id", content = { { type = "text", text = "kept result 2" } } },
                },
            }
            local s3, dropped3 = Z3.summarize({}, dup_units, "## Goal\nsummarize")
            assert(type(s3) == "string" and #dropped3 >= 1, "expected unit 1 dropped: " .. tostring(#(dropped3 or {})))
            local kept_results = 0
            for _, m in ipairs(reqs3[#reqs3].messages) do
                if m.role == "tool_result" then
                    kept_results = kept_results + 1
                    assert(m.content[1].text == "kept result 2", tostring(m.content[1].text))
                end
            end
            assert(kept_results == 1, "expected 1 retained result, got " .. tostring(kept_results))

            return mare.json.encode({ ok = true })
            "###,
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["ok"], true, "{v}");
        h.shutdown().await;
    })
    .await
}

/// Regression (#1046): auto-compaction pressure calibrates provider usage with local delta
/// (`measured + (local_used - local_at_usage)`) so dense code/CJK + trailing tool result growth
/// triggers compaction even when `max(local_used, measured)` is still below the threshold.
#[tokio::test]
async fn calibrated_provider_usage_plus_local_growth_triggers_auto_compaction() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(
            env.cwd.join("dense.txt"),
            "中文密集代码测试 const fn αβγ() -> usize { 42 }\n".repeat(35),
        )
        .unwrap();
        let base = super::stages::overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": base + 2000,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "stages": ["local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            &format!(
                r###"
                COMPACTED, SENT = 0, {{}}
                C.cordis:on("compact/completed", function(ev)
                    if ev.reason == "auto" and ev.status == "completed" then
                        COMPACTED = COMPACTED + 1
                    end
                end)
                local turn = 0
                local base = {base}
                L:provider("faux").stream = function(req, sink)
                    if req.purpose == "compact" then
                        return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "## Summary\nCALIBRATED-SUMMARY" }} }} }}
                    end
                    turn = turn + 1
                    SENT[turn] = mare.json.encode(req.messages)
                    if turn == 1 then
                        return {{
                            role = "assistant",
                            stop_reason = "tool_use",
                            content = {{ {{ type = "tool_call", id = "c1", name = "read", arguments = {{ path = "dense.txt" }} }} }},
                            usage = {{ input = base + 1700, output = 100, cache_read = 0, cache_write = 0 }},
                        }}
                    end
                    sink({{ type = "text_delta", delta = "done" }})
                    return {{
                        role = "assistant",
                        stop_reason = "stop",
                        content = {{ {{ type = "text", text = "done" }} }},
                        usage = {{ input = 50, output = 10, cache_read = 0, cache_write = 0 }},
                    }}
                end
                "###
            ),
        )
        .await;

        let res = h.prompt("inspect dense.txt", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let (compacted, second_req): (i64, String) =
            eval(&h, "return COMPACTED, SENT[2] or ''").await;
        assert_eq!(
            compacted, 1,
            "measured (base+1800) + trailing tool_result (~400) > base+2000 must trigger auto-compaction"
        );
        assert!(
            second_req.contains("CALIBRATED-SUMMARY"),
            "second request must carry the calibrated compaction summary: {second_req}"
        );
        h.shutdown().await;
    })
    .await
}

/// Regression (#1046): shrinking overhead (`usage_overhead_epoch` via `mcp/changed`) or
/// unloading tools (`usage_tools_rev` via tool disposal) invalidates stale provider usage so
/// `prepare_request` falls back to `local_used` instead of triggering early compaction.
#[tokio::test]
async fn shrinking_overhead_or_unloading_tools_invalidates_stale_provider_usage() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        for mode in ["tools_rev", "overhead_epoch"] {
            let cfg = json!({ "plugins": { "compact": {
                "threshold_tokens": base + 2000,
                "keep_recent_tokens": 1,
                "recent_user_tokens": 0,
                "stages": ["local"]
            } } });
            let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "T", h.service_table("tools").unwrap());
            global(&h, "MODE", mode);
            exec(
                &h,
                &format!(
                    r###"
                    COMPACTED = 0
                    C.cordis:on("compact/started", function(ev)
                        if ev.reason == "auto" then COMPACTED = COMPACTED + 1 end
                    end)
                    local base = {base}
                    local dispose_big_tool = nil
                    if MODE == "tools_rev" then
                        dispose_big_tool = T:register("big_ephemeral_tool", {{
                            description = "ephemeral " .. string.rep("schema ", 800),
                            parameters = {{ type = "object", properties = {{}} }},
                            execute = function() return {{ content = "ok" }} end,
                        }})
                    end
                    local turn = 0
                    L:provider("faux").stream = function(req, sink)
                        if req.purpose == "compact" then
                            return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "## Summary\nUNEXPECTED" }} }} }}
                        end
                        turn = turn + 1
                        sink({{ type = "text_delta", delta = "ok" }})
                        return {{
                            role = "assistant",
                            stop_reason = "stop",
                            content = {{ {{ type = "text", text = "ok" }} }},
                            usage = {{ input = base + 4500, output = 50, cache_read = 0, cache_write = 0 }},
                        }}
                    end
                    function SHRINK()
                        if MODE == "tools_rev" and dispose_big_tool then
                            dispose_big_tool()
                            dispose_big_tool = nil
                        elseif MODE == "overhead_epoch" then
                            C.cordis:emit("mcp/changed", {{}})
                        end
                    end
                    "###
                ),
            )
            .await;

            let r1 = h.prompt("turn 1", json!({})).await.unwrap();
            assert!(r1["error"].is_null(), "{mode} turn 1: {r1}");
            assert_eq!(eval::<i64>(&h, "return COMPACTED").await, 0, "{mode}: turn 1 precondition");

            exec(&h, "SHRINK()").await;
            let r2 = h.prompt("tiny follow-up", json!({})).await.unwrap();
            assert!(r2["error"].is_null(), "{mode} turn 2: {r2}");
            assert_eq!(
                eval::<i64>(&h, "return COMPACTED").await,
                0,
                "{mode}: stale provider usage must be invalidated rather than triggering early compaction"
            );
            h.shutdown().await;
        }
    })
    .await
}

/// #1081: Out-of-order parallel `tool_result` completion in stored agent history must still
/// match the `repair_tool_order`-canonicalized `baseline_history` in `compact:prepare_request` and
/// run automatic compaction instead of skipping with a mapping warning.
#[tokio::test]
async fn out_of_order_parallel_tool_results_still_auto_compact() {
    local(async {
        let env = TestEnv::new().await;
        let base = super::stages::overhead(&env).await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": base + 2500,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r###"
            COMPACTED, SKIP_NOTICES, SENT_ORDER, COMPACT_EVENTS = 0, 0, "", {}
            C.cordis:on("compact/completed", function(ev)
                COMPACT_EVENTS[#COMPACT_EVENTS + 1] = mare.json.encode(ev)
                if ev.reason == "auto" and ev.status == "completed" then COMPACTED = COMPACTED + 1 end
            end)
            C.cordis:on("host/notice", function(ev)
                if type(ev) == "table" and tostring(ev.text or ""):find("cannot be mapped uniquely", 1, true) then
                    SKIP_NOTICES = SKIP_NOTICES + 1
                end
            end)
            local pad = string.rep("out of order parallel tool result content ", 80)
            A:set_messages({
                { role = "user", content = { { type = "text", text = "old prompt 1 " .. string.rep("words ", 1200) } } },
                { role = "assistant", content = { { type = "text", text = "ack 1" } } },
                { role = "user", content = { { type = "text", text = "old prompt 2 " .. string.rep("words ", 1200) } } },
                { role = "assistant", content = { { type = "text", text = "ack 2" } } },
                { role = "user", content = { { type = "text", text = "old prompt 3" } } },
                {
                    role = "assistant",
                    content = {
                        { type = "tool_call", id = "call_1", name = "echo", arguments = { x = 1 } },
                        { type = "tool_call", id = "call_2", name = "echo", arguments = { x = 2 } },
                    },
                },
                -- Stored in reverse completion order (call_2 finished before call_1).
                { role = "tool_result", tool_call_id = "call_2", tool_name = "echo", content = { { type = "text", text = "second:" .. pad } } },
                { role = "tool_result", tool_call_id = "call_1", tool_name = "echo", content = { { type = "text", text = "first:" .. pad } } },
                { role = "assistant", content = { { type = "text", text = "previous turn done" } } },
            })
            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "## Summary\nPARALLEL-COMPACTED" } } }
                end
                SENT_ORDER = mare.json.encode(req.messages)
                sink({ type = "text_delta", delta = "done" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
            end
            "###,
        )
        .await;
        let res = h.prompt("CURRENT", json!({})).await.unwrap();
        let (compacted, skips, sent, events): (i64, i64, String, String) =
            eval(&h, "return COMPACTED, SKIP_NOTICES, SENT_ORDER, table.concat(COMPACT_EVENTS, ';')").await;
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(skips, 0, "out-of-order parallel tool_results must not trigger mapping skip notice");
        assert_eq!(compacted, 1, "auto-compaction must run once (events={events})");
        assert!(sent.contains("PARALLEL-COMPACTED") && sent.contains("CURRENT"), "compacted history must reach provider: {sent}");
        h.shutdown().await;
    })
    .await
}

/// #1082: Codex measured/input context windows (e.g. `/codex/models` 272k) must not deduct
/// `default_max_output = 128k`, and fallback `max_output_default` reserve must stay bounded.
#[tokio::test]
async fn measured_codex_window_and_default_max_output_avoid_double_deduction() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (codex_limit, codex_reserved, codex_mapped_measured, fallback_reserved, explicit_thresh): (
            i64,
            i64,
            bool,
            i64,
            i64,
        ) = eval(
            &h,
            r#"
            local budget = require("compact.budget")
            local codex = require("provider-openai.codex_models")
            local mapped = codex.entry({ slug = "gpt-6.3-astra", context_window = 272000 })
            local cfg = { threshold_ratio = 0.8, headroom_tokens = 32768, model_thresholds = {} }
            local cb = assert(budget.compute(cfg, {
                ref = "openai/gpt-6.3-astra",
                context_window = mapped.context_window,
                context_window_measured = mapped.context_window_measured,
                max_output = 128000,
                max_output_default = true,
            }, nil, true))
            local fb = assert(budget.compute(cfg, {
                ref = "openai/custom-default",
                context_window = 200000,
                max_output = 128000,
                max_output_default = true,
            }, nil, true))
            local explicit_cfg = { threshold_ratio = 0.8, threshold_tokens = 230000, headroom_tokens = 32768, model_thresholds = {} }
            local exp_b = assert(budget.compute(explicit_cfg, {
                ref = "openai/gpt-6.3-astra",
                context_window = 272000,
                context_window_measured = true,
                max_output = 128000,
                max_output_default = true,
            }, nil, true))
            return cb.limit, cb.reserved, mapped.context_window_measured == true, fb.reserved, exp_b.limit
            "#,
        )
        .await;
        assert!(codex_mapped_measured, "codex_models.entry must mark context_window_measured");
        assert_eq!(codex_reserved, 0, "measured input window must not reserve default_max_output");
        assert_eq!(codex_limit, 217600, "272k measured window must trigger at 80% (~217.6k)");
        assert_eq!(fallback_reserved, 16384, "synthesized fallback max_output_default must cap reserve at 16384");
        assert_eq!(explicit_thresh, 230000, "explicit threshold_tokens=230000 must not be clamped to 115k");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn summary_budget_measured_window_and_per_model_ratio_precedence() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        expose(&h);
        let (measured_input_budget, measured_out_cap, unmeasured_input_budget, per_ratio_limit): (i64, i64, i64, i64) =
            eval(
                &h,
                r#"
            local budget = require("compact.budget")
            local cfg = {
                threshold_ratio = 0.8,
                threshold_tokens = 150000,
                headroom_tokens = 32768,
                summary_max_tokens = 16000,
                model_thresholds = {
                    ["openai/per-ratio"] = { ratio = 0.5 },
                },
            }
            local measured_model = {
                ref = "openai/measured",
                context_window = 272000,
                context_window_measured = true,
                max_output = 128000,
            }
            local mb = assert(budget.compute(cfg, measured_model, nil, true))
            local ms = assert(budget.summary(cfg, measured_model, mb))

            local unmeasured_model = {
                ref = "openai/unmeasured",
                context_window = 200000,
                max_output = 32000,
            }
            local ub = assert(budget.compute(cfg, unmeasured_model, nil, true))
            local us = assert(budget.summary(cfg, unmeasured_model, ub))

            local ratio_model = {
                ref = "openai/per-ratio",
                context_window = 200000,
                max_output = 20000,
            }
            local rb = assert(budget.compute(cfg, ratio_model, nil, true))
            return ms.input_budget, ms.out_cap, us.input_budget, rb.limit
            "#,
            )
            .await;
        assert_eq!(measured_out_cap, 16000);
        assert_eq!(
            measured_input_budget, 272000,
            "context_window_measured == true must not double-subtract summary out_cap from input_budget"
        );
        assert_eq!(unmeasured_input_budget, 200000 - 16000);
        assert_eq!(
            per_ratio_limit, 100000,
            "per-model ratio (0.5 * 200k = 100k) must take precedence over global threshold_tokens (150k)"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn request_tokens_handles_over_100_multi_property_tools_above_strict_json_node_cap() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        expose(&h);
        let (ok_req, err_or_tools_tok, expected_tools_tok): (bool, String, i64) = eval(
            &h,
            r#"
            local tools = {}
            for i = 1, 120 do
                local props = {}
                for p = 1, 30 do
                    props["field_" .. p] = { type = "string", description = "param " .. p }
                end
                tools[i] = {
                    name = "tool_" .. i,
                    description = "multi-property tool " .. i,
                    parameters = { type = "object", properties = props, required = { "field_1" } },
                }
            end
            local cm = require("compact.measure").create(C.cordis, {}, { svc = {} })
            local ok_req, total_or_err, breakdown = pcall(cm.request_tokens, {
                system = "sys",
                tools = tools,
                messages = mare.json.array(),
            })
            return ok_req, ok_req and tostring(breakdown.tools) or tostring(total_or_err), mare.text.tokens(tools)
            "#,
        )
        .await;
        assert!(ok_req, "request_tokens failed on 120 multi-property tools: {err_or_tools_tok}");
        assert_eq!(err_or_tools_tok.parse::<i64>().unwrap(), expected_tools_tok);
        h.shutdown().await;
    })
    .await
}
