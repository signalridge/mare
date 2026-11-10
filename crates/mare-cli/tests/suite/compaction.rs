//! Compaction (SPEC §5.5.1; pi incremental summary, dsh prune-then-remeasure and threshold,
//! Codex compact / compact_remote / history protocol units, Kimi overflow limit): staged,
//! re-measured after each stage, a summary replaces only when it succeeded, originals stay in the
//! log, dropped messages are recorded and said.

use crate::common::*;
use serde_json::json;

/// Record every summary request (llm:complete) as JSON in the global SENT (a list).
const RECORD_REQUESTS: &str = r#"local orig = L.complete
    SENT = {}
    L.complete = function(self, c, req) SENT[#SENT + 1] = mare.json.encode(req.messages) return orig(self, c, req) end"#;

/// What every request carries besides the messages (system prompt + tool declarations): the
/// compaction estimate counts it (Codex history.rs), so token thresholds in tests sit above it.
async fn overhead(env: &TestEnv) -> i64 {
    let h = env.host().faux(json!([])).no_session().build().await;
    global(&h, "K", h.service_table("compact").unwrap());
    let o: i64 = eval(&h, "return K:measure()").await;
    h.shutdown().await;
    o
}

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
async fn the_most_recent_user_message_is_kept_and_truncated_to_the_budget() {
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
            r#"BIG = "BIG-START " .. string.rep("requirement ", 15000) .. "BIG-END"
               local msgs = { { role = "user", content = { { type = "text", text = BIG } } } }
               for i = 1, 6 do
                   msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "step " .. i } } }
               end
               A:set_messages(nil, msgs)"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, kept, tokens): (bool, String, i64) = eval(
            &h,
            r#"local ok = K:run(nil)
               for _, m in ipairs(A:messages(nil)) do
                   if m.role == "user" and not m.compaction then
                       local t = m.content[1].text
                       return ok == true, t, mare.text.tokens(t)
                   end
               end
               return ok == true, "", 0"#,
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

/// A provider's "too many images" (error kind image_limit, SPEC §5.5.1) goes through the image
/// offload stage — the older images first — and the request is sent again.
#[tokio::test]
async fn an_image_limit_error_offloads_images_and_sends_again() {
    local(async {
        let env = TestEnv::new().await;
        let refused = json!({ "error": "Too many images in request", "kind": "image_limit" });
        let h = env.host().faux(json!([refused, { "text": "seen them" }])).no_session().build().await;
        expose(&h);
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
        let res = h.prompt("and now?", json!({})).await.unwrap();
        assert_eq!(res["text"], "seen them", "{res}");
        let (inline, refs, errors): (i64, i64, i64) = eval(
            &h,
            r#"local inline, refs, errors = 0, 0, 0
               for _, m in ipairs(A:messages(nil)) do
                   if m.stop_reason == "error" then errors = errors + 1 end
                   for _, b in ipairs(m.content) do
                       if b.type == "image" then inline = inline + 1 end
                       if b.type == "text" and b.text:find("[Attachment:", 1, true) then refs = refs + 1 end
                   end
               end
               return inline, refs, errors"#,
        )
        .await;
        assert_eq!((inline, refs), (2, 2), "the older two images were offloaded, the latest two kept");
        assert_eq!(errors, 0, "the refused reply is not kept");
        h.shutdown().await;
    })
    .await
}

/// Mid-turn compaction follows Codex (SPEC §5.5.1 part three): the whole turn goes into the
/// summary, which is the last message; the turn's prompt is kept verbatim before it. The
/// summary request reports its usage as `compact`, the conversation's as `agent`.
#[tokio::test]
async fn mid_turn_compaction_puts_the_summary_last() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "text": "## Summary\nMID-TURN" },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"PURPOSES, ORDER = {}, nil
               C:on("llm/usage", function(ev) PURPOSES[#PURPOSES + 1] = ev.purpose end)
               -- compact right before the request that follows the tool results (an overflow
               -- there runs the same staged compaction)
               C:on("context/transform", function(msgs)
                   if msgs[#msgs].role ~= "tool_result" or DONE then return msgs end
                   DONE = true
                   assert(K:run(nil, nil, { reason = "overflow" }))
                   local roles = {}
                   for _, m in ipairs(A:messages(nil)) do
                       roles[#roles + 1] = m.compaction and "summary" or m.role
                   end
                   ORDER = table.concat(roles, ",")
                   return table.copy(A:messages(nil))
               end, { priority = -10 })"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        let (order, purposes): (String, String) = eval(&h, "return ORDER, table.concat(PURPOSES, ',')").await;
        assert_eq!(order, "user,summary", "the turn's prompt kept before the summary, nothing after it");
        assert_eq!(purposes, "agent,compact,agent");
        let kept: String = eval(&h, "return A:messages(nil)[1].content[1].text").await;
        assert_eq!(kept, "go");
        h.shutdown().await;
        // the persisted compaction rebuilds the same context
        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        let roles: String = eval(
            &h,
            r#"local roles = {}
               for _, m in ipairs(A:messages(nil)) do roles[#roles + 1] = m.compaction and "summary" or m.role end
               return table.concat(roles, ",")"#,
        )
        .await;
        assert_eq!(roles, "user,summary,assistant");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn older_images_are_offloaded_to_files_not_dropped() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["offload"] } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        assert!(!eval::<bool>(&h, "return package.loaded['compact.projection'] ~= nil").await);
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
            r#"local ok = K:run(nil, nil, { reason = "auto" })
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
        assert!(eval::<bool>(&h, "return package.loaded['compact.projection'] ~= nil").await);
        h.kernel.reload(Some("compact")).await.unwrap();
        assert!(!eval::<bool>(&h, "return package.loaded['compact.projection'] ~= nil").await);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn offloaded_images_from_reused_positions_keep_their_own_contents() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["offload"], "offload_keep_images": 0 } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (first_path, second_path, first, second): (String, String, String, String) = eval(
            &h,
            r#"local function offload(bytes)
                 A:set_messages(nil, {{ role = "user", content = {
                   { type = "image", mime = "image/png", data = mare.crypto.base64_encode(bytes) }
                 } }})
                 K:run(nil, nil, { reason = "auto" })
                 return A:messages(nil)[1].content[1].text:match("%[Attachment: (.-) %(read%-only")
               end
               local a = offload("FIRST-IMAGE")
               local b = offload("SECOND-IMAGE")
               return a, b, mare.fs.read(a), mare.fs.read(b)"#,
        )
        .await;
        assert_ne!(first_path, second_path, "different contents must not share an attachment path");
        assert_eq!(first, "FIRST-IMAGE");
        assert_eq!(second, "SECOND-IMAGE");
        h.shutdown().await;
    })
    .await
}

/// A failed image write or projection record must not let the summary discard the image.
#[tokio::test]
async fn image_offload_failures_stop_before_summary_and_leave_context_intact() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["local"], "keep_recent_tokens": 1 } } });
        let h = env.host().faux(json!([{ "text": "must not be requested" }])).config(cfg).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        let (first, second, requests, intact): (String, String, i64, bool) = eval(
            &h,
            r#"local function history(data)
                 A:set_messages(nil, {
                   { role = "user", content = {{ type = "text", text = "look" }, { type = "image", mime = "image/png", data = data }} },
                   { role = "assistant", content = {{ type = "text", text = "seen" }} },
                   { role = "user", content = {{ type = "text", text = "latest" }} },
                 })
               end
               history("")
               local before = mare.json.encode(A:messages(nil))
               local _, first = K:run(nil)
               local intact1 = before == mare.json.encode(A:messages(nil))
               history(mare.crypto.base64_encode("PNG"))
               before = mare.json.encode(A:messages(nil))
               S.append_prune = function() return nil, "disk full" end
               local _, second = K:run(nil)
               return tostring(first), tostring(second), #SENT, intact1 and before == mare.json.encode(A:messages(nil))"#,
        )
        .await;
        assert!(first.contains("failed to offload"), "{first}");
        assert!(second.contains("disk full"), "{second}");
        assert_eq!(requests, 0);
        assert!(intact);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn remote_compaction_offloads_input_images_before_sending() {
    local(async {
        // a provider with a compaction endpoint: every input image becomes a durable attachment
        // reference before the request goes out
        let (called, sent, live) = remote_with_image(true).await;
        assert!(called, "the remote request was sent");
        assert!(sent.contains("[Attachment:") && !sent.contains(r#""type":"image""#), "{sent}");
        assert!(live.contains("[Attachment:"), "the completed offload remains after remote fails: {live}");
    })
    .await
}

/// A provider without remote compaction (Anthropic, Google, compat, faux): the remote stage
/// stops before preparing anything — the images stay inline, nothing is sent.
#[tokio::test]
async fn remote_compaction_keeps_images_inline_when_the_provider_has_none() {
    local(async {
        let (called, _, live) = remote_with_image(false).await;
        assert!(!called, "no remote request for an unsupported provider");
        assert!(live.contains(r#""type":"image""#) && !live.contains("[Attachment:"), "{live}");
    })
    .await
}

/// One image turn, compacted with only the remote stage; `supported` stands in for the
/// provider's compaction endpoint. → (compact_remote called, its messages, the context after)
async fn remote_with_image(supported: bool) -> (bool, String, String) {
    let env = TestEnv::new().await;
    let cfg = json!({ "plugins": { "compact": { "stages": ["remote"] } } });
    let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
    expose(&h);
    global(&h, "K", h.service_table("compact").unwrap());
    global(&h, "L", h.service_table("llm").unwrap());
    global(&h, "SUPPORTED", supported);
    let out: (bool, String, String) = eval(
        &h,
        r#"A:set_messages(nil, {
             { role = "user", content = {{ type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG") }} },
             { role = "assistant", content = {{ type = "text", text = "seen" }} },
           })
           if SUPPORTED then
             L.supports_remote_compact = function() return true end
           end
           local called, sent = false, nil
           L.compact_remote = function(_, _, req)
             called, sent = true, mare.json.encode(req.messages)
             return nil, "server down", "server"
           end
           K:run(nil)
           return called, tostring(sent), mare.json.encode(A:messages(nil))"#,
    )
    .await;
    h.shutdown().await;
    out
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
            { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "STALE-INSTRUCTIONS" }] },
            { "type": "reasoning", "encrypted_content": "STALE-REASONING" },
            { "type": "function_call", "call_id": "c9", "name": "ls", "arguments": "{}" },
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
        // Codex should_keep_compacted_history_item: developer, reasoning and tool items are dropped
        for stale in ["STALE-INSTRUCTIONS", "STALE-REASONING", "\"c9\""] {
            assert!(!req.body.contains(stale), "{stale} must be filtered out: {}", req.body);
        }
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

#[tokio::test]
async fn the_local_summary_merges_the_previous_summary_with_newer_messages() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let script = json!([{ "text": "## Summary\nFIRST-SUMMARY" }, { "text": "## Summary\nSECOND-SUMMARY" }]);
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        // a trailing user message: the cut lands on it (no split turn, one request per run)
        exec(&h, r#"local m = A:messages(nil) m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-1" } } } A:set_messages(nil, m)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        assert!(eval::<bool>(&h, "return K:run(nil) == true").await);
        // newer messages after the first summary, then a second compaction
        exec(
            &h,
            r#"local m = A:messages(nil)
               for i = 1, 3 do
                   m[#m + 1] = { role = "user", content = { { type = "text", text = ("NEW-%d "):format(i) .. string.rep("words ", 50) } } }
                   m[#m + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
               end
               m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
               A:set_messages(nil, m)"#,
        )
        .await;
        assert!(eval::<bool>(&h, "return K:run(nil) == true").await);
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 2, "one request per compaction");
        let second = &sent[1];
        assert!(second.contains("<previous-summary>") && second.contains("FIRST-SUMMARY"), "{second}");
        assert!(second.contains("NEW-1 "), "the newer messages are merged in");
        assert!(!second.contains("OLD-1 "), "what the previous summary covers is not resent: {second}");
        let text: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert!(text.contains("SECOND-SUMMARY"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// History: an earlier summary, then a tool call with a big result, then more turns.
const TOOL_HISTORY: &str = r#"A:set_messages(nil, {
    { role = "user", compaction = true, summary = "PREV-SUMMARY", content = { { type = "text", text = "<summary>PREV-SUMMARY</summary>" } } },
    { role = "user", content = { { type = "text", text = "list files" } } },
    { role = "assistant", content = { { type = "tool_call", id = "c1", name = "ls", arguments = { path = "OLD-ARGS" } } } },
    { role = "tool_result", tool_call_id = "c1", tool_name = "ls", content = { { type = "text", text = "OLD-RESULT" } } },
    { role = "assistant", content = { { type = "text", text = "listed" } } },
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
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, TOOL_HISTORY).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, text): (bool, String) =
            eval(&h, "local ok = K:run(nil); return ok == true, mare.json.encode(A:messages(nil))").await;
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
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, TOOL_HISTORY).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let _ = eval::<bool>(&h, "return K:run(nil) == true").await;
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
        let h = env.host().faux(json!([{ "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"A:set_messages(nil, {
                { role = "user", content = { { type = "text", text = "huge paste " .. string.rep("x", 420000) } } },
                { role = "assistant", content = { { type = "text", text = "ok" } } },
                { role = "user", content = { { type = "text", text = "next" } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
            })"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, err, n): (bool, String, i64) =
            eval(&h, "local ok, err = K:run(nil); return ok == true, tostring(err), #A:messages(nil)").await;
        assert!(!ok);
        assert!(err.contains("tokens") && err.contains("window allows") && err.contains("nothing replaced"), "{err}");
        assert_eq!(n, 4, "history untouched");
        h.shutdown().await;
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

/// One estimator (pi compaction.ts:276-288, Codex truncate.rs:71-74): an image is a constant, not
/// its base64; text is bytes / 4 (CJK isn't undercounted); /context's total equals measure().
#[tokio::test]
async fn the_estimate_counts_images_as_a_constant_cjk_by_bytes_and_matches_the_context_breakdown() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let (empty, with_image, cjk, total, measured): (i64, i64, i64, i64, i64) = eval(
            &h,
            r#"local empty = K:measure()
               A:set_messages(nil, { { role = "user", content = {
                   { type = "text", text = "screenshot" },
                   { type = "image", mime = "image/png", data = string.rep("A", 2000000) } } } })
               local with_image = K:measure()
               local b = K:measure(nil, { by_source = true })
               return empty, with_image, mare.text.tokens(string.rep("中", 400)), b.total, K:measure()"#,
        )
        .await;
        let image = with_image - empty;
        assert!((1200..1300).contains(&image), "a 2 MB screenshot is ~1.2k tokens, not 500k: {image}");
        assert_eq!(cjk, 300, "400 CJK characters = 1200 bytes / 4");
        assert_eq!(total, measured, "/context and the compaction trigger agree");
        assert!(empty > 500, "the system prompt and tool declarations count even with no messages: {empty}");
        h.shutdown().await;
    })
    .await
}

/// Pruning shrinks text blocks one by one and keeps images (dsh tool-result-pruner.spec.ts:147-170);
/// a result whose images were offloaded is still prunable (dsh :81).
#[tokio::test]
async fn pruning_keeps_images_and_still_prunes_results_whose_images_were_offloaded() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "stages": ["prune"], "prune_tool_result_chars": 2000,
            "prune_head_chars": 500, "prune_tail_chars": 100, "prune_protect_tokens": 10, "prune_min_saving_tokens": 10 } } });
        let h = env.host().faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"local big = "HEAD-ü " .. string.rep("ünïcödé ", 2000) .. " TAIL"
               A:set_messages(nil, {
                 { role = "user", content = { { type = "text", text = "go" } } },
                 { role = "assistant", content = { { type = "tool_call", id = "a", name = "x", arguments = {} },
                                                   { type = "tool_call", id = "b", name = "x", arguments = {} } } },
                 { role = "tool_result", tool_call_id = "a", content = { { type = "text", text = big },
                     { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG") },
                     { type = "text", text = "short note" } } },
                 { role = "tool_result", tool_call_id = "b", pruned = true, content = { { type = "text", text = big },
                     { type = "text", text = "[Attachment: /tmp/x.png (read-only image offloaded to save context; re-read the file to view it)]" } } },
                 { role = "assistant", content = { { type = "text", text = "done" } } },
                 { role = "user", content = { { type = "text", text = "next" } } },
               })"#,
        )
        .await;
        global(&h, "K", h.service_table("compact").unwrap());
        let (ok, a, b): (bool, String, String) = eval(
            &h,
            r#"local ok = K:run(nil, nil, { reason = "auto" })
               local m = A:messages(nil)
               return ok ~= nil, mare.json.encode(m[3].content), mare.json.encode(m[4].content)"#,
        )
        .await;
        let _ = ok;
        assert!(a.contains(r#""type":"image""#) && a.contains("short note"), "other blocks stay: {a}");
        assert!(a.contains("tool result middle pruned") && a.contains("HEAD-ü") && a.contains("TAIL"), "{a}");
        assert!(b.contains("tool result middle pruned") && b.contains("[Attachment:"), "offloaded, then pruned: {b}");
        // a second prune leaves already pruned text alone
        let again: String = eval(&h, r#"K:run(nil, nil, { reason = "auto" }) return mare.json.encode(A:messages(nil)[3].content)"#).await;
        assert_eq!(again.matches("tool result middle pruned").count(), 1, "{again}");
        h.shutdown().await;
    })
    .await
}

/// /compact twice with nothing new: no model call and the kept user messages stay (pi
/// compaction.ts:901); a later compaction lets earlier kept messages compete again (Codex
/// compact.rs:526-545); the previous summary is sent once, without mare's footer and lists.
#[tokio::test]
async fn compacting_again_reuses_the_kept_messages_and_sends_the_previous_summary_once() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } });
        let script = json!([{ "text": "## Summary\nFIRST-SUMMARY" }, { "text": "## Summary\nSECOND-SUMMARY" }]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        exec(&h, &long_history(3)).await;
        exec(&h, r#"local m = A:messages(nil) m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-1" } } } A:set_messages(nil, m)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let kept = r#"local out = {} for _, m in ipairs(A:messages(nil)) do if m.preserved then out[#out + 1] = m.content[1].text:sub(1, 6) end end return table.concat(out, ",")"#;
        assert!(eval::<bool>(&h, "return K:run(nil) == true").await);
        let first_kept: String = eval(&h, kept).await;
        assert_eq!(first_kept, "OLD-1 ,OLD-2 ,OLD-3 ", "recent user messages are kept verbatim");
        let (again, err): (bool, String) = eval(&h, "local ok, e = K:run(nil) return ok == true, tostring(e)").await;
        assert!(!again && err.contains("nothing to compact"), "{err}");
        assert_eq!(eval::<i64>(&h, "return #SENT").await, 1, "no model call for nothing new");
        assert_eq!(eval::<String>(&h, kept).await, first_kept, "the kept messages survive");
        exec(&h, r#"local m = A:messages(nil)
            m[#m + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            m[#m + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
            A:set_messages(nil, m)"#).await;
        assert!(eval::<bool>(&h, "return K:run(nil) == true").await);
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

/// /compact <focus> reaches the split-turn summary too (pi compaction.ts:1079)...
#[tokio::test]
async fn a_compact_focus_reaches_the_turn_prefix_summary() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let h = env
            .host()
            .faux(json!([{ "text": "## Summary\nS" }, { "text": "## Turn\nT" }]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(&h, &long_history(2)).await;
        exec(
            &h,
            r#"local m = A:messages(nil)
            m[#m + 1] = { role = "user", content = { { type = "text", text = "do the work" } } }
            for i = 1, 3 do m[#m + 1] = { role = "assistant", content = { { type = "text", text = "step " .. i } } } end
            A:set_messages(nil, m)"#,
        )
        .await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, RECORD_REQUESTS).await;
        global(&h, "K", h.service_table("compact").unwrap());
        assert!(eval::<bool>(&h, r#"return K:run(nil, "FOCUS-ON-TESTS") == true"#).await);
        let sent: Vec<String> = eval(&h, "return SENT").await;
        assert_eq!(sent.len(), 2, "history summary + turn prefix");
        for s in &sent {
            assert!(s.contains("Additional focus: FOCUS-ON-TESTS"), "{s}");
        }
        h.shutdown().await;
    })
    .await
}

/// ... and skips the provider-side stage, which takes no instructions.
#[tokio::test]
async fn a_compact_focus_skips_remote_compaction() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai/responses/compact", vec![Resp::status(200, r#"{"output":[]}"#)]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        assert!(eval::<bool>(&h, r#"return K:run(nil, "FOCUS") == true"#).await);
        assert_eq!(server.count("/openai/responses/compact"), 0, "remote never sees a focus it would ignore");
        h.shutdown().await;
    })
    .await
}

/// A summary request that doesn't fit first cuts tool results to 2000 characters in the request
/// copy (pi utils.ts:95, :150), and only then drops the oldest units.
#[tokio::test]
async fn an_overlong_summary_request_trims_tool_results_before_dropping_anything() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env.host().faux(json!([overflow, { "text": "## Summary\nS" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, r#"A:set_messages(nil, {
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
            eval(&h, "local ok = K:run(nil) return ok == true, mare.json.encode(A:messages(nil))").await;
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
            { "text": "## Summary\nslow summary that gets cancelled", "delay_ms": 50 },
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
