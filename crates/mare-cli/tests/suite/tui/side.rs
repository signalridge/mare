//! Faux TUI screen tests for `/side` and `/btw` side conversations.

use super::*;

/// Wait until the side turn settles and `needle` appears on screen.
async fn until_side_settled(t: &mut Term, what: &str, needle: &str) {
    let end = Instant::now() + WAIT;
    loop {
        t.step().await;
        let settled: bool = eval(
            &t.vt.host,
            r#"
            local c = C.cordis:get("conversations")
            local info = c and c:info()
            return info ~= nil and info.selected == true and info.busy == false
            "#,
        )
        .await;
        if settled && t.screen().contains(needle) {
            t.step().await;
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}; screen:\n{}", t.screen());
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn side_conversation_renders_streamed_and_nonstreamed_answers_once() {
    local(async {
        let mut t = Term::new(
            json!([
                { "text": "parent baseline" },
                { "text": "UNIQUE_SIDE_STREAM_41", "delay_ms": 5 },
                { "text": "UNIQUE_BTW_STREAM_41", "delay_ms": 5 }
            ]),
            90,
            24,
        )
        .await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        t.submit("seed parent turn").await;
        t.idle().await;
        t.vt.dismiss_notices();

        // 1. Streaming `/side <question>` renders the answer once.
        t.submit("/side explain this").await;
        until_side_settled(&mut t, "streaming /side answer", "UNIQUE_SIDE_STREAM_41").await;
        let screen = t.screen();
        assert!(screen.contains("SIDE · Esc / /side back"), "side header missing:\n{screen}");
        assert_eq!(
            screen.matches("UNIQUE_SIDE_STREAM_41").count(),
            1,
            "streaming /side answer must render once:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after /side", |s| !s.contains("SIDE · Esc")).await;

        // 2. Streaming `/btw <question>` renders the answer once.
        t.submit("/btw quick check").await;
        until_side_settled(&mut t, "streaming /btw answer", "UNIQUE_BTW_STREAM_41").await;
        let screen = t.screen();
        assert_eq!(
            screen.matches("UNIQUE_BTW_STREAM_41").count(),
            1,
            "streaming /btw answer must render once:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after /btw", |s| !s.contains("SIDE · Esc")).await;

        // 3. Non-streaming provider and multi-step streaming tool turn each render once.
        exec(
            &t.vt.host,
            r#"
            T:register("side_probe_tool", {
                side_effect = "read",
                description = "read-only probe",
                parameters = { type = "object" },
                execute = function()
                    return { content = "probe-ok" }
                end,
            })
            local L = C.cordis:get("llm")
            local step = 0
            L:register_provider({
                provider = "side41",
                is_configured = function() return true end,
                models = {
                    { model_id = "nonstream", context_window = 128000, max_output = 4096 },
                    { model_id = "multistep", context_window = 128000, max_output = 4096 },
                },
                stream = function(req, emit)
                    if req.model and req.model.model_id == "nonstream" then
                        return {
                            role = "assistant",
                            stop_reason = "stop",
                            content = { { type = "text", text = "UNIQUE_NONSTREAM_SIDE_41" } },
                        }
                    end
                    step = step + 1
                    if step == 1 then
                        if emit then emit({ type = "text_delta", delta = "STEP_ONE_SIDE_41" }) end
                        return {
                            role = "assistant",
                            stop_reason = "tool_use",
                            content = {
                                { type = "text", text = "STEP_ONE_SIDE_41" },
                                { type = "tool_call", id = "c_probe_1", name = "side_probe_tool", arguments = {} },
                            },
                        }
                    end
                    if emit then emit({ type = "text_delta", delta = "STEP_TWO_SIDE_41" }) end
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "STEP_TWO_SIDE_41" } },
                    }
                end,
            })
            assert(L:set_model("side41/nonstream"))
            "#,
        )
        .await;

        t.submit("/btw nonstream check").await;
        until_side_settled(&mut t, "non-streaming /btw answer", "UNIQUE_NONSTREAM_SIDE_41").await;
        let screen = t.screen();
        assert_eq!(
            screen.matches("UNIQUE_NONSTREAM_SIDE_41").count(),
            1,
            "non-streaming side answer must render once:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after nonstream", |s| !s.contains("SIDE · Esc")).await;

        exec(&t.vt.host, r#"assert(C.cordis:get("llm"):set_model("side41/multistep"))"#).await;
        t.submit("/side run probe").await;
        until_side_settled(&mut t, "multi-step side answer", "STEP_TWO_SIDE_41").await;
        let screen = t.screen();
        assert_eq!(screen.matches("STEP_ONE_SIDE_41").count(), 1, "step 1 streamed text must render once:\n{screen}");
        assert_eq!(screen.matches("STEP_TWO_SIDE_41").count(), 1, "step 2 streamed text must render once:\n{screen}");
    })
    .await
}

#[tokio::test]
async fn btw_and_side_answer_on_brand_new_empty_session() {
    local(async {
        let mut t = Term::new(
            json!([
                { "text": "EMPTY_BTW_REPLY_42" },
                { "text": "EMPTY_SIDE_REPLY_42" }
            ]),
            90,
            24,
        )
        .await;

        // Brand-new session, nothing sent in main conversation yet.
        t.submit("/btw hello from empty").await;
        t.until("btw answer on empty session", |s| {
            s.contains("SIDE · Esc / /side back") && s.contains("EMPTY_BTW_REPLY_42")
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after btw", |s| !s.contains("SIDE · Esc")).await;

        // Second side question before any main message also succeeds.
        t.submit("/side second empty check").await;
        t.until("side answer on empty session", |s| {
            s.contains("SIDE · Esc / /side back") && s.contains("EMPTY_SIDE_REPLY_42")
        })
        .await;
    })
    .await
}

#[tokio::test]
async fn btw_and_side_answer_after_compaction() {
    local(async {
        let a1 = format!("compacted turn one {}", "work ".repeat(800));
        let mut t = Term::with(
            json!([
                { "text": a1 },
                { "text": "compacted turn two" },
                { "text": "## Summary\nCompacted summary text." },
                { "text": "SIDE_AFTER_COMPACT_TUI_129" },
                { "text": "BTW_AFTER_COMPACT_TUI_129" }
            ]),
            json!({
                "plugins": {
                    "compact": { "keep_recent_tokens": 100, "recent_user_tokens": 0 }
                }
            }),
            100,
            30,
        )
        .await;
        expose(&t.vt.host);

        t.submit("first long turn").await;
        t.idle().await;
        let keep_turn_two = format!("second long turn {}", "keep ".repeat(200));
        t.submit(&keep_turn_two).await;
        t.idle().await;
        t.submit("/compact").await;
        t.until_vt("compaction settled", |t| !t.vt.busy() && t.history().contains("Compacted")).await;
        t.vt.dismiss_notices();
        t.step().await;

        t.submit("/side What is 2+2?").await;
        until_side_settled(&mut t, "/side answer after compaction", "SIDE_AFTER_COMPACT_TUI_129").await;
        let screen = t.screen();
        assert_eq!(
            screen.matches("SIDE_AFTER_COMPACT_TUI_129").count(),
            1,
            "/side after compaction must render once:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after /side", |s| !s.contains("SIDE · Esc")).await;

        t.submit("/btw What is 3+3?").await;
        until_side_settled(&mut t, "/btw answer after compaction", "BTW_AFTER_COMPACT_TUI_129").await;
        let screen = t.screen();
        assert_eq!(
            screen.matches("BTW_AFTER_COMPACT_TUI_129").count(),
            1,
            "/btw after compaction must render once:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("side closed after /btw", |s| !s.contains("SIDE · Esc")).await;
    })
    .await
}

#[tokio::test]
async fn ctrl_d_in_side_conversation_does_not_exit_mare() {
    local(async {
        let mut t = Term::new(json!([{ "text": "idle side reply" }]), 90, 24).await;
        expose(&t.vt.host);
        t.until_vt("startup", |t| !t.vt.starting()).await;

        // Install a controllable provider so we can test Ctrl+D mid-stream while a side turn is active.
        exec(
            &t.vt.host,
            r#"
            SIDE_GATE_TX = nil
            local L = C.cordis:get("llm")
            L:register_provider({
                provider = "side_ctrld",
                is_configured = function() return true end,
                models = {
                    { model_id = "slow", context_window = 128000, max_output = 4096 },
                },
                stream = function(req, emit, cancel)
                    if emit then emit({ type = "text_delta", delta = "STREAMING_SIDE_288" }) end
                    local tx, rx = mare.task.channel()
                    SIDE_GATE_TX = tx
                    if cancel then
                        cancel:on_cancel(function() tx:send("cancelled") end)
                    end
                    local sig = rx:recv()
                    if sig == "cancelled" then
                        return { role = "assistant", stop_reason = "aborted", content = {} }
                    end
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "STREAMING_SIDE_288 done" } },
                    }
                end,
            })
            assert(L:set_model("side_ctrld/slow"))
            "#,
        )
        .await;

        // 1. Idle side conversation with empty editor and idle parent: Ctrl+D must NOT quit Mare.
        t.submit("/side").await;
        t.until("side conversation open", |s| s.contains("SIDE · Esc / /side back")).await;
        assert!(t.vt.editor_text().is_empty());
        assert!(!t.vt.busy(), "parent must be idle");

        // Non-empty side editor: Ctrl+D forward-deletes and keeps side open.
        t.vt.type_str("ab");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.ctrl('d');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "b", "Ctrl+D with text in side editor must forward-delete");
        assert!(!t.vt.quit_requested());
        assert!(t.screen().contains("SIDE · Esc / /side back"));
        t.ctrl('d');
        t.step().await;
        assert!(t.vt.editor_text().is_empty());

        // Empty idle side editor: Ctrl+D leaves side without quitting Mare.
        t.ctrl('d');
        t.step().await;
        assert!(!t.vt.quit_requested(), "Ctrl+D in idle side conversation must not quit Mare");
        t.until("idle side closed on Ctrl+D", |s| !s.contains("SIDE · Esc")).await;

        // 2. Active side turn with empty editor and idle parent: Ctrl+D must NOT quit Mare.
        t.submit("/side slow question").await;
        t.until("active side turn streaming", |s| s.contains("SIDE · Esc") && s.contains("STREAMING_SIDE_288")).await;
        assert!(
            eval::<bool>(
                &t.vt.host,
                r#"local info = C.cordis:get("conversations"):info()
                   return info ~= nil and info.selected == true and info.busy == true"#
            )
            .await,
            "side turn must be active and focused"
        );
        assert!(t.vt.editor_text().is_empty());
        assert!(!t.vt.busy(), "parent remains idle during side turn");
        t.ctrl('d');
        t.step().await;
        assert!(!t.vt.quit_requested(), "Ctrl+D during active side turn must not quit Mare");
        t.until("active side closed on Ctrl+D", |s| !s.contains("SIDE · Esc")).await;
        assert!(
            eval::<bool>(&t.vt.host, r#"return C.cordis:get("conversations"):info() == nil"#).await,
            "side conversation should be closed after Ctrl+D"
        );

        // 3. Toggled-hidden side conversation (/side toggle): main editor owns input, so Ctrl+D quits Mare.
        t.submit("/side").await;
        t.until("side reopened", |s| s.contains("SIDE · Esc")).await;
        t.submit("/side toggle").await;
        t.until("side hidden by toggle", |s| !s.contains("SIDE · Esc")).await;
        t.ctrl('d');
        t.step().await;
        assert!(t.vt.quit_requested(), "Ctrl+D on empty idle main editor must quit when side is hidden");
    })
    .await
}
