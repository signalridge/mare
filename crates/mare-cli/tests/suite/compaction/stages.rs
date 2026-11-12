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
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": base + 300, "keep_recent_tokens": 1 } } });
        let script = json!([
            { "text": "first answer" },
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
        let res = h.prompt(&"please consider this long request ".repeat(80), json!({})).await.unwrap();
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
        h.prompt("one", json!({})).await.unwrap();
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

/// The thrash guard (SPEC §5.5.1 part one; CC "autocompact thrash", dsh "still above threshold
/// after N attempts"): a threshold just above the fixed overhead (system prompt + tools) can never
/// be reached by a summary, so every step compacted again (the A/B run: 99 compactions in 20 min).
/// Without the guard every tool batch triggers another summary; with it the run stops after
/// `stall_limit` (2) with an actionable error and nothing more is sent.
#[tokio::test]
async fn auto_compaction_that_frees_no_room_stops_after_two_in_a_row() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("notes.txt"), "a line of notes to read\n".repeat(80)).unwrap();
        let base = overhead(&env).await;
        let read = json!({ "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] });
        let summary = json!({ "text": "## Summary\nstill reading notes.txt" });
        let script = json!([
            read, summary, read, summary, read, summary, read, summary, { "text": "done" }
        ]);
        // (compactions, error) of one run with the given stall_limit
        let run = |stall_limit: i64| {
            let env = &env;
            let script = script.clone();
            async move {
                let cfg = json!({ "plugins": { "compact": {
                    "threshold_tokens": base + 200, "keep_recent_tokens": 1, "stall_limit": stall_limit } } });
                let h = env.host().faux(script).config(cfg).no_session().build().await;
                expose(&h);
                exec(
                    &h,
                    r#"COMPACTED, STALLED = 0, nil
                       C:on("compact/after", function(ev) if ev.ok then COMPACTED = COMPACTED + 1 end end)
                       C:on("compact/stalled", function(ev) STALLED = ev end)"#,
                )
                .await;
                let res = h.prompt("read notes.txt in steps", json!({})).await.unwrap();
                let (n, stalled): (i64, bool) = eval(&h, "return COMPACTED, STALLED ~= nil").await;
                h.shutdown().await;
                (n, stalled, res)
            }
        };
        // guard effectively off (the old behaviour): a compaction before every request
        let (n, stalled, res) = run(1000).await;
        assert_eq!(n, 4, "every tool batch compacts again: {res}");
        assert!(!stalled && res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "done");
        // the guard: two compactions that left no room, then the run ends, nothing more sent
        let (n, stalled, res) = run(2).await;
        assert_eq!(n, 2, "stops after two compactions in a row: {res}");
        assert!(stalled, "compact/stalled is emitted");
        let err = res["error"].as_str().unwrap_or_default();
        assert!(err.contains("can't get the context below the compaction threshold"), "{res}");
        assert!(err.contains("/new") && err.contains("keep_recent_tokens"), "actionable: {err}");
        assert!(res["text"] != "done", "the run stopped before the next request: {res}");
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
