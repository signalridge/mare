//! The compaction stages: automatic and manual runs, order, limits and what a failed run leaves.

use super::*;

/// What every request carries besides the messages (system prompt + tool declarations): the
/// compaction estimate counts it (Codex history.rs), so token thresholds in tests sit above it.
async fn overhead(env: &TestEnv) -> i64 {
    let h = env.host().faux(json!([])).no_session().build().await;
    global(&h, "K", h.service_table("compact").unwrap());
    let o: i64 = eval(&h, "return K:measure()").await;
    h.shutdown().await;
    o
}

#[tokio::test]
async fn auto_compaction_summarizes_and_resume_sees_the_same_context() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": base + 2200, "keep_recent_tokens": 1 } } });
        let script = json!([
            { "text": format!("first answer {}", "detail ".repeat(700)) },
            { "text": "## Summary\nSUMMARY-MARKER: user asked twice" },
            { "text": "second answer" }
        ]);
        let h = env.host().faux(script.clone()).config(cfg.clone()).build().await;
        expose(&h);
        exec(
            &h,
            r#"COMPACTED = 0 C:on("compact/end", function(ev) if not ev.error then COMPACTED = COMPACTED + 1 end end)
               C:on("request/build", function(req) LAST = mare.json.encode(req.messages) end)"#,
        )
        .await;
        h.prompt("hi", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return COMPACTED").await, 0, "below the threshold nothing is compacted");
        let res = h.prompt(&"please consider this long request ".repeat(150), json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "second answer");
        assert_eq!(eval::<i64>(&h, "return COMPACTED").await, 1);
        let last: String = eval(&h, "return LAST").await;
        assert!(last.contains("SUMMARY-MARKER"), "summary must lead the next request: {last}");
        assert!(!last.contains("first answer"), "compacted turns are not resent verbatim: {last}");
        assert!(last.contains("<recovery>"), "the summary says where the originals are: {last}");
        let (count, path): (i64, String) = eval(&h, "return #A:messages(nil), S:info(nil).path").await;
        h.shutdown().await;

        let entries: Vec<serde_json::Value> =
            std::fs::read_to_string(&path).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let c = entries.iter().find(|e| e["type"] == "compaction").expect("compaction entry");
        assert!(c["first_kept"].is_string() && c["summary"].as_str().unwrap().contains("SUMMARY-MARKER"), "{c}");
        assert_eq!(c["method"], "local", "{c}");
        assert!(c["range"]["from"].is_string() && c["range"]["to"].is_string(), "{c}");

        let h = env.host().faux(script).config(cfg).resume().build().await;
        assert_eq!(h.state().await["message_count"], count, "resume rebuilds the post-compaction context");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn manual_compact_command_rewrites_history() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "a1" }, { "text": "a2" }, { "text": "## Summary\nMANUAL-SUMMARY" }]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } }))
            .no_session()
            .build()
            .await;
        h.prompt(&"one detailed request ".repeat(200), json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        let before: i64 = eval(&h, "return #A:messages(nil)").await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, after, text): (bool, i64, String) =
            eval(&h, "local ok = K:run(nil); return ok == true, #A:messages(nil), mare.json.encode(A:messages(nil))")
                .await;
        assert!(ok);
        assert!(after < before, "{before} → {after}");
        assert!(text.contains("MANUAL-SUMMARY"), "{text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn stages_run_in_order_and_stop_once_below_the_threshold() {
    local(async {
        let env = TestEnv::new().await;
        // the read returns ~12k tokens (capped at 50KB); the threshold is 14k tokens
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": base + 14_000, "keep_recent_tokens": 5000, "prune_tool_result_chars": 2000,
            "prune_protect_tokens": 5000, "prune_min_saving_tokens": 1000 } } });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "read it" },
            { "text": "answer without any summary" }
        ]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        exec(&h, r#"STAGES, SUMMARIZED = {}, 0
            C:on("compact/stage", function(ev) if ev.phase == "after" then STAGES[#STAGES + 1] = ev.stage .. (ev.changed and "+" or "-") end end)
            C:on("compact/start", function() SUMMARIZED = SUMMARIZED + 1 end)"#).await;
        h.prompt("read big.txt", json!({})).await.unwrap();
        // the next prompt crosses the threshold; the (now old) big output is pruned instead
        let res = h.prompt(&"please answer now ".repeat(1000), json!({})).await.unwrap();
        assert_eq!(res["text"], "answer without any summary", "{res}");
        let (stages, summarized, path): (String, i64, String) =
            eval(&h, "return table.concat(STAGES, ','), SUMMARIZED, S:info(nil).path").await;
        assert_eq!(stages, "prune+", "pruning alone was enough: later stages never ran");
        assert_eq!(summarized, 0);
        h.shutdown().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        let prune = raw.lines().find(|l| l.contains(r#""type":"prune""#)).expect("the prune is persisted");
        assert!(prune.contains(r#""method":"prune""#), "{prune}");
    })
    .await
}

#[tokio::test]
async fn overflow_compacts_at_most_three_times_in_a_row_then_stops() {
    local(async {
        let env = TestEnv::new().await;
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env.host().faux(json!([overflow, overflow, overflow, overflow, overflow])).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        // a summary stage that always "succeeds": each overflow round compacts, then retries
        exec(
            &h,
            r#"ROUNDS = 0
               K:register_stage(nil, "local", function() ROUNDS = ROUNDS + 1 return true end, { summary = true })"#,
        )
        .await;
        let res = h.prompt("hello", json!({})).await.unwrap();
        let rounds: i64 = eval(&h, "return ROUNDS").await;
        assert_eq!(rounds, 3, "three compactions, then no more");
        let err = res["error"].as_str().unwrap_or_default();
        assert!(err.contains("after 3 compactions"), "{res}");
        h.shutdown().await;
    })
    .await
}

/// A low threshold makes the original runaway impossible to compact below the target. The
/// three candidate failures happen in one run, leave the conversation intact and stop the turn.
#[tokio::test]
async fn auto_compaction_that_frees_no_room_stops_after_three_attempts() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("notes.txt"), "a line of notes to read\n".repeat(80)).unwrap();
        let base = overhead(&env).await;
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "## Summary\nstill reading notes.txt" },
            { "text": "## Summary\nstill reading notes.txt" },
            { "text": "## Summary\nstill reading notes.txt" },
            { "text": "done" }
        ]);
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": base + 200, "keep_recent_tokens": 1 } } });
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"ATTEMPTS, STALLED = 0, nil
            C:on("compact/start", function() ATTEMPTS = ATTEMPTS + 1 end)
            C:on("compact/stalled", function(ev) STALLED = ev end)"#,
        )
        .await;
        let res = h.prompt("read notes.txt in steps", json!({})).await.unwrap();
        let (attempts, stalled, summaries): (i64, bool, i64) = eval(
            &h,
            r#"
            local n = 0 for _, m in ipairs(A:messages(nil)) do if m.compaction then n = n + 1 end end
            return ATTEMPTS, STALLED ~= nil, n"#,
        )
        .await;
        assert_eq!(attempts, 3, "three attempts within one run: {res}");
        assert!(stalled, "compact/stalled is emitted");
        assert_eq!(summaries, 0, "failed candidates never replace the context");
        let err = res["error"].as_str().unwrap_or_default();
        assert!(err.contains("can't get the context below the compaction threshold"), "{res}");
        assert!(err.contains("/new") && err.contains("keep_recent_tokens"), "actionable: {err}");
        assert!(res["text"] != "done", "the run stopped before the next request: {res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn provider_usage_is_void_after_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let h = env.host().faux(json!([{ "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(4)).await;
        global(&h, "K", h.service_table("compact").unwrap());
        // the provider reported a nearly full window for the current context
        exec(&h, r#"C:emit("agent/message", { message = { role = "assistant", usage = { input = 90000, output = 0, cache_read = 0, cache_write = 0 } } })"#).await;
        let stale: i64 = eval(&h, "return K:measure()").await;
        assert!(stale >= 90000, "usage of the current context counts: {stale}");
        let (ok, fresh): (bool, i64) = eval(&h, "local ok = K:run(nil); return ok == true, K:measure()").await;
        assert!(ok);
        assert!(fresh < 90000, "the old high-water mark no longer applies (new context version): {fresh}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_prune_stays_persisted_when_the_later_summary_fails() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let cfg = json!({ "plugins": { "compact": {
            "keep_recent_tokens": 1, "prune_tool_result_chars": 2000,
            "prune_protect_tokens": 100, "prune_min_saving_tokens": 1000 } } });
        let fail = json!({ "error": "summarizer down", "retryable": false });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "read it" },
            fail, fail, fail
        ]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        h.prompt("read big.txt", json!({})).await.unwrap();
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, text, path): (bool, String, String) =
            eval(&h, "local ok = K:run(nil); return ok == true, mare.json.encode(A:messages(nil)), S:info(nil).path")
                .await;
        assert!(!ok, "the summary failed");
        assert!(
            text.contains("tool result middle pruned"),
            "the prune is still in effect: {}",
            &text[..text.len().min(400)]
        );
        h.shutdown().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.lines().any(|l| l.contains(r#""type":"prune""#)), "and persisted");
        assert!(!raw.lines().any(|l| l.contains(r#""type":"compaction""#)), "no summary was recorded");
    })
    .await
}

#[tokio::test]
async fn a_model_without_a_pressure_budget_is_a_configuration_error() {
    local(async {
        let env = TestEnv::new().await;
        // faux: 100k window, 4096 output reserve → 95904 message budget; 99000 headroom leaves none
        let cfg = json!({ "plugins": { "compact": { "headroom_tokens": 99_000 } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, r#"NOTICES = {} C:on("agent/notice", function(ev) NOTICES[#NOTICES + 1] = ev.text end)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, &long_history(3)).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err): (bool, String) = eval(&h, "local ok, err = K:run(nil); return ok == true, tostring(err)").await;
        assert!(!ok);
        assert!(err.contains("no pressure budget") && err.contains("headroom"), "{err}");
        // selecting the model reports it right away
        let notices: Vec<String> =
            eval(&h, r#"L:set_model(nil, "faux/echo2") mare.task.sleep(10) return NOTICES"#).await;
        assert!(notices.iter().any(|n| n.contains("no pressure budget")), "{notices:?}");
        h.shutdown().await;
    })
    .await
}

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
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        exec(&h, r#"local m = A:messages(nil) m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } } A:set_messages(nil, m)"#).await;
        global(&h, "K", h.service_table("compact").unwrap());
        for want in ["empty", "token cap"] {
            let (ok, err, n): (bool, String, i64) =
                eval(&h, "local ok, e = K:run(nil) return ok == true, tostring(e), #A:messages(nil)").await;
            assert!(!ok && err.contains(want), "{want}: {err}");
            assert_eq!(n, 7, "{want}: history untouched");
        }
        let (ok, concurrent, n): (bool, String, i64) = eval(
            &h,
            r#"local second
               local t = mare.task.spawn(function() mare.task.sleep(20) local _, e = K:run(nil) second = e K:abort() end)
               local ok = K:run(nil)
               t:wait()
               return ok == true, tostring(second), #A:messages(nil)"#,
        )
        .await;
        assert!(!ok, "the cancelled compaction failed");
        assert!(concurrent.contains("already compacting"), "{concurrent}");
        assert_eq!(n, 7, "cancelled: history untouched");
        let (ok, text): (bool, String) = eval(&h, "local ok = K:run(nil) return ok == true, mare.json.encode(A:messages(nil))").await;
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
        let h = env.host().faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first request ".repeat(30), json!({})).await.unwrap();
        h.prompt(&"second request ".repeat(30), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, before, after, path): (bool, String, String, String) = eval(
            &h,
            r#"
            local before = mare.json.encode(A:messages(nil))
            local ok = K:run(nil)
            return ok == true, before, mare.json.encode(A:messages(nil)), S:info(nil).path"#,
        )
        .await;
        assert!(!ok);
        assert_eq!(after, before, "rejected summaries do not replace history");
        h.shutdown().await;
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(!raw.lines().any(|line| line.contains(r#""type":"compaction""#)), "no rejected candidate is recorded");
        let h = env.host().faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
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
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (initial, unchanged, grown): (i64, i64, i64) = eval(&h, r#"
            COUNT = 0
            K:register_stage(nil, "local", function() COUNT = COUNT + 1 return true end, { summary = true })
            A:set_messages(nil, { { role = "user", content = { { type = "text", text = string.rep("x", 400) } } } })
            local m = L:current(nil)
            C:waterfall("context/transform", A:messages(nil), m)
            local initial = COUNT
            C:waterfall("context/transform", A:messages(nil), m)
            local unchanged = COUNT
            local messages = A:messages(nil)
            messages[#messages + 1] = { role = "assistant", content = { { type = "text", text = string.rep("y", 100) } } }
            A:set_messages(nil, messages)
            C:waterfall("context/transform", A:messages(nil), m)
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
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        let (calls, stalled, changed, err, first, second): (i64, bool, bool, String, i64, i64) = eval(
            &h,
            r#"
            CALLS, STALLED, LAST_ERROR = 0, false, nil
            L.complete = function()
                CALLS = CALLS + 1
                return { stop_reason = "error", error = "AUTH-FAIL-SENTINEL", error_kind = "auth" }
            end
            C:on("compact/stalled", function() STALLED = true end)
            C:on("compact/end", function(ev) LAST_ERROR = ev.error end)
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("first ", 1600) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 1600) } } },
                { role = "user", content = { { type = "text", text = string.rep("last ", 1600) } } },
            })
            local before = mare.json.encode(A:messages(nil))
            local model = L:current(nil)
            C:waterfall("context/transform", A:messages(nil), model)
            local first = CALLS
            C:waterfall("context/transform", A:messages(nil), model)
            return CALLS, STALLED, before ~= mare.json.encode(A:messages(nil)), tostring(LAST_ERROR), first, CALLS"#,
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
        let answer = "answer ".repeat(860);
        let summary = json!({ "text": "## Summary\nCONVERGED" });
        let script = json!([{ "text": answer }, { "text": answer }, summary, summary, summary, summary]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "keep_recent_tokens": 2000, "recent_user_tokens": 10000, "stages": ["local"] } } });
        let h = env.host().faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first request ".repeat(430), json!({})).await.unwrap();
        h.prompt(&"second request ".repeat(400), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, r#"ATTEMPTS = 0 C:on("compact/start", function() ATTEMPTS = ATTEMPTS + 1 end)"#).await;
        let (ok, attempts, used, path): (bool, i64, i64, String) = eval(
            &h,
            r#"
            local ok = K:run(nil)
            return ok == true, ATTEMPTS, K:measure(), S:info(nil).path"#,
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
        let h = env.host().faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert!(resumed.contains("CONVERGED"), "resume restores the accepted summary: {resumed}");
        h.shutdown().await;
    })
    .await
}

/// Re-summarizing only the previous checkpoint preserves a usable log range across resume.
#[tokio::test]
async fn a_previous_summary_can_be_recompressed_with_a_durable_recovery_range() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": {
            "auto": false, "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"],
            "model_thresholds": { "faux/echo2": { "tokens": base + 1000 } } } } });
        let script = json!([{ "text": "a1" }, { "text": "a2" },
            { "text": "previous summary ".repeat(500) }, { "text": "turn prefix" },
            { "text": "SHORT-SUMMARY" }]);
        let h = env.host().faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first ".repeat(2000), json!({})).await.unwrap();
        h.prompt(&"second ".repeat(1700), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (first, first_error, second, second_error, path, replies): (bool, String, bool, String, String, String) = eval(
            &h,
            r#"
            local first, first_error = K:run(nil)
            L:set_model(nil, "faux/echo2")
            local replies, complete = {}, L.complete
            L.complete = function(self, caller, req)
                local res = complete(self, caller, req)
                replies[#replies + 1] = #(L:text_of(nil, res) or "")
                return res
            end
            local second, second_error = K:run(nil)
            return first == true, tostring(first_error), second == true, tostring(second_error), S:info(nil).path, mare.json.encode(replies)"#,
        )
        .await;
        assert!(first && second, "first: {first_error}; second: {second_error}; reply lengths: {replies}");
        h.shutdown().await;
        let entries: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|entry: &serde_json::Value| entry["type"] == "compaction")
            .collect();
        assert_eq!(entries.len(), 2);
        let old_id = entries[0]["id"].as_str().unwrap();
        assert_eq!(entries[1]["range"]["from"], old_id);
        assert_eq!(entries[1]["range"]["to"], old_id);
        assert!(
            entries[1]["summary"].as_str().unwrap().contains(old_id),
            "the recovery footer points to the old checkpoint"
        );
        let h = env.host().faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert!(resumed.contains("SHORT-SUMMARY") && resumed.contains(old_id), "{resumed}");
        h.shutdown().await;
    })
    .await
}

/// An extension may recover after the built-in local stage exhausts its candidates.
#[tokio::test]
async fn a_later_custom_stage_can_recover_after_local_candidates_fail() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let summary = json!({ "text": "small summary" });
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": base + 200,
            "keep_recent_tokens": 1, "stages": ["local", "rescue"] } } });
        let h = env.host().faux(json!([summary, summary, summary])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, attempts, rescued, stalled): (bool, i64, bool, bool) = eval(
            &h,
            r#"
            ATTEMPTS, RESCUED, STALLED = 0, false, false
            C:on("compact/start", function() ATTEMPTS = ATTEMPTS + 1 end)
            C:on("compact/stalled", function() STALLED = true end)
            K:register_stage(nil, "rescue", function()
                RESCUED = true
                A:set_messages(nil, {})
                return true
            end, { summary = true })
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("first ", 700) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 700) } } },
                { role = "user", content = { { type = "text", text = string.rep("last ", 700) } } },
            })
            local ok = K:run(nil, nil, { reason = "auto" })
            return ok == true, ATTEMPTS, RESCUED, STALLED"#,
        )
        .await;
        assert!(ok && rescued, "the extension successfully reduced the context");
        assert_eq!(attempts, 3, "the built-in stage exhausted its candidates first");
        assert!(!stalled, "a recovered run must not trip the circuit breaker");
        h.shutdown().await;
    })
    .await
}
