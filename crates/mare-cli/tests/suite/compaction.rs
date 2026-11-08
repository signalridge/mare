//! Compaction (SPEC §5.5.1; pi agent-session-compaction, dsh prune-then-remeasure, oh-my-pi
//! windowed folding, Codex compact / compact_remote, Kimi overflow limit): staged, re-measured
//! after each stage, nothing replaced that wasn't covered, originals stay in the log.

use crate::common::*;
use serde_json::json;

/// Record every summary request (llm:complete) as JSON in the global SENT (a list).
const RECORD_REQUESTS: &str = r#"local orig = L.complete
    SENT = {}
    L.complete = function(self, c, req) SENT[#SENT + 1] = mare.json.encode(req.messages) return orig(self, c, req) end"#;

/// A long synthetic history: `n` user/assistant pairs of ~200 words each, tagged OLD-<i>.
fn long_history(n: usize) -> String {
    format!(
        r#"local msgs = {{}}
        for i = 1, {n} do
            msgs[#msgs + 1] = {{ role = "user", content = {{ {{ type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) }} }} }}
            msgs[#msgs + 1] = {{ role = "assistant", content = {{ {{ type = "text", text = "ack" }} }} }}
        end
        A:set_messages(nil, msgs)"#
    )
}

#[tokio::test]
async fn auto_compaction_summarizes_and_resume_sees_the_same_context() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "threshold_tokens": 300, "keep_recent_tokens": 1 } } });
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
        let cfg = json!({ "plugins": { "compact": {
            "threshold_tokens": 14_000, "keep_recent_tokens": 5000, "prune_tool_result_chars": 2000,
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
async fn windowed_folding_covers_the_whole_range() {
    local(async {
        let env = TestEnv::new().await;
        // summary windows hold ~8k tokens: window 100k − reserve − output 4096 − overhead 1000
        let cfg = json!({ "plugins": { "compact": {
            "reserve_tokens": 100_000 - 4096 - 1000 - 8000, "summary_overhead_tokens": 1000,
            "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let summaries: Vec<_> = (1..=12).map(|i| json!({ "text": format!("## Summary\nWINDOW-{i}") })).collect();
        let h = env.host().faux(json!(summaries)).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(60)).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let ok: bool = eval(&h, "return K:run(nil) == true").await;
        assert!(ok, "compaction ran");
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert!(sent.len() >= 3, "the range needed several windows: {}", sent.len());
        let all = sent.join("\n");
        for i in 1..=59 {
            assert!(all.contains(&format!("OLD-{i} ")), "OLD-{i} was not read by any window");
        }
        assert!(!all.contains("earlier messages omitted"), "nothing is dropped to fit");
        // each window carries only its own slice plus the running summary
        assert!(sent[1].contains("<previous-summary>"), "later windows fold into the running summary");
        let text: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert!(text.contains("WINDOW-"), "{text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn incomplete_coverage_replaces_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": {
            "reserve_tokens": 100_000 - 4096 - 1000 - 8000, "summary_overhead_tokens": 1000,
            "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        // the second window fails (not an overflow): the range can't be covered
        let script = json!([
            { "text": "## Summary\nPARTIAL" },
            { "error": "upstream broke", "retryable": false },
            { "error": "upstream broke", "retryable": false }
        ]);
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(60)).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, before_after_same, text): (bool, bool, String) = eval(
            &h,
            r#"local before = A:messages(nil)
               local ok = K:run(nil)
               local now = A:messages(nil)
               return ok == true, mare.json.encode(now) == mare.json.encode(before), mare.json.encode(now)"#,
        )
        .await;
        assert!(!ok, "a partial summary is a failure");
        assert!(before_after_same, "the history is left as it was");
        assert!(!text.contains("PARTIAL"), "the partial summary never replaces anything");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unsplittable_content_blocks_replacement_unless_lossy_is_allowed() {
    local(async {
        let lossy_history = r#"A:set_messages(nil, {
            { role = "user", content = { { type = "text", text = "here is a blob" }, { type = "file", data = "AAAA", mime = "application/octet-stream" } } },
            { role = "assistant", content = { { type = "text", text = "got it" } } },
            { role = "user", content = { { type = "text", text = "next" } } },
            { role = "assistant", content = { { type = "text", text = "ok" } } },
        })"#;
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let h = env.host().faux(json!([{ "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, lossy_history).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, n): (bool, String, i64) =
            eval(&h, "local ok, err = K:run(nil); return ok == true, tostring(err), #A:messages(nil)").await;
        assert!(!ok, "binary content can't be summarized: not replaced by default");
        assert!(err.contains("can't be represented"), "{err}");
        assert_eq!(n, 4, "history untouched");
        h.shutdown().await;

        let h = env
            .host()
            .faux(json!([{ "text": "## Summary\nS" }, { "text": "## Summary\nS2" }]))
            .config(json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "allow_lossy": true } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(&h, lossy_history).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, text): (bool, String) =
            eval(&h, "local ok = K:run(nil); return ok == true, mare.json.encode(A:messages(nil))").await;
        assert!(ok, "allow_lossy replaces");
        assert!(text.contains("lossy"), "the summary says it is lossy: {text}");
        h.shutdown().await;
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
        let (stale, version): (i64, i64) = eval(&h, "return K:measure(), K:context_version()").await;
        assert!(stale >= 90000, "usage of the current context counts: {stale}");
        let (ok, fresh, v2): (bool, i64, i64) =
            eval(&h, "local ok = K:run(nil); return ok == true, K:measure(), K:context_version()").await;
        assert!(ok);
        assert!(v2 > version, "compaction starts a new context version");
        assert!(fresh < 90000, "the old high-water mark no longer applies: {fresh}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_most_recent_user_message_is_never_truncated() {
    local(async {
        let env = TestEnv::new().await;
        // one long turn: a huge request (over the 20k user budget), then work; the cut lands
        // inside the turn, so the request itself is in the summarized range
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let h = env
            .host()
            .faux(json!([{ "text": "## Summary\nS" }, { "text": "## Turn\nT" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"BIG = "BIG-START " .. string.rep("requirement ", 30000) .. "BIG-END"
               local msgs = { { role = "user", content = { { type = "text", text = BIG } } } }
               for i = 1, 6 do
                   msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "step " .. i } } }
               end
               A:set_messages(nil, msgs)"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, intact): (bool, bool) = eval(
            &h,
            r#"local ok = K:run(nil)
               local found = false
               for _, m in ipairs(A:messages(nil)) do
                   if m.role == "user" and not m.compaction and m.content[1].text == BIG then found = true end
               end
               return ok == true, found"#,
        )
        .await;
        assert!(ok);
        assert!(intact, "the newest user message is kept verbatim, whole");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn older_images_are_offloaded_to_files_not_dropped() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        // four images (base64 of "PNG-<n>"); the two most recent stay inline
        exec(
            &h,
            r#"local msgs = {}
               for i = 1, 4 do
                   msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "look " .. i },
                       { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG-" .. i) } } }
                   msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "seen" } } }
               end
               A:set_messages(nil, msgs)"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, inline, refs): (bool, i64, Vec<String>) = eval(
            &h,
            r#"local ok = K:run(nil, nil, { only = "offload" })
               local inline, refs = 0, {}
               for _, m in ipairs(A:messages(nil)) do
                   for _, b in ipairs(m.content) do
                       if b.type == "image" then inline = inline + 1 end
                       if b.type == "text" then
                           local p = b.text:match("%[Attachment: (.-) %(read%-only")
                           if p then refs[#refs + 1] = p end
                       end
                   end
               end
               return ok == true, inline, refs"#,
        )
        .await;
        assert!(ok);
        assert_eq!(inline, 2, "the two most recent images stay");
        assert_eq!(refs.len(), 2, "the older two became file references");
        let mut contents: Vec<String> = refs.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
        contents.sort();
        assert_eq!(contents, ["PNG-1", "PNG-2"], "the files hold the original image bytes");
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

fn compact_history() -> &'static str {
    r#"A:set_messages(nil, {
        { role = "user", content = { { type = "text", text = "first question" } } },
        { role = "assistant", content = { { type = "text", text = "first answer" } } },
        { role = "user", content = { { type = "text", text = "second question" } } },
        { role = "assistant", content = { { type = "text", text = "second answer" } } },
    })"#
}

const TEXT_SSE: &str = "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"## Summary\\nLOCAL-FALLBACK\"}]}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n";

async fn openai_host(env: &mut TestEnv, server: &MockServer) -> std::sync::Arc<mare_host::Host> {
    env.set_var("OPENAI_API_KEY", "test-openai");
    let h = env
        .host()
        .config(json!({ "model": "openai/gpt-6.1-terra", "plugins": {
            "provider-openai": { "base_url": format!("{}/openai", server.base) },
            "llm": { "retry_base_ms": 1, "retries": 0 },
            "compact": { "keep_recent_tokens": 1 } } }))
        .no_session()
        .build()
        .await;
    expose(&h);
    exec(&h, compact_history()).await;
    global(&h, "K", h.service_table("compact").unwrap());
    h
}

#[tokio::test]
async fn remote_compaction_is_used_when_the_provider_has_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let items = json!({ "output": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "second question" }] },
            { "type": "compaction", "encrypted_content": "ENC-COMPACTED" }
        ] });
        server.route("/openai/responses/compact", vec![Resp::status(200, items.to_string())]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        let (ok, method): (bool, String) =
            eval(&h, "local ok = K:run(nil); return ok == true, tostring(A:messages(nil)[1].method)").await;
        assert!(ok);
        assert_eq!(method, "remote");
        assert_eq!(server.count("/openai/responses/compact"), 1);
        // the next request replays the server's compacted history
        h.prompt("third", json!({})).await.unwrap();
        let req = server.requests().into_iter().rev().find(|r| r.path == "/openai/responses").expect("a request");
        assert!(req.body.contains("ENC-COMPACTED"), "{}", req.body);
        assert!(!req.body.contains("first answer"), "compacted turns are not resent");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn local_summary_is_the_fallback_when_remote_compaction_fails() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai/responses/compact", vec![Resp::status(500, r#"{"error":{"message":"boom"}}"#)]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        let (ok, method, text): (bool, String, String) = eval(
            &h,
            "local ok = K:run(nil); local m = A:messages(nil); return ok == true, tostring(m[1].method), mare.json.encode(m)",
        )
        .await;
        assert!(ok, "the local summary took over");
        assert_eq!(server.count("/openai/responses/compact"), 1, "remote was tried first");
        assert!(text.contains("LOCAL-FALLBACK"), "{text}");
        assert_ne!(method, "remote");
        h.shutdown().await;
    })
    .await
}
