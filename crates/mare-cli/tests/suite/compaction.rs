//! Compaction (pi agent-session-compaction, Codex compact / compact_resume_fork): triggers before
//! a request would overflow, the summary leads the next request, `first_kept` is recorded and a
//! resumed session sees the same context.

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn auto_compaction_summarizes_and_resume_sees_the_same_context() {
    local(async {
        let env = TestEnv::new().await;
        // faux: 100k window, 4096 max output → compaction above ~300 estimated tokens
        let cfg =
            json!({ "plugins": { "compact": { "reserve_tokens": 100_000 - 4096 - 300, "keep_recent_tokens": 1 } } });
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
        let (count, path): (i64, String) = eval(&h, "return #A:messages(nil), S:info(nil).path").await;
        h.shutdown().await;

        let entries: Vec<serde_json::Value> =
            std::fs::read_to_string(&path).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let c = entries.iter().find(|e| e["type"] == "compaction").expect("compaction entry");
        assert!(c["first_kept"].is_string() && c["summary"].as_str().unwrap().contains("SUMMARY-MARKER"), "{c}");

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
            .config(json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } }))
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
async fn pruning_old_tool_output_avoids_a_summary_when_it_frees_enough() {
    local(async {
        let env = TestEnv::new().await;
        // the read returns ~12k tokens (capped at 50KB); the threshold is ~14k tokens
        std::fs::write(env.cwd.join("big.txt"), "line of filler text\n".repeat(3000)).unwrap();
        let cfg = json!({ "plugins": { "compact": {
            "reserve_tokens": 100_000 - 4096 - 14_000, "keep_recent_tokens": 5000, "prune_tool_result_chars": 2000 } } });
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "big.txt" } }] },
            { "text": "read it" },
            { "text": "answer without any summary" }
        ]);
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        exec(&h, r#"PRUNED, SUMMARIZED = 0, 0
            C:on("compact/pruned", function() PRUNED = PRUNED + 1 end)
            C:on("compact/start", function() SUMMARIZED = SUMMARIZED + 1 end)"#).await;
        h.prompt("read big.txt", json!({})).await.unwrap();
        // the next prompt crosses the threshold; the (now old) big output is pruned instead
        let res = h.prompt(&"please answer now ".repeat(1000), json!({})).await.unwrap();
        assert_eq!(res["text"], "answer without any summary", "{res}");
        let (pruned, summarized, path): (i64, i64, String) =
            eval(&h, "return PRUNED, SUMMARIZED, S:info(nil).path").await;
        assert_eq!((pruned, summarized), (1, 0), "pruning alone was enough");
        h.shutdown().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.lines().any(|l| l.contains(r#""type":"prune""#)), "the prune is persisted");
    })
    .await
}

#[tokio::test]
async fn summary_request_stays_within_the_window_by_dropping_oldest() {
    local(async {
        let env = TestEnv::new().await;
        // budget = window - reserve - overhead: leave room for only part of the history
        let cfg = json!({ "plugins": { "compact": { "reserve_tokens": 100_000 - 9000, "summary_overhead_tokens": 1000, "keep_recent_tokens": 1 } } });
        let h = env.host().faux(json!([{ "text": "## Summary\nOK" }])).config(cfg).no_session().build().await;
        expose(&h);
        // a long history (~20k tokens); the summary request may hold ~8k tokens of it
        exec(&h, r#"local msgs = {}
            for i = 1, 60 do
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            end
            A:set_messages(nil, msgs)"#).await;
        global(&h, "L", h.service_table("llm").unwrap());
        // the summary request goes through llm:complete (no request/build): record it there
        exec(&h, r#"local orig = L.complete
            SENT = ""
            L.complete = function(self, c, req) SENT = SENT .. mare.json.encode(req.messages) return orig(self, c, req) end"#).await;
        global(&h, "K", h.service_table("compact").unwrap());
        let ok: bool = eval(&h, r#"local ok = K:run(nil) return ok == true"#).await;
        assert!(ok, "compaction ran");
        let sent: String = eval(&h, "return SENT").await;
        assert!(sent.contains("earlier messages omitted"), "oldest messages dropped to fit");
        assert!(!sent.contains("OLD-1 "), "the oldest message is not in any summary request");
        assert!(sent.contains("OLD-59 "), "recent history is summarized");
        h.shutdown().await;
    })
    .await
}
