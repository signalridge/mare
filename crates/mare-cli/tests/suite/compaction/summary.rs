//! The local summary request: what it keeps, drops and merges.

use super::*;

#[tokio::test]
async fn the_most_recent_user_message_is_kept_and_truncated_to_the_budget() {
    local(async {
        let env = TestEnv::new().await;
        // one long turn: a huge request (over the 20k user budget), then work; the cut lands
        // inside the turn, so the request itself is in the summarized range
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "## Summary\nS" }, { "text": "## Turn\nT" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"BIG = "BIG-START " .. string.rep("requirement ", 15000) .. "BIG-END"
               local msgs = { { role = "user", content = { { type = "text", text = BIG } } } }
               for i = 1, 6 do
                   msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "step " .. i } } }
               end
               A:set_messages(msgs)"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, kept, tokens): (bool, String, i64) = eval(
            &h,
            r#"local r = K:run()
               for _, m in ipairs(A:list_messages().data) do
                   if m.role == "user" and not m.compaction then
                       local t = m.content[1].text
                       return r.status == "compacted", t, mare.text.tokens(t)
                   end
               end
               return r.status == "compacted", "", 0"#,
        )
        .await;
        assert!(ok);
        assert!(kept.starts_with("BIG-START "), "the newest user message is kept: {}", &kept[..kept.len().min(60)]);
        assert!(!kept.contains("BIG-END") && kept.contains("truncated"), "truncated to what is left of the budget");
        assert!(tokens <= 20_100, "within the 20k user budget: {tokens}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn compaction_works_when_the_session_plugin_is_disabled() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 },
                "session": { "enabled": false }
            }
        });
        let script = json!([{ "text": "## Summary\nSESSION-DISABLED-SUMMARY" }]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        assert!(h.service_table("session").is_none(), "the session service must be unavailable");
        global(&h, "A", h.service_table("agent").unwrap());
        h.kernel.expose_test_boot();
        exec(&h, &long_history(3)).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (status, summary): (String, String) = eval(
            &h,
            r#"local result = K:run()
               local summary = ""
               for _, message in ipairs(A:list_messages().data) do
                   if message.compaction then summary = message.content[1].text end
               end
               return result.status, summary"#,
        )
        .await;
        assert_eq!(status, "compacted");
        assert!(summary.contains("SESSION-DISABLED-SUMMARY"), "{summary}");
        h.shutdown().await;
    })
    .await
}

/// Mid-turn compaction: the whole turn goes into the
/// summary, which is the last message; the turn's prompt is kept verbatim before it. The
/// summary request reports its usage as `compact`, the conversation's as `agent`.
#[tokio::test]
async fn mid_turn_compaction_puts_the_summary_last() {
    local(async {
        let env = TestEnv::new().await;
        // Give the tool result enough content for a framed summary to actually reduce history.
        for i in 0..100 {
            std::fs::write(env.cwd.join(format!("file-with-a-long-name-for-compaction-{i:03}")), "x").unwrap();
        }
        let script = json!([
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "text": "## Summary\nMID-TURN" },
            { "text": "done" }
        ]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"PURPOSES, ORDER = {}, nil
               C.cordis:on("llm/usage", function(ev) PURPOSES[#PURPOSES + 1] = ev.purpose end)
               -- compact right before the request that follows the tool results (an overflow
               -- there runs the same staged compaction)
               C.cordis:on("context/transform", function(data, ev)
                   local msgs = data.messages
                   if msgs[#msgs].role ~= "tool_result" or DONE then return ev.next() end
                   DONE = true
                   assert(C.cordis:get("bus"):waterfall("compact/overflow", {}).res.status == "compacted")
                   local roles = {}
                   for _, m in ipairs(A:list_messages().data) do
                       roles[#roles + 1] = m.compaction and "summary" or m.role
                   end
                   ORDER = table.concat(roles, ",")
                   data.messages = table.copy(A:list_messages().data)
                   return ev.next(data)
               end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        let (order, purposes): (String, String) = eval(&h, "return ORDER, table.concat(PURPOSES, ',')").await;
        assert_eq!(order, "user,summary", "the turn's prompt kept before the summary, nothing after it");
        assert_eq!(purposes, "agent,compact,agent");
        let kept: String = eval(&h, "return A:list_messages().data[1].content[1].text").await;
        assert_eq!(kept, "go");
        h.shutdown().await;
        // the persisted compaction rebuilds the same context
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).resume().build().await;
        expose(&h);
        let roles: String = eval(
            &h,
            r#"local roles = {}
               for _, m in ipairs(A:list_messages().data) do roles[#roles + 1] = m.compaction and "summary" or m.role end
               return table.concat(roles, ",")"#,
        )
        .await;
        assert_eq!(roles, "user,summary,assistant");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_local_summary_merges_the_previous_summary_with_newer_messages() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let script = json!([{ "text": "## Summary\nFIRST-SUMMARY" }, { "text": "## Summary\nSECOND-SUMMARY" }]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        // a trailing user message: the cut lands on it (no split turn, one request per run)
        exec(&h, r#"local m = A:list_messages().data m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-1" } } } A:set_messages(m)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        assert!(eval::<bool>(&h, "return K:run().status == 'compacted'").await);
        // newer messages after the first summary, then a second compaction
        exec(
            &h,
            r#"local m = A:list_messages().data
               for i = 1, 3 do
                   m[#m + 1] = { role = "user", content = { { type = "text", text = ("NEW-%d "):format(i) .. string.rep("words ", 50) } } }
                   m[#m + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
               end
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
               A:set_messages(m)"#,
        )
        .await;
        assert!(eval::<bool>(&h, "return K:run().status == 'compacted'").await);
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 2, "one request per compaction");
        let second = &sent[1];
        assert!(second.contains("<previous-summary>") && second.contains("FIRST-SUMMARY"), "{second}");
        assert!(second.contains("NEW-1 "), "the newer messages are merged in");
        assert!(!second.contains("OLD-1 "), "what the previous summary covers is not resent: {second}");
        let text: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
        assert!(text.contains("SECOND-SUMMARY"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// History: an earlier summary, then a tool call with a big result, then more turns.
const TOOL_HISTORY: &str = r#"A:set_messages({
    { role = "user", compaction = true, summary = "PREV-SUMMARY", content = { { type = "text", text = "<summary>PREV-SUMMARY</summary>" } } },
    { role = "user", content = { { type = "text", text = "list files" } } },
    { role = "assistant", content = { { type = "tool_call", id = "c1", name = "ls", arguments = { path = "OLD-ARGS" } } } },
    { role = "tool_result", tool_call_id = "c1", tool_name = "ls", content = { { type = "text", text = "OLD-RESULT" } } },
    { role = "assistant", content = { { type = "text", text = "listed " .. string.rep("detail ", 300) } } },
    { role = "user", content = { { type = "text", text = "KEEP-ME question" } } },
    { role = "assistant", content = { { type = "text", text = "answer" } } },
    { role = "user", content = { { type = "text", text = "last" } } },
})"#;

#[tokio::test]
async fn an_overlong_summary_request_drops_the_oldest_tool_call_together_with_its_result() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let script = json!([overflow, overflow, { "text": "## Summary\nAFTER-DROP" }]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, TOOL_HISTORY).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, text): (bool, String) =
            eval(&h, "local r = K:run(); return r.status == 'compacted', mare.json.encode(A:list_messages().data)")
                .await;
        assert!(ok, "the lossy summary still commits");
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 3);
        // first retry: the oldest unit ("list files") is gone; second: the tool call AND its result
        let last = &sent[2];
        assert!(!last.contains("OLD-ARGS") && !last.contains("OLD-RESULT"), "call and result dropped together: {last}");
        for s in &sent[..2] {
            assert_eq!(s.contains("OLD-ARGS"), s.contains("OLD-RESULT"), "never one without the other: {s}");
        }
        assert!(last.contains("KEEP-ME"), "only the oldest units are dropped");
        assert!(
            text.contains("AFTER-DROP") && text.contains("did not fit"),
            "the summary says what was left out: {text}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_previous_summary_is_never_dropped_from_a_summary_request() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let script = json!([overflow, overflow, overflow, { "text": "## Summary\nS" }]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, TOOL_HISTORY).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let _ = eval::<bool>(&h, "return K:run().status == 'compacted'").await;
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert!(sent.len() >= 3, "{}", sent.len());
        for s in &sent {
            assert!(s.contains("PREV-SUMMARY"), "every attempt keeps the earlier summary: {s}");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_single_message_larger_than_the_window_fails_without_replacing() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"A:set_messages({
                { role = "user", content = { { type = "text", text = "huge paste " .. string.rep("x", 420000) } } },
                { role = "user", content = { { type = "text", text = "next" } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
            })"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, n): (bool, String, i64) = eval(
            &h,
            "local ok, err = pcall(K.run, K); return ok and err.status == 'compacted', tostring(err), #A:list_messages().data",
        )
        .await;
        assert!(!ok);
        assert!(err.contains("tokens") && err.contains("window allows") && err.contains("nothing replaced"), "{err}");
        assert_eq!(n, 3, "history untouched");
        h.shutdown().await;
    })
    .await
}

/// Manual compaction does nothing when the whole conversation fits in the retained tail.
#[tokio::test]
async fn manual_compaction_with_no_cut_keeps_history_and_sends_no_request() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["local"], "keep_recent_tokens": 32000 } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "short summary" }])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        let (ok, err, before, after, requests): (bool, String, String, String, i64) = eval(
            &h,
            r#"
            A:set_messages({
              { role = "user", content = { { type = "text", text = string.rep("hello ", 200) } } },
              { role = "assistant", content = { { type = "text", text = string.rep("answer ", 200) } } },
            })
            local before = mare.json.encode(A:list_messages().data)
            local r = K:run()
            return r.status == "compacted", tostring(r.status), before, mare.json.encode(A:list_messages().data), #SENT"#,
        )
        .await;
        assert!(!ok && err == "nothing_to_compact", "{err}");
        assert_eq!(requests, 0, "a no-op must not send a model request");
        assert_eq!(before, after, "a no-op must preserve the conversation exactly");
        h.shutdown().await;
    })
    .await
}

/// `/compact` twice with nothing new: no model call and the kept user messages stay;
/// a later compaction lets earlier kept messages compete again;
/// the previous summary is sent once, without mare's footer and lists.
#[tokio::test]
async fn compacting_again_reuses_the_kept_messages_and_sends_the_previous_summary_once() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let script = json!([{ "text": "## Summary\nFIRST-SUMMARY" }, { "text": "## Summary\nSECOND-SUMMARY" }]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        // Retained users stay verbatim; enough assistant content must be removed to pay for the summary.
        exec(&h, r#"local m = A:list_messages().data
            for _, item in ipairs(m) do if item.role == "assistant" then item.content[1].text = string.rep("work ", 400) end end
            A:set_messages(m)"#).await;
        exec(&h, r#"local m = A:list_messages().data m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-1" } } } A:set_messages(m)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let kept = r#"local out = {} for _, m in ipairs(A:list_messages().data) do if m.preserved then out[#out + 1] = m.content[1].text:sub(1, 6) end end return table.concat(out, ",")"#;
        assert!(eval::<bool>(&h, "return K:run().status == 'compacted'").await);
        let first_kept: String = eval(&h, kept).await;
        assert_eq!(first_kept, "OLD-1 ,OLD-2 ,OLD-3 ", "recent user messages are kept verbatim");
        let (again, err): (bool, String) = eval(&h, "local r = K:run() return r.status == 'compacted', tostring(r.status)").await;
        assert!(!again && err == "nothing_to_compact", "{err}");
        assert_eq!(eval::<i64>(&h, "return #SENT").await, 1, "no model call for nothing new");
        assert_eq!(eval::<String>(&h, kept).await, first_kept, "the kept messages survive");
        exec(&h, r#"local m = A:list_messages().data
            m[#m + 1] = { role = "assistant", content = { { type = "text", text = string.rep("work ", 400) } } }
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
            A:set_messages(m)"#).await;
        assert!(eval::<bool>(&h, "return K:run().status == 'compacted'").await);
        let second_kept: String = eval(&h, kept).await;
        assert_eq!(second_kept, "OLD-1 ,OLD-2 ,OLD-3 ,TAIL-1", "earlier kept messages compete again");
        let sent: Vec<String> = eval(&h, "return SENT").await;
        let req = &sent[1];
        assert_eq!(req.matches("FIRST-SUMMARY").count(), 1, "the previous summary goes in once: {req}");
        assert!(!req.contains("<recovery>") && !req.contains("Context Recovery"), "no recovery footer: {req}");
        h.shutdown().await;
    })
    .await
}

/// `/compact <focus>` reaches the split-turn summary too...
#[tokio::test]
async fn a_compact_focus_reaches_the_turn_prefix_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "## Summary\nS" }, { "text": "## Turn\nT" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(&h, &long_history(2)).await;
        exec(
            &h,
            r#"local m = A:list_messages().data
            m[#m + 1] = { role = "user", content = { { type = "text", text = "do the work" } } }
            for i = 1, 3 do m[#m + 1] = { role = "assistant", content = { { type = "text", text = "step " .. i } } } end
            A:set_messages(m)"#,
        )
        .await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        assert!(eval::<bool>(&h, r#"return K:run("FOCUS-ON-TESTS").status == "compacted""#).await);
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 2, "history summary + turn prefix");
        for s in &sent {
            assert!(s.contains("Additional focus: FOCUS-ON-TESTS"), "{s}");
        }
        h.shutdown().await;
    })
    .await
}

/// A summary request that doesn't fit first cuts tool results to 2000 characters in the request
/// copy, and only then drops the oldest units.
#[tokio::test]
async fn an_overlong_summary_request_trims_tool_results_before_dropping_anything() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([overflow, { "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, r#"A:set_messages({
            { role = "user", content = { { type = "text", text = "FIRST-REQUEST" } } },
            { role = "assistant", content = { { type = "tool_call", id = "c1", name = "ls", arguments = { path = "CALL-ARGS" } } } },
            { role = "tool_result", tool_call_id = "c1", content = { { type = "text", text = "RESULT-HEAD " .. string.rep("z", 9000) .. " RESULT-END" } } },
            { role = "assistant", content = { { type = "text", text = "listed" } } },
            { role = "user", content = { { type = "text", text = "last" } } },
        })"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, text): (bool, String) =
            eval(&h, "local r = K:run() return r.status == 'compacted', mare.json.encode(A:list_messages().data)").await;
        assert!(ok);
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("RESULT-END"), "the first attempt sends the result as is");
        let retry = &sent[1];
        assert!(retry.contains("RESULT-HEAD") && !retry.contains("RESULT-END"), "cut to 2000 characters");
        assert!(retry.contains("more characters truncated") && retry.contains("FIRST-REQUEST") && retry.contains("CALL-ARGS"));
        assert!(!text.contains("did not fit"), "nothing was dropped: {text}");
        h.shutdown().await;
    })
    .await
}

/// The model a summary goes to. `summary_model = "auxiliary"` follows `auxiliary_model`; without a
/// `summary_model` summaries stay on the conversation model, whose prompt cache they reuse, even
/// when an auxiliary model is configured (dsh
/// packages/llm/auxiliary-model/tests/selection.spec.ts:427 and :441: the primary model without an
/// auxiliary one, the task's own default without a per-task row).
#[tokio::test]
async fn summary_model_auxiliary_follows_the_auxiliary_model_option() {
    local(async {
        for (summary, auxiliary, expected) in [
            (Some("auxiliary"), Some("faux/echo2"), "faux/echo2"),
            (Some("auxiliary"), None, "faux/echo"),
            (None, Some("faux/echo2"), "faux/echo"),
        ] {
            let env = TestEnv::new().await;
            let mut cfg = json!({ "model": "faux/echo", "plugins": { "llm": {}, "compact": {
                "auto": false, "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"]
            } } });
            if let Some(m) = summary {
                cfg["plugins"]["compact"]["summary_model"] = json!(m);
            }
            if let Some(m) = auxiliary {
                cfg["plugins"]["llm"]["auxiliary_model"] = json!(m);
            }
            let h = env
                .host()
                .builtins(&["compact"])
                .faux(json!([{ "text": "## Summary\nThe parser was fixed." }]))
                .config(cfg)
                .no_session()
                .build()
                .await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            exec(&h, &long_history(3)).await;
            let (status, models): (String, Vec<String>) = eval(
                &h,
                r#"local msgs, models = A:list_messages().data, {}
                   msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
                   A:set_messages(msgs)
                   C.cordis:on("llm/usage", function(ev) models[#models + 1] = ev.model_ref end)
                   return tostring(K:run().status), models"#,
            )
            .await;
            assert_eq!(status, "compacted");
            assert_eq!(models, [expected], "summary_model = {summary:?}, auxiliary_model = {auxiliary:?}");
            h.shutdown().await;
        }
    })
    .await
}

/// Summary model window/limit failure falls back once to the current model and records both usages.
#[tokio::test]
async fn summary_model_window_or_limit_failure_falls_back_to_current_model_and_records_both_usages() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": {
            "llm": { "retries": 0 },
            "compact": {
                "auto": false,
                "keep_recent_tokens": 1,
                "recent_user_tokens": 0,
                "summary_model": "faux/echo2",
                "stages": ["local"]
            }
        } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r###"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS, USAGES, MODE = {}, {}, "rate_limit"
               C.cordis:on("llm/usage", function(ev)
                   USAGES[#USAGES + 1] = { model = ev.model_ref, purpose = ev.purpose, input = ev.usage and ev.usage.input }
               end)
               local fp = L:provider("faux")
               fp.stream = function(req, sink)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   if #MODELS == 1 then
                       error({
                           message = MODE == "rate_limit" and "rate limit exceeded" or "context length exceeded",
                           kind = MODE,
                           usage = { input = 111, output = 7 },
                       })
                   end
                   sink({ type = "text_delta", id = "t1", delta = "## Summary\nFALLBACK-OK" })
                   return {
                       role = "assistant",
                       stop_reason = "stop",
                       usage = { input = 222, output = 13 },
                       content = { { type = "text", text = "## Summary\nFALLBACK-OK" } },
                   }
               end"###,
        )
        .await;
        let (ok, err, models, usages, total_in, text): (bool, String, Vec<String>, String, i64, String) = eval(
            &h,
            r#"local ok, err = pcall(K.run, K)
               local tot = U:totals()
               return ok and err.status == 'compacted', tostring(err), MODELS, mare.json.encode(USAGES), tot and tot.input or 0, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "fallback to current model must succeed: {err}");
        assert_eq!(models, vec!["faux/echo2", "faux/echo"]);
        assert!(text.contains("FALLBACK-OK"), "{text}");
        assert_eq!(total_in, 333, "usage service must sum both attempts: {total_in}");
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&usages).unwrap();
        assert_eq!(parsed.len(), 2, "both attempts must record usage: {usages}");
        assert_eq!(parsed[0]["model"], "faux/echo2");
        assert_eq!(parsed[0]["input"], 111);
        assert_eq!(parsed[0]["purpose"], "compact");
        assert_eq!(parsed[1]["model"], "faux/echo");
        assert_eq!(parsed[1]["input"], 222);
        assert_eq!(parsed[1]["purpose"], "compact");

        // Window failure (context_overflow) also falls back once to current model.
        exec(&h, &long_history(3)).await;
        let (ok2, err2, models2): (bool, String, Vec<String>) = eval(
            &h,
            r#"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL2" } } }
               A:set_messages(m)
               MODELS, MODE = {}, "context_overflow"
               local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS"#,
        )
        .await;
        assert!(ok2, "context_overflow fallback must succeed: {err2}");
        assert_eq!(models2, vec!["faux/echo2", "faux/echo"]);
        h.shutdown().await;
    })
    .await
}

/// b1-1520 CMP1b #1: the summary model's own request opts out of `fallback_models` so the
/// current model is tried next, but errors `fallback_models` answer (overloaded, a missing model)
/// must still reach them: summary model → current model → fallback_models.
/// A not-found or overload error falls back/retries, while a filtered response fails fast (kept
/// as the policy counter-example below).
#[tokio::test]
async fn summary_model_overload_or_missing_model_tries_current_then_global_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "fallback_models": ["summary-fallback/m"],
            "plugins": {
                "llm": { "retries": 0, "overloaded_retries": 0 },
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "summary_model": "faux/echo2",
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r###"MODELS, FAIL = {}, {}
               local function answer(ref, sink)
                   MODELS[#MODELS + 1] = ref
                   local e = FAIL[ref]
                   if e then
                       error({ message = e.message, kind = e.kind, retryable = e.retryable or false, retry_after_ms = e.retry_after_ms })
                   end
                   sink({ type = "text_delta", id = "t1", delta = "## Summary\nBY " .. ref })
                   return { role = "assistant", stop_reason = "stop", usage = { input = 10, output = 2 },
                       content = { { type = "text", text = "## Summary\nBY " .. ref } } }
               end
               L:provider("faux").stream = function(req, sink) return answer(req.model.ref, sink) end
               L:register_provider({ provider = "summary-fallback", is_configured = function() return true end,
                   models = { { model_id = "m", name = "Fallback", context_window = 100000, max_output = 4096 } },
                   stream = function(req, sink) return answer(req.model.ref, sink) end })"###,
        )
        .await;
        let run = |fail: &'static str| {
            let h = h.clone();
            async move {
                exec(&h, &long_history(3)).await;
                eval::<(bool, String, Vec<String>, String)>(
                    &h,
                    &format!(
                        r#"local m = A:list_messages().data
                           m[#m + 1] = {{ role = "user", content = {{ {{ type = "text", text = "TAIL" }} }} }}
                           A:set_messages(m)
                           MODELS, FAIL = {{}}, {fail}
                           local ok, err = pcall(K.run, K)
                           return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#
                    ),
                )
                .await
            }
        };

        // overloaded everywhere but the fallback: all three, in order
        let (ok, err, models, text) = run(r#"{ ["faux/echo2"] = { message = "overloaded", kind = "overloaded" },
                 ["faux/echo"] = { message = "overloaded", kind = "overloaded" } }"#)
        .await;
        assert!(ok, "fallback_models must still answer: {err}");
        assert_eq!(models, ["faux/echo2", "faux/echo", "summary-fallback/m"]);
        assert!(text.contains("BY summary-fallback/m"), "{text}");

        // a missing summary model (recognised by its message) hands over to the current model
        let (ok, err, models, text) =
            run(r#"{ ["faux/echo2"] = { message = "404: model not found", kind = "invalid" } }"#).await;
        assert!(ok, "the current model must answer: {err}");
        assert_eq!(models, ["faux/echo2", "faux/echo"]);
        assert!(text.contains("BY faux/echo"), "{text}");

        // the summary model's own request never jumps to fallback_models ahead of the current model
        let (ok, err, models, _) = run(r#"{ ["faux/echo2"] = { message = "overloaded", kind = "overloaded" } }"#).await;
        assert!(ok, "{err}");
        assert_eq!(models, ["faux/echo2", "faux/echo"]);
        h.shutdown().await;
    })
    .await
}

/// b11 CMP1b #1: an overloaded summary model that asks to wait longer than
/// `retry_after_max_ms` fails as `retry_delay_too_long` (original kind `overloaded`); that is
/// still an overload, so it hands over: summary model → current model → fallback_models
/// (advised errors fall back and retry using server-advised delay).
#[tokio::test]
async fn summary_model_overloaded_with_a_too_long_retry_after_still_hands_over() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "fallback_models": ["summary-fallback/m"],
            "plugins": {
                "llm": { "retries": 2, "overloaded_retries": 2, "retry_after_max_ms": 1000 },
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "summary_model": "faux/echo2",
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r###"MODELS = {}
               local function answer(ref, sink)
                   MODELS[#MODELS + 1] = ref
                   if ref ~= "summary-fallback/m" then
                       error({ message = "overloaded", kind = "overloaded", retryable = true, retry_after_ms = 3600000 })
                   end
                   sink({ type = "text_delta", id = "t1", delta = "## Summary\nBY " .. ref })
                   return { role = "assistant", stop_reason = "stop", usage = { input = 10, output = 2 },
                       content = { { type = "text", text = "## Summary\nBY " .. ref } } }
               end
               L:provider("faux").stream = function(req, sink) return answer(req.model.ref, sink) end
               L:register_provider({ provider = "summary-fallback", is_configured = function() return true end,
                   models = { { model_id = "m", name = "Fallback", context_window = 100000, max_output = 4096 } },
                   stream = function(req, sink) return answer(req.model.ref, sink) end })"###,
        )
        .await;
        exec(&h, &long_history(3)).await;
        let (ok, err, models, text): (bool, String, Vec<String>, String) = eval(
            &h,
            r#"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "a long Retry-After on an overloaded model must still fall back: {err}");
        assert_eq!(models, ["faux/echo2", "faux/echo", "summary-fallback/m"], "no waiting retries, one call each");
        assert!(text.contains("BY summary-fallback/m"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// b20 CMP1b (should-fix): a filtered answer is a refusal even when it carries text — it is
/// never committed as the summary and never handed to the current model.
#[tokio::test]
async fn filtered_summary_text_is_not_a_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": {
            "auto": false, "keep_recent_tokens": 1, "recent_user_tokens": 0,
            "summary_model": "faux/echo2", "stages": ["local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        let (ok, err, models, text): (bool, String, Vec<String>, String) = eval(
            &h,
            r#"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS = {}
               L.complete = function(self, req)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   return { role = "assistant", stop_reason = "filtered",
                       content = { { type = "text", text = "REFUSAL TEXT" } } }
               end
               local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(!ok && err.contains("filtered"), "a filtered answer must fail compaction: {err}");
        assert_eq!(models, ["faux/echo2"], "a refusal is not handed to the current model");
        assert!(!text.contains("REFUSAL TEXT"), "the refusal must not become the summary: {text}");
        h.shutdown().await;
    })
    .await
}

/// Counter-example: policy refusal and cancellation never fall back to the current model.
#[tokio::test]
async fn summary_model_policy_refusal_and_cancellation_do_not_fall_back() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": {
            "auto": false,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "summary_model": "faux/echo2",
            "stages": ["local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r#"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS, KIND = {}, "policy"
               L.complete = function(self, req)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   if KIND == "aborted" then
                       return { role = "assistant", stop_reason = "aborted" }
                   end
                   return {
                       role = "assistant",
                       stop_reason = "error",
                       error = "blocked by policy",
                       error_kind = KIND,
                   }
               end"#,
        )
        .await;
        let (ok1, err1, models1): (bool, String, Vec<String>) = eval(
            &h,
            r#"local ok, err = pcall(K.run, K); return ok and err.status == "compacted", tostring(err), MODELS"#,
        )
        .await;
        assert!(!ok1 && err1.contains("policy"), "policy refusal must fail: {err1}");
        assert_eq!(models1, vec!["faux/echo2"], "policy refusal must not fall back");

        let (ok2, err2, models2): (bool, String, Vec<String>) = eval(
            &h,
            r#"MODELS, KIND = {}, "aborted"
               local ok, err = pcall(K.run, K); return ok and err.status == "compacted", tostring(err), MODELS"#,
        )
        .await;
        assert!(!ok2 && err2.contains("cancelled"), "cancellation must fail: {err2}");
        assert_eq!(models2, vec!["faux/echo2"], "cancellation must not fall back");
        h.shutdown().await;
    })
    .await
}

/// Budget/window failure on the configured summary model must also return an error kind and fall
/// back once to the current model.
#[tokio::test]
async fn summary_model_budget_failure_falls_back_to_current_model() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": {
            "auto": false,
            "keep_recent_tokens": 1,
            "recent_user_tokens": 0,
            "summary_model": "faux/echo2",
            "model_thresholds": { "faux/echo2": { "headroom_tokens": 9_999_999 } },
            "stages": ["local"]
        } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r##"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS = {}
               L.complete = function(self, req)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   return {
                       role = "assistant",
                       stop_reason = "stop",
                       content = { { type = "text", text = '## Summary\nBUDGET-FALLBACK-OK' } },
                   }
               end"##,
        )
        .await;
        let (ok, err, models, text): (bool, String, Vec<String>, String) = eval(
            &h,
            r#"local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "budget failure on summary_model must fall back to current model: {err}");
        assert_eq!(models, vec!["faux/echo"]);
        assert!(text.contains("BUDGET-FALLBACK-OK"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// Summary fallback must try `summary_model -> current` even when global `fallback_models` is
/// configured and the global fallback fails (or would succeed before `current` is tried).
/// Runs through the real `llm.stream` wrapper (`stream_with_fallback`).
#[tokio::test]
async fn summary_model_quota_falls_back_to_current_model_despite_global_fallback_models() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "fallback_models": ["testfb/fb1"],
            "plugins": { "compact": {
                "auto": false,
                "keep_recent_tokens": 1,
                "recent_user_tokens": 0,
                "summary_model": "faux/echo2",
                "stages": ["local"]
            } }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r###"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS = {}
               L:register_provider({
                   provider = "testfb",
                   is_configured = function() return true end,
                   models = {
                       { model_id = "fb1", context_window = 128000, max_output = 4096 },
                   },
                   stream = function(req, sink)
                       MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                       error({ message = "bad api key", kind = "auth" })
                   end,
               })
               local fp = L:provider("faux")
               fp.stream = function(req, sink)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   if req.model and req.model.ref == "faux/echo2" then
                       error({ message = "quota exceeded", kind = "quota" })
                   end
                   sink({ type = "text_delta", id = "t1", delta = "## Summary\nCURRENT-AFTER-QUOTA" })
                   return {
                       role = "assistant",
                       stop_reason = "stop",
                       content = { { type = "text", text = "## Summary\nCURRENT-AFTER-QUOTA" } },
                   }
               end"###,
        )
        .await;
        let (ok, err, models, text): (bool, String, Vec<String>, String) = eval(
            &h,
            r#"local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "quota on summary_model must fall back to current model, not global fallback: {err}");
        assert_eq!(models, vec!["faux/echo2", "faux/echo"]);
        assert!(text.contains("CURRENT-AFTER-QUOTA"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// When `llm.stream` aborts retries because `retry_after_ms > retry_after_max_ms`, the original
/// `rate_limit` kind must be preserved so summary fallback still retries with the current model.
#[tokio::test]
async fn summary_model_long_retry_after_falls_back_to_current_model_via_real_llm_stream() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "llm": { "retry_after_max_ms": 1000 },
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "summary_model": "faux/echo2",
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r###"local m = A:list_messages().data
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
               A:set_messages(m)
               MODELS = {}
               local fp = L:provider("faux")
               fp.stream = function(req, sink)
                   MODELS[#MODELS + 1] = req.model and req.model.ref or "nil"
                   if req.model and req.model.ref == "faux/echo2" then
                       error({
                           message = "rate limit exceeded",
                           kind = "rate_limit",
                           retry_after_ms = 120000,
                       })
                   end
                   sink({ type = "text_delta", id = "t1", delta = "## Summary\nCURRENT-AFTER-LONG-RETRY" })
                   return {
                       role = "assistant",
                       stop_reason = "stop",
                       content = { { type = "text", text = "## Summary\nCURRENT-AFTER-LONG-RETRY" } },
                   }
               end"###,
        )
        .await;
        let (ok, err, models, text): (bool, String, Vec<String>, String) = eval(
            &h,
            r#"local ok, err = pcall(K.run, K)
               return ok and err.status == "compacted", tostring(err), MODELS, mare.json.encode(A:list_messages().data)"#,
        )
        .await;
        assert!(ok, "long Retry-After rate_limit must still fall back to current model: {err}");
        assert_eq!(models, vec!["faux/echo2", "faux/echo"]);
        assert!(text.contains("CURRENT-AFTER-LONG-RETRY"), "{text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn compaction_rejects_unfinished_paused_or_non_stop_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(2)).await;
        exec(
            &h,
            r###"
            L:provider("faux").stream = function(_req, _sink)
                return {
                    role = "assistant",
                    stop_reason = "paused",
                    content = { { type = "text", text = "## Summary\nPARTIAL-PAUSED" } },
                }
            end
            "###,
        )
        .await;
        let (ok, err, encoded): (bool, String, String) = eval(
            &h,
            "local ok, err = pcall(K.run, K); return ok and err.status == 'compacted', tostring(err), mare.json.encode(A:list_messages().data)",
        )
        .await;
        assert!(!ok, "paused summary must not be committed as active compaction");
        assert!(err.contains("did not complete cleanly") || err.contains("paused"), "{err}");
        assert!(!encoded.contains("PARTIAL-PAUSED"), "{encoded}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_oversized_older_unit_is_dropped_while_newer_units_summarize() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "## Summary\nKEPT-NEWER" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"A:set_messages({
                { role = "user", content = { { type = "text", text = "huge paste " .. string.rep("x", 420000) } } },
                { role = "assistant", content = { { type = "text", text = "newer unit fits fine" } } },
                { role = "user", content = { { type = "text", text = "next" } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
            })"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, summary): (bool, String, String) = eval(
            &h,
            "local ok, res = pcall(K.run, K); return ok and res.status == 'compacted', tostring(res), mare.json.encode(A:list_messages().data[1])",
        )
        .await;
        assert!(ok, "oversized older unit must be dropped rather than failing up front: {err}");
        assert!(summary.contains("KEPT-NEWER"), "{summary}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn compaction_handles_413_payload_too_large_strips_images_and_bounds_live_shrink() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 6, "recent_user_tokens": 0, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"A:set_messages({
                { role = "user", content = { { type = "text", text = "old" }, { type = "image", mime = "image/png", data = "AAA=" } } },
                { role = "assistant", content = { { type = "text", text = "reply1" } } },
                { role = "user", content = { { type = "text", text = "u2" } } },
                { role = "assistant", content = { { type = "text", text = "reply2" } } },
                { role = "user", content = { { type = "text", text = "u3" } } },
                { role = "assistant", content = { { type = "text", text = "reply3" } } },
                { role = "user", content = { { type = "text", text = "tail" } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
            })"#,
        )
        .await;
        exec(
            &h,
            r###"
            CALLS = 0
            HAD_IMAGE = {}
            L:register_provider({
                provider = "imgsum",
                is_configured = function() return true end,
                models = { { model_id = "m", context_window = 128000, max_output = 4096, input = { "text", "image" } } },
                stream = function(req, sink)
                    CALLS = CALLS + 1
                    local enc = mare.json.encode(req.messages)
                    if CALLS == 1 then
                        FIRST_ENC = enc
                    end
                    HAD_IMAGE[CALLS] = enc:find('"type":"image"', 1, true) ~= nil
                    if CALLS == 1 then
                        error({ message = "payload too large", kind = "payload_too_large", should_retry = false })
                    elseif CALLS == 2 then
                        error({ message = "still overflowing", kind = "context_overflow", should_retry = false })
                    end
                    sink({ type = "text_delta", id = "t1", delta = "## Summary\nSTRIPPED-AND-SHRUNK" })
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "## Summary\nSTRIPPED-AND-SHRUNK" } },
                    }
                end,
            })
            assert(L:set_model("imgsum/m"))
            "###,
        )
        .await;
        let (ok, err, calls, had_json, summary): (bool, String, i64, String, String) = eval(
            &h,
            r#"
            local ok, res = pcall(K.run, K, "", {
                summarize_only = true,
                messages = {
                    { role = "user", content = { { type = "text", text = "old" }, { type = "image", mime = "image/png", data = "AAA=" } } },
                    { role = "assistant", content = { { type = "text", text = "reply1" } } },
                    { role = "user", content = { { type = "text", text = "u2" } } },
                    { role = "assistant", content = { { type = "text", text = "reply2" } } },
                    { role = "user", content = { { type = "text", text = "u3" } } },
                    { role = "assistant", content = { { type = "text", text = "reply3" } } },
                },
            })
            return ok and type(res) == "table" and res.status == "summarized", mare.json.encode(res), CALLS, mare.json.encode(HAD_IMAGE), type(res) == "table" and tostring(res.summary or "") or ""
            "#,
        )
        .await;
        assert!(ok, "413 + context_overflow must strip images then shrink: {err}, had={had_json}");
        assert_eq!(had_json, "[true,false,false]", "second attempt must strip images: calls={calls}, err={err}");
        assert_eq!(calls, 3, "err={err}, summary={summary}");
        assert!(summary.contains("STRIPPED-AND-SHRUNK"), "{summary}");
        h.shutdown().await;
    })
    .await
}

/// Local summary reads `todo:snapshot()` (not removed `todo:render()`) to render
/// `## Current Todo List` when todos are present, and omits the section when empty.
#[tokio::test]
async fn local_summary_renders_current_todo_list_from_snapshot() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"] } } });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "## Summary\nCompact body" }, { "text": "## Summary\nSecond compact body" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok1, text1, ok2, text2): (bool, String, bool, String) = eval(
            &h,
            r#"
            local snap = {
                todos = {
                    { content = "Ship checklist summary", status = "in_progress" },
                    { content = "Verify tests", status = "pending" },
                    { content = "Read spec", status = "completed" },
                },
                explanation = "Working through F1b",
            }
            C.cordis:provide("todo", {
                snapshot = function() return snap end,
            })
            local long_text = string.rep("context history detail ", 40)
            A:set_messages({
                { role = "user", content = { { type = "text", text = long_text } } },
                { role = "assistant", content = { { type = "text", text = long_text } } },
                { role = "user", content = { { type = "text", text = "tail" } } },
            })
            local r1 = K:run()
            local t1 = A:list_messages().data[1].content[1].text or ""

            snap = { todos = mare.json.null }
            A:set_messages({
                { role = "user", content = { { type = "text", text = long_text } } },
                { role = "assistant", content = { { type = "text", text = long_text } } },
                { role = "user", content = { { type = "text", text = "tail" } } },
            })
            local r2 = K:run()
            local t2 = A:list_messages().data[1].content[1].text or ""
            return r1.status == "compacted", t1, r2.status == "compacted", t2
            "#,
        )
        .await;
        assert!(ok1, "first compaction must succeed");
        assert!(text1.contains("## Current Todo List"), "missing todo section: {text1}");
        assert!(text1.contains("[~] Ship checklist summary"), "missing in_progress item: {text1}");
        assert!(text1.contains("[ ] Verify tests"), "missing pending item: {text1}");
        assert!(text1.contains("[x] Read spec"), "missing completed item: {text1}");
        assert!(ok2, "second compaction must succeed");
        assert!(!text2.contains("## Current Todo List"), "empty todo snapshot must omit section: {text2}");
        h.shutdown().await;
    })
    .await
}

/// Enforce the "summary is longer than what it summarizes" guard without a 2000-token floor, and run
/// convergence checks on `summarize_only` too.
#[tokio::test]
async fn short_summary_expansion_and_summarize_only_fail_convergence_check() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"] } } });
        let bloated = format!("## Summary\n{}", "verbose expansion text ".repeat(260));
        let mildly_longer = format!("## Summary\n{}", "longer than branch input ".repeat(25));
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": bloated },
                { "text": bloated },
                { "text": bloated },
                { "text": mildly_longer },
                { "text": "short summary" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok_local, err_local, ok_only, err_only, ok_good, before_good, after_good): (
            bool,
            String,
            bool,
            String,
            bool,
            i64,
            i64,
        ) = eval(
            &h,
            r#"
            -- Part A: history below 2000 tokens (above summary envelope) whose summary is longer than its input must fail
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("short question about build ", 30) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("short answer about build ", 30) } } },
                { role = "user", content = { { type = "text", text = "ok" } } },
            })
            local ok_local, err_local = pcall(K.run, K)

            -- Part B: summarize_only with a summary longer than its messages (yet shorter than messages + focus instruction)
            -- must still fail the summarize_only convergence check in stages.lua
            local short_msgs = {
                { role = "user", content = { { type = "text", text = "branch question" } } },
                { role = "assistant", content = { { type = "text", text = "branch answer" } } },
            }
            local focus = string.rep("focus guidance for branch summary ", 40)
            local ok_only, err_only = pcall(K.run, K, focus, { summarize_only = true, messages = short_msgs })

            -- Part C: summarize_only with a genuinely shorter summary succeeds and reports token counts
            local long_msgs = {
                { role = "user", content = { { type = "text", text = string.rep("detailed branch discussion ", 40) } } },
                { role = "assistant", content = { { type = "text", text = string.rep("detailed branch resolution ", 40) } } },
            }
            local ok_good, res_good = pcall(K.run, K, nil, { summarize_only = true, messages = long_msgs })
            return ok_local, tostring(err_local),
                ok_only, tostring(err_only),
                ok_good and type(res_good) == "table" and res_good.status == "summarized",
                type(res_good) == "table" and (res_good.tokens_before or 0) or 0,
                type(res_good) == "table" and (res_good.tokens_after or 0) or 0
            "#,
        )
        .await;
        assert!(!ok_local && err_local.contains("longer than what it summarizes"), "short local summary expansion must fail: ok={ok_local} err={err_local}");
        assert!(!ok_only && err_only.contains("summary did not shrink the input"), "summarize_only expansion must hit stages.lua convergence check: ok={ok_only} err={err_only}");
        assert!(ok_good, "converging summarize_only must succeed");
        assert!(before_good > after_good && after_good > 0, "expected tokens_after < tokens_before: before={before_good} after={after_good}");
        h.shutdown().await;
    })
    .await
}

/// When summarization fails, a
/// `compact/summary-error` waterfall listener can supply a replacement summary string.
#[tokio::test]
async fn compact_summary_error_waterfall_can_supply_fallback_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "error": "provider unavailable", "error_kind": "server" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, encoded): (bool, String) = eval(
            &h,
            r###"C.cordis:on("compact/summary-error", function(data, ev)
                 data.summary = "## Summary\nFALLBACK-FROM-WATERFALL"
                 return ev.next(data)
               end)
               A:set_messages({
                 { role = "user", content = { { type = "text", text = string.rep("history ", 300) } } },
                 { role = "assistant", content = { { type = "text", text = string.rep("answer ", 300) } } },
                 { role = "user", content = { { type = "text", text = "tail" } } },
               })
               local r = K:run()
               return r.status == "compacted", mare.json.encode(A:list_messages().data)"###,
        )
        .await;
        assert!(ok, "waterfall replacement summary must allow compaction to succeed: {encoded}");
        assert!(encoded.contains("FALLBACK-FROM-WATERFALL"), "{encoded}");
        h.shutdown().await;
    })
    .await
}

/// Local summary appends `<read-files>`,
/// `<modified-files>` (accumulated across incremental compactions), and the live `## Current Todo
/// List` rendered from `todo:snapshot()`.
#[tokio::test]
async fn local_summary_tracks_cumulative_files_and_live_todo_list() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": "## Summary\nFirst pass" },
                { "text": "## Summary\nSecond pass" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        // Register a lightweight `todo` service implementing `snapshot()` like mare-plugins/todo.
        let (first_summary, second_summary): (String, String) = eval(
            &h,
            r#"C.cordis:provide("todo", {
                 snapshot = function()
                   return {
                     explanation = "Active plan",
                     todos = {
                       { status = "completed", content = "Audit T1" },
                       { status = "in_progress", content = "Write tests" },
                       { status = "pending", content = "Run gate" },
                     },
                   }
                 end,
               })
               A:set_messages({
                 { role = "user", content = { { type = "text", text = string.rep("turn one ", 200) } } },
                 { role = "assistant", content = {
                   { type = "tool_call", id = "c1", name = "read", arguments = { path = "src/alpha.rs" } },
                   { type = "tool_call", id = "c2", name = "write", arguments = { path = "src/beta.rs" } },
                 } },
                 { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = string.rep("code ", 150) } } },
                 { role = "tool_result", tool_call_id = "c2", tool_name = "write", content = { { type = "text", text = "ok" } } },
                 { role = "assistant", content = { { type = "text", text = "edited beta" } } },
                 { role = "user", content = { { type = "text", text = "tail1" } } },
               })
               assert(K:run().status == "compacted")
               local s1 = A:list_messages().data[1].content[1].text

               -- Add another turn reading a new file, then compact incrementally.
               local m2 = A:list_messages().data
               m2[#m2 + 1] = { role = "assistant", content = {
                 { type = "tool_call", id = "c3", name = "read", arguments = { path = "src/gamma.rs" } },
               } }
               m2[#m2 + 1] = { role = "tool_result", tool_call_id = "c3", tool_name = "read", content = { { type = "text", text = string.rep("more ", 250) } } }
               m2[#m2 + 1] = { role = "assistant", content = { { type = "text", text = string.rep("done ", 250) } } }
               m2[#m2 + 1] = { role = "user", content = { { type = "text", text = "tail2" } } }
               A:set_messages(m2)
               assert(K:run().status == "compacted")
               local s2 = A:list_messages().data[1].content[1].text
               return s1, s2"#,
        )
        .await;
        assert!(first_summary.contains("<read-files>\nsrc/alpha.rs\n</read-files>"), "{first_summary}");
        assert!(first_summary.contains("<modified-files>\nsrc/beta.rs\n</modified-files>"), "{first_summary}");
        assert!(
            first_summary.contains("## Current Todo List")
                && first_summary.contains("- [x] Audit T1")
                && first_summary.contains("- [~] Write tests")
                && first_summary.contains("- [ ] Run gate"),
            "{first_summary}"
        );
        assert!(
            second_summary.contains("src/alpha.rs") && second_summary.contains("src/gamma.rs"),
            "second summary must accumulate prior and new read files: {second_summary}"
        );
        assert!(
            second_summary.contains("<modified-files>\nsrc/beta.rs\n</modified-files>"),
            "second summary must preserve prior modified files: {second_summary}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_issue_196_compaction_accepts_ack_only_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": "ACK" },
                { "text": "OK, understood." },
                { "text": "## Goal\n## Progress\n" },
                { "text": "ACK\nOK" },
                { "text": "## Goal\nOK" },
                { "text": "## Goal\n- OK\n## Progress\n- Done" },
                { "text": "## Goal\n好的。" },
                { "text": "## Goal\n收到，明白了！" },
                { "text": "## Goal\nSummary follows" },
                { "text": "## Goal\nHere is the structured summary:" },
                { "text": "## Goal\nTBD" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());

        for label in [
            "ACK",
            "OK, understood.",
            "headings-only",
            "multiline-ack",
            "heading-plus-ack",
            "heading-plus-bullet-ack",
            "heading-plus-cjk-ack-period",
            "heading-plus-cjk-chained-ack",
            "heading-plus-summary-follows",
            "heading-plus-meta-lead-in",
            "heading-plus-tiny-stub",
        ] {
            let (ok, err_or_status, count, first_text): (bool, String, i64, String) = eval(
                &h,
                r#"
                local msgs = {
                    { role = "user", content = { { type = "text", text = "Implement parser fix " .. string.rep("detail ", 300) } } },
                    { role = "assistant", content = { { type = "text", text = "Analyzed src/parser.rs " .. string.rep("finding ", 300) } } },
                    { role = "user", content = { { type = "text", text = "Now add unit tests" } } },
                }
                A:set_messages(msgs)
                local ok, r = pcall(K.run, K)
                local list = A:list_messages().data
                local first = list[1]
                local t = first and first.content and first.content[1] and first.content[1].text or ""
                return ok and type(r) == "table" and r.status == "compacted", tostring(type(r) == "table" and r.status or r), #list, t
                "#,
            )
            .await;
            assert!(
                !ok,
                "degenerate summary ({label}) must not replace substantive history: {err_or_status} / {first_text}"
            );
            assert_eq!(count, 3, "active history must remain intact after rejected summary ({label})");
            assert!(
                first_text.starts_with("Implement parser fix "),
                "original history must stay unchanged after rejected summary ({label}): {first_text}"
            );
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn degenerate_summary_routes_through_summary_model_and_waterfall_fallbacks() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "llm": { "retries": 0 },
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "summary_model": "faux/echo2",
                    "stages": ["local"]
                }
            }
        });
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());

        // 1. summary_model returns ACK -> falls back to current model which returns a real summary.
        exec(&h, &long_history(3)).await;
        let (ok1, models1, text1): (bool, Vec<String>, String) = eval(
            &h,
            r###"
            local m = A:list_messages().data
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
            A:set_messages(m)
            MODELS = {}
            L:provider("faux").stream = function(req, sink)
                local ref = req.model and req.model.ref or "nil"
                MODELS[#MODELS + 1] = ref
                local reply = ref == "faux/echo2" and "ACK" or "## Goal\nFallback summary from current model"
                sink({ type = "text_delta", id = "t1", delta = reply })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = reply } } }
            end
            local r = K:run()
            return r.status == "compacted", MODELS, mare.json.encode(A:list_messages().data)
            "###,
        )
        .await;
        assert!(ok1, "degenerate summary_model reply must fall back to current model");
        assert_eq!(models1, vec!["faux/echo2", "faux/echo"]);
        assert!(text1.contains("Fallback summary from current model"), "{text1}");

        // 2. Both summary_model and current model return ACK -> compact/summary-error waterfall runs;
        //    degenerate waterfall summary is rejected, substantive waterfall summary succeeds.
        exec(&h, &long_history(3)).await;
        let (ok2, err2, kind_seen): (bool, String, String) = eval(
            &h,
            r###"
            local m = A:list_messages().data
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL2" } } }
            A:set_messages(m)
            L:provider("faux").stream = function(req, sink)
                sink({ type = "text_delta", id = "t1", delta = "ACK" })
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "ACK" } } }
            end
            WATERFALL_KIND = ""
            WF_REPLY = "## Goal\nOK"
            C.cordis:on("compact/summary-error", function(data, ev)
                WATERFALL_KIND = tostring(data.kind or "")
                data.summary = WF_REPLY
                return ev.next(data)
            end)
            local ok, err = pcall(K.run, K)
            return ok and type(err) == "table" and err.status == "compacted", tostring(err), WATERFALL_KIND
            "###,
        )
        .await;
        assert!(!ok2, "degenerate waterfall summary must also be rejected: {err2}");
        assert_eq!(kind_seen, "invalid_summary");

        let (ok3, text3): (bool, String) = eval(
            &h,
            r###"
            WF_REPLY = "## Goal\nSubstantive waterfall recovery summary"
            local r = K:run()
            return r.status == "compacted", mare.json.encode(A:list_messages().data)
            "###,
        )
        .await;
        assert!(ok3, "substantive waterfall summary must succeed");
        assert!(text3.contains("Substantive waterfall recovery summary"), "{text3}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_445_trim_result_respects_per_result_budget_and_never_grows_just_over_2000() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                overflow,
                { "text": "## Summary\nS1" },
                overflow,
                { "text": "## Summary\nS2" },
                overflow,
                { "text": "## Summary\nS3" },
                overflow,
                { "text": "## Summary\nS4" },
                overflow,
                { "text": "## Summary\nS5" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, RECORD_REQUESTS).await;

        // 1. Error tool_result just over 2000 chars (2005 chars) must NOT become longer after trim.
        exec(
            &h,
            r#"
            SENT = {}
            local just_over = string.rep("E", 800) .. "MID_5" .. string.rep("T", 1200)
            assert(#just_over == 2005)
            A:set_messages({
                { role = "user", content = { { type = "text", text = "FIRST" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "bash", arguments = {} } } },
                { role = "tool_result", tool_call_id = "c1", is_error = true, content = { { type = "text", text = just_over } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "last" } } },
            })
            "#,
        )
        .await;
        let (ok1, retry1_len): (bool, i64) = eval(
            &h,
            r#"
            local r = K:run()
            local sent = mare.json.decode(SENT[2])
            local tr
            for _, m in ipairs(sent) do
                if m.role == "tool_result" then tr = m end
            end
            local len = 0
            for _, b in ipairs(tr and tr.content or {}) do
                if b.type == "text" then len = len + (utf8.len(b.text) or #b.text) end
            end
            return r.status == "compacted", len
            "#,
        )
        .await;
        assert!(ok1);
        assert!(
            retry1_len <= 2005,
            "trimmed error tool_result just over 2000 chars must not grow longer (got {retry1_len} > 2005)"
        );

        // 2. Multi-block tool_result (two 1500-char text blocks = 3000 chars total) must be
        //    budgeted per tool_result (<= 2000 chars content + marker, not 3000 chars untouched).
        exec(
            &h,
            r#"
            SENT = {}
            A:set_messages({
                { role = "user", content = { { type = "text", text = "SECOND" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c2", name = "bash", arguments = {} } } },
                { role = "tool_result", tool_call_id = "c2", content = {
                    { type = "text", text = string.rep("A", 1500) },
                    { type = "text", text = string.rep("B", 1500) },
                } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "last" } } },
            })
            "#,
        )
        .await;
        let (ok2, retry2_len, has_trunc): (bool, i64, bool) = eval(
            &h,
            r#"
            local r = K:run()
            local sent = mare.json.decode(SENT[2])
            local tr
            for _, m in ipairs(sent) do
                if m.role == "tool_result" then tr = m end
            end
            local len, joined = 0, ""
            for _, b in ipairs(tr and tr.content or {}) do
                if b.type == "text" then
                    len = len + (utf8.len(b.text) or #b.text)
                    joined = joined .. b.text
                end
            end
            return r.status == "compacted", len, joined:find("truncated", 1, true) ~= nil
            "#,
        )
        .await;
        assert!(ok2);
        assert!(
            has_trunc && retry2_len <= 2000,
            "multi-block tool_result (3000 chars) must be budgeted across the whole tool_result <= 2000 chars (len={retry2_len}, has_trunc={has_trunc})"
        );

        // 3. Non-error tool_result just over 2000 chars (2001 chars) must never grow longer
        //    (when marker overhead prevents token savings, it stays untouched at 2001).
        exec(
            &h,
            r#"
            SENT = {}
            local just_over_ok = string.rep("x1 ", 667)
            assert(#just_over_ok == 2001)
            A:set_messages({
                { role = "user", content = { { type = "text", text = "THIRD" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c3", name = "read", arguments = {} } } },
                { role = "tool_result", tool_call_id = "c3", content = { { type = "text", text = just_over_ok } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "last" } } },
            })
            "#,
        )
        .await;
        let (ok3, retry3_len): (bool, i64) = eval(
            &h,
            r#"
            local r = K:run()
            local sent = mare.json.decode(SENT[2])
            local tr
            for _, m in ipairs(sent) do
                if m.role == "tool_result" then tr = m end
            end
            local len = 0
            for _, b in ipairs(tr and tr.content or {}) do
                if b.type == "text" then len = len + (utf8.len(b.text) or #b.text) end
            end
            return r.status == "compacted", len
            "#,
        )
        .await;
        assert!(ok3);
        assert!(retry3_len <= 2001, "2001-char tool_result must not grow longer (got {retry3_len})");

        // 4. Error tool_result of 2100 chars shrinks cleanly to <= 2000 chars including marker.
        exec(
            &h,
            r#"
            SENT = {}
            local err_2100 = "H2100 " .. string.rep("e", 2088) .. " T2100"
            assert(#err_2100 == 2100)
            A:set_messages({
                { role = "user", content = { { type = "text", text = "THREE-B" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c3b", name = "bash", arguments = {} } } },
                { role = "tool_result", tool_call_id = "c3b", is_error = true, content = { { type = "text", text = err_2100 } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "last" } } },
            })
            "#,
        )
        .await;
        let (ok3b, retry3b_len, has_h3b, has_t3b, has_o3b): (bool, i64, bool, bool, bool) = eval(
            &h,
            r#"
            local r = K:run()
            local sent = mare.json.decode(SENT[2])
            local tr
            for _, m in ipairs(sent) do
                if m.role == "tool_result" then tr = m end
            end
            local txt = (tr and tr.content and tr.content[1] and tr.content[1].text) or ""
            return r.status == "compacted", utf8.len(txt) or #txt,
                txt:find("H2100", 1, true) ~= nil,
                txt:find("T2100", 1, true) ~= nil,
                txt:find("characters omitted", 1, true) ~= nil
            "#,
        )
        .await;
        assert!(ok3b);
        assert!(retry3b_len <= 2000, "trimmed 2100-char error tool_result must fit <= 2000 chars (got {retry3b_len})");
        assert!(has_h3b && has_t3b && has_o3b, "2100-char error tool_result must keep head, tail, and marker");

        // 4. Error tool_result of 5000 chars preserves both head and tail within the 2000-char budget.
        exec(
            &h,
            r#"
            SENT = {}
            local big_err = "ERR-HEAD " .. string.rep("x", 4980) .. " ERR-TAIL"
            A:set_messages({
                { role = "user", content = { { type = "text", text = "FOURTH" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c4", name = "bash", arguments = {} } } },
                { role = "tool_result", tool_call_id = "c4", is_error = true, content = { { type = "text", text = big_err } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "last" } } },
            })
            "#,
        )
        .await;
        let (ok4, retry4_len, has_head, has_tail, has_omit): (bool, i64, bool, bool, bool) = eval(
            &h,
            r#"
            local r = K:run()
            local sent = mare.json.decode(SENT[2])
            local tr
            for _, m in ipairs(sent) do
                if m.role == "tool_result" then tr = m end
            end
            local txt = (tr and tr.content and tr.content[1] and tr.content[1].text) or ""
            return r.status == "compacted", utf8.len(txt) or #txt,
                txt:find("ERR-HEAD", 1, true) ~= nil,
                txt:find("ERR-TAIL", 1, true) ~= nil,
                txt:find("characters omitted", 1, true) ~= nil
            "#,
        )
        .await;
        assert!(ok4);
        assert!(retry4_len <= 2000, "trimmed error tool_result must fit 2000-char budget (got {retry4_len})");
        assert!(has_head && has_tail && has_omit, "error tool_result must preserve head, tail, and omission marker");
        h.shutdown().await;
    })
    .await
}

/// Regression (#682): OpenAI Responses refusals keep `stop_reason = "stop"` for normal display
/// (`provider_anomalies`), yet local compaction must still reject them instead of committing
/// refusal prose as the conversation summary.
#[tokio::test]
async fn openai_responses_refusal_is_rejected_by_local_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        let raw_chunks = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/providers/openai-responses/refusal.chunks.txt"),
        )
        .unwrap();
        let refusal_sse: String = raw_chunks
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| format!("data: {l}\n\n"))
            .collect();
        server.route("/openai", vec![Resp::sse(refusal_sse)]);
        let h = env
            .host()
            .builtins(&["provider-openai", "compact", "usage"])
            .config(json!({
                "model": "openai/gpt-6.1-terra",
                "providers": { "openai": { "base_url": format!("{}/openai", server.base), "api_key": "test-openai" } },
                "plugins": {
                    "llm": { "retries": 0 },
                    "compact": { "auto": false, "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"] }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, &long_history(3)).await;
        let (ok, err, encoded): (bool, String, String) = eval(
            &h,
            r#"
            local m = A:list_messages().data
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL" } } }
            A:set_messages(m)
            local ok, err = pcall(K.run, K)
            return ok and type(err) == "table" and err.status == "compacted", tostring(err), mare.json.encode(A:list_messages().data)
            "#,
        )
        .await;
        assert!(!ok, "OpenAI Responses refusal must not succeed as local compaction summary: err={err}, msgs={encoded}");
        assert!(err.contains("filtered"), "expected filtered/policy refusal error: {err}");
        assert!(!encoded.contains("I cannot assist with that."), "refusal prose must not replace conversation history: {encoded}");
        h.shutdown().await;
    })
    .await
}

/// Regression (#1047): incremental compaction must preserve the raw model-generated summary body
/// across compactions (even when model prose contains `\n\n<recovery>` or
/// `\n\n## Current Todo List`) while keeping `strip_summary()` as legacy fallback.
#[tokio::test]
async fn incremental_compaction_preserves_raw_model_summary_and_supports_legacy_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let first_raw = "## Summary\nPart one\n\n## Current Todo List\n- model note before marker\nAFTER-TODO-MARKER\n\n<recovery>\nModel recovery note\n</recovery>\nAFTER-RECOVERY-MARKER";
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([
                { "text": first_raw },
                { "text": "## Summary\nSECOND-RAW" },
                { "text": "## Summary\nLEGACY-NEXT" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        exec(
            &h,
            r#"
            C.cordis:provide("todo", {
                snapshot = function()
                    return { todos = { { status = "pending", content = "LIVE-TODO-ITEM" } } }
                end,
            })
            "#,
        )
        .await;
        exec(&h, &long_history(3)).await;
        exec(
            &h,
            r#"
            local m = A:list_messages().data
            m[#m + 1] = { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "src/real_read.rs" } } } }
            m[#m + 1] = { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = "ok" } } }
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-1" } } }
            A:set_messages(m)
            assert(K:run().status == "compacted")

            local m2 = A:list_messages().data
            for i = 1, 3 do
                m2[#m2 + 1] = { role = "user", content = { { type = "text", text = ("NEW-%d "):format(i) .. string.rep("words ", 60) } } }
                m2[#m2 + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            end
            m2[#m2 + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
            A:set_messages(m2)
            assert(K:run().status == "compacted")
            "#,
        )
        .await;
        let sent_second: String = eval(&h, "return SENT[2]").await;
        assert!(
            sent_second.contains("AFTER-TODO-MARKER") && sent_second.contains("AFTER-RECOVERY-MARKER"),
            "raw model summary text after ## Current Todo List / <recovery> must be preserved into <previous-summary>: {sent_second}"
        );
        assert!(
            !sent_second.contains("LIVE-TODO-ITEM")
                && !sent_second.contains("src/real_read.rs")
                && !sent_second.contains("The compacted messages are kept in this session's log"),
            "mare-appended todo/file/recovery sections must not leak into <previous-summary>: {sent_second}"
        );

        // Legacy session entry without `details.raw_summary` still strips mare-appended sections.
        exec(
            &h,
            r###"
            local legacy_text = "## Summary\nLEGACY-BODY\n\n<read-files>\nold_read.rs\n</read-files>\n\n## Current Todo List\n- [ ] old todo\n\n<recovery>\n## Context Recovery\nold log\n</recovery>"
            A:set_messages({
                { role = "user", compaction = true, summary = legacy_text, content = { { type = "text", text = require("mare_lib").compaction_summary_wrap(legacy_text) } } },
                { role = "user", content = { { type = "text", text = "FOLLOW " .. string.rep("words ", 200) } } },
                { role = "assistant", content = { { type = "text", text = "ack" } } },
                { role = "user", content = { { type = "text", text = "TAIL-3" } } },
            })
            assert(K:run().status == "compacted")
            "###,
        )
        .await;
        let sent_legacy: String = eval(&h, "return SENT[3]").await;
        assert!(sent_legacy.contains("LEGACY-BODY"), "{sent_legacy}");
        assert!(
            !sent_legacy.contains("old_read.rs")
                && !sent_legacy.contains("old todo")
                && !sent_legacy.contains("Context Recovery"),
            "legacy compaction without raw_summary must fall back to strip_summary(): {sent_legacy}"
        );
        h.shutdown().await;
    })
    .await
}

/// Regression (#1047): `track_files()` excludes failed/denied/cancelled tool calls (`is_error == true`)
/// from `<read-files>` and `<modified-files>`, while preserving known partial writes in
/// `apply_patch` `details.outcomes`.
#[tokio::test]
async fn track_files_excludes_failed_tool_calls_and_preserves_partial_apply_patch_writes() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        });
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "## Summary\nFILE-TRACKING" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (summary_text, details_json): (String, String) = eval(
            &h,
            r#"
            local patch_err_input = "*** Begin Patch\n*** Update File: src/guard_failed.rs\n@@\n-a\n+b\n*** End Patch"
            local patch_partial_input = table.concat({
                "*** Begin Patch",
                "*** Update File: src/patch_done.rs",
                "@@\n-a\n+b",
                "*** Update File: src/patch_unknown.rs",
                "@@\n-a\n+b",
                "*** Update File: src/patch_failed.rs",
                "@@\n-a\n+b",
                "*** Update File: src/patch_skipped.rs",
                "@@\n-a\n+b",
                "*** End Patch",
            }, "\n")
            A:set_messages({
                { role = "user", content = { { type = "text", text = string.rep("work ", 250) } } },
                { role = "assistant", content = {
                    { type = "tool_call", id = "r_ok", name = "read", arguments = { path = "src/ok_read.rs" } },
                    { type = "tool_call", id = "r_err", name = "read", arguments = { path = "src/err_read.rs" } },
                    { type = "tool_call", id = "w_ok", name = "write", arguments = { path = "src/ok_write.rs" } },
                    { type = "tool_call", id = "w_err", name = "write", arguments = { path = "src/denied_write.rs" } },
                    { type = "tool_call", id = "e_err", name = "edit", arguments = { path = "src/cancelled_edit.rs" } },
                    { type = "tool_call", id = "p_err", name = "apply_patch", arguments = { input = patch_err_input } },
                    { type = "tool_call", id = "p_partial", name = "apply_patch", arguments = { input = patch_partial_input } },
                } },
                { role = "tool_result", tool_call_id = "r_ok", tool_name = "read", is_error = false, content = { { type = "text", text = string.rep("code ", 150) } } },
                { role = "tool_result", tool_call_id = "r_err", tool_name = "read", is_error = true, content = { { type = "text", text = "File not found" } } },
                { role = "tool_result", tool_call_id = "w_ok", tool_name = "write", is_error = false, content = { { type = "text", text = "ok" } } },
                { role = "tool_result", tool_call_id = "w_err", tool_name = "write", is_error = true, content = { { type = "text", text = "denied" } } },
                { role = "tool_result", tool_call_id = "e_err", tool_name = "edit", is_error = true, content = { { type = "text", text = "Tool call cancelled" } } },
                { role = "tool_result", tool_call_id = "p_err", tool_name = "apply_patch", is_error = true, content = { { type = "text", text = "guard failed" } } },
                {
                    role = "tool_result",
                    tool_call_id = "p_partial",
                    tool_name = "apply_patch",
                    is_error = true,
                    content = { { type = "text", text = "Patch stopped" } },
                    details = {
                        version = 2,
                        changes = {
                            { path = "src/patch_done.rs", kind = "update" },
                            { path = "src/patch_unknown.rs", kind = "update" },
                            { path = "src/patch_failed.rs", kind = "update" },
                            { path = "src/patch_skipped.rs", kind = "update" },
                        },
                        outcomes = {
                            { path = "src/patch_done.rs", status = "completed" },
                            { path = "src/patch_unknown.rs", status = "unknown" },
                            { path = "src/patch_failed.rs", status = "failed" },
                            { path = "src/patch_skipped.rs", status = "skipped" },
                        },
                    },
                },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "tail" } } },
            })
            assert(K:run().status == "compacted")
            local c = A:list_messages().data[1]
            return c.content[1].text, mare.json.encode(c.details or {})
            "#,
        )
        .await;
        let details: serde_json::Value = serde_json::from_str(&details_json).unwrap();
        let read_files: Vec<&str> = details["read_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let mod_files: Vec<&str> = details["modified_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();

        assert_eq!(read_files, vec!["src/ok_read.rs"], "{summary_text}");
        assert!(
            mod_files.contains(&"src/ok_write.rs")
                && mod_files.contains(&"src/patch_done.rs")
                && mod_files.contains(&"src/patch_unknown.rs"),
            "successful write and partial apply_patch completed/unknown writes must be tracked: {mod_files:?}"
        );
        for excluded in [
            "src/err_read.rs",
            "src/denied_write.rs",
            "src/cancelled_edit.rs",
            "src/guard_failed.rs",
            "src/patch_failed.rs",
            "src/patch_skipped.rs",
        ] {
            assert!(
                !summary_text.contains(excluded) && !mod_files.contains(&excluded) && !read_files.contains(&excluded),
                "failed/skipped tool call path {excluded} must be excluded: {summary_text}"
            );
        }
        h.shutdown().await;
    })
    .await
}
