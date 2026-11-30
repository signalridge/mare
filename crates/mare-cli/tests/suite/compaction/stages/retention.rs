use super::*;

/// Failure modes replace nothing: an empty or truncated summary,
/// a cancel mid-summary, and a second compaction while one runs; a summarizer that calls a tool
/// despite tool_choice = none is retried once without tools.
#[tokio::test]
async fn failed_cancelled_or_concurrent_compactions_replace_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 },
                "llm": { "retries": 0 }
            }
        });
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

/// Manual /compact stays a no-op below target and falls back to existing retention tiers above it.
#[tokio::test]
async fn manual_compaction_with_low_threshold_below_retention_compacts_when_over_target() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 3000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": "## Summary\nCompact summary of earlier turns." },
                { "text": "## Turn context\nLatest turn prefix." }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, RECORD_REQUESTS).await;

        let (under_status, under_requests): (String, i64) = eval(
            &h,
            r#"
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("short ", 40) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("reply ", 40) } } },
            })
            local result = K:run()
            return tostring(result.status), #SENT
            "#,
        )
        .await;
        assert_eq!(under_status, "nothing_to_compact");
        assert_eq!(under_requests, 0, "short under-threshold history must not call the model");

        let (over_status, over_requests, after_tokens): (String, i64, i64) = eval(
            &h,
            r#"
            local messages = {}
            for i = 1, 4 do
                messages[#messages + 1] = { role = "user", content = { { type = "text", text = ("U%d "):format(i) .. string.rep("detail ", 280) } } }
                messages[#messages + 1] = { role = "assistant", content = { { type = "text", text = ("A%d "):format(i) .. string.rep("answer ", 280) } } }
            end
            A:set_messages(messages)
            local result = K:run()
            return tostring(result.status), #SENT, K:measure()
            "#,
        )
        .await;
        assert_eq!(over_status, "compacted", "over-threshold manual compact must not return nothing_to_compact");
        assert!(over_requests >= 1, "expected at least one summary request, got {over_requests}");
        assert!(after_tokens <= limit * 9 / 10, "compacted tokens ({after_tokens}) must fit below 90% of {limit}");
        h.shutdown().await;
    })
    .await
}

/// Automatic compaction with a low threshold can prune old tool output below the default protect and saving floors.
#[tokio::test]
async fn auto_compaction_with_low_threshold_prunes_despite_default_prune_protect() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 12_000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "stages": ["prune", "local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let (pruned, after_tokens): (bool, i64) = eval(
            &h,
            r#"
            local big_tool = "HEAD " .. string.rep("tool output payload line\n", 1800) .. " TAIL"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "read large output" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "big.txt" } } } },
                { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big_tool } } },
                { role = "assistant", content = { { type = "text", text = "read it" } } },
                { role = "user", content = { { type = "text", text = string.rep("follow up question ", 350) } } },
            })
            PREPARE_REQUEST()
            local messages = A:list_messages().data
            local did_prune = messages[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil
            return did_prune, K:measure()
            "#,
        )
        .await;
        assert!(pruned, "low-threshold automatic compaction must prune old tool output");
        assert!(after_tokens <= limit, "post-prune tokens ({after_tokens}) must be <= threshold ({limit})");
        h.shutdown().await;
    })
    .await
}

/// Overflow compaction with default retention recovers a small history that exceeds the configured target.
#[tokio::test]
async fn overflow_compaction_with_default_retention_recovers_to_target() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 12_000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "stages": ["prune", "local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "## Summary\nOverflow compacted cleanly." }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());

        let (ok, recovered, after_tokens): (bool, bool, i64) = eval(
            &h,
            r#"
            local big_tool = "HEAD " .. string.rep("overflow payload line\n", 1800) .. " TAIL"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "read large output" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "big.txt" } } } },
                { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big_tool } } },
                { role = "assistant", content = { { type = "text", text = "done reading" } } },
                { role = "user", content = { { type = "text", text = string.rep("next question ", 350) } } },
            })
            local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
            local res = reply.res
            local encoded = mare.json.encode(A:list_messages().data)
            local recovered = encoded:find("tool result middle pruned", 1, true) ~= nil
                or encoded:find("Overflow compacted cleanly", 1, true) ~= nil
            return reply.succeeded == true and type(res) == "table" and res.status == "compacted",
                recovered,
                K:measure()
            "#,
        )
        .await;
        assert!(ok, "overflow compaction must recover");
        assert!(recovered, "overflow compaction must preserve a pruned result or write the summary");
        assert!(after_tokens <= limit * 9 / 10, "post-overflow tokens ({after_tokens}) must fit target");
        h.shutdown().await;
    })
    .await
}

/// A working configured protect tail wins over lower fallback tiers.
#[tokio::test]
async fn over_threshold_prune_respects_configured_protect_tail_before_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 12_000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "prune_protect_tokens": 8000,
                    "prune_min_saving_tokens": 1500,
                    "prune_tool_result_chars": 400,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "stages": ["prune"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let (old_pruned, protected_pruned, tail_tokens): (bool, bool, i64) = eval(
            &h,
            r#"
            local old_big = "OLD_HEAD " .. string.rep("older output chunk payload\n", 1100) .. " OLD_TAIL"
            local recent_big = "PROT_HEAD " .. string.rep("protected recent output chunk\n", 450) .. " PROT_TAIL"
            local tail_filler = string.rep("recent conversation turn text ", 440)
            local m5 = { role = "tool_result", tool_call_id = "c2", tool_name = "read", content = { { type = "text", text = recent_big } } }
            local m6 = { role = "assistant", content = { { type = "text", text = tail_filler } } }
            local m7 = { role = "user", content = { { type = "text", text = "continue" } } }
            local tail_t = mare.text.tokens(m5) + mare.text.tokens(m6) + mare.text.tokens(m7)
            assert(tail_t > 6000 and tail_t <= 8000, "expected tail_t in (6000, 8000], got " .. tostring(tail_t))
            A:set_messages({
                { role = "user", content = { { type = "text", text = "step 1" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "old.txt" } } } },
                { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = old_big } } },
                { role = "assistant", content = { { type = "tool_call", id = "c2", name = "read", arguments = { path = "recent.txt" } } } },
                m5,
                m6,
                m7,
            })
            PREPARE_REQUEST()
            local messages = A:list_messages().data
            local old_pruned = messages[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil
            local protected_pruned = messages[5].content[1].text:find("tool result middle pruned", 1, true) ~= nil
            return old_pruned, protected_pruned, tail_t
            "#,
        )
        .await;
        assert!(old_pruned, "older tool output outside configured protect tail must be pruned (tail_tokens={tail_tokens})");
        assert!(!protected_pruned, "tool output inside the configured 8000-token tail must remain protected");
        h.shutdown().await;
    })
    .await
}

/// Each low-threshold prune tier first tries uncached messages before breaking the prompt cache.
#[tokio::test]
async fn low_threshold_prune_preserves_cached_output_when_new_output_suffices() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 12_000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "prune_tool_result_chars": 400,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "stages": ["prune"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        global(&h, "LIMIT", limit);
        exec(&h, PREPARE_REQUEST).await;

        let (before, old_unchanged, new_pruned, after_tokens): (i64, bool, bool, i64) = eval(
            &h,
            r#"
            local old_big = "CACHED-OLD-HEAD " .. string.rep("cached old output chunk\n", 450) .. " CACHED-OLD-TAIL"
            local new_big = "UNCACHED-NEW-HEAD " .. string.rep("new uncached output chunk\n", 3600) .. " UNCACHED-NEW-TAIL"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "read old output" } } },
                { role = "assistant", content = { { type = "tool_call", id = "old-call", name = "read", arguments = { path = "old.txt" } } } },
                { role = "tool_result", tool_call_id = "old-call", tool_name = "read", content = { { type = "text", text = old_big } } },
                { role = "assistant", content = { { type = "text", text = "old output read" } } },
                { role = "user", content = { { type = "text", text = "read new output" } } },
                { role = "assistant", content = { { type = "tool_call", id = "new-call", name = "read", arguments = { path = "new.txt" } } } },
                { role = "tool_result", tool_call_id = "new-call", tool_name = "read", content = { { type = "text", text = new_big } } },
                { role = "assistant", content = { { type = "text", text = "new output read" } } },
                { role = "user", content = { { type = "text", text = "continue" } } },
            })
            C.cordis:get("bus"):emit("item/completed", {
                item = {
                    message = {
                        role = "assistant",
                        provider_id = "faux",
                        model_id = "echo",
                        usage = { input = 100, output = 20, cache_read = 5000 },
                    },
                },
            })
            local cache_read = (U:totals() or {}).last_cache_read or 0
            assert(cache_read == 5000, "expected cached-prefix usage, got " .. tostring(cache_read))
            local before = K:measure()
            local initial = A:list_messages().data
            local old_end, new_end = 0, 0
            for i, message in ipairs(initial) do
                if i <= 3 then old_end = old_end + mare.text.tokens(message) end
                if i <= 7 then new_end = new_end + mare.text.tokens(message) end
            end
            assert(old_end < cache_read and new_end > cache_read, "expected old output cached and new output to cross cache boundary")
            PREPARE_REQUEST()
            local messages = A:list_messages().data
            return before, messages[3].content[1].text == old_big,
                messages[7].content[1].text:find("tool result middle pruned", 1, true) ~= nil, K:measure()
            "#,
        )
        .await;
        assert!(before > limit, "history must start above the configured threshold");
        assert!(old_unchanged, "an uncached candidate at the fallback tier must be tried before pruning cached history");
        assert!(new_pruned, "the newer uncached tool output should be enough to prune");
        assert!(after_tokens <= limit, "automatic compaction must reach the configured target ({after_tokens} > {limit})");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn lower_saving_floor_retries_cached_output_at_configured_protection() {
    cached_prune_at_configured_protection(false).await;
}

#[tokio::test]
async fn overflow_prune_retries_cached_output_when_uncached_saving_is_small() {
    cached_prune_at_configured_protection(true).await;
}

async fn cached_prune_at_configured_protection(overflow: bool) {
    local(async {
        let env = TestEnv::new().await;
        let limit = overhead(&env).await + 12_000;
        let cfg = json!({ "plugins": { "compact": {
            "auto": !overflow, "threshold_tokens": limit, "prune_protect_tokens": 5000,
            "prune_tool_result_chars": 400, "prune_head_chars": 80, "prune_tail_chars": 40,
            "stages": ["prune"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        global(&h, "OVERFLOW", overflow);
        exec(&h, PREPARE_REQUEST).await;
        let (before, old_pruned, new_pruned, after): (i64, bool, bool, i64) = eval(&h, r#"
            local mt = require("mare_lib").message_tokens
            local old = string.rep("cached old output chunk\n", 800)
            local new = string.rep("new uncached output chunk\n", 200)
            local messages = {
                { role = "user", content = { { type = "text", text = "read old" } } },
                { role = "assistant", content = { { type = "tool_call", id = "old", name = "read", arguments = { path = "old.txt" } } } },
                { role = "tool_result", tool_call_id = "old", tool_name = "read", content = { { type = "text", text = old } } },
                { role = "assistant", content = { { type = "tool_call", id = "new", name = "read", arguments = { path = "new.txt" } } } },
                { role = "tool_result", tool_call_id = "new", tool_name = "read", content = { { type = "text", text = new } } },
                { role = "assistant", content = { { type = "text", text = string.rep("recent conversation turn text ", 1400) } } },
                { role = "user", content = { { type = "text", text = "continue" } } },
            }
            A:set_messages(messages)
            local cached = mt(messages[1]) + mt(messages[2]) + mt(messages[3])
            assert(mt(messages[6]) + mt(messages[7]) > 5000)
            assert(mare.text.tokens(new) < 3000 and mare.text.tokens(old) > 3000)
            C.cordis:get("bus"):emit("item/completed", { item = { message = {
                role = "assistant", provider_id = "faux", model_id = "echo",
                usage = { input = 100, output = 20, cache_read = cached },
            } } })
            assert(U:totals().last_cache_read == cached)
            local before = K:measure()
            if OVERFLOW then
                C.cordis:get("bus"):waterfall("compact/overflow", {})
            else
                PREPARE_REQUEST()
            end
            local result = A:list_messages().data
            return before, result[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil,
                result[5].content[1].text:find("tool result middle pruned", 1, true) ~= nil, K:measure()
        "#).await;
        assert!(before > limit, "fixture must exceed threshold: {before} <= {limit}");
        assert!(old_pruned, "cached output must be pruned at the configured protection tier");
        assert!(new_pruned, "uncached output must also be pruned");
        assert!(after <= limit, "pruning must reach target: {after} > {limit}");
        h.shutdown().await;
    }).await
}

/// Overflow pruning should stop at the configured protected tail when force_prune already permits enough saving.
#[tokio::test]
async fn overflow_prune_keeps_configured_protected_output_when_existing_prune_recovers() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 12_000;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "prune_protect_tokens": 8000,
                    "prune_tool_result_chars": 400,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "stages": ["prune"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "LIMIT", limit);

        let (
            threshold,
            target_budget,
            fallback_floor,
            fallback_protect,
            before,
            ok,
            old_pruned,
            protected_pruned,
            after_tokens,
            tail_tokens,
            old_saved,
        ): (i64, i64, i64, i64, i64, bool, bool, bool, i64, i64, i64) = eval(
            &h,
            r#"
            A:set_messages({})
            local target = LIMIT
            local overhead = K:measure()
            local target_budget = target - overhead
            local fallback_floor = math.min(20000, math.max(1, math.floor(target_budget * 0.25)))
            local fallback_protect = math.min(8000, math.max(1, math.floor(target_budget * 0.5)))
            local old_big = "OLD_HEAD " .. string.rep("older output chunk payload\n", 300) .. " OLD_TAIL"
            local recent_big = "PROT_HEAD " .. string.rep("protected recent output chunk\n", 450) .. " PROT_TAIL"
            local tail_filler = string.rep("recent conversation turn text ", 440)
            local m5 = { role = "tool_result", tool_call_id = "c2", tool_name = "read", content = { { type = "text", text = recent_big } } }
            local m6 = { role = "assistant", content = { { type = "text", text = tail_filler } } }
            local m7 = { role = "user", content = { { type = "text", text = "continue" } } }
            local tail_t = mare.text.tokens(m5) + mare.text.tokens(m6) + mare.text.tokens(m7)
            assert(tail_t > 6000 and tail_t <= 8000, "expected tail_t in (6000, 8000], got " .. tostring(tail_t))
            A:set_messages({
                { role = "user", content = { { type = "text", text = "step 1 " .. string.rep("prior conversation context ", 700) } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "old.txt" } } } },
                { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = old_big } } },
                { role = "assistant", content = { { type = "tool_call", id = "c2", name = "read", arguments = { path = "recent.txt" } } } },
                m5,
                m6,
                m7,
            })
            local before = K:measure()
            local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
            local res = reply.res
            local messages = A:list_messages().data
            local old_saved = mare.text.tokens(old_big) - mare.text.tokens(messages[3].content[1].text)
            return target, target_budget, fallback_floor, fallback_protect, before,
                reply.succeeded == true and type(res) == "table" and res.status == "compacted",
                messages[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil,
                messages[5].content[1].text:find("tool result middle pruned", 1, true) ~= nil,
                K:measure(), tail_t, old_saved
            "#,
        )
        .await;
        assert!(before > threshold, "overflow test history must start above threshold ({before} <= {threshold}; config={limit})");
        assert!(ok, "overflow compaction must recover");
        assert!(old_pruned, "older tool output outside configured protection must be pruned");
        assert!(
            fallback_protect < tail_tokens,
            "fallback protection ({fallback_protect}) must be smaller than the configured protected tail ({tail_tokens}; budget={target_budget})"
        );
        assert!(
            (1..fallback_floor).contains(&old_saved),
            "configured overflow pruning should make progress below the fallback floor (saved={old_saved}, floor={fallback_floor}, budget={target_budget})"
        );
        assert!(!protected_pruned, "overflow should retain protected recent output when force_prune already allows progress");
        assert!(
            after_tokens <= limit,
            "the configured prune must reduce usage to the target (before={before}, after={after_tokens}, limit={limit}, old_saved={old_saved}, tail={tail_tokens})"
        );
        assert!(tail_tokens > 6000 && tail_tokens <= 8000, "test history must distinguish configured and fallback tails");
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
        let (calls, stalled, changed, err_code, err_msg, first, second): (i64, bool, bool, String, String, i64, i64) =
            eval(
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
            return CALLS, STALLED, before ~= mare.json.encode(A:list_messages().data),
                type(LAST_ERROR) == "table" and tostring(LAST_ERROR.code or "") or "",
                type(LAST_ERROR) == "table" and tostring(LAST_ERROR.message or "") or tostring(LAST_ERROR),
                first, CALLS"#,
            )
            .await;
        assert_eq!((calls, first, second), (1, 1, 1), "provider failures must use the existing backoff");
        assert!(!stalled && !changed, "provider failure is not an irreducible context");
        assert_eq!(err_code, "compact.not_compacted", "compact/completed error must carry structured code");
        assert!(err_msg.contains("AUTH-FAIL-SENTINEL"), "{err_msg}");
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

/// When attempt 1 (`cut <= #msgs`) returns a summary longer than the short
/// `history` slice, compaction must downgrade tiers (`attempt 1 -> 2 -> 3`) so `overflow` / `auto`
/// can fold `kept` and converge; if even attempt 3 still expands, `auto` must trip `S.stalled`
/// instead of backoff-looping on attempt 1 forever.
#[tokio::test]
async fn nonshrinking_attempt_1_downgrades_to_converge_and_stalls_when_irreducible() {
    local(async {
        // 1. Overflow converges by downgrading from attempt 1 (short history slice, nonshrinking)
        //    to a later attempt that folds the large kept tail into the summarized range.
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 5000) * 10 / 9;
        let summary_text = format!("## Summary\n{}", "structured summary ".repeat(260)); // ~1235 tokens
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 3500,
                    "recent_user_tokens": 100,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": summary_text }, { "text": summary_text }, { "text": summary_text }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, attempts, err): (bool, i64, String) = eval(
            &h,
            r#"
            ATTEMPTS = 0
            C.cordis:on("compact/stage", function(ev)
                if ev.stage == "local" and ev.phase == "candidate" then ATTEMPTS = ATTEMPTS + 1 end
            end)
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("early context ", 70) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("early reply ", 70) } } },
                { role = "user", content = { { type = "text", text = "big recent turn" } } },
                { role = "assistant", content = { { type = "text", text = string.rep("recent work detail ", 600) } } },
            })
            local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
            local res = reply.res
            return reply.succeeded == true and type(res) == "table" and res.status == "compacted", ATTEMPTS, mare.json.encode(res)
            "#,
        )
        .await;
        assert!(ok, "overflow must downgrade past attempt 1 nonshrinking slice and converge: attempts={attempts} err={err}");
        assert!(attempts >= 2, "expected tier downgrade attempts >= 2, got {attempts}");
        h.shutdown().await;
        drop(env);

        // 2. Irreducible auto compaction with `cut <= #msgs` at attempt 1 must walk tiers 1 -> 3
        //    and trip `stalled = true` so the next `PREPARE_REQUEST` does not loop on attempt 1.
        let env2 = TestEnv::new().await;
        let base2 = overhead(&env2).await;
        let limit2 = (base2 + 2200) * 10 / 9;
        let huge = format!("## Summary\n{}", "bloated summary ".repeat(1800)); // ~7200 tokens (> all tiers)
        let cfg2 = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": limit2,
                    "keep_recent_tokens": 1200,
                    "recent_user_tokens": 100,
                    "stages": ["local"]
                }
            }
        });
        let h2 = env2.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg2).no_session().build().await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        global(&h2, "L", h2.service_table("llm").unwrap());
        global(&h2, "HUGE", huge);
        exec(&h2, PREPARE_REQUEST).await;
        let (attempts2, reqs_first, reqs_second, stalled): (i64, i64, i64, bool) = eval(
            &h2,
            r#"
            ATTEMPTS, REQUESTS, STALLED = 0, 0, false
            L.complete = function()
                REQUESTS = REQUESTS + 1
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = HUGE } } }
            end
            C.cordis:on("compact/stage", function(ev)
                if ev.stage == "local" and ev.phase == "candidate" then ATTEMPTS = ATTEMPTS + 1 end
            end)
            C.cordis:on("compact/completed", function(ev)
                if ev.stalled then STALLED = true end
            end)
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("older prompt ", 250) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("older answer ", 250) } } },
                { role = "user", content = { { type = "text", text = string.rep("newer prompt ", 120) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("newer answer ", 250) } } },
            })
            PREPARE_REQUEST()
            local first = REQUESTS
            PREPARE_REQUEST()
            return ATTEMPTS, first, REQUESTS, STALLED
            "#,
        )
        .await;
        assert!(stalled, "irreducible auto compaction must trip S.stalled instead of backoff-looping: attempts={attempts2} reqs={reqs_first}");
        assert!(attempts2 >= 2, "expected downgrade through retention tiers before stalling: attempts={attempts2}");
        assert_eq!(reqs_first, reqs_second, "stalled auto compaction must not retry on subsequent PREPARE_REQUEST");
        h2.shutdown().await;
    })
    .await
}

/// A split turn whose short turn-prefix summary is longer than that tiny prefix
/// alone must not abort compaction when the overall history + split-turn summary shrinks context.
#[tokio::test]
async fn split_turn_short_prefix_does_not_abort_converging_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 3000) * 10 / 9;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 500,
                    "recent_user_tokens": 100,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": "## Summary\nCompressed earlier 4000 tokens cleanly." },
                { "text": format!("## Turn context\n{}", "detailed split-turn state ".repeat(140)) }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, encoded): (bool, String, String) = eval(
            &h,
            r#"
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("long history question ", 400) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("long history answer ", 400) } } },
                -- split turn: tiny user prompt followed by kept tool call + result
                { role = "user", content = { { type = "text", text = "fix it" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "a.rs" } } } },
                { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = string.rep("file line ", 220) } } },
            })
            local ok, res = pcall(K.run, K)
            return ok and type(res) == "table" and res.status == "compacted", tostring(res), mare.json.encode(A:list_messages().data)
            "#,
        )
        .await;
        assert!(ok, "converging split-turn compaction must succeed even when turn-prefix summary exceeds tiny prefix: {err}");
        assert!(
            encoded.contains("Compressed earlier 4000 tokens cleanly") && encoded.contains("Turn context (split turn)"),
            "expected both history summary and split-turn section: {encoded}"
        );
        h.shutdown().await;
    })
    .await
}

/// Repeated auto-compaction failures double the retry
/// backoff from 30s (`failure_backoff_ms`) up to the 600s cap (`failure_backoff_max_ms`).
#[tokio::test]
async fn auto_compaction_failure_backoff_doubles_from_30s_to_600s_cap() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 400) * 10 / 9;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let gaps: Vec<i64> = eval(
            &h,
            r#"local now = 1000000
               local orig_clock = mare.task.clock
               mare.task.clock = function() return now end
               local calls = 0
               L.complete = function()
                 calls = calls + 1
                 error({ message = "transient failure", kind = "server" })
               end
               A:set_messages({
                 { role = "user", content = { { type = "text", text = string.rep("history ", 400) } } },
                 { role = "assistant", content = { { type = "text", text = string.rep("answer ", 400) } } },
                 { role = "user", content = { { type = "text", text = "tail" } } },
               })
               local expected = { 30000, 60000, 120000, 240000, 480000, 600000, 600000 }
               local observed = {}
               -- Initial attempt triggers failure #1 (sets backoff = 30000)
               PREPARE_REQUEST()
               assert(calls == 1, "first attempt must run")
               for _, step in ipairs(expected) do
                 now = now + step - 1
                 local before_early = calls
                 PREPARE_REQUEST()
                 assert(calls == before_early, "must stay backed off 1ms before " .. step)
                 now = now + 1
                 PREPARE_REQUEST()
                 assert(calls == before_early + 1, "must retry exactly at " .. step)
                 observed[#observed + 1] = step
               end
               mare.task.clock = orig_clock
               return observed"#,
        )
        .await;
        assert_eq!(gaps, vec![30_000, 60_000, 120_000, 240_000, 480_000, 600_000, 600_000]);
        h.shutdown().await;
    })
    .await
}

/// Retained tail budget scales proportionally with `retain_ratio` when
/// `keep_recent_tokens` is above the ratio cap.
#[tokio::test]
async fn retain_ratio_scales_retained_tail_with_message_budget() {
    local(async {
        let env = TestEnv::new().await;
        // Run with small retain_ratio (0.04) vs larger retain_ratio (0.12) on identical 6-turn history.
        let mut kept_counts = Vec::new();
        for ratio in [0.04_f64, 0.12_f64] {
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": 20000, "max_output": 2000 }
                },
                "plugins": {
                    "compact": {
                        "auto": false,
                        "headroom_tokens": 1000,
                        "keep_recent_tokens": 50000,
                        "recent_user_tokens": 0,
                        "retain_ratio": ratio,
                        "stages": ["local"]
                    }
                }
            });
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([{ "text": "## Summary\nShort" }]))
                .config(cfg)
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            let kept: i64 = eval(
                &h,
                r#"local msgs = {}
                   for i = 1, 6 do
                     msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("U%d "):format(i) .. string.rep("word ", 220) } } }
                     msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = ("A%d "):format(i) .. string.rep("reply ", 220) } } }
                   end
                   A:set_messages(msgs)
                   local r = K:run()
                   assert(r.status == "compacted", tostring(r.error or r.status))
                   return #A:list_messages().data"#,
            )
            .await;
            kept_counts.push(kept);
            h.shutdown().await;
        }
        assert!(
            kept_counts[1] > kept_counts[0],
            "larger retain_ratio (0.40) must keep more recent messages than smaller (0.04): {kept_counts:?}"
        );
    })
    .await
}

#[tokio::test]
async fn repro_261_repeated_local_compactions_budget_file_lists() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 50,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());

        let (read_count, modified_count, summary_len, full_read, full_mod, has_recent_mod, has_recent_read, has_omission_note): (i64, i64, i64, i64, i64, bool, bool, bool) = eval(
            &h,
            r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nMaintain repo\n## Progress\nChecked files" } },
                }
            end
            local function make_batch(prefix, n)
                local msgs = {}
                local calls = {}
                for i = 1, n do
                    calls[#calls + 1] = { type = "tool_call", id = prefix .. "_r" .. i, name = "read", arguments = { path = string.format("src/%s/read_%03d.rs", prefix, i) } }
                    calls[#calls + 1] = { type = "tool_call", id = prefix .. "_e" .. i, name = "edit", arguments = { path = string.format("src/%s/edit_%03d.rs", prefix, i) } }
                end
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "batch " .. prefix } } }
                msgs[#msgs + 1] = { role = "assistant", content = calls }
                for i = 1, n do
                    msgs[#msgs + 1] = { role = "tool_result", tool_call_id = prefix .. "_r" .. i, tool_name = "read", content = { { type = "text", text = "ok" } } }
                    msgs[#msgs + 1] = { role = "tool_result", tool_call_id = prefix .. "_e" .. i, tool_name = "edit", content = { { type = "text", text = "ok" } } }
                end
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "done " .. prefix } } }
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "tail " .. prefix } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack " .. prefix } } }
                return msgs
            end

            A:set_messages(make_batch("round1", 100))
            local r1 = K:run()
            assert(r1.status == "compacted", tostring(r1.error or r1.status))

            local cur = A:list_messages().data
            for _, m in ipairs(make_batch("round2", 100)) do
                cur[#cur + 1] = m
            end
            A:set_messages(cur)
            local r2 = K:run()
            assert(r2.status == "compacted", tostring(r2.error or r2.status))

            local summary = A:list_messages().data[1].content[1].text or ""
            local function count_tag(tag)
                local open_tag = "<" .. tag .. ">\n"
                local close_tag = "\n</" .. tag .. ">"
                local s = summary:find(open_tag, 1, true)
                if not s then return 0 end
                local e = summary:find(close_tag, s + #open_tag, true)
                if not e then return 0 end
                local body = summary:sub(s + #open_tag, e - 1)
                local n = 0
                for line in body:gmatch("[^\n]+") do
                    if line:match("^src/") then n = n + 1 end
                end
                return n
            end
            local details = A:list_messages().data[1].details or {}
            local full_read = type(details.read_files) == "table" and #details.read_files or 0
            local full_mod = type(details.modified_files) == "table" and #details.modified_files or 0
            local has_recent_mod = summary:find("src/round2/edit_100.rs", 1, true) ~= nil
            local has_recent_read = summary:find("src/round2/read_100.rs", 1, true) ~= nil
            local has_omission_note = summary:find("earlier path(s)", 1, true) ~= nil
            return count_tag("read-files"), count_tag("modified-files"), #summary, full_read, full_mod, has_recent_mod, has_recent_read, has_omission_note
            "###,
        )
        .await;
        h.shutdown().await;
        assert!(read_count > 0 && modified_count > 0, "expected tracked files in summary (read={read_count}, modified={modified_count})");
        assert!(
            read_count + modified_count < 400,
            "file lists carried across local compactions must be budgeted rather than dumping all paths unboundedly (read={read_count}, modified={modified_count}, summary_len={summary_len})"
        );
        assert!(modified_count > read_count, "budget should favour modified paths over read-only paths (read={read_count}, modified={modified_count})");
        assert!(has_recent_mod && has_recent_read, "budgeted lists must favour recent paths from round2");
        assert!(has_omission_note, "budgeted lists should note omitted earlier paths in session log");
        assert_eq!((full_read, full_mod), (200, 200), "full cumulative lists must remain in compaction details for recovery");
    })
    .await
}

#[tokio::test]
async fn long_file_paths_in_tight_window_stay_within_candidate_budget() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 400) * 10 / 9;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());

        let (status, err, summary_len, full_mod, has_omission_note): (String, String, i64, i64, bool) = eval(
            &h,
            r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nRefactor deep tree\n## Progress\nEdited files" } },
                }
            end
            local deep_dir = "src/" .. string.rep("nested_dir/", 180)
            local calls, msgs = {}, {}
            for i = 1, 40 do
                calls[#calls + 1] = {
                    type = "tool_call",
                    id = "e" .. i,
                    name = "edit",
                    arguments = { path = string.format("%sfile_%02d.rs", deep_dir, i) },
                }
            end
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "edit deep files" } } }
            msgs[#msgs + 1] = { role = "assistant", content = calls }
            for i = 1, 40 do
                msgs[#msgs + 1] = {
                    role = "tool_result",
                    tool_call_id = "e" .. i,
                    tool_name = "edit",
                    content = { { type = "text", text = "ok" } },
                }
            end
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "done" } } }
            A:set_messages(msgs)
            local r, rerr = K:run()
            local first = A:list_messages().data[1] or {}
            local summary = (first.content and first.content[1] and first.content[1].text) or ""
            local details = first.details or {}
            local full_mod = type(details.modified_files) == "table" and #details.modified_files or 0
            local has_omission_note = summary:find("earlier path(s)", 1, true) ~= nil
            return tostring(r and r.status or "failed"), tostring(rerr or (r and r.error) or ""), #summary, full_mod, has_omission_note
            "###,
        )
        .await;
        h.shutdown().await;
        assert_eq!(status, "compacted", "40 x 2KiB paths must not blow candidate budget: err={err}");
        assert!(
            summary_len < 3000,
            "rendered summary must stay within token budget rather than dumping 80 KiB of paths (summary_len={summary_len})"
        );
        assert!(has_omission_note, "tight-budget rendered file list should note omitted paths");
        assert_eq!(full_mod, 40, "full cumulative modified_files list must remain in details");
        drop(env);

        // Sub-case 2: fewer than 40 long paths (~500B each) where only a subset fits in the
        // remaining token budget — must select the most recent paths, include the omission note
        // within budget, and keep all 10 paths in details.
        let env2 = TestEnv::new().await;
        let base2 = overhead(&env2).await;
        let limit2 = (base2 + 500) * 10 / 9;
        let cfg2 = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit2,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h2 = env2.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg2).no_session().build().await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        global(&h2, "L", h2.service_table("llm").unwrap());

        let (status2, err2, rendered_mod2, full_mod2, has_newest, has_oldest, has_omission2): (
            String,
            String,
            i64,
            i64,
            bool,
            bool,
            bool,
        ) = eval(
            &h2,
            r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nEdit deep modules\n## Progress\nDone" } },
                }
            end
            local deep_dir = "src/" .. string.rep("sub_module/", 42)
            local calls, msgs = {}, {}
            for i = 1, 10 do
                calls[#calls + 1] = {
                    type = "tool_call",
                    id = "m" .. i,
                    name = "edit",
                    arguments = { path = string.format("%smod_%02d.rs", deep_dir, i) },
                }
            end
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "edit modules" } } }
            msgs[#msgs + 1] = { role = "assistant", content = calls }
            for i = 1, 10 do
                msgs[#msgs + 1] = {
                    role = "tool_result",
                    tool_call_id = "m" .. i,
                    tool_name = "edit",
                    content = { { type = "text", text = "ok" } },
                }
            end
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "done" } } }
            A:set_messages(msgs)
            local r, rerr = K:run()
            local first = A:list_messages().data[1] or {}
            local summary = (first.content and first.content[1] and first.content[1].text) or ""
            local details = first.details or {}
            local full_mod = type(details.modified_files) == "table" and #details.modified_files or 0
            local rendered = 0
            local open_tag = "<modified-files>\n"
            local close_tag = "\n</modified-files>"
            local s = summary:find(open_tag, 1, true)
            local e = s and summary:find(close_tag, s + #open_tag, true)
            if s and e then
                for line in summary:sub(s + #open_tag, e - 1):gmatch("[^\n]+") do
                    if line:match("^src/") then rendered = rendered + 1 end
                end
            end
            local has_newest = summary:find("mod_10.rs", 1, true) ~= nil
            local has_oldest = summary:find("mod_01.rs", 1, true) ~= nil
            local has_omission = summary:find("earlier path(s)", 1, true) ~= nil
            return tostring(r and r.status or "failed"), tostring(rerr or (r and r.error) or ""), rendered, full_mod, has_newest, has_oldest, has_omission
            "###,
        )
        .await;
        h2.shutdown().await;
        assert_eq!(status2, "compacted", "partial long-path budget must compact cleanly: err={err2}");
        assert!(
            (1..10).contains(&rendered_mod2),
            "token budget must select a strict subset of the 10 long paths (rendered={rendered_mod2})"
        );
        assert!(has_newest, "most recent path mod_10.rs must be prioritized under token budget");
        assert!(!has_oldest, "oldest path mod_01.rs must be omitted when over token budget");
        assert!(has_omission2, "omitted earlier paths must be noted within the budget");
        assert_eq!(full_mod2, 10, "all 10 modified paths must remain in compaction details");
    })
    .await
}

#[tokio::test]
async fn rereading_earliest_modified_file_refreshes_its_recency_in_budgeted_list() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 50,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());

        let (status, has_first, has_second, mod_count, full_mod, full_read): (String, bool, bool, i64, i64, i64) = eval(
            &h,
            r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nReview edits\n## Progress\nRe-read first file" } },
                }
            end
            local calls, msgs = {}, {}
            for i = 1, 41 do
                calls[#calls + 1] = {
                    type = "tool_call",
                    id = "e" .. i,
                    name = "edit",
                    arguments = { path = string.format("src/file_%02d.rs", i) },
                }
            end
            calls[#calls + 1] = {
                type = "tool_call",
                id = "r1",
                name = "read",
                arguments = { path = "src/file_01.rs" },
            }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "edit 41 files then reread file_01" } } }
            msgs[#msgs + 1] = { role = "assistant", content = calls }
            for i = 1, 41 do
                msgs[#msgs + 1] = {
                    role = "tool_result",
                    tool_call_id = "e" .. i,
                    tool_name = "edit",
                    content = { { type = "text", text = "ok" } },
                }
            end
            msgs[#msgs + 1] = {
                role = "tool_result",
                tool_call_id = "r1",
                tool_name = "read",
                content = { { type = "text", text = "ok" } },
            }
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "done" } } }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "tail" } } }
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            A:set_messages(msgs)
            local r = K:run()
            local first = A:list_messages().data[1] or {}
            local summary = (first.content and first.content[1] and first.content[1].text) or ""
            local details = first.details or {}
            local open_tag = "<modified-files>\n"
            local close_tag = "\n</modified-files>"
            local s = summary:find(open_tag, 1, true)
            local e = s and summary:find(close_tag, s + #open_tag, true)
            local body = (s and e) and summary:sub(s + #open_tag, e - 1) or ""
            local n = 0
            for line in body:gmatch("[^\n]+") do
                if line:match("^src/") then n = n + 1 end
            end
            return tostring(r and r.status or "failed"),
                body:find("src/file_01.rs", 1, true) ~= nil,
                body:find("src/file_02.rs", 1, true) ~= nil,
                n,
                type(details.modified_files) == "table" and #details.modified_files or 0,
                type(details.read_files) == "table" and #details.read_files or 0
            "###,
        )
        .await;
        h.shutdown().await;
        assert_eq!(status, "compacted");
        assert_eq!(mod_count, 40, "expected 40 modified files under count cap");
        assert!(has_first, "re-reading src/file_01.rs must refresh its recency so it stays in <modified-files>");
        assert!(!has_second, "untouched oldest src/file_02.rs should be the omitted path under the 40-file cap");
        assert_eq!((full_mod, full_read), (41, 0), "details must keep all 41 modified files without duplicating into read_files");
    })
    .await
}

#[tokio::test]
async fn oversized_newest_path_is_skipped_so_earlier_short_paths_still_render() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 400) * 10 / 9;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());

        let (status, err, rendered_short, has_huge, has_omission, full_mod): (String, String, i64, bool, bool, i64) =
            eval(
                &h,
                r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nRefactor files\n## Progress\nEdited 25 short paths and 1 deep path" } },
                }
            end
            local calls, msgs = {}, {}
            for i = 1, 25 do
                calls[#calls + 1] = {
                    type = "tool_call",
                    id = "s" .. i,
                    name = "edit",
                    arguments = { path = string.format("src/short_%02d.rs", i) },
                }
            end
            local huge_path = "src/" .. string.rep("nested_dir/", 180) .. "huge.rs"
            calls[#calls + 1] = {
                type = "tool_call",
                id = "h1",
                name = "edit",
                arguments = { path = huge_path },
            }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "edit short files then one deep file" } } }
            msgs[#msgs + 1] = { role = "assistant", content = calls }
            for i = 1, 25 do
                msgs[#msgs + 1] = {
                    role = "tool_result",
                    tool_call_id = "s" .. i,
                    tool_name = "edit",
                    content = { { type = "text", text = "ok" } },
                }
            end
            msgs[#msgs + 1] = {
                role = "tool_result",
                tool_call_id = "h1",
                tool_name = "edit",
                content = { { type = "text", text = "ok" } },
            }
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "done" } } }
            A:set_messages(msgs)
            local r, rerr = K:run()
            local first = A:list_messages().data[1] or {}
            local summary = (first.content and first.content[1] and first.content[1].text) or ""
            local details = first.details or {}
            local open_tag = "<modified-files>\n"
            local close_tag = "\n</modified-files>"
            local s = summary:find(open_tag, 1, true)
            local e = s and summary:find(close_tag, s + #open_tag, true)
            local body = (s and e) and summary:sub(s + #open_tag, e - 1) or ""
            local short_count = 0
            for line in body:gmatch("[^\n]+") do
                if line:match("^src/short_%d+%.rs$") then short_count = short_count + 1 end
            end
            return tostring(r and r.status or "failed"),
                tostring(rerr or (r and r.error) or ""),
                short_count,
                body:find("huge.rs", 1, true) ~= nil,
                body:find("1 earlier path(s)", 1, true) ~= nil,
                type(details.modified_files) == "table" and #details.modified_files or 0
            "###,
            )
            .await;
        h.shutdown().await;
        assert_eq!(status, "compacted", "tight window with oversized newest path must still compact: err={err}");
        assert_eq!(
            rendered_short, 25,
            "skipping oversized newest path must still render all 25 fitting short paths"
        );
        assert!(!has_huge, "oversized 2KiB path must be skipped under tight token budget");
        assert!(has_omission, "omission note must report the 1 skipped path");
        assert_eq!(full_mod, 26, "full cumulative modified_files in details must keep all 26 paths");
    })
    .await
}

/// When prune falls back to rewriting inside a prompt-cached prefix and local summarisation runs
/// next on the same model within `input_budget`, the summary request reuses the original unpruned
/// cached prefix; when the unpruned prefix does not fit `input_budget`, it keeps the pruned input.
#[tokio::test]
async fn local_summary_reuses_cached_prefix_after_cache_breaking_prune_when_budget_allows() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let threshold = (base + 1400) * 10 / 9;

        // Case 1: unpruned history fits the summary model's window -> summary request preserves
        // the original unpruned tool_result verbatim (no prune marker).
        {
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": 40000, "max_output": 2000 }
                },
                "plugins": {
                    "compact": {
                        "auto": false,
                        "threshold_tokens": threshold,
                        "keep_recent_tokens": 50,
                        "recent_user_tokens": 0,
                        "prune_tool_result_chars": 400,
                        "prune_head_chars": 80,
                        "prune_tail_chars": 40,
                        "prune_protect_tokens": 50,
                        "prune_min_saving_tokens": 20,
                        "stages": ["prune", "local"]
                    }
                }
            });
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([{ "text": "## Summary\nCompact overview" }]))
                .config(cfg)
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "U", h.service_table("usage").unwrap());
            let (status, summary_req): (String, String) = eval(
                &h,
                r#"
                local big_cached_output = "CACHED-HEAD " .. string.rep("cached-tool-body ", 220) .. " CACHED-TAIL"
                local big_recent_reply = string.rep("subsequent work details ", 360)
                A:set_messages({
                    { role = "user", content = { { type = "text", text = "inspect repository" } } },
                    { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = {} } } },
                    { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = big_cached_output } } },
                    { role = "assistant", content = { { type = "text", text = big_recent_reply } } },
                    { role = "user", content = { { type = "text", text = "final question" } } },
                    { role = "assistant", content = { { type = "text", text = "short answer" } } },
                })
                -- Record real provider cache_read usage on the latest assistant message so both
                -- usage.last_cache_read and compact's usage_current() reflect the cached prefix.
                C.cordis:get("bus"):emit("item/completed", {
                    item = {
                        message = {
                            role = "assistant",
                            provider_id = "faux",
                            model_id = "echo",
                            usage = { input = 100, output = 20, cache_read = 5000 },
                        },
                    },
                })
                local captured = ""
                local orig_complete = L.complete
                L.complete = function(self, req)
                    if req.purpose == "compact" then
                        captured = mare.json.encode(req.messages)
                    end
                    return orig_complete(self, req)
                end
                local res = K:run()
                return tostring(res and res.status or ""), captured
                "#,
            )
            .await;
            assert_eq!(status, "compacted");
            assert!(
                summary_req.contains("CACHED-HEAD ") && summary_req.contains("cached-tool-body "),
                "summary request must reuse original unpruned cached prefix: {summary_req}"
            );
            assert!(
                !summary_req.contains("tool result middle pruned"),
                "summary request must not rewrite the cached prefix when unpruned fits budget: {summary_req}"
            );
            h.shutdown().await;
        }

        // Case 2: tight window where the unpruned tool output exceeds input_budget -> falls back
        // to the pruned input so compaction still succeeds cleanly.
        {
            let tight_window = base + 3200;
            let tight_threshold = (base + 1400) * 10 / 9;
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": tight_window, "max_output": 1000 }
                },
                "plugins": {
                    "compact": {
                        "auto": false,
                        "threshold_tokens": tight_threshold,
                        "headroom_tokens": 500,
                        "summary_max_tokens": 1000,
                        "keep_recent_tokens": 50,
                        "recent_user_tokens": 0,
                        "prune_tool_result_chars": 400,
                        "prune_head_chars": 80,
                        "prune_tail_chars": 40,
                        "prune_protect_tokens": 50,
                        "prune_min_saving_tokens": 20,
                        "stages": ["prune", "local"]
                    }
                }
            });
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([{ "text": "## Summary\nCompact tight" }]))
                .config(cfg)
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "U", h.service_table("usage").unwrap());
            let (status, summary_req): (String, String) = eval(
                &h,
                r#"
                -- Huge tool output (~3000+ tokens) exceeds tight input_budget (~2200 tokens)
                -- unless pruned, while pruned output + remaining messages fit easily.
                local huge_cached_output = "HUGE-HEAD " .. string.rep("overflow-body-chunk ", 700) .. " HUGE-TAIL"
                local medium_reply = string.rep("subsequent work details ", 260)
                A:set_messages({
                    { role = "user", content = { { type = "text", text = "inspect huge file" } } },
                    { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = {} } } },
                    { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = huge_cached_output } } },
                    { role = "assistant", content = { { type = "text", text = medium_reply } } },
                    { role = "user", content = { { type = "text", text = "final question" } } },
                    { role = "assistant", content = { { type = "text", text = "short answer" } } },
                })
                C.cordis:get("bus"):emit("item/completed", {
                    item = {
                        message = {
                            role = "assistant",
                            provider_id = "faux",
                            model_id = "echo",
                            usage = { input = 100, output = 20, cache_read = 5000 },
                        },
                    },
                })
                local captured = ""
                local orig_complete = L.complete
                L.complete = function(self, req)
                    if req.purpose == "compact" then
                        captured = mare.json.encode(req.messages)
                    end
                    return orig_complete(self, req)
                end
                local res = K:run()
                return tostring(res and res.status or ""), captured
                "#,
            )
            .await;
            assert_eq!(status, "compacted");
            assert!(
                summary_req.contains("tool result middle pruned"),
                "tight budget must keep pruned input when unpruned prefix does not fit: {summary_req}"
            );
            h.shutdown().await;
        }

        // Case 3: hybrid budget — full pre-prune history exceeds input_budget, but restoring ONLY
        // the messages inside `cached_tokens` while keeping post-cache messages pruned fits the
        // budget. The summary request must preserve the unpruned cached prefix and keep the
        // post-cache suffix pruned.
        {
            let hybrid_window = base + 3400;
            let hybrid_threshold = (base + 1400) * 10 / 9;
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": hybrid_window, "max_output": 800 }
                },
                "plugins": {
                    "compact": {
                        "auto": false,
                        "threshold_tokens": hybrid_threshold,
                        "headroom_tokens": 500,
                        "summary_max_tokens": 800,
                        "keep_recent_tokens": 50,
                        "recent_user_tokens": 0,
                        "prune_tool_result_chars": 400,
                        "prune_head_chars": 80,
                        "prune_tail_chars": 40,
                        "prune_protect_tokens": 50,
                        "prune_min_saving_tokens": 3500,
                        "stages": ["prune", "local"]
                    }
                }
            });
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([{ "text": "## Summary\nCompact hybrid" }]))
                .config(cfg)
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            let (status, summary_req): (String, String) = eval(
                &h,
                r#"
                -- Cached prefix tool output (~900 tokens) + post-cache huge tool output (~2600 tokens):
                -- Full pre-prune (~3500+) exceeds input_budget (~2600), while cached pre-prune (~900)
                -- + pruned post-cache (~150) fits cleanly.
                local cached_out = "CACHED-PREFIX-HEAD " .. string.rep("cached-prefix-body ", 130) .. " CACHED-PREFIX-MIDDLE-MARKER " .. string.rep("cached-prefix-body ", 130) .. " CACHED-PREFIX-TAIL"
                local post_out = "POST-CACHE-HEAD " .. string.rep("post-cache-huge-chunk ", 375) .. " POST-CACHE-MIDDLE-MARKER " .. string.rep("post-cache-huge-chunk ", 375) .. " POST-CACHE-TAIL"
                local m1 = { role = "user", content = { { type = "text", text = "step 1" } } }
                local m2 = { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = {} } } }
                local m3 = { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = cached_out } } }
                local m4 = { role = "assistant", content = { { type = "tool_call", id = "c2", name = "read", arguments = {} } } }
                local m5 = { role = "tool_result", tool_call_id = "c2", content = { { type = "text", text = post_out } } }
                local m6 = { role = "assistant", content = { { type = "text", text = "done reading" } } }
                local m7 = { role = "user", content = { { type = "text", text = "final question" } } }
                local m8 = { role = "assistant", content = { { type = "text", text = "short answer" } } }
                A:set_messages({ m1, m2, m3, m4, m5, m6, m7, m8 })
                -- Cache covers m1..m3 only; m5 is outside the cached prefix.
                local cached_boundary = mare.text.tokens(m1) + mare.text.tokens(m2) + mare.text.tokens(m3) + 10
                C.cordis:get("bus"):emit("item/completed", {
                    item = {
                        message = {
                            role = "assistant",
                            provider_id = "faux",
                            model_id = "echo",
                            usage = { input = 100, output = 20, cache_read = cached_boundary },
                        },
                    },
                })
                local captured = ""
                local orig_complete = L.complete
                L.complete = function(self, req)
                    if req.purpose == "compact" then
                        captured = mare.json.encode(req.messages)
                    end
                    return orig_complete(self, req)
                end
                local res = K:run()
                return tostring(res and res.status or ""), captured
                "#,
            )
            .await;
            assert_eq!(status, "compacted");
            assert!(
                summary_req.contains("CACHED-PREFIX-MIDDLE-MARKER"),
                "hybrid summary request must preserve unpruned cached prefix: {summary_req}"
            );
            assert!(
                summary_req.contains("tool result middle pruned") && !summary_req.contains("POST-CACHE-MIDDLE-MARKER"),
                "hybrid summary request must keep post-cache suffix pruned so total fits budget: {summary_req}"
            );
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn repro_398_apply_patch_ranks_moved_file_in_patch_order() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 50,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());

        let (status, has_moved, has_file_01, has_file_40, mod_count, full_mod): (
            String,
            bool,
            bool,
            bool,
            i64,
            i64,
        ) = eval(
            &h,
            r###"
            L.complete = function()
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "## Goal\nPatch files\n## Progress\nMoved old.rs and added 40 files" } },
                }
            end
            local patch = {
                "*** Begin Patch",
                "*** Update File: src/old.rs",
                "*** Move to: src/moved.rs",
                "@@",
                "-old",
                "+new",
            }
            for i = 1, 40 do
                patch[#patch + 1] = string.format("*** Add File: src/file_%02d.rs", i)
                patch[#patch + 1] = "+pub fn f() {}"
            end
            patch[#patch + 1] = "*** End Patch"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "move old.rs and add 40 files" } } },
                {
                    role = "assistant",
                    content = {
                        {
                            type = "tool_call",
                            id = "p1",
                            name = "apply_patch",
                            arguments = { input = table.concat(patch, "\n") },
                        },
                    },
                },
                { role = "tool_result", tool_call_id = "p1", tool_name = "apply_patch", content = { { type = "text", text = "ok" } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "tail" } } },
                { role = "assistant", content = { { type = "text", text = "ack" } } },
            })
            local r = K:run()
            local first = A:list_messages().data[1] or {}
            local summary = (first.content and first.content[1] and first.content[1].text) or ""
            local details = first.details or {}
            local open_tag = "<modified-files>\n"
            local close_tag = "\n</modified-files>"
            local s = summary:find(open_tag, 1, true)
            local e = s and summary:find(close_tag, s + #open_tag, true)
            local body = (s and e) and summary:sub(s + #open_tag, e - 1) or ""
            local n = 0
            for line in body:gmatch("[^\n]+") do
                if line:match("^src/") then n = n + 1 end
            end
            return tostring(r and r.status or "failed"),
                body:find("src/moved.rs", 1, true) ~= nil,
                body:find("src/file_01.rs", 1, true) ~= nil,
                body:find("src/file_40.rs", 1, true) ~= nil,
                n,
                type(details.modified_files) == "table" and #details.modified_files or 0
            "###,
        )
        .await;
        h.shutdown().await;
        assert_eq!(status, "compacted");
        assert_eq!(mod_count, 40, "expected 40 modified files under count cap");
        assert!(!has_moved, "earlier src/moved.rs must rank before later-added src/file_01..40.rs and be omitted");
        assert!(has_file_01, "later-added src/file_01.rs must stay in <modified-files>");
        assert!(has_file_40, "later-added src/file_40.rs must stay in <modified-files>");
        assert_eq!(full_mod, 42, "details must retain old.rs, moved.rs, and all 40 added files");
    })
    .await
}
