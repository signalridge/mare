//! The compaction stages: automatic and manual runs, order, limits and what a failed run leaves.

use super::*;

/// What every request carries besides the messages (system prompt + tool declarations): the
/// compaction estimate counts it (Codex history.rs), so token thresholds in tests sit above it.
pub(super) async fn overhead(env: &TestEnv) -> i64 {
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

/// A target below the fixed overhead cannot be reached even with an empty summary.
/// Detect this before calling the summarizer, leave the conversation intact and stop the turn.
#[tokio::test]
async fn auto_compaction_impossible_budget_stalls_without_summary_requests() {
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
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"ATTEMPTS, REQUESTS, STALLED = 0, 0, nil
            local complete = L.complete
            L.complete = function(self, caller, req)
                if req.purpose == "compact" then REQUESTS = REQUESTS + 1 end
                return complete(self, caller, req)
            end
            C:on("compact/start", function() ATTEMPTS = ATTEMPTS + 1 end)
            C:on("compact/stalled", function(ev) STALLED = ev end)"#,
        )
        .await;
        let res = h.prompt("read notes.txt in steps", json!({})).await.unwrap();
        let (attempts, requests, stalled, count, summaries, history): (i64, i64, bool, i64, i64, String) = eval(
            &h,
            r#"
            local n = 0 for _, m in ipairs(A:messages(nil)) do if m.compaction then n = n + 1 end end
            return ATTEMPTS, REQUESTS, STALLED ~= nil, STALLED and STALLED.compactions or -1, n, mare.json.encode(A:messages(nil))"#,
        )
        .await;
        assert_eq!((attempts, requests), (0, 0), "impossible candidates must not request summaries: {res}");
        assert!(stalled, "compact/stalled is emitted");
        assert_eq!(count, 0, "stalled event reports the actual number of candidates");
        assert_eq!(summaries, 0, "failed candidates never replace the context");
        assert!(
            history.contains("read notes.txt in steps") && history.contains("a line of notes to read"),
            "{history}"
        );
        let err = res["error"].as_str().unwrap_or_default();
        assert!(err.contains("can't get the context below the compaction threshold"), "{res}");
        assert!(err.contains("after 0 attempts"), "{err}");
        assert!(err.contains("/new") && err.contains("keep_recent_tokens"), "actionable: {err}");
        assert!(res["text"] != "done", "the run stopped before the next request: {res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn no_summary_is_requested_when_even_minimal_user_retention_cannot_fit() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let probe = env.host().faux(json!([])).no_session().build().await;
        let (envelope, minimum_user): (i64, i64) = eval(&probe, r#"
            local envelope = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n\n</summary>"
            local user = "L\n[... truncated to fit the compacted context ...]"
            return mare.text.tokens({ { type = "text", text = envelope } }),
                   mare.text.tokens({ { type = "text", text = user } })"#).await;
        probe.shutdown().await;
        let limit = (base + envelope + minimum_user / 2) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": limit,
            "keep_recent_tokens": 1, "recent_user_tokens": 1, "stages": ["local"] } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (ok, requests, stalled, unchanged): (bool, i64, bool, bool) = eval(&h, r#"
            REQUESTS, STALLED = 0, false
            L.complete = function() REQUESTS = REQUESTS + 1; return { stop_reason = "stop", content = {
                { type = "text", text = "summary" } } } end
            C:on("compact/stalled", function() STALLED = true end)
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("first ", 1000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 1000) } } },
                { role = "user", content = { { type = "text", text = "LATEST " .. string.rep("last ", 1000) } } },
            })
            local before = mare.json.encode(A:messages(nil))
            local ok = K:run(nil, nil, { reason = "auto" })
            return ok == true, REQUESTS, STALLED, before == mare.json.encode(A:messages(nil))"#).await;
        assert!(!ok && stalled && unchanged, "unreachable budget must fail without changing the history");
        assert_eq!(requests, 0, "even the minimum retained user message cannot fit");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn a_nonshrinking_mid_turn_summary_stops_without_repeated_requests() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": (base + 900) * 10 / 9,
            "stages": ["local"] } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (ok, requests, stalled, attempts, unchanged): (bool, i64, bool, i64, bool) = eval(
            &h,
            r#"
            REQUESTS, STALLED = 0, nil
            L.complete = function()
                REQUESTS = REQUESTS + 1
                return { role = "assistant", stop_reason = "stop", content = {
                    { type = "text", text = string.rep("long summary ", 500) } } }
            end
            C:on("compact/stalled", function(ev) STALLED = ev end)
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("request ", 400) } } },
                { role = "assistant", content = { { type = "tool_call", id = "call-1", name = "read",
                    arguments = { path = "notes.txt" } } } },
                { role = "tool_result", tool_call_id = "call-1", content = {
                    { type = "text", text = string.rep("result ", 400) } } },
            })
            A.busy = function() return true end
            local before = mare.json.encode(A:messages(nil))
            local ok = K:run(nil, nil, { reason = "auto" })
            return ok == true, REQUESTS, STALLED ~= nil, STALLED and STALLED.compactions or -1,
                before == mare.json.encode(A:messages(nil))"#,
        )
        .await;
        assert!(!ok && stalled && unchanged, "ok={ok} stalled={stalled} unchanged={unchanged} requests={requests}");
        assert_eq!((requests, attempts), (1, 1), "a full-range nonshrinking summary cannot benefit from retries");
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
        let (notices, accepted, selected): (Vec<String>, bool, String) = eval(
            &h,
            r#"
            local accepted = pcall(L.set_model, L, nil, "faux/echo2")
            mare.task.sleep(10)
            return NOTICES, accepted, L:current(nil).ref
        "#,
        )
        .await;
        assert!(notices.iter().any(|n| n.contains("no pressure budget")), "{notices:?}");
        assert!(!accepted, "invalid pressure budgets must reject model admission");
        assert_eq!(selected, "faux/echo");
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
        let answer = "answer ".repeat(500);
        let summary = json!({ "text": format!("## Summary\n{}", "CONVERGED ".repeat(500)) });
        let script = json!([{ "text": answer }, { "text": answer }, summary, summary, summary, summary]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "threshold_tokens": limit,
            "keep_recent_tokens": 2000, "recent_user_tokens": 100, "stages": ["local"] } } });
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

#[tokio::test]
async fn last_compaction_tier_keeps_the_latest_user_message_truncated() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 1000) * 10 / 9;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": limit,
            "keep_recent_tokens": 10000, "recent_user_tokens": 10000, "stages": ["local"] } } });
        let summary = json!({ "text": "small summary" });
        let h = env.host().faux(json!([summary, summary, summary])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (ok, err, latest, used, requests): (bool, String, String, i64, i64) = eval(&h, r#"
            REQUESTS = 0
            local complete = L.complete
            L.complete = function(self, caller, req)
                if req.purpose == "compact" then REQUESTS = REQUESTS + 1 end
                return complete(self, caller, req)
            end
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("first ", 1000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 1000) } } },
                { role = "user", content = { { type = "text", text = "LATEST-USER-START " .. string.rep("latest ", 15000) } } },
            })
            local ok, err = K:run(nil, nil, { reason = "auto" })
            local kept = ""
            for _, m in ipairs(A:messages(nil)) do
                if m.preserved and m.role == "user" then
                    for _, b in ipairs(m.content or {}) do kept = kept .. (b.text or "") end
                end
            end
            return ok == true, tostring(err), kept, K:measure(), REQUESTS"#).await;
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
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            REQUESTS, STARTS, COMPACT_OK, COMPACT_ERROR, KEPT = 0, 0, false, nil, ""
            local complete = L.complete
            L.complete = function(self, caller, req)
                if req.purpose == "compact" then
                    REQUESTS = REQUESTS + 1
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "Summary\n" .. string.rep("summary ", 400) } } }
                end
                return complete(self, caller, req)
            end
            C:on("compact/start", function() STARTS = STARTS + 1 end)
            C:on("context/transform", function(msgs)
                if msgs[#msgs].role ~= "tool_result" or DONE then return msgs end
                DONE = true
                COMPACT_OK, COMPACT_ERROR = K:run(nil, nil, { reason = "overflow" })
                for _, m in ipairs(A:messages(nil)) do
                    if m.preserved and m.role == "user" then KEPT = m.content[1].text end
                end
                return COMPACT_OK and table.copy(A:messages(nil)) or msgs
            end, { priority = -10 })"#,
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
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            INPUTS, COMPACT_OK, COMPACT_ERROR = {}, false, nil
            local complete = L.complete
            L.complete = function(self, caller, req)
                if req.purpose == "compact" then
                    INPUTS[#INPUTS + 1] = mare.json.encode(req.messages)
                    if #INPUTS == 1 then
                        local m = A:messages(nil)
                        local tail = m[#m]
                        tail.content[1].text = tail.content[1].text .. " MUTATED-IN-PLACE"
                    end
                    return { role = "assistant", stop_reason = "stop", content = {
                        { type = "text", text = "Summary\n" .. string.rep("summary ", 400) } } }
                end
                return complete(self, caller, req)
            end
            C:on("context/transform", function(msgs)
                if msgs[#msgs].role ~= "tool_result" or DONE then return msgs end
                DONE = true
                COMPACT_OK, COMPACT_ERROR = K:run(nil, nil, { reason = "overflow" })
                return COMPACT_OK and table.copy(A:messages(nil)) or msgs
            end, { priority = -10 })"#,
        )
        .await;
        let prompt = format!("MID-USER-START {}", "user ".repeat(1000));
        let res = h.prompt(&prompt, json!({})).await.unwrap();
        let (ok, err, requests, summaries): (bool, String, i64, i64) = eval(
            &h,
            r#"local n = 0
                for _, m in ipairs(A:messages(nil)) do if m.compaction then n = n + 1 end end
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
        let h = env.host().faux(json!([{ "text": "tiny summary" }])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, messages): (bool, String, String) = eval(
            &h,
            r#"
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = "image request" },
                    { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG-CONTENT") } } },
                { role = "assistant", content = { { type = "text", text = string.rep("work ", 1200) } } },
                { role = "user", content = { { type = "text", text = "tail request" } } },
            })
            local ok, err = K:run(nil)
            return ok == true, tostring(err), mare.json.encode(A:messages(nil))"#,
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
            local replies, complete = {}, L.complete
            L.complete = function(self, caller, req)
                local res = complete(self, caller, req)
                replies[#replies + 1] = #(L:text_of(nil, res) or "")
                return res
            end
            -- A smaller target now recompresses the checkpoint during model admission.
            local second, second_error = pcall(L.set_model, L, nil, "faux/echo2")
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
        let summary = json!({ "text": "large but valid summary ".repeat(1000) });
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": (base + 2200) * 10 / 9,
            "keep_recent_tokens": 1, "recent_user_tokens": 100, "stages": ["local", "rescue"] } } });
        let h = env.host().faux(json!([summary, summary, summary])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (ok, attempts, rescued, stalled, requests, ranges_differ): (bool, i64, bool, bool, i64, bool) = eval(
            &h,
            r#"
            ATTEMPTS, RESCUED, STALLED = 0, false, false
            local requests, complete = {}, L.complete
            L.complete = function(self, caller, req)
                if req.purpose == "compact" then requests[#requests + 1] = mare.json.encode(req.messages) end
                return complete(self, caller, req)
            end
            C:on("compact/start", function() ATTEMPTS = ATTEMPTS + 1 end)
            C:on("compact/stalled", function() STALLED = true end)
            K:register_stage(nil, "rescue", function()
                RESCUED = true
                A:set_messages(nil, {})
                return true
            end, { summary = true })
            A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = string.rep("first ", 3000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 3000) } } },
                { role = "user", content = { { type = "text", text = string.rep("last ", 300) } } },
            })
            local ok = K:run(nil, nil, { reason = "auto" })
            return ok == true, ATTEMPTS, RESCUED, STALLED, #requests,
                #requests == 2 and requests[1] ~= requests[2]"#,
        )
        .await;
        assert!(ok && rescued, "the extension successfully reduced the context");
        assert_eq!(attempts, 3, "the built-in stage exhausted its candidates first");
        assert_eq!(requests, 2, "equal ranges share a request, changed ranges do not");
        assert!(ranges_differ, "distinct requests must contain different summary inputs");
        assert!(!stalled, "a recovered run must not trip the circuit breaker");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn register_stage_out_of_order_disposal_does_not_resurrect_or_leak_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["custom", "tail"] } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (r1, r2, r3, r4, r5): (String, String, String, String, String) = eval(
            &h,
            r#"
            local calls = {}
            local function make_caller()
                local cbs = {}
                return {
                    on_dispose = function(_, fn) cbs[#cbs + 1] = fn end,
                    dispose = function()
                        for i = #cbs, 1, -1 do cbs[i]() end
                    end,
                }
            end
            K:register_stage(nil, "tail", function()
                calls[#calls + 1] = "tail"
                return true
            end)
            local function run_once()
                calls = {}
                K:run(nil)
                return table.concat(calls, ",")
            end

            -- Case 1: out-of-order disposal (register A, register B, dispose A, dispose B)
            local callerA, callerB = make_caller(), make_caller()
            K:register_stage(callerA, "custom", function()
                calls[#calls + 1] = "A"
                return true
            end, { summary = true })
            K:register_stage(callerB, "custom", function()
                calls[#calls + 1] = "B"
                return true
            end, { summary = false })
            local r1 = run_once() -- B active (not summary) -> B,tail
            callerA.dispose()
            local r2 = run_once() -- A disposed, B still active -> B,tail
            callerB.dispose()
            local r3 = run_once() -- B disposed, A must NOT resurrect -> tail

            -- Case 2: in-order disposal restores A and its SUMMARY_STAGES flag, then clears both
            local callerA2, callerB2 = make_caller(), make_caller()
            K:register_stage(callerA2, "custom", function()
                calls[#calls + 1] = "A2"
                return true
            end, { summary = true })
            K:register_stage(callerB2, "custom", function()
                calls[#calls + 1] = "B2"
                return true
            end, { summary = false })
            callerB2.dispose()
            local r4 = run_once() -- A2 restored with summary=true -> stops before tail -> A2
            callerA2.dispose()
            local r5 = run_once() -- both disposed -> tail

            return r1, r2, r3, r4, r5"#,
        )
        .await;
        assert_eq!(r1, "B,tail", "B should override A and not be a summary stage");
        assert_eq!(r2, "B,tail", "disposing A out of order must not clobber B");
        assert_eq!(r3, "tail", "disposing B must not resurrect already-disposed A");
        assert_eq!(r4, "A2", "disposing B2 must restore A2 and its summary=true flag");
        assert_eq!(r5, "tail", "disposing A2 must clean up custom stage and summary flag");
        h.shutdown().await;
    })
    .await
}

/// Overflow retries when pre-summary pruning persisted progress even if the summary stage fails
/// (dsh `packages/compaction/compaction-basic/src/index.ts:240-257`).
#[tokio::test]
async fn overflow_retries_when_prune_persisted_progress_even_if_summary_fails() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let cfg = json!({ "plugins": { "compact": {
            "auto": false, "keep_recent_tokens": 1, "prune_tool_result_chars": 2000,
            "prune_protect_tokens": 100, "prune_min_saving_tokens": 1000,
            "stages": ["prune", "local"] } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let summary_fail = json!({ "error": "summarizer down", "retryable": false });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "read it" },
            overflow,
            summary_fail,
            { "text": "after-prune-retry" }
        ]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        h.prompt("read big.txt", json!({})).await.unwrap();
        let res = h.prompt("continue", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "after-prune-retry", "{res}");
        let (pruned, path): (bool, String) = eval(
            &h,
            "return mare.json.encode(A:messages(nil)):find('tool result middle pruned', 1, true) ~= nil, S:info(nil).path",
        )
        .await;
        assert!(pruned, "the pruned tool result must stay in effect");
        h.shutdown().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.lines().any(|l| l.contains(r#""type":"prune""#)), "prune must be persisted");
        assert!(!raw.lines().any(|l| l.contains(r#""type":"compaction""#)), "summary failed so no compaction entry");
    })
    .await
}

/// b20 CMP1b: persisted pruning progress does not turn a later stage's exception into success.
/// The stage after `prune` raises (as the image offload's mkdir does on a read-only attachment
/// directory): the error is reported, the pruning stays committed, and the agent does not send
/// the request again. Reference test: dsh
/// packages/compaction/compaction-basic/tests/manual-compaction.spec.ts:620 (a commit failure is
/// reported, not retried over).
#[tokio::test]
async fn overflow_reports_a_stage_exception_even_after_persisted_progress() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let cfg = json!({ "plugins": { "compact": {
            "auto": false, "keep_recent_tokens": 1, "prune_tool_result_chars": 2000,
            "prune_protect_tokens": 100, "prune_min_saving_tokens": 1000,
            "stages": ["prune", "boom"] } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "read it" },
            overflow,
            { "text": "MUST NOT BE SENT AGAIN" }
        ]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("read big.txt", json!({})).await.unwrap();
        exec(
            &h,
            r#"AFTER = {}
               AGENT_REQUESTS = 0
               local stream = L.stream
               L.stream = function(self, caller, req, sink)
                   if req.purpose == "agent" then AGENT_REQUESTS = AGENT_REQUESTS + 1 end
                   return stream(self, caller, req, sink)
               end
               C:on("compact/after", function(e) AFTER[#AFTER + 1] = e end)
               K:register_stage(nil, "boom", function() error("mkdir: permission denied", 0) end)"#,
        )
        .await;
        let res = h.prompt("continue", json!({})).await.unwrap();
        assert!(res["error"].is_string(), "the turn ends with an error, not a retried request: {res}");
        let (compact_ok, compact_err): (bool, String) =
            eval(&h, "local e = AFTER[#AFTER]; return e.ok == true, tostring(e.error)").await;
        assert!(!compact_ok, "the overflow compaction must report failure");
        assert!(compact_err.contains("mkdir: permission denied"), "the stage error is reported: {compact_err}");
        assert_ne!(res["text"], "MUST NOT BE SENT AGAIN", "the request must not be retried: {res}");
        // b25: counted at the LLM service — the overflowed request is the turn's only one
        assert_eq!(eval::<i64>(&h, "return AGENT_REQUESTS").await, 1, "no model request after the failed compaction");
        let (pruned, path): (bool, String) = eval(
            &h,
            "return mare.json.encode(A:messages(nil)):find('tool result middle pruned', 1, true) ~= nil, S:info(nil).path",
        )
        .await;
        assert!(pruned, "the committed pruning stays in effect");
        h.shutdown().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.lines().any(|l| l.contains(r#""type":"prune""#)), "prune stays persisted");
    })
    .await
}

/// Counter-example: without persisted progress, overflow compaction must not retry or loop
/// (dsh `packages/compaction/compaction-basic/src/index.ts:266-268`).
#[tokio::test]
async fn overflow_does_not_loop_when_no_progress_is_persisted() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "stages": ["noop", "local"] } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env
            .host()
            .faux(json!([overflow, overflow, { "text": "must-not-reach" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"AGENT_CALLS = 0
               local stream = L.stream
               L.stream = function(self, caller, req, sink)
                   if req.purpose ~= "compact" then AGENT_CALLS = AGENT_CALLS + 1 end
                   return stream(self, caller, req, sink)
               end
               K:register_stage(nil, "noop", function() return true end)
               K:register_stage(nil, "local", function() return false, "no summary" end, { summary = true })"#,
        )
        .await;
        let res = h.prompt("hello", json!({})).await.unwrap();
        let calls: i64 = eval(&h, "return AGENT_CALLS").await;
        assert_eq!(calls, 1, "no progress must not retry or loop: {res}");
        assert!(res["error"].as_str().unwrap_or_default().contains("context length exceeded"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn measure_propagates_error_instead_of_returning_zero() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "CTX", h.service_table("context").unwrap());
        let (ok1, err1, ok2, err2): (bool, String, bool, String) = eval(
            &h,
            r#"CTX.system_prompt = function() error("measure-boom") end
               local ok1, err1 = pcall(K.measure, K)
               local ok2, err2 = pcall(K.measure, K, nil, { by_source = true })
               return ok1, tostring(err1), ok2, tostring(err2)"#,
        )
        .await;
        assert!(!ok1 && err1.contains("measure-boom"), "measure() must fail loudly: ok={ok1} err={err1}");
        assert!(
            !ok2 && err2.contains("measure-boom"),
            "measure({{by_source=true}}) must fail loudly: ok={ok2} err={err2}"
        );
        h.shutdown().await;
    })
    .await
}

/// A stage leaves `measure()` throwing after `busy` was taken: the error surfaces and the next run
/// is admitted. What releases `busy` on this path is the admission's `<close>` guard
/// (`busy_guard` in `compact/stages.lua`, from ADMIT); with that guard removed this test fails
/// with "already compacting" (b1-1520 CMP1b #2).
/// Reference test: dsh packages/compaction/compaction-basic/tests/manual-compaction.spec.ts:388
/// (admission is released after a summarizer failure and the next request runs).
#[tokio::test]
async fn compaction_clears_busy_when_post_stage_measure_throws_and_allows_retry() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "a1" }, { "text": "a2" }, { "text": "## Summary\nRETRY-AFTER-MEASURE-FAIL" }]);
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
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "CTX", h.service_table("context").unwrap());
        let (ok1, err1, ok2, err2, text): (bool, String, bool, String, String) = eval(
            &h,
            r#"local orig_sp = CTX.system_prompt
               local fail_once, fail_measure = true, false
               CTX.system_prompt = function(self, caller, model)
                   if fail_measure then
                       error("post-stage-measure-boom")
                   end
                   return orig_sp(self, caller, model)
               end
               K:register_stage(nil, "prune", function()
                   if fail_once then
                       fail_once = false
                       fail_measure = true
                   end
                   return false
               end)
               local ok1, err1 = pcall(K.run, K, nil)
               fail_measure = false
               local ok2, err2 = K:run(nil)
               return ok1, tostring(err1), ok2 == true, tostring(err2), mare.json.encode(A:messages(nil))"#,
        )
        .await;
        assert!(
            !ok1 && err1.contains("post-stage-measure-boom"),
            "first run should surface measure error: ok={ok1} err={err1}"
        );
        assert!(ok2, "second run after measure failure must not be stuck busy: {err2}");
        assert!(text.contains("RETRY-AFTER-MEASURE-FAIL"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// Overflow progress must compare local message estimates on the same scale before and after
/// projection, never provider-reported usage before vs local estimate after:
/// - grew (e.g. prune_tool_result_chars=2000 with default 4096 head / 1024 tail on a ~3000-char
///   tool result): must NOT report progressed
/// - unchanged: must NOT report progressed
/// - shrank: MUST report progressed
#[tokio::test]
async fn overflow_progressed_compares_local_estimate_consistently_across_grew_same_and_shrank() {
    local(async {
        let env = TestEnv::new().await;
        // 1. Actual growth: ~3000-char tool result with prune_tool_result_chars=2000 and default
        //    head=4096 / tail=1024 duplicates overlapping head+tail when force-pruned on overflow.
        let cfg_grew = json!({ "plugins": { "compact": {
            "auto": false,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "prune_tool_result_chars": 2000,
            "prune_protect_tokens": 0,
            "prune_min_saving_tokens": 1,
            "stages": ["prune"]
        } } });
        let h = env.host().faux(json!([])).config(cfg_grew).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        let (ok_grew, err_grew, before_est, after_est): (bool, String, i64, i64) = eval(
            &h,
            r#"A:set_messages(nil, {
                   { role = "user", content = { { type = "text", text = "read it" } } },
                   { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "x" } } } },
                   { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = string.rep("A", 3000) } } },
                   { role = "assistant", content = { { type = "text", text = "done" } } },
                   { role = "user", content = { { type = "text", text = "next" } } },
                   { role = "assistant", content = { { type = "text", text = "ok" } } }
               })
               local before_est = K:measure(nil)
               U:set_context(nil, 50000)
               local ok, err = K:run(nil, nil, { reason = "overflow" })
               local after_est = K:measure(nil)
               return ok == true, tostring(err), before_est, after_est"#,
        )
        .await;
        assert!(
            after_est > before_est,
            "expected tool result to grow: {before_est} -> {after_est} (ok={ok_grew}, err={err_grew})"
        );
        assert!(
            !ok_grew,
            "overflow must NOT report progress when local estimate grew ({before_est} -> {after_est}): {err_grew}"
        );
        h.shutdown().await;

        // 2. Unchanged size: projection commits same-size messages while provider usage was higher.
        let cfg_same = json!({ "plugins": { "compact": {
            "auto": false,
            "stages": ["same_proj"]
        } } });
        let h2 = env.host().faux(json!([])).config(cfg_same).no_session().build().await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        global(&h2, "U", h2.service_table("usage").unwrap());
        let (ok_same, err_same): (bool, String) = eval(
            &h2,
            r#"A:set_messages(nil, {
                   { role = "user", content = { { type = "text", text = "hello world" } } },
                   { role = "assistant", content = { { type = "text", text = "reply world" } } }
               })
               K:register_stage(nil, "same_proj", function()
                   local msgs = A:messages(nil)
                   A:set_messages(nil, msgs)
                   U:set_context(nil, 1000)
                   return true
               end)
               U:set_context(nil, 50000)
               local ok, err = K:run(nil, nil, { reason = "overflow" })
               return ok == true, tostring(err)"#,
        )
        .await;
        assert!(!ok_same, "overflow must NOT report progress when local estimate is unchanged: {err_same}");
        h2.shutdown().await;

        // 3. Actually shrank: prune shrinks a large tool result and overflow reports progress.
        let cfg_shrank = json!({ "plugins": { "compact": {
            "auto": false,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "prune_tool_result_chars": 200,
            "prune_head_chars": 50,
            "prune_tail_chars": 50,
            "prune_protect_tokens": 0,
            "prune_min_saving_tokens": 1,
            "stages": ["prune"]
        } } });
        let h3 = env.host().faux(json!([])).config(cfg_shrank).no_session().build().await;
        expose(&h3);
        global(&h3, "K", h3.service_table("compact").unwrap());
        global(&h3, "U", h3.service_table("usage").unwrap());
        let (ok_shrank, err_shrank, b3, a3): (bool, String, i64, i64) = eval(
            &h3,
            r#"A:set_messages(nil, {
                   { role = "user", content = { { type = "text", text = "read it" } } },
                   { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "x" } } } },
                   { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = string.rep("B", 3000) } } },
                   { role = "assistant", content = { { type = "text", text = "done" } } },
                   { role = "user", content = { { type = "text", text = "next" } } },
                   { role = "assistant", content = { { type = "text", text = "ok" } } }
               })
               local b = K:measure(nil)
               U:set_context(nil, 50000)
               local ok, err = K:run(nil, nil, { reason = "overflow" })
               local a = K:measure(nil)
               return ok == true, tostring(err), b, a"#,
        )
        .await;
        assert!(a3 < b3, "expected tool result to shrink: {b3} -> {a3}");
        assert!(ok_shrank, "overflow MUST report progress when local estimate shrank ({b3} -> {a3}): {err_shrank}");
        h3.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_after_compaction_invalidates_stale_pre_compaction_usage() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 200,
                    "recent_user_tokens": 0
                }
            }
        });
        let script = json!([
            { "text": format!("large first answer {}", "detail ".repeat(2500)) },
            { "text": format!("kept recent answer {}", "kept ".repeat(200)) },
            { "text": "## Summary\nCOMPACTED-SUMMARY" },
            { "text": "post-resume answer" }
        ]);
        let h = env.host().faux(script).config(cfg.clone()).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());

        h.prompt("turn 1", json!({})).await.unwrap();
        h.prompt("turn 2", json!({})).await.unwrap();
        let pre_compact_context: i64 = eval(&h, "return U:get(nil).context_tokens").await;

        let (ok, err): (bool, String) =
            eval(&h, "local ok, err = K:run(nil, nil, { reason = 'manual' }); return ok == true, tostring(err)").await;
        assert!(ok, "manual compaction failed: {err}");

        let (post_compact_usage, post_compact_measure, has_kept_assistant): (i64, i64, bool) = eval(
            &h,
            r#"local kept = false
               for _, m in ipairs(A:messages(nil)) do
                   if m.role == "assistant" and m.usage then
                       kept = true
                   end
               end
               return U:get(nil).context_tokens, K:measure(nil), kept"#,
        )
        .await;
        assert!(has_kept_assistant, "test requires a kept recent assistant message with pre-compaction usage");
        assert!(
            post_compact_usage < pre_compact_context,
            "compaction must shrink context_tokens: {pre_compact_context} -> {post_compact_usage}"
        );
        assert_eq!(post_compact_usage, post_compact_measure);
        h.shutdown().await;

        // Resume before any new model request: usage.get must NOT report the stale pre-compaction context size.
        let h = env.host().faux(json!([{ "text": "post-resume answer" }])).config(cfg).resume().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());

        let (resumed_usage, resumed_measure): (i64, i64) =
            eval(&h, "return U:get(nil).context_tokens, K:measure(nil)").await;
        assert_eq!(
            resumed_usage, resumed_measure,
            "resumed usage.get().context_tokens must report post-compaction estimate, not stale pre-compaction usage ({pre_compact_context})"
        );
        assert!(
            resumed_usage < pre_compact_context,
            "resumed context_tokens ({resumed_usage}) must stay below pre-compaction ({pre_compact_context})"
        );

        // On the next model response, usage.get updates normally from the fresh provider usage.
        let res = h.prompt("turn 3 after resume", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let (after_prompt_usage, fresh_last_usage): (i64, i64) = eval(
            &h,
            r#"local msgs = A:messages(nil)
               local last = msgs[#msgs]
               local u = last.usage
               return U:get(nil).context_tokens, (u.input or 0) + (u.cache_read or 0) + (u.cache_write or 0) + (u.output or 0)"#,
        )
        .await;
        assert_eq!(after_prompt_usage, fresh_last_usage);
        assert!(after_prompt_usage > 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_after_prune_invalidates_stale_pre_prune_usage() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "prune_tool_result_chars": 2000,
                    "prune_head_chars": 100,
                    "prune_tail_chars": 100,
                    "prune_protect_tokens": 100,
                    "prune_min_saving_tokens": 1000,
                    "stages": ["prune"]
                }
            }
        });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "done reading" }
        ]);
        let h = env.host().faux(script).config(cfg.clone()).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());

        h.prompt("read the big file", json!({})).await.unwrap();
        let pre_prune_context: i64 = eval(&h, "return U:get(nil).context_tokens").await;
        let (ok, err): (bool, String) =
            eval(&h, "local ok, err = K:run(nil, nil, { reason = 'overflow' }); return ok == true, tostring(err)")
                .await;
        assert!(ok, "prune compaction failed: {err}");
        let (post_prune_usage, post_prune_measure): (i64, i64) =
            eval(&h, "return U:get(nil).context_tokens, K:measure(nil)").await;
        assert_eq!(post_prune_usage, post_prune_measure);
        assert!(post_prune_usage < pre_prune_context, "{post_prune_usage} < {pre_prune_context}");
        h.shutdown().await;

        let h = env.host().faux(json!([{ "text": "after prune resume" }])).config(cfg).resume().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());

        let (resumed_usage, resumed_measure): (i64, i64) =
            eval(&h, "return U:get(nil).context_tokens, K:measure(nil)").await;
        assert_eq!(resumed_usage, resumed_measure);
        assert!(
            resumed_usage < pre_prune_context,
            "resumed context_tokens ({resumed_usage}) must not revert to stale pre-prune usage ({pre_prune_context})"
        );
        h.shutdown().await;
    })
    .await
}
