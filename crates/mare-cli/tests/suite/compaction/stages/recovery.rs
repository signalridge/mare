use super::*;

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
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg.clone()).build().await;
        h.prompt(&"first ".repeat(2000), json!({})).await.unwrap();
        h.prompt(&"second ".repeat(1700), json!({})).await.unwrap();
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let (first, first_error, second, second_error, path, replies): (bool, String, bool, String, String, String) = eval(
            &h,
            r#"
            local first, first_error = pcall(K.run, K)
            local replies, complete = {}, L.complete
            L.complete = function(self, req)
                local res = complete(self, req)
                replies[#replies + 1] = #(L:text_of(res) or "")
                return res
            end
            -- A smaller target now recompresses the checkpoint during model admission.
            local second, second_error = pcall(L.set_model, L, "faux/echo2")
            return first and first_error.status == "compacted", tostring(first_error), second == true, tostring(second_error), S:info().path, mare.json.encode(replies)"#,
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
        let old_id = entries[0]["entry_id"].as_str().unwrap();
        assert_eq!(entries[1]["range"]["from_entry_id"], old_id);
        assert_eq!(entries[1]["range"]["to_entry_id"], old_id);
        assert!(
            entries[1]["summary"].as_str().unwrap().contains(old_id),
            "the recovery footer points to the old checkpoint"
        );
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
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
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([summary, summary, summary])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;
        let (ok, attempts, rescued, stalled, requests, ranges_differ): (bool, i64, bool, bool, i64, bool) = eval(
            &h,
            r#"
            ATTEMPTS, RESCUED, STALLED = 0, false, false
            local requests, complete = {}, L.complete
            L.complete = function(self, req)
                if req.purpose == "compact" then requests[#requests + 1] = mare.json.encode(req.messages) end
                return complete(self, req)
            end
            C.cordis:on("compact/stage", function(ev) if ev.stage == "local" and ev.phase == "candidate" then ATTEMPTS = ATTEMPTS + 1 end end)
            C.cordis:on("compact/completed", function(ev) if ev.stalled then STALLED = true end end)
            K:register_stage("rescue", function()
                RESCUED = true
                A:set_messages({})
                return true
            end, { summary = true })
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first ", 3000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer ", 3000) } } },
                { role = "user", content = { { type = "text", text = string.rep("last ", 300) } } },
            })
            local after = nil
            C.cordis:on("compact/completed", function(ev) after = ev end)
            PREPARE_REQUEST()
            return after and after.status == "completed", ATTEMPTS, RESCUED, STALLED, #requests,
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
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (r1, r2, r3, r4, r5): (String, String, String, String, String) = eval(
            &h,
            r#"
            local calls = {}
            K:register_stage("tail", function()
                calls[#calls + 1] = "tail"
                return true
            end)
            local function run_once()
                calls = {}
                K:run()
                return table.concat(calls, ",")
            end

            -- Case 1: out-of-order disposal (register A, register B, dispose A, dispose B)
            local offA = K:register_stage("custom", function()
                calls[#calls + 1] = "A"
                return true
            end, { summary = true })
            local offB = K:register_stage("custom", function()
                calls[#calls + 1] = "B"
                return true
            end, { summary = false })
            local r1 = run_once() -- B active (not summary) -> B,tail
            offA()
            local r2 = run_once() -- A disposed, B still active -> B,tail
            offB()
            local r3 = run_once() -- B disposed, A must NOT resurrect -> tail

            -- Case 2: in-order disposal restores A and its SUMMARY_STAGES flag, then clears both
            local offA2 = K:register_stage("custom", function()
                calls[#calls + 1] = "A2"
                return true
            end, { summary = true })
            local offB2 = K:register_stage("custom", function()
                calls[#calls + 1] = "B2"
                return true
            end, { summary = false })
            offB2()
            local r4 = run_once() -- A2 restored with summary=true -> stops before tail -> A2
            offA2()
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
/// .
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
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).build().await;
        expose(&h);
        h.prompt("read big.txt", json!({})).await.unwrap();
        let res = h.prompt("continue", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "after-prune-retry", "{res}");
        let (pruned, path): (bool, String) = eval(
            &h,
            "return mare.json.encode(A:list_messages().data):find('tool result middle pruned', 1, true) ~= nil, S:info().path",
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
/// the request again. Reference test: reference implementation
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
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("read big.txt", json!({})).await.unwrap();
        exec(
            &h,
            r#"AFTER = {}
               AGENT_REQUESTS = 0
               local stream = L.stream
               L.stream = function(self, req, sink)
                   if req.purpose == "agent" then AGENT_REQUESTS = AGENT_REQUESTS + 1 end
                   return stream(self, req, sink)
               end
               C.cordis:on("compact/completed", function(e) AFTER[#AFTER + 1] = e end)
               K:register_stage("boom", function() error("mkdir: permission denied", 0) end)"#,
        )
        .await;
        let res = h.prompt("continue", json!({})).await.unwrap();
        assert!(res["error"]["message"].is_string(), "the turn ends with an error, not a retried request: {res}");
        let (compact_ok, compact_code, compact_err): (bool, String, String) = eval(
            &h,
            "local e = AFTER[#AFTER]; return e.status == 'completed', type(e.error) == 'table' and tostring(e.error.code or '') or '', type(e.error) == 'table' and tostring(e.error.message or '') or tostring(e.error)",
        )
        .await;
        assert!(!compact_ok, "the overflow compaction must report failure");
        assert_eq!(compact_code, "compact.not_compacted", "compact/completed error must be structured");
        assert!(compact_err.contains("mkdir: permission denied"), "the stage error is reported: {compact_err}");
        assert_ne!(res["text"], "MUST NOT BE SENT AGAIN", "the request must not be retried: {res}");
        // Counted at the LLM service — the overflowed request is the turn's only one.
        assert_eq!(eval::<i64>(&h, "return AGENT_REQUESTS").await, 1, "no model request after the failed compaction");
        let (pruned, path): (bool, String) = eval(
            &h,
            "return mare.json.encode(A:list_messages().data):find('tool result middle pruned', 1, true) ~= nil, S:info().path",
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
/// .
#[tokio::test]
async fn overflow_does_not_loop_when_no_progress_is_persisted() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "stages": ["noop", "local"] } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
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
               L.stream = function(self, req, sink)
                   if req.purpose ~= "compact" then AGENT_CALLS = AGENT_CALLS + 1 end
                   return stream(self, req, sink)
               end
               K:register_stage("noop", function() return true end)
               K:register_stage("local", function() return false, "no summary" end, { summary = true })"#,
        )
        .await;
        let res = h.prompt("hello", json!({})).await.unwrap();
        let calls: i64 = eval(&h, "return AGENT_CALLS").await;
        assert_eq!(calls, 1, "no progress must not retry or loop: {res}");
        assert!(res["error"]["message"].as_str().unwrap_or_default().contains("context length exceeded"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn measure_propagates_error_instead_of_returning_zero() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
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
/// Reference test: reference implementation
/// (admission is released after a summarizer failure and the next request runs).
#[tokio::test]
async fn compaction_clears_busy_when_post_stage_measure_throws_and_allows_retry() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "a1" }, { "text": "a2" }, { "text": "## Summary\nRETRY-AFTER-MEASURE-FAIL" }]);
        let h = env
            .host().builtins(&["compact", "usage"])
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
               K:register_stage("prune", function()
                   if fail_once then
                       fail_once = false
                       fail_measure = true
                   end
                   return false
               end)
               local ok1, err1 = pcall(K.run, K, nil)
               fail_measure = false
               local ok2, err2 = pcall(K.run, K)
               return ok1, tostring(err1), ok2 and err2.status == "compacted", tostring(err2), mare.json.encode(A:list_messages().data)"#,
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
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_grew).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        let (ok_grew, err_grew, before_est, after_est): (bool, String, i64, i64) = eval(
            &h,
            r#"A:set_messages({
                   { role = "user", content = { { type = "text", text = "read it" } } },
                   { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "x" } } } },
                   { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = string.rep("A", 3000) } } },
                   { role = "assistant", content = { { type = "text", text = "done" } } },
                   { role = "user", content = { { type = "text", text = "next" } } },
                   { role = "assistant", content = { { type = "text", text = "ok" } } }
               })
               local before_est = K:measure()
               U:set_context(50000)
               local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
               local ok, err = reply.succeeded == true, reply.res
               local after_est = K:measure()
               return ok and (err.status == "compacted" or err.status == "unchanged"), tostring(err), before_est, after_est"#,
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
        let h2 = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_same).no_session().build().await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        global(&h2, "U", h2.service_table("usage").unwrap());
        let (ok_same, err_same): (bool, String) = eval(
            &h2,
            r#"A:set_messages({
                   { role = "user", content = { { type = "text", text = "hello world" } } },
                   { role = "assistant", content = { { type = "text", text = "reply world" } } }
               })
               K:register_stage("same_proj", function()
                   local msgs = A:list_messages().data
                   A:set_messages(msgs)
                   U:set_context(1000)
                   return true
               end)
               U:set_context(50000)
               local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
               local ok, err = reply.succeeded == true, reply.res
               return ok and (err.status == "compacted" or err.status == "unchanged"), tostring(err)"#,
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
        let h3 = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_shrank).no_session().build().await;
        expose(&h3);
        global(&h3, "K", h3.service_table("compact").unwrap());
        global(&h3, "U", h3.service_table("usage").unwrap());
        let (ok_shrank, err_shrank, b3, a3): (bool, String, i64, i64) = eval(
            &h3,
            r#"A:set_messages({
                   { role = "user", content = { { type = "text", text = "read it" } } },
                   { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "x" } } } },
                   { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = string.rep("B", 3000) } } },
                   { role = "assistant", content = { { type = "text", text = "done" } } },
                   { role = "user", content = { { type = "text", text = "next" } } },
                   { role = "assistant", content = { { type = "text", text = "ok" } } }
               })
               local b = K:measure()
               U:set_context(50000)
               local reply = C.cordis:get("bus"):waterfall("compact/overflow", {})
               local ok, err = reply.succeeded == true, reply.res
               local a = K:measure()
               return ok and (err.status == "compacted" or err.status == "unchanged"), tostring(err), b, a"#,
        )
        .await;
        assert!(a3 < b3, "expected tool result to shrink: {b3} -> {a3}");
        assert!(ok_shrank, "overflow MUST report progress when local estimate shrank ({b3} -> {a3}): {err_shrank}");
        h3.shutdown().await;
    })
    .await
}

/// Pruning skips tool results inside the
/// prompt-cache prefix (`last_cache_read`) when uncached tool outputs alone save enough, skips
/// pruning when only cached outputs exist and context is under threshold, and falls back to
/// pruning the cached prefix when context is over threshold (`st.over`).
#[tokio::test]
async fn prune_respects_prompt_cache_boundary_until_over_threshold() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        // Case A: auto compaction over threshold where uncached tool result #2 alone saves enough
        // -> #1 inside last_cache_read prefix stays intact, #2 after boundary is pruned!
        let cfg_a = json!({
            "plugins": {
                "compact": {
                    "auto": true,
                    "prune_protect_tokens": 20,
                    "prune_min_saving_tokens": 400,
                    "prune_tool_result_chars": 500,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "threshold_tokens": base + 2200,
                    "stages": ["prune"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_a).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let (first_pruned_a, second_pruned_a): (bool, bool) = eval(
            &h,
            r#"local big1 = "CACHED1_" .. string.rep("alpha ", 1200) .. "_END1"
               local big2 = "UNCACHED2_" .. string.rep("beta ", 1200) .. "_END2"
               local m1 = { role = "user", content = { { type = "text", text = "step 1" } } }
               local m2 = { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "a" } } } }
               local m3 = { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big1 } } }
               local m4 = { role = "assistant", content = { { type = "tool_call", id = "c2", name = "read", arguments = { path = "b" } } } }
               local m5 = { role = "tool_result", tool_call_id = "c2", tool_name = "read", content = { { type = "text", text = big2 } } }
               local m6 = { role = "assistant", content = { { type = "text", text = "recent protected reply" } } }
               A:set_messages({ m1, m2, m3, m4, m5, m6 })
               local cached_prefix = mare.text.tokens(m1) + mare.text.tokens(m2) + mare.text.tokens(m3) + 50
               C.cordis:get("bus"):emit("item/completed", {
                 status = "completed",
                 item = { message = { role = "assistant", content = {}, usage = { input = 100, output = 10, cache_read = cached_prefix } } },
               })
               PREPARE_REQUEST()
               local msgs = A:list_messages().data
               local p1 = msgs[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil
               local p2 = msgs[5].content[1].text:find("tool result middle pruned", 1, true) ~= nil
               return p1, p2"#,
        )
        .await;
        assert!(!first_pruned_a, "tool output inside last_cache_read prefix must stay untouched");
        assert!(second_pruned_a, "tool output after last_cache_read boundary must be pruned");
        h.shutdown().await;

        // Case B: only tool result #1 is big (inside cache prefix), and context IS over threshold ->
        // fallback `plan(false)` prunes inside the cached prefix.
        let cfg_over = json!({
            "plugins": {
                "compact": {
                    "auto": true,
                    "prune_protect_tokens": 20,
                    "prune_min_saving_tokens": 400,
                    "prune_tool_result_chars": 500,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "threshold_tokens": base + 500,
                    "stages": ["prune"]
                }
            }
        });
        let h2 = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_over).no_session().build().await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        global(&h2, "L", h2.service_table("llm").unwrap());
        exec(&h2, PREPARE_REQUEST).await;
        let first_pruned_b: bool = eval(
            &h2,
            r#"local big1 = "CACHED_OVER_" .. string.rep("gamma ", 1200) .. "_END"
               A:set_messages({
                 { role = "user", content = { { type = "text", text = "step 1" } } },
                 { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "a" } } } },
                 { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big1 } } },
                 { role = "assistant", content = { { type = "text", text = "recent" } } },
               })
               C.cordis:get("bus"):emit("item/completed", {
                 status = "completed",
                 item = { message = { role = "assistant", content = {}, usage = { input = 100, output = 10, cache_read = 50000 } } },
               })
               PREPARE_REQUEST()
               local msgs = A:list_messages().data
               return msgs[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil"#,
        )
        .await;
        assert!(first_pruned_b, "over-threshold prune must fall back to plan(false) and prune cached prefix");
        h2.shutdown().await;

        // Case C: only tool result #1 is big (inside cache prefix), and context is UNDER threshold ->
        // manual prune must skip it rather than breaking the prompt cache.
        let cfg_under = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "prune_protect_tokens": 20,
                    "prune_min_saving_tokens": 400,
                    "prune_tool_result_chars": 500,
                    "prune_head_chars": 80,
                    "prune_tail_chars": 40,
                    "threshold_tokens": base + 50000,
                    "stages": ["prune"]
                }
            }
        });
        let h3 = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg_under).no_session().build().await;
        expose(&h3);
        global(&h3, "K", h3.service_table("compact").unwrap());
        let first_pruned_c: bool = eval(
            &h3,
            r#"local big1 = "CACHED_UNDER_" .. string.rep("delta ", 1200) .. "_END"
               A:set_messages({
                 { role = "user", content = { { type = "text", text = "step 1" } } },
                 { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "a" } } } },
                 { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big1 } } },
                 { role = "assistant", content = { { type = "text", text = "recent" } } },
               })
               C.cordis:get("bus"):emit("item/completed", {
                 status = "completed",
                 item = { message = { role = "assistant", content = {}, usage = { input = 100, output = 10, cache_read = 50000 } } },
               })
               pcall(K.run, K)
               local msgs = A:list_messages().data
               return msgs[3].content[1].text:find("tool result middle pruned", 1, true) ~= nil"#,
        )
        .await;
        assert!(!first_pruned_c, "under-threshold prune must not break the cached prefix");
        h3.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_auto_compact_stops_repeating_length_capped_summary() {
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

        let (after_first, after_second, after_growth, notice_count): (i64, i64, i64, i64) = eval(
            &h,
            r###"local now = 1000000
               local orig_clock = mare.task.clock
               mare.task.clock = function() return now end
               local calls, notices = 0, 0
               C.cordis:on("host/notice", function(ev)
                   if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("token cap", 1, true) then
                       notices = notices + 1
                   end
               end)
               L.complete = function()
                   calls = calls + 1
                   return {
                       role = "assistant",
                       stop_reason = "length",
                       content = { { type = "text", text = "## Goal\npartial" } },
                   }
               end
               A:set_messages({
                   { role = "user", content = { { type = "text", text = string.rep("history ", 400) } } },
                   { role = "assistant", content = { { type = "text", text = string.rep("answer ", 400) } } },
                   { role = "user", content = { { type = "text", text = "tail" } } },
               })
               PREPARE_REQUEST()
               local after_first = calls
               now = now + 700000
               PREPARE_REQUEST()
               local after_second = calls
               local msgs = A:list_messages().data
               msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "new message changes input" } } }
               A:set_messages(msgs)
               PREPARE_REQUEST()
               local after_growth = calls
               mare.task.clock = orig_clock
               return after_first, after_second, after_growth, notices"###,
        )
        .await;
        assert_eq!(after_first, 1, "first auto-compaction attempt must run");
        assert_eq!(
            after_second, 1,
            "unchanged input/model/budget must not repeat length-capped auto-compaction after backoff (after_first={after_first}, after_second={after_second})"
        );
        assert_eq!(after_growth, 2, "changing history must allow a fresh attempt (after_growth={after_growth})");
        assert!(notice_count >= 1, "expected actionable notice on deterministic length cap");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_budget_or_model_change_clears_length_cap_and_keeps_transient_backoff_separate() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 400) * 10 / 9;

        // 1. With an explicit `summary_max_tokens = 256`, changing an unused catalog `max_output`
        //    (4096 -> 2048) leaves the effective summary budget at 256 and must NOT retry.
        {
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": 128000, "max_output": 4096 }
                },
                "plugins": {
                    "compact": {
                        "threshold_tokens": limit,
                        "summary_max_tokens": 256,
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

            let (calls_first, calls_after_unused_max_output, max_tokens_seen): (i64, i64, Vec<i64>) = eval(
                &h,
                r###"local now = 1000000
                   local orig_clock = mare.task.clock
                   mare.task.clock = function() return now end
                   local calls, max_tokens_seen = 0, {}
                   L.complete = function(self, req)
                       calls = calls + 1
                       max_tokens_seen[#max_tokens_seen + 1] = req.max_tokens
                       return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
                   end
                   A:set_messages({
                       { role = "user", content = { { type = "text", text = string.rep("history ", 400) } } },
                       { role = "assistant", content = { { type = "text", text = string.rep("answer ", 400) } } },
                       { role = "user", content = { { type = "text", text = "tail" } } },
                   })
                   PREPARE_REQUEST()
                   local calls_first = calls
                   local cur = L:current()
                   cur.max_output = 2048
                   now = now + 700000
                   PREPARE_REQUEST()
                   local calls_after_unused_max_output = calls
                   mare.task.clock = orig_clock
                   return calls_first, calls_after_unused_max_output, max_tokens_seen"###,
            )
            .await;
            assert_eq!(calls_first, 1);
            assert_eq!(
                calls_after_unused_max_output, 1,
                "changing unused max_output while summary_max_tokens=256 is fixed must NOT retry"
            );
            assert_eq!(max_tokens_seen, vec![256]);
            h.shutdown().await;
        }

        // 2. When `summary_max_tokens` is unset and model `max_output` IS the effective cap
        //    (256 -> 2048), raising `max_output` changes the request's `max_tokens` and allows a
        //    fresh attempt, while transient errors still obey the 30s backoff independently.
        {
            let cfg = json!({
                "models": {
                    "faux/echo": { "context_window": 128000, "max_output": 256 }
                },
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

            let (calls_length, calls_after_backoff, calls_after_budget, calls_after_transient_wait, max_tokens_seen): (
                i64,
                i64,
                i64,
                i64,
                Vec<i64>,
            ) = eval(
                &h,
                r###"local now = 1000000
                   local orig_clock = mare.task.clock
                   mare.task.clock = function() return now end
                   local calls, mode, max_tokens_seen = 0, "length", {}
                   L.complete = function(self, req)
                       calls = calls + 1
                       max_tokens_seen[#max_tokens_seen + 1] = req.max_tokens
                       if mode == "length" then
                           return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
                       elseif mode == "server" then
                           error({ message = "transient server failure", kind = "server" })
                       else
                           return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "## Goal\nRecovered summary" } } }
                       end
                   end
                   A:set_messages({
                       { role = "user", content = { { type = "text", text = string.rep("history ", 400) } } },
                       { role = "assistant", content = { { type = "text", text = string.rep("answer ", 400) } } },
                       { role = "user", content = { { type = "text", text = "tail" } } },
                   })
                   PREPARE_REQUEST()
                   local calls_length = calls
                   now = now + 700000
                   PREPARE_REQUEST()
                   local calls_after_backoff = calls

                   mode = "server"
                   local cur = L:current()
                   cur.max_output = 2048
                   PREPARE_REQUEST()
                   local calls_after_budget = calls
                   now = now + 29999
                   PREPARE_REQUEST()
                   assert(calls == calls_after_budget, "transient error must respect 30s backoff")
                   mode = "ok"
                   now = now + 1
                   PREPARE_REQUEST()
                   local calls_after_transient_wait = calls
                   mare.task.clock = orig_clock
                   return calls_length, calls_after_backoff, calls_after_budget, calls_after_transient_wait, max_tokens_seen"###,
            )
            .await;
            assert_eq!(calls_length, 1);
            assert_eq!(calls_after_backoff, 1);
            assert_eq!(calls_after_budget, 2, "raising effective summary budget must allow a fresh attempt");
            assert_eq!(
                calls_after_transient_wait, 3,
                "transient failure after budget change must still retry after backoff"
            );
            assert_eq!(max_tokens_seen, vec![256, 2048, 2048]);
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn repro_262_default_retention_retries_only_when_selected_input_or_cap_changes() {
    local(async {
        let env = TestEnv::new().await;
        let setup_lua = r###"
            function BUILD_MESSAGES(pad)
                local msgs = {}
                for i = 1, 5 do
                    msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "Q" .. i } } }
                    msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "A" .. i .. " " .. string.rep("a", 72000) } } }
                end
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "BOUNDARY " .. string.rep("b", 1200) } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "BRIDGE" } } }
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "TAIL " .. string.rep("t", pad) } } }
                return msgs
            end

            function INSTALL_CAPTURE()
                local state = {
                    now = 1000000,
                    calls = 0,
                    notices = 0,
                    caps = {},
                    reqs = {},
                    orig_clock = mare.task.clock,
                }
                mare.task.clock = function() return state.now end
                C.cordis:on("host/notice", function(ev)
                    if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("token cap", 1, true) then
                        state.notices = state.notices + 1
                    end
                end)
                L.complete = function(self, req)
                    state.calls = state.calls + 1
                    state.caps[#state.caps + 1] = req.max_tokens
                    state.reqs[#state.reqs + 1] = {
                        model = req.model and req.model.ref or nil,
                        system = req.system,
                        tools = req.tools,
                        tool_choice = req.tool_choice,
                        max_tokens = req.max_tokens,
                        messages = req.messages,
                    }
                    return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
                end
                return state
            end
        "###;

        let make_cfg = |max_output: i64| {
            json!({
                "models": {
                    "faux/echo": { "context_window": 128000, "max_output": max_output }
                },
                "plugins": {
                    "compact": {
                        "summary_max_tokens": 256
                    }
                }
            })
        };

        // 1. Stable cut (pad = 82000): 4096 -> 2048 shifts retain(20000) from 19824 to 20000 and
        //    threshold from 99124 to 100762, but selects the exact same summary request (msgs 1..12
        //    + instruction, max_tokens = 256, input_budget = 127744) -> must NOT retry.
        //    Continuing: 2048 -> 128 changes effective out_cap -> MUST retry with identical messages.
        //    Same-length edits: TAIL->SAIL (outside cut) must not retry; A2->B2 (selected) MUST retry.
        let (req_4096_json, req_128_edit_json): (serde_json::Value, serde_json::Value) = {
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([]))
                .config(make_cfg(4096))
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            exec(&h, PREPARE_REQUEST).await;
            exec(&h, setup_lua).await;

            let summary_json: String = eval(
                &h,
                r###"
                local st = INSTALL_CAPTURE()
                A:set_messages(BUILD_MESSAGES(82000))
                local t1, used1 = K:threshold(), K:measure()
                PREPARE_REQUEST()
                local calls1, notices1 = st.calls, st.notices
                local caps1 = mare.json.decode(mare.json.encode(st.caps))

                local cur = L:current()
                cur.max_output = 2048
                local t2, used2 = K:threshold(), K:measure()
                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls2, notices2 = st.calls, st.notices
                local caps2 = mare.json.decode(mare.json.encode(st.caps))
                local req1_snapshot = mare.json.decode(mare.json.encode(st.reqs[1]))

                cur.max_output = 128
                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls_128 = st.calls
                local caps_128 = mare.json.decode(mare.json.encode(st.caps))
                local msgs_eq_128 = mare.json.encode(st.reqs[2] and st.reqs[2].messages) == mare.json.encode(req1_snapshot.messages)

                local msgs = A:list_messages().data
                msgs[13].content[1].text = msgs[13].content[1].text:gsub("^TAIL ", "SAIL ")
                A:set_messages(msgs)
                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls_sail = st.calls

                local msgs2 = A:list_messages().data
                msgs2[4].content[1].text = msgs2[4].content[1].text:gsub("^A2 ", "B2 ")
                A:set_messages(msgs2)
                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls_b2 = st.calls
                local caps_b2 = mare.json.decode(mare.json.encode(st.caps))

                mare.task.clock = st.orig_clock
                return mare.json.encode({
                    t1 = t1,
                    used1 = used1,
                    calls1 = calls1,
                    notices1 = notices1,
                    caps1 = caps1,
                    t2 = t2,
                    used2 = used2,
                    calls2 = calls2,
                    notices2 = notices2,
                    caps2 = caps2,
                    req1 = req1_snapshot,
                    calls_128 = calls_128,
                    caps_128 = caps_128,
                    msgs_eq_128 = msgs_eq_128,
                    calls_sail = calls_sail,
                    calls_b2 = calls_b2,
                    caps_b2 = caps_b2,
                    req_b2 = st.reqs[3],
                })
                "###,
            )
            .await;

            let v: serde_json::Value = serde_json::from_str(&summary_json).unwrap();
            let t1 = v["t1"].as_i64().unwrap();
            let used1 = v["used1"].as_i64().unwrap();
            assert_eq!(t1, 99124);
            assert!(used1 > t1, "initial context ({used1}) must exceed threshold ({t1})");
            assert_eq!(v["calls1"], 1);
            assert_eq!(v["notices1"], 1);
            assert_eq!(v["caps1"], json!([256]));
            let t2 = v["t2"].as_i64().unwrap();
            let used2 = v["used2"].as_i64().unwrap();
            assert_eq!(t2, 100762);
            assert!(used2 > t2, "updated context ({used2}) must exceed threshold ({t2})");
            assert_eq!(v["calls2"], 1, "4096 -> 2048 with stable cut (pad=82000) must NOT retry");
            assert_eq!(v["notices2"], 1, "suppressed prepare must not emit a second pause notice");
            assert_eq!(v["caps2"], json!([256]));

            assert_eq!(v["calls_128"], 2, "2048 -> 128 changes out_cap and MUST retry");
            assert_eq!(v["caps_128"], json!([256, 128]));
            assert_eq!(v["msgs_eq_128"], true, "2048 -> 128 must keep the exact same selected summary messages");

            assert_eq!(v["calls_sail"], 2, "editing excluded TAIL -> SAIL must leave count unchanged");
            assert_eq!(v["calls_b2"], 3, "editing selected A2 -> B2 must add one call at the same cut and cap");
            assert_eq!(v["caps_b2"], json!([256, 128, 128]));

            h.shutdown().await;
            (v["req1"].clone(), v["req_b2"].clone())
        };

        let req_4096_str = req_4096_json.to_string();
        let req1_msgs = req_4096_json["messages"].as_array().unwrap();
        assert_eq!(req1_msgs.len(), 13, "expected history messages 1..12 plus instruction");
        assert!(req_4096_str.contains("BRIDGE"));
        assert!(!req_4096_str.contains("TAIL "));

        let req_b2_str = req_128_edit_json.to_string();
        let req_b2_msgs = req_128_edit_json["messages"].as_array().unwrap();
        assert_eq!(req_b2_msgs.len(), 13, "B2 edit must keep messages 1..12 plus instruction");
        assert!(req_b2_msgs[3]["content"][0]["text"].as_str().unwrap().starts_with("B2 "));
        assert!(req_b2_str.contains("BRIDGE"));
        assert!(!req_b2_str.contains("SAIL "));

        // Verify independently on a fresh host at max_output = 2048 that the suppressed request at
        // 2048 really was identical (same system, tools, tool_choice, model, max_tokens, messages).
        {
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([]))
                .config(make_cfg(2048))
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            exec(&h, PREPARE_REQUEST).await;
            exec(&h, setup_lua).await;

            let fresh_json: String = eval(
                &h,
                r###"
                local st = INSTALL_CAPTURE()
                A:set_messages(BUILD_MESSAGES(82000))
                PREPARE_REQUEST()
                mare.task.clock = st.orig_clock
                assert(#st.reqs == 1)
                return mare.json.encode(st.reqs[1])
                "###,
            )
            .await;
            let fresh_req: serde_json::Value = serde_json::from_str(&fresh_json).unwrap();
            assert_eq!(fresh_req["model"], req_4096_json["model"]);
            assert_eq!(fresh_req["system"], req_4096_json["system"]);
            assert_eq!(fresh_req["tools"], req_4096_json["tools"]);
            assert_eq!(fresh_req["tool_choice"], req_4096_json["tool_choice"]);
            assert_eq!(fresh_req["max_tokens"], req_4096_json["max_tokens"]);
            assert_eq!(fresh_req["messages"], req_4096_json["messages"]);
            h.shutdown().await;
        }

        // 2. Moving cut (pad = 79560): 4096 -> 2048 moves cut from 12 messages (including
        //    BOUNDARY + BRIDGE) to 10 messages (1..10), so it MUST retry once and suppress the 3rd.
        {
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([]))
                .config(make_cfg(4096))
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            exec(&h, PREPARE_REQUEST).await;
            exec(&h, setup_lua).await;

            let summary2_json: String = eval(
                &h,
                r###"
                local st = INSTALL_CAPTURE()
                A:set_messages(BUILD_MESSAGES(79560))
                local t1, used1 = K:threshold(), K:measure()
                PREPARE_REQUEST()
                local calls1 = st.calls
                local caps1 = mare.json.decode(mare.json.encode(st.caps))

                local cur = L:current()
                cur.max_output = 2048
                local t2, used2 = K:threshold(), K:measure()
                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls2 = st.calls
                local caps2 = mare.json.decode(mare.json.encode(st.caps))

                st.now = st.now + 700000
                PREPARE_REQUEST()
                local calls3 = st.calls

                mare.task.clock = st.orig_clock
                return mare.json.encode({
                    t1 = t1,
                    used1 = used1,
                    calls1 = calls1,
                    caps1 = caps1,
                    t2 = t2,
                    used2 = used2,
                    calls2 = calls2,
                    caps2 = caps2,
                    calls3 = calls3,
                    req1 = st.reqs[1],
                    req2 = st.reqs[2],
                })
                "###,
            )
            .await;

            let v: serde_json::Value = serde_json::from_str(&summary2_json).unwrap();
            let t1 = v["t1"].as_i64().unwrap();
            let used1 = v["used1"].as_i64().unwrap();
            assert_eq!(t1, 99124);
            assert!(used1 > t1);
            assert_eq!(v["calls1"], 1);
            assert_eq!(v["caps1"], json!([256]));
            let t2 = v["t2"].as_i64().unwrap();
            let used2 = v["used2"].as_i64().unwrap();
            assert_eq!(t2, 100762);
            assert!(used2 > t2);
            assert_eq!(v["calls2"], 2, "4096 -> 2048 with moved cut (pad=79560) MUST retry");
            assert_eq!(v["caps2"], json!([256, 256]));
            assert_eq!(v["calls3"], 2, "third identical prepare must remain suppressed at 2");

            let r1_str = v["req1"].to_string();
            let r2_str = v["req2"].to_string();
            assert_eq!(v["req1"]["messages"].as_array().unwrap().len(), 13);
            assert!(r1_str.contains("BOUNDARY ") && r1_str.contains("BRIDGE"));
            assert_eq!(
                v["req2"]["messages"].as_array().unwrap().len(),
                11,
                "second request must contain messages 1..10 plus instruction"
            );
            assert!(!r2_str.contains("BOUNDARY ") && !r2_str.contains("BRIDGE"));

            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn repro_262_multi_tier_length_cap_suppresses_repeats_after_tier1_nonconvergence() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 2500) * 10 / 9;
        let cfg = json!({
            "models": {
                "faux/echo": { "context_window": 128000, "max_output": 256 }
            },
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 2000,
                    "recent_user_tokens": 100,
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let out_json: String = eval(
            &h,
            r###"
            local now = 1000000
            local orig_clock = mare.task.clock
            mare.task.clock = function() return now end
            local calls, notices, caps, candidates = 0, 0, {}, 0
            local compact_events, item_events, ui_notifies = {}, {}, {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                ui_notifies[#ui_notifies + 1] = { msg = tostring(msg), level = level }
            end
            C.cordis:emit("turn/started", { turn_id = "turn-pure-dedup" })
            C.cordis:on("host/notice", function(ev)
                if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("token cap", 1, true) then
                    notices = notices + 1
                end
            end)
            C.cordis:on("compact/stage", function(ev)
                if ev.stage == "local" and ev.phase == "candidate" then
                    candidates = candidates + 1
                end
            end)
            C.cordis:on("compact/completed", function(ev)
                compact_events[#compact_events + 1] = mare.json.decode(mare.json.encode(ev))
            end)
            C.cordis:on("item/completed", function(ev)
                if ev.item and ev.item.type == "compaction" then
                    item_events[#item_events + 1] = mare.json.decode(mare.json.encode(ev))
                end
            end)
            L.complete = function(self, req)
                calls = calls + 1
                caps[#caps + 1] = req.max_tokens
                if req.max_tokens == 256 and calls == 1 then
                    -- Tier 1 succeeds with an oversized non-convergent summary so local retries Tier 2.
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "## Summary\n" .. string.rep("OVERSIZED ", 900) } },
                    }
                elseif req.max_tokens == 256 then
                    -- Tier 2 hits the output cap.
                    return {
                        role = "assistant",
                        stop_reason = "length",
                        content = { { type = "text", text = "## Goal\npartial" } },
                    }
                else
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "## Goal\nCompact summary after cap increase" } },
                    }
                end
            end
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first request ", 430) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer one ", 500) } } },
                { role = "user", content = { { type = "text", text = string.rep("second request ", 400) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer two ", 450) } } },
            })
            PREPARE_REQUEST()
            local calls_first, notices_first = calls, notices
            local cand_first = candidates
            local ui_after_first = #ui_notifies

            now = now + 700000
            PREPARE_REQUEST()
            local calls_second, notices_second = calls, notices
            local ui_after_second = #ui_notifies
            assert(candidates == cand_first, "suppressed multi-tier prepare must not re-run tier 1 or tier 2")

            local cur = L:current()
            cur.max_output = 2048
            PREPARE_REQUEST()
            local calls_after_budget = calls

            C.cordis:emit("turn/completed", {})
            mare.task.clock = orig_clock
            return mare.json.encode({
                calls_first = calls_first,
                calls_second = calls_second,
                calls_after_budget = calls_after_budget,
                notices_first = notices_first,
                notices_second = notices_second,
                caps = caps,
                dedup_compact = compact_events[2],
                dedup_item = item_events[2],
                ui_after_first = ui_after_first,
                ui_after_second = ui_after_second,
                ui_notifies = ui_notifies,
            })
            "###,
        )
        .await;

        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["calls_first"], 2, "tier 1 oversized summary + tier 2 length cap must issue 2 calls initially");
        assert_eq!(v["notices_first"], 1);
        assert_eq!(
            v["calls_second"], 2,
            "unchanged re-prepare after tier 2 length cap must NOT re-run tier 1 or tier 2"
        );
        assert_eq!(v["notices_second"], 1, "suppressed multi-tier prepare must not emit a duplicate notice");
        assert_eq!(v["ui_after_first"], 1, "first length cap must emit 1 Compaction failed toast");
        assert_eq!(
            v["ui_after_second"], 1,
            "pure-dedup prepare must NOT emit a duplicate Compaction failed toast: {}",
            v["ui_notifies"]
        );
        assert!(v["calls_after_budget"].as_i64().unwrap() > 2, "raising effective summary cap must retry cleanly");
        let caps: Vec<i64> = serde_json::from_value(v["caps"].clone()).unwrap();
        assert_eq!(&caps[..2], &[256, 256]);
        assert_eq!(*caps.last().unwrap(), 2048);

        // Pure-dedup public contract assertions: compact/completed and item/completed agree.
        let dc = &v["dedup_compact"];
        let di = &v["dedup_item"];
        assert_eq!(dc["status"], "failed", "pure-dedup compact/completed must stay within public enum: {dc}");
        assert_eq!(di["status"], "failed", "pure-dedup item/completed must agree: {di}");
        assert_eq!(dc["changed"], false);
        assert_eq!(di["item"]["changed"], false);
        assert!(dc.get("length_suppressed").is_none(), "undeclared length_suppressed must not appear: {dc}");
        assert!(dc["error"].is_object(), "failed status must carry structured_error: {dc}");
        assert_eq!(di["item"]["error"], dc["error"]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_suppressed_local_summary_still_runs_image_offload_stage() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 9000) * 10 / 9;
        let cfg = json!({
            "models": {
                "faux/echo": { "context_window": 128000, "max_output": 4096 }
            },
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 5000,
                    "recent_user_tokens": 0,
                    "summary_max_tokens": 256
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let out_json: String = eval(
            &h,
            r###"
            local now = 1000000
            local orig_clock = mare.task.clock
            mare.task.clock = function() return now end
            local calls, notices, offloads = 0, 0, 0
            local compact_events, item_events, ui_notifies = {}, {}, {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                ui_notifies[#ui_notifies + 1] = { msg = tostring(msg), level = level }
            end
            C.cordis:emit("turn/started", { turn_id = "turn-partial-offload" })
            C.cordis:on("host/notice", function(ev)
                if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("token cap", 1, true) then
                    notices = notices + 1
                end
            end)
            C.cordis:on("compact/stage", function(ev)
                if ev.stage == "offload" and ev.phase == "after" and ev.changed then
                    offloads = offloads + 1
                end
            end)
            C.cordis:on("compact/completed", function(ev)
                compact_events[#compact_events + 1] = mare.json.decode(mare.json.encode(ev))
            end)
            C.cordis:on("item/completed", function(ev)
                if ev.item and ev.item.type == "compaction" then
                    item_events[#item_events + 1] = mare.json.decode(mare.json.encode(ev))
                end
            end)
            L.complete = function()
                calls = calls + 1
                return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
            end
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first ", 3000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("second ", 3000) } } },
                { role = "user", content = { { type = "text", text = string.rep("tail ", 4500) } } },
            })
            PREPARE_REQUEST()
            local calls_first, notices_first = calls, notices

            -- Add 3 recent screenshots (> offload_keep_images = 2) inside the kept tail while
            -- keeping the local summary cut (messages 1..2) unchanged.
            local png = mare.crypto.base64_encode("PNG-SCREENSHOT")
            local msgs = A:list_messages().data
            for i = 1, 3 do
                msgs[#msgs + 1] = {
                    role = "user",
                    content = {
                        { type = "text", text = "shot " .. i },
                        { type = "image", mime = "image/png", data = png },
                    },
                }
            end
            A:set_messages(msgs)
            now = now + 700000
            local out2 = PREPARE_REQUEST()
            local calls_second, notices_second = calls, notices

            C.cordis:emit("turn/completed", {})
            mare.task.clock = orig_clock
            return mare.json.encode({
                calls_first = calls_first,
                calls_second = calls_second,
                notices_first = notices_first,
                notices_second = notices_second,
                offloads = offloads,
                compacted2 = out2.compacted,
                messages2 = out2.messages,
                offload_compact = compact_events[2],
                offload_item = item_events[2],
                ui_notifies = ui_notifies,
            })
            "###,
        )
        .await;

        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["calls_first"], 1);
        assert_eq!(v["notices_first"], 1);
        assert_eq!(
            v["offloads"], 1,
            "offload stage must still run when recent images exceed offload_keep_images"
        );
        assert_eq!(v["compacted2"], true, "offloading older screenshot must update prepared messages");
        let req2_wire = v["messages2"].to_string();
        assert!(req2_wire.contains("[Attachment:"), "expected offloaded attachment reference in: {req2_wire}");
        assert_eq!(
            v["calls_second"], 1,
            "duplicate local summary LLM call must stay suppressed when cut/input did not change"
        );
        assert_eq!(v["notices_second"], 1, "suppressed local stage must not emit a duplicate pause notice");
        let ui_notifies = v["ui_notifies"].as_array().unwrap();
        assert_eq!(ui_notifies.len(), 2, "expected initial failed + partial offload warning: {ui_notifies:?}");
        assert_eq!(ui_notifies[0]["level"], "error");
        assert!(ui_notifies[0]["msg"].as_str().unwrap().starts_with("Compaction failed: "));
        assert_eq!(ui_notifies[1]["level"], "warning");
        assert!(
            ui_notifies[1]["msg"].as_str().unwrap().starts_with("Compaction incomplete: "),
            "partial offload must still emit Compaction incomplete warning: {:?}",
            ui_notifies[1]
        );

        let msgs2 = v["messages2"].as_array().unwrap();
        let remaining_images: usize = msgs2
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "image")
            .count();
        assert_eq!(remaining_images, 2, "expected offload_keep_images=2 screenshots left inline");

        // Partial-progress contract assertions: offload ran while local summary stayed suppressed
        // and context remained over threshold -> both completion events report "failed" with
        // changed=true and offloaded_count=1.
        let oc = &v["offload_compact"];
        let oi = &v["offload_item"];
        assert_eq!(oc["status"], "failed", "partial offload still over threshold must report failed: {oc}");
        assert_eq!(oi["status"], "failed", "item/completed must agree with compact/completed: {oi}");
        assert_eq!(oc["changed"], true);
        assert_eq!(oi["item"]["changed"], true);
        assert_eq!(oc["offloaded_count"], 1);
        assert_eq!(oi["item"]["offloaded_count"], 1);
        assert!(oc.get("length_suppressed").is_none(), "undeclared length_suppressed must not appear: {oc}");
        assert!(oc["error"].is_object(), "failed status must carry structured_error: {oc}");
        assert_eq!(oi["item"]["error"], oc["error"]);

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_tier2_cache_reuse_before_tier3_length_cap_suppresses_repeats() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = (base + 2500) * 10 / 9;
        let cfg = json!({
            "models": {
                "faux/echo": { "context_window": 128000, "max_output": 256 }
            },
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 1500,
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

        let out_json: String = eval(
            &h,
            r###"
            local now = 1000000
            local orig_clock = mare.task.clock
            mare.task.clock = function() return now end
            local calls, notices, candidates = 0, 0, 0
            local caps, msg_counts = {}, {}
            C.cordis:on("host/notice", function(ev)
                if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("token cap", 1, true) then
                    notices = notices + 1
                end
            end)
            C.cordis:on("compact/stage", function(ev)
                if ev.stage == "local" and ev.phase == "candidate" then
                    candidates = candidates + 1
                end
            end)
            L.complete = function(self, req)
                calls = calls + 1
                caps[#caps + 1] = req.max_tokens
                msg_counts[#msg_counts + 1] = #req.messages
                -- Messages 1..2 (plus instruction = 3) come from Tier 1 (and Tier 2 cache reuse);
                -- Tier 3 expands to include message 3 (total 4 messages in req.messages).
                if #req.messages == 3 then
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "## Summary\n" .. string.rep("OVERSIZED ", 600) } },
                    }
                elseif req.max_tokens == 256 then
                    return {
                        role = "assistant",
                        stop_reason = "length",
                        content = { { type = "text", text = "## Goal\ntier 3 hit cap" } },
                    }
                else
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "## Goal\nConverged tier 3 summary" } },
                    }
                end
            end
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("first request ", 300) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("answer one ", 400) } } },
                { role = "user", content = { { type = "text", text = string.rep("long recent message ", 320) } } },
            })

            PREPARE_REQUEST()
            local calls_first, notices_first, cand_first = calls, notices, candidates

            now = now + 700000
            PREPARE_REQUEST()
            local calls_second, notices_second, cand_second = calls, notices, candidates

            local cur = L:current()
            cur.max_output = 2048
            PREPARE_REQUEST()
            local calls_after_cap = calls

            mare.task.clock = orig_clock
            return mare.json.encode({
                calls_first = calls_first,
                calls_second = calls_second,
                calls_after_cap = calls_after_cap,
                notices_first = notices_first,
                notices_second = notices_second,
                cand_first = cand_first,
                cand_second = cand_second,
                caps = caps,
                msg_counts = msg_counts,
            })
            "###,
        )
        .await;

        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        // Tier 1 makes 1 call (3 msgs -> oversized), Tier 2 hits st.local_cache (0 calls, candidate #2),
        // Tier 3 makes 1 call (4 msgs -> length) => 3 candidate attempts, 2 LLM calls.
        assert_eq!(v["cand_first"], 3, "expected 3 candidate attempts across tiers 1, 2 (cached), 3");
        assert_eq!(v["calls_first"], 2, "tier 2 must reuse tier 1 cache before tier 3 hits length");
        assert_eq!(v["notices_first"], 1);
        assert_eq!(
            v["calls_second"], 2,
            "unchanged re-prepare after tier-2 cache reuse + tier-3 length must make 0 additional LLM calls"
        );
        assert_eq!(v["cand_second"], 3, "suppressed re-prepare must not re-evaluate candidates");
        assert_eq!(v["notices_second"], 1);
        assert_eq!(v["calls_after_cap"], 4, "raising max_output must retry (tier 1 + cached tier 2 + tier 3 at 2048)");
        assert_eq!(v["caps"], json!([256, 256, 2048, 2048]));
        assert_eq!(v["msg_counts"], json!([3, 4, 3, 4]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_suppressed_local_before_succeeding_prune_stage_emits_success_ui() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 15000;
        let cfg = json!({
            "models": {
                "faux/echo": { "context_window": 128000, "max_output": 4096 }
            },
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 10000,
                    "recent_user_tokens": 0,
                    "summary_max_tokens": 256,
                    "prune_protect_tokens": 5000,
                    "prune_min_saving_tokens": 100,
                    "prune_tool_result_chars": 1000,
                    "prune_head_chars": 200,
                    "prune_tail_chars": 200,
                    "stages": ["local", "prune"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let out_json: String = eval(
            &h,
            r###"
            local now = 1000000
            local orig_clock = mare.task.clock
            mare.task.clock = function() return now end
            local calls, ui_notifies, ui_pushes, ui_finishes = 0, {}, {}, 0
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                ui_notifies[#ui_notifies + 1] = { msg = tostring(msg), level = level }
            end
            mare.ui.push = function(kind, opts)
                ui_pushes[#ui_pushes + 1] = { kind = kind, text = mare.json.encode(opts) }
                return #ui_pushes
            end
            mare.ui.finish = function()
                ui_finishes = ui_finishes + 1
            end
            L.complete = function()
                calls = calls + 1
                return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
            end

            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("a ", 6000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("b ", 6000) } } },
                { role = "user", content = { { type = "text", text = string.rep("c ", 12000) } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "foo.rs" } } } },
                { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = string.rep("d ", 6000) } } },
                { role = "assistant", content = { { type = "text", text = "noted" } } },
                { role = "user", content = { { type = "text", text = string.rep("e ", 2000) } } },
            })
            PREPARE_REQUEST()
            local calls_first = calls
            local pushes_first = #ui_pushes

            -- Adding a recent user message pushes the old tool_result past prune_protect_tokens
            -- while keeping local summary's cut (messages 1..2) unchanged; prune runs AFTER local
            -- suppresses and reduces tokens below threshold -> success UI push must fire.
            local msgs = A:list_messages().data
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = string.rep("f ", 2400) } } }
            A:set_messages(msgs)
            now = now + 700000
            local out2 = PREPARE_REQUEST()

            mare.task.clock = orig_clock
            return mare.json.encode({
                calls_first = calls_first,
                calls_second = calls,
                pushes_first = pushes_first,
                ui_pushes = ui_pushes,
                ui_finishes = ui_finishes,
                ui_notifies = ui_notifies,
                compacted2 = out2.compacted,
                after_measure = K:measure(),
                threshold = K:threshold(),
            })
            "###,
        )
        .await;

        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["calls_first"], 1);
        assert_eq!(v["calls_second"], 1, "local summary call must remain suppressed");
        assert_eq!(v["compacted2"], true);
        assert!(
            v["after_measure"].as_i64().unwrap() <= v["threshold"].as_i64().unwrap(),
            "prune after suppressed local must bring tokens below threshold: {v}"
        );
        assert_eq!(v["pushes_first"], 0);
        let pushes = v["ui_pushes"].as_array().unwrap();
        assert_eq!(pushes.len(), 1, "succeeding prune after suppressed local must emit success UI: {v}");
        assert!(
            pushes[0]["text"].as_str().unwrap().contains("Compacted conversation"),
            "expected Compacted conversation push: {:?}",
            pushes[0]
        );
        assert_eq!(v["ui_finishes"], 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_262_remote_failure_with_local_dedup_reports_error_and_obeys_backoff() {
    local(async {
        let env = TestEnv::new().await;
        let base = overhead(&env).await;
        let limit = base + 15000;
        let cfg = json!({
            "models": {
                "faux/echo": { "context_window": 128000, "max_output": 4096 }
            },
            "plugins": {
                "compact": {
                    "threshold_tokens": limit,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "summary_max_tokens": 256,
                    "failure_backoff_ms": 30000,
                    "failure_backoff_max_ms": 300000,
                    "remote": true,
                    "stages": ["remote", "local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, PREPARE_REQUEST).await;

        let out_json: String = eval(
            &h,
            r###"
            local now = 1000000
            local orig_clock = mare.task.clock
            mare.task.clock = function() return now end
            local remote_calls, local_calls, ui_errors = 0, 0, {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                if level == "error" then
                    ui_errors[#ui_errors + 1] = { msg = tostring(msg), level = level }
                end
            end
            L.supports_remote_compact = function() return true end
            L.compact_remote = function()
                remote_calls = remote_calls + 1
                return nil, "REMOTE-SERVER-BOOM", "server"
            end
            L.complete = function()
                local_calls = local_calls + 1
                return { role = "assistant", stop_reason = "length", content = { { type = "text", text = "## Goal\npartial" } } }
            end

            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("a ", 6000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("b ", 6000) } } },
                { role = "user", content = { { type = "text", text = string.rep("c ", 12000) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("d ", 6000) } } },
                { role = "user", content = { { type = "text", text = string.rep("e ", 2000) } } },
            })

            -- Pass 1: remote fails ("server"), falls back to local -> local hits length and arms length_cap_key.
            PREPARE_REQUEST()
            local remote_after_1, local_after_1, errors_after_1 = remote_calls, local_calls, #ui_errors

            -- Pass 2: remote fails again while local skips via length_cap_key dedup.
            -- Real remote error must surface (UI notify + failure backoff), while local does not re-run.
            now = now + 1
            PREPARE_REQUEST()
            local remote_after_2, local_after_2, errors_after_2 = remote_calls, local_calls, #ui_errors

            -- Pass 3: 1ms before backoff expires (30000ms), retry_at must block compaction completely.
            now = now + 29999
            PREPARE_REQUEST()
            local remote_after_3, local_after_3, errors_after_3 = remote_calls, local_calls, #ui_errors

            -- Pass 4: backoff expires with cap and history unchanged -> remote retries, local STILL skips via preserved cap.
            now = now + 1
            PREPARE_REQUEST()
            local remote_after_4, local_after_4, errors_after_4 = remote_calls, local_calls, #ui_errors

            mare.task.clock = orig_clock
            return mare.json.encode({
                remote_after_1 = remote_after_1,
                local_after_1 = local_after_1,
                errors_after_1 = errors_after_1,
                remote_after_2 = remote_after_2,
                local_after_2 = local_after_2,
                errors_after_2 = errors_after_2,
                remote_after_3 = remote_after_3,
                local_after_3 = local_after_3,
                errors_after_3 = errors_after_3,
                remote_after_4 = remote_after_4,
                local_after_4 = local_after_4,
                errors_after_4 = errors_after_4,
                ui_errors = ui_errors,
            })
            "###,
        )
        .await;

        let v: serde_json::Value = serde_json::from_str(&out_json).unwrap();
        assert_eq!(v["remote_after_1"], 1);
        assert_eq!(v["local_after_1"], 1);

        assert_eq!(v["remote_after_2"], 2, "remote must run on pass 2");
        assert_eq!(v["local_after_2"], 1, "local summary must stay suppressed by length_cap_key");
        assert_eq!(
            v["errors_after_2"],
            v["errors_after_1"].as_i64().unwrap() + 1,
            "remote failure with suppressed local must emit UI error notification: {v}"
        );
        let err2 = &v["ui_errors"].as_array().unwrap()[v["errors_after_1"].as_u64().unwrap() as usize];
        let msg2 = err2["msg"].as_str().unwrap();
        assert!(
            msg2.contains("Compaction failed") && msg2.contains("REMOTE-SERVER-BOOM"),
            "notification must report remote failure, got: {msg2}"
        );

        assert_eq!(v["remote_after_3"], 2, "fail_backoff/retry_at must block pass 3 before expiry: {v}");
        assert_eq!(v["local_after_3"], 1);
        assert_eq!(v["errors_after_3"], v["errors_after_2"]);

        assert_eq!(v["remote_after_4"], 3, "remote must retry once backoff expires: {v}");
        assert_eq!(v["local_after_4"], 1, "preserved length_cap_key must still suppress local after backoff: {v}");
        assert_eq!(
            v["errors_after_4"],
            v["errors_after_2"].as_i64().unwrap() + 1,
            "remote failure after backoff must emit UI notification again: {v}"
        );
        let err4 = &v["ui_errors"].as_array().unwrap()[v["errors_after_2"].as_u64().unwrap() as usize];
        let msg4 = err4["msg"].as_str().unwrap();
        assert!(
            msg4.contains("Compaction failed") && msg4.contains("REMOTE-SERVER-BOOM"),
            "post-backoff notification must report remote failure, got: {msg4}"
        );
        h.shutdown().await;
    })
    .await
}
