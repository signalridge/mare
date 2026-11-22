use super::*;

/// Failure modes replace nothing (dsh manual-compaction.spec.ts): an empty or truncated summary,
/// a cancel mid-summary, and a second compaction while one runs; a summarizer that calls a tool
/// despite tool_choice = none is retried once without tools.
#[tokio::test]
async fn failed_cancelled_or_concurrent_compactions_replace_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let script = json!([
            { "text": "   " },
            { "text": "## Summary\ncut off", "stop": "length" },
            { "text": format!("## Summary\n{}", "slow summary that gets cancelled ".repeat(60)), "delay_ms": 50 },
            { "tool_calls": [{ "name": "ls", "arguments": {} }] },
            { "text": "## Summary\nAFTER-TOOL-RETRY" }
        ]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        exec(&h, r#"local m = A:list_messages().data m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } } A:set_messages(m)"#).await;
        global(&h, "K", h.service_table("compact").unwrap());
        for want in ["empty", "token cap"] {
            let (ok, err, n): (bool, String, i64) =
                eval(&h, "local ok, e = pcall(K.run, K) return ok and e.status == 'compacted', tostring(e), #A:list_messages().data").await;
            assert!(!ok && err.contains(want), "{want}: {err}");
            assert_eq!(n, 7, "{want}: history untouched");
        }
        let (ok, concurrent, n): (bool, String, i64) = eval(
            &h,
            r#"local second
               local t = mare.task.spawn(function() mare.task.sleep(20) local _, e = pcall(K.run, K) second = e K:cancel() end)
               local ok = pcall(K.run, K)
               t:wait()
               return ok == true, tostring(second), #A:list_messages().data"#,
        )
        .await;
        assert!(!ok, "the cancelled compaction failed");
        assert!(concurrent.contains("already compacting"), "{concurrent}");
        assert_eq!(n, 7, "cancelled: history untouched");
        let (ok, text): (bool, String) = eval(&h, "local r = K:run() return r.status == 'compacted', mare.json.encode(A:list_messages().data)").await;
        assert!(ok && text.contains("AFTER-TOOL-RETRY"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// Failed candidates never enter the session log, and resuming sees the original messages.
#[tokio::test]
async fn oversized_candidates_are_not_persisted() {
    local(async {
        let env = TestEnv::new().await;
        let too_long = json!({ "text": "large summary ".repeat(400) });
        let script = json!([{ "text": "first answer" }, { "text": "second answer" },
            too_long, too_long, too_long]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1,
            "recent_user_tokens": 0, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first request ".repeat(30), json!({})).await.unwrap();
        h.prompt(&"second request ".repeat(30), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, before, after, path): (bool, String, String, String) = eval(
            &h,
            r#"
            local before = mare.json.encode(A:list_messages().data)
            local ok, res = pcall(K.run, K)
            return ok and res.status == "compacted", before, mare.json.encode(A:list_messages().data), S:info().path"#,
        )
        .await;
        assert!(!ok);
        assert_eq!(after, before, "rejected summaries do not replace history");
        h.shutdown().await;
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(!raw.lines().any(|line| line.contains(r#""type":"compaction""#)), "no rejected candidate is recorded");
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
        assert_eq!(resumed, before, "resume rebuilds the original history");
        h.shutdown().await;
    })
    .await
}

/// A replacement stage can leave the count above threshold; repeated transforms of the same
/// context must not call it again, while a growing context becomes eligible again.
#[tokio::test]
async fn auto_compaction_waits_for_context_growth() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": base + 10,
            "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;
        let (initial, unchanged, grown): (i64, i64, i64) = eval(&h, r#"
            COUNT = 0
            K:register_stage("local", function() COUNT = COUNT + 1 return true end, { summary = true })
            A:set_messages({ { role = "user", content = { { type = "text", text = string.rep("x", 400) } } } })
            local m = L:current()
            PREPARE_REQUEST(m)
            local initial = COUNT
            PREPARE_REQUEST(m)
            local unchanged = COUNT
            local messages = A:list_messages().data
            messages[#messages + 1] = { role = "assistant", content = { { type = "text", text = string.rep("y", 100) } } }
            A:set_messages(messages)
            PREPARE_REQUEST(m)
            return initial, unchanged, COUNT"#).await;
        assert_eq!((initial, unchanged, grown), (1, 1, 2));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn provider_failure_does_not_trip_compaction_circuit_breaker() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": base + 1500,
            "keep_recent_tokens": 1, "failure_backoff_ms": 600000, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;
        let (calls, stalled, changed, err, first, second): (i64, bool, bool, String, i64, i64) = eval(
            &h,
            r#"
            CALLS, STALLED, LAST_ERROR = 0, false, nil
            L.complete = function()
                CALLS = CALLS + 1
                return { stop_reason = "error", error = "AUTH-FAIL-SENTINEL", error_kind = "auth" }
            end
            C.cordis:on("compact/completed", function(ev)
                if ev.stalled then STALLED = true end
                LAST_ERROR = ev.error
            end)
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first ", 1600) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 1600) } } },
                { role = "user", content = { { type = "text", text = string.rep("last ", 1600) } } },
            })
            local before = mare.json.encode(A:list_messages().data)
            local model = L:current()
            PREPARE_REQUEST(model)
            local first = CALLS
            PREPARE_REQUEST(model)
            return CALLS, STALLED, before ~= mare.json.encode(A:list_messages().data), tostring(LAST_ERROR), first, CALLS"#,
        )
        .await;
        assert_eq!((calls, first, second), (1, 1, 1), "provider failures must use the existing backoff");
        assert!(!stalled && !changed, "provider failure is not an irreducible context");
        assert!(err.contains("AUTH-FAIL-SENTINEL"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// Shrinking retained portions is done before the single durable compaction is written.
#[tokio::test]
async fn oversized_retention_converges_before_the_persisted_summary() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 2500) * 10 / 9;
        let answer = "answer ".repeat(500);
        let summary = json!({ "text": format!("## Summary\n{}", "CONVERGED ".repeat(500)) });
        let script = json!([{ "text": answer }, { "text": answer }, summary, summary, summary, summary]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "keep_recent_tokens": 2000, "recent_user_tokens": 100, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first request ".repeat(430), json!({})).await.unwrap();
        h.prompt(&"second request ".repeat(400), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, r#"ATTEMPTS = 0 C.cordis:on("compact/stage", function(ev) if ev.stage == "local" and ev.phase == "candidate" then ATTEMPTS = ATTEMPTS + 1 end end)"#).await;
        let (ok, attempts, used, path): (bool, i64, i64, String) = eval(
            &h,
            r#"
            local r = K:run()
            return r.status == "compacted", ATTEMPTS, K:measure(), S:info().path"#,
        )
        .await;
        assert!(ok, "a smaller retained portion should converge");
        assert!((2..=3).contains(&attempts), "candidate attempts: {attempts}");
        assert!(used <= limit * 9 / 10, "{used} exceeds 90% of {limit}");
        h.shutdown().await;
        let entries: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|entry: &serde_json::Value| entry["type"] == "compaction")
            .collect();
        assert_eq!(entries.len(), 1, "only the accepted candidate is persisted");
        assert!(entries[0]["tokens_after"].as_i64().unwrap() < entries[0]["tokens_before"].as_i64().unwrap());
        assert!(entries[0]["summary"].as_str().unwrap().contains("CONVERGED"));
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
        assert!(resumed.contains("CONVERGED"), "resume restores the accepted summary: {resumed}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn last_compaction_tier_keeps_the_latest_user_message_truncated() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 1000) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": limit,
            "keep_recent_tokens": 10000, "recent_user_tokens": 10000, "stages": ["local"] } } });
        let summary = json!({ "text": "small summary" });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([summary, summary, summary])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;
        let (ok, err, latest, used, requests): (bool, String, String, i64, i64) = eval(&h, r#"
            REQUESTS = 0
            local complete = L.complete
            L.complete = function(self, req)
                if req.purpose == "compact" then REQUESTS = REQUESTS + 1 end
                return complete(self, req)
            end
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first ", 1000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 1000) } } },
                { role = "user", content = { { type = "text", text = "LATEST-USER-START " .. string.rep("latest ", 15000) } } },
            })
            local after = nil
            C.cordis:on("compact/completed", function(ev) after = ev end)
            PREPARE_REQUEST()
            local ok, err = after and after.status == "completed", after and tostring(after.error or "") or "missing compact/completed"
            local kept = ""
            for _, m in ipairs(A:list_messages().data) do
                if m.preserved and m.role == "user" then
                    for _, b in ipairs(m.content or {}) do kept = kept .. (b.text or "") end
                end
            end
            return ok, err, kept, K:measure(), REQUESTS"#).await;
        assert!(ok, "{err}");
        assert!(latest.contains("LATEST-USER-START"), "latest user message must remain: {latest}");
        assert!(latest.contains("truncated"), "large latest user message should be truncated: {latest}");
        assert!(used <= limit * 9 / 10, "{used} exceeds target");
        assert_eq!(requests, 1, "infeasible retained tails must be skipped before calling the model");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn mid_turn_reuses_a_summary_when_only_user_retention_changes() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("notes.txt"), "notes for the task\n".repeat(1000)).unwrap();
        let base = overhead(&env).await;
        let limit = (base + 1500) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "recent_user_tokens": 1800, "stages": ["local"] } } });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "done" }
        ]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            REQUESTS, STARTS, COMPACT_OK, COMPACT_ERROR, KEPT = 0, 0, false, nil, ""
            local complete = L.complete
            L.complete = function(self, req)
                if req.purpose == "compact" then
                    REQUESTS = REQUESTS + 1
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "Summary\n" .. string.rep("summary ", 400) } } }
                end
                return complete(self, req)
            end
            C.cordis:on("compact/stage", function(ev) if ev.stage == "local" and ev.phase == "candidate" then STARTS = STARTS + 1 end end)
            C.cordis:on("context/transform", function(data, ev)
                local msgs = data.messages
                if msgs[#msgs].role ~= "tool_result" or DONE then return ev.next() end
                DONE = true
                local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
                COMPACT_OK, COMPACT_ERROR = reply.succeeded == true, reply.res
                COMPACT_OK = COMPACT_OK and COMPACT_ERROR.status == "compacted"
                for _, m in ipairs(A:list_messages().data) do
                    if m.preserved and m.role == "user" then KEPT = m.content[1].text end
                end
                if COMPACT_OK then data.messages = table.copy(A:list_messages().data) end
                return ev.next(data)
            end)"#,
        )
        .await;
        let prompt = format!("MID-USER-START {}", "user ".repeat(1000));
        let res = h.prompt(&prompt, json!({})).await.unwrap();
        let (ok, err, requests, starts, kept): (bool, String, i64, i64, String) =
            eval(&h, "return COMPACT_OK == true, tostring(COMPACT_ERROR), REQUESTS, STARTS, KEPT").await;
        assert_eq!(res["text"], "done", "{res}");
        assert!(ok, "{err}");
        assert!(starts >= 2, "the same range must be evaluated at multiple retention tiers: {starts}");
        assert_eq!(requests, 1, "unchanged summary input must not be requested again");
        assert!(kept.starts_with("MID-USER-START"), "{kept}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn in_place_history_change_discards_the_stale_summary() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("notes.txt"), "notes for the task\n".repeat(1000)).unwrap();
        let base = overhead(&env).await;
        let limit = (base + 1500) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "recent_user_tokens": 1800, "stages": ["local"] } } });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "done" }
        ]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            INPUTS, COMPACT_OK, COMPACT_ERROR = {}, false, nil
            local complete = L.complete
            L.complete = function(self, req)
                if req.purpose == "compact" then
                    INPUTS[#INPUTS + 1] = mare.json.encode(req.messages)
                    if #INPUTS == 1 then
                        local m = A:messages()
                        local tail = m[#m]
                        tail.content[1].text = tail.content[1].text .. " MUTATED-IN-PLACE"
                    end
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "Summary\n" .. string.rep("summary ", 400) } } }
                end
                return complete(self, req)
            end
            C.cordis:on("context/transform", function(data, ev)
                local msgs = data.messages
                if msgs[#msgs].role ~= "tool_result" or DONE then return ev.next() end
                DONE = true
                local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
                COMPACT_OK, COMPACT_ERROR = reply.succeeded == true, reply.res
                COMPACT_OK = COMPACT_OK and COMPACT_ERROR.status == "compacted"
                if COMPACT_OK then data.messages = table.copy(A:list_messages().data) end
                return ev.next(data)
            end)"#,
        )
        .await;
        let prompt = format!("MID-USER-START {}", "user ".repeat(1000));
        let res = h.prompt(&prompt, json!({})).await.unwrap();
        let (ok, err, requests, summaries): (bool, String, i64, i64) = eval(
            &h,
            r#"local n = 0
                for _, m in ipairs(A:list_messages().data) do if m.compaction then n = n + 1 end end
                return COMPACT_OK == true, tostring(COMPACT_ERROR), #INPUTS, n"#,
        )
        .await;
        assert_eq!(res["text"], "done", "{res}");
        assert!(!ok && err.contains("conversation changed during compaction"), "{err}");
        assert_eq!((requests, summaries), (1, 0), "a stale summary must be discarded without retry or commit");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tier_preflight_does_not_reject_an_image_that_can_be_offloaded() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 600) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "keep_recent_tokens": 1, "recent_user_tokens": 20000, "stages": ["local"] } } });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "tiny summary" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, messages): (bool, String, String) = eval(
            &h,
            r#"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "image request" },
                    { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG-CONTENT") } } },
                { role = "assistant", content = { { type = "text", text = string.rep("work ", 1200) } } },
                { role = "user", content = { { type = "text", text = "tail request" } } },
            })
            local ok, err = pcall(K.run, K)
            return ok and err.status == "compacted", tostring(err), mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "an offloadable image must not make a feasible tier look impossible: {err}");
        assert!(
            messages.contains("[Attachment:") && messages.contains("tiny summary"),
            "the offloaded reference and summary must survive: {messages}"
        );
        h.shutdown().await;
    })
    .await
}
