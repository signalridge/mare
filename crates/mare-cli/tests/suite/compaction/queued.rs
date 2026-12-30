//! Queued `/compact` during a turn: step boundary execution, turn-end claim hand-off before
//! queued follow-ups, focus replacement, `--cancel`, interrupt drop, and above-editor widget.
//! Ports dim `crates/dim-agent-capabilities/tests/context_flow/manual_compaction.rs:927,1357,1598`,
//! Kimi `packages/agent-core-v2/test/features/compaction/fullCompaction.test.ts:4650,4737`, and
//! Codex `codex-rs/tui/src/chatwidget/tests/slash_commands.rs:386`.

use super::*;
use mare_host::Host;
use std::sync::Arc;

const MODEL: &str = r###"
    REQS, STEPS, EVENTS, QUEUED_EVENTS, COMPACT_EVENTS, ORDER = {}, {}, {}, {}, {}, {}
    HOLD_REQ, RELEASE_REQ, HOLD_COMPACT, FAIL_SUMMARY, SUMMARY = nil, nil, nil, false, "## Summary\nQUEUED-SUMMARY"
    L:provider("faux").stream = function(req, sink)
        local messages = require("mare_lib").copy_deep(req.messages)
        for _, m in ipairs(messages) do m.turn_id = nil end
        REQS[#REQS + 1] = { purpose = req.purpose, messages = messages }
        ORDER[#ORDER + 1] = "req:" .. tostring(req.purpose or "chat")
        if req.purpose == "compact" then
            if HOLD_COMPACT then
                mare.task.select(function() HOLD_COMPACT:wait() end, function() req.cancel:wait() end)
            end
            if FAIL_SUMMARY then
                return { role = "assistant", stop_reason = "error", error = "summary boom", content = {} }
            end
            return {
                role = "assistant",
                stop_reason = "stop",
                content = { { type = "text", text = SUMMARY } },
                usage = { input = 500, output = 40, cache_read = 0, cache_write = 0 },
            }
        end
        local step = assert(table.remove(STEPS, 1), "unexpected chat request")
        if step.hold then
            HOLD_REQ = true
            mare.task.select(function() RELEASE_REQ:wait() end, function() req.cancel:wait() end)
            if req.cancel:is_cancelled() then
                return { role = "assistant", stop_reason = "aborted", content = {} }
            end
        end
        if step.error then
            return { role = "assistant", stop_reason = "error", error = step.error, content = {} }
        end
        if step.tool then
            return {
                role = "assistant",
                stop_reason = "tool_use",
                content = { { type = "tool_call", id = step.tool, name = "ls", arguments = { path = "." } } },
                usage = { input = 500, output = 20, cache_read = 0, cache_write = 0 },
            }
        end
        sink({ type = "text_delta", delta = step.text })
        return {
            role = "assistant",
            stop_reason = "stop",
            content = { { type = "text", text = step.text } },
            usage = { input = 500, output = 20, cache_read = 0, cache_write = 0 },
        }
    end
    function SUMMARIES()
        local out = {}
        for _, r in ipairs(REQS) do if r.purpose == "compact" then out[#out + 1] = r end end
        return out
    end
    function CHATS()
        local out = {}
        for _, r in ipairs(REQS) do if r.purpose ~= "compact" then out[#out + 1] = r end end
        return out
    end
    C.cordis:on("compact/queued", function(ev)
        QUEUED_EVENTS[#QUEUED_EVENTS + 1] = { queued = ev.queued, focus = ev.focus }
        ORDER[#ORDER + 1] = "queued:" .. tostring(ev.queued)
    end)
    C.cordis:on("compact/completed", function(ev)
        COMPACT_EVENTS[#COMPACT_EVENTS + 1] = { status = ev.status, reason = ev.reason }
        ORDER[#ORDER + 1] = "compact_completed:" .. tostring(ev.status) .. ":" .. tostring(ev.reason)
    end)
    C.cordis:on("compact/idle", function()
        ORDER[#ORDER + 1] = "compact_idle"
    end)
"###;

async fn setup(env: &TestEnv, auto: bool) -> Arc<Host> {
    let h = env
        .host()
        .builtins(&["compact", "commands", "usage"])
        .faux(json!([]))
        .config(json!({
            "plugins": {
                "compact": {
                    "auto": auto,
                    "keep_recent_tokens": 1,
                    "recent_user_tokens": 0,
                    "stages": ["local"]
                }
            }
        }))
        .build()
        .await;
    expose(&h);
    global(&h, "L", h.service_table("llm").unwrap());
    global(&h, "CMD", h.service_table("commands").unwrap());
    exec(&h, MODEL).await;
    exec(&h, "RELEASE_REQ = mare.task.token()").await;
    exec(&h, &long_history(3)).await;
    h
}

async fn set_steps(h: &Host, steps: serde_json::Value) {
    global(h, "NEXT_STEPS", steps.to_string());
    exec(h, "STEPS = mare.json.decode(NEXT_STEPS)").await;
}

/// dim `crates/dim-agent-capabilities/tests/context_flow/manual_compaction.rs:927`:
/// `/compact <focus>` during a tool-loop turn runs at the next step boundary with `reason = "manual"`
/// and the focus text, then the turn continues on the compacted history.
#[tokio::test]
async fn queued_compact_during_tool_loop_runs_at_next_step_boundary() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, false).await;
        set_steps(
            &h,
            json!([
                { "hold": true, "tool": "call-1" },
                { "text": "after compact" }
            ]),
        )
        .await;

        let queue = async {
            wait_until(WAIT_SECS, "tool request held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            let queued_ok: bool = eval(
                &h,
                r#"local res = CMD:run("/compact keep migration ids")
                return res and res.result and res.result.status == "queued""#,
            )
            .await;
            assert!(queued_ok, "/compact during a turn must be accepted");
            let q_ev: String = eval(&h, "return mare.json.encode(QUEUED_EVENTS)").await;
            assert!(q_ev.contains(r#""queued":true"#) && q_ev.contains("keep migration ids"), "{q_ev}");
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        let res = res.unwrap();
        assert_eq!(res["text"], "after compact", "{res}");

        let (sum_count, sum_text, compact_ev, next_chat, order): (i64, String, String, String, String) = eval(
            &h,
            r#"local s, c = SUMMARIES(), CHATS()
            return #s,
                #s > 0 and mare.json.encode(s[1].messages) or "",
                mare.json.encode(COMPACT_EVENTS),
                #c >= 2 and mare.json.encode(c[2].messages) or "",
                table.concat(ORDER, " ")"#,
        )
        .await;
        assert_eq!(sum_count, 1, "exactly one compaction request must run");
        assert!(sum_text.contains("keep migration ids"), "summary request must carry focus: {sum_text}");
        assert!(
            compact_ev.contains(r#""status":"completed""#) && compact_ev.contains(r#""reason":"manual""#),
            "{compact_ev}"
        );
        assert!(next_chat.contains("QUEUED-SUMMARY"), "next step must see the compacted history: {next_chat}");
        assert!(
            order.contains("queued:true")
                && order.contains("queued:false")
                && order.find("compact_completed:completed:manual").unwrap() < order.rfind("req:agent").unwrap(),
            "compaction must finish before the next chat request: {order}"
        );
        h.shutdown().await;
    })
    .await
}

/// Kimi `packages/agent-core-v2/test/features/compaction/fullCompaction.test.ts:4650` and
/// Codex `codex-rs/tui/src/chatwidget/tests/slash_commands.rs:386`:
/// when a turn ends without another request, the claimed turn-end compaction actually commits
/// before queued follow-up prompts run, and the follow-up sees the compacted history.
#[tokio::test]
async fn queued_compact_runs_at_turn_end_before_queued_followups() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, true).await;
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"TURN_ENDED = false
            COMPACT_STARTED = false
            C.cordis:on("turn/completed", function() TURN_ENDED = true end)
            C.cordis:on("compact/started", function() COMPACT_STARTED = true end)
            HOLD_COMPACT = mare.task.token()"#,
        )
        .await;
        set_steps(
            &h,
            json!([
                { "hold": true, "text": "first done" },
                { "text": "followup done" }
            ]),
        )
        .await;

        let queue = async {
            wait_until(WAIT_SECS, "turn 1 held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep migration ids").result.status == "queued")"#).await;
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["text"], "first done");

        // Turn 1 ended without another request: turn/completed claimed S.busy and started compaction.
        wait_until(WAIT_SECS, "turn-end compaction started", || {
            eval::<bool>(&h, "return TURN_ENDED == true and COMPACT_STARTED == true and K:busy() == true")
        })
        .await;
        // A follow-up arriving while the claimed compaction holds S.busy must queue behind compact/idle.
        exec(&h, r#"assert(A:prompt("FOLLOWUP-AFTER-COMPACT", { when_busy = "queue" }).status == "queued")"#).await;
        assert_eq!(eval::<i64>(&h, "return #CHATS()").await, 1, "follow-up waits for claimed compaction");
        exec(&h, "HOLD_COMPACT:cancel()").await;

        wait_until(WAIT_SECS, "followup finished", || eval::<bool>(&h, "return #CHATS() == 2")).await;
        let (sum_count, all_have_focus, compact_ev, followup_msgs, has_entry, order): (
            i64,
            bool,
            String,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"local s, c = SUMMARIES(), CHATS()
            local all_focus = #s > 0
            for _, r in ipairs(s) do
                if not mare.json.encode(r.messages):find("keep migration ids", 1, true) then
                    all_focus = false
                end
            end
            local found = false
            for _, e in ipairs(S:entries()) do
                if e.type == "compaction" and e.method == "local" then found = true end
            end
            return #s,
                all_focus,
                mare.json.encode(COMPACT_EVENTS),
                mare.json.encode(c[2].messages),
                found,
                table.concat(ORDER, " ")"#,
        )
        .await;
        assert!(sum_count >= 1, "turn-end compaction must send summary request(s)");
        assert!(all_have_focus, "summary request(s) must carry focus");
        assert!(
            compact_ev.contains(r#""status":"completed""#) && compact_ev.contains(r#""reason":"manual""#),
            "compact/completed must report manual completed: {compact_ev}"
        );
        assert!(has_entry, "a compaction entry must be committed to the session log");
        assert!(
            followup_msgs.contains("QUEUED-SUMMARY") && followup_msgs.contains("FOLLOWUP-AFTER-COMPACT"),
            "follow-up must see the compacted history: {followup_msgs}"
        );
        let idle_pos = order.find("compact_idle").expect("compact/idle must fire");
        let last_chat_pos = order.rfind("req:agent").expect("follow-up request must be recorded");
        assert!(idle_pos < last_chat_pos, "follow-up request must run after compact/idle: {order}");
        h.shutdown().await;
    })
    .await
}

/// dim `manual_compaction.rs:1598` and Kimi `fullCompaction.test.ts:4706`:
/// submitting `/compact` again during a turn replaces the focus and runs only once.
#[tokio::test]
async fn second_queued_compact_replaces_focus_and_runs_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, true).await;
        set_steps(&h, json!([{ "hold": true, "text": "done" }])).await;

        let queue = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep OLD-FOCUS").result.status == "queued")"#).await;
            exec(&h, r#"assert(CMD:run("/compact keep NEW-FOCUS").result.status == "queued")"#).await;
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["text"], "done");
        wait_until(WAIT_SECS, "compaction settled", || eval::<bool>(&h, "return #COMPACT_EVENTS == 1")).await;

        let (ev_count, all_new, any_old): (i64, bool, bool) = eval(
            &h,
            r#"local s = SUMMARIES()
            local all_new, any_old = #s > 0, false
            for _, r in ipairs(s) do
                local encoded = mare.json.encode(r.messages)
                if not encoded:find("NEW-FOCUS", 1, true) then all_new = false end
                if encoded:find("OLD-FOCUS", 1, true) then any_old = true end
            end
            return #COMPACT_EVENTS, all_new, any_old"#,
        )
        .await;
        assert_eq!(ev_count, 1, "repeated queued /compact must run once");
        assert!(all_new && !any_old, "every summary leg must carry only the latest focus");
        h.shutdown().await;
    })
    .await
}

/// Kimi `packages/agent-core-v2/test/features/compaction/fullCompaction.test.ts:4737`:
/// `/compact --cancel` withdraws a queued compaction without disturbing the turn or follow-ups.
#[tokio::test]
async fn queued_compact_cancel_flag_removes_pending_without_stopping_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, true).await;
        let none_msg: String = eval(&h, r#"return tostring(CMD:run("/compact --cancel").result)"#).await;
        assert!(none_msg.contains("No queued compaction"), "{none_msg}");

        set_steps(
            &h,
            json!([
                { "hold": true, "text": "first done" },
                { "text": "followup done" }
            ]),
        )
        .await;
        let queue = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep migration ids").result.status == "queued")"#).await;
            exec(&h, r#"assert(A:prompt("FOLLOWUP-OK", { when_busy = "queue" }).status == "queued")"#).await;
            let removed: String = eval(&h, r#"return tostring(CMD:run("/compact --cancel").result)"#).await;
            assert!(removed.contains("Queued compaction removed"), "{removed}");
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["text"], "followup done");
        wait_until(WAIT_SECS, "followup finished", || eval::<bool>(&h, "return #CHATS() == 2")).await;

        let (sum_count, q_ev, followup_msgs): (i64, String, String) =
            eval(&h, "return #SUMMARIES(), mare.json.encode(QUEUED_EVENTS), mare.json.encode(CHATS()[2].messages)")
                .await;
        assert_eq!(sum_count, 0, "cancelled queued compaction must send no summary request");
        assert!(q_ev.contains(r#""queued":false"#), "compact/queued must clear: {q_ev}");
        assert!(followup_msgs.contains("FOLLOWUP-OK"), "{followup_msgs}");
        h.shutdown().await;
    })
    .await
}

/// dim `crates/dim-agent-capabilities/tests/context_flow/manual_compaction.rs:1357`:
/// interrupting the turn drops the pending manual compaction and notifies the user.
#[tokio::test]
async fn interrupt_drops_queued_compact() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, true).await;
        set_steps(
            &h,
            json!([
                { "hold": true, "text": "never" },
                { "text": "next turn ok" }
            ]),
        )
        .await;
        let queue = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep migration ids").result.status == "queued")"#).await;
            exec(&h, "A:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["termination_reason"], "interrupted");

        let q_ev: String = eval(&h, "return mare.json.encode(QUEUED_EVENTS)").await;
        assert!(q_ev.contains(r#""queued":false"#), "interrupt must emit queued=false: {q_ev}");

        let next = h.prompt("NEXT-TURN", json!({})).await.unwrap();
        assert_eq!(next["text"], "next turn ok");
        let sum_count: i64 = eval(&h, "return #SUMMARIES()").await;
        assert_eq!(sum_count, 0, "dropped queued compaction must not run on a later turn");
        h.shutdown().await;
    })
    .await
}

/// Codex visual reference: the queued `/compact` widget shows above the editor with the cancel hint
/// and clears when `/compact --cancel` is run; interrupting the turn also drops it with a notice.
#[tokio::test]
async fn queued_compact_widget_renders_above_editor_in_tui() {
    use crate::suite::tui::Term;
    use mare_tui::tty::{KeyCode, Modifiers};
    crate::suite::tui::local(async {
        let mut t = Term::with(
            json!([]),
            json!({
                "plugins": {
                    "compact": {
                        "auto": false,
                        "keep_recent_tokens": 1,
                        "recent_user_tokens": 0,
                        "stages": ["local"]
                    }
                }
            }),
            80,
            24,
        )
        .await;
        expose(&t.vt.host);
        global(&t.vt.host, "L", t.vt.host.service_table("llm").unwrap());
        exec(&t.vt.host, MODEL).await;
        exec(&t.vt.host, "RELEASE_REQ = mare.task.token()").await;
        set_steps(
            &t.vt.host,
            json!([
                { "hold": true, "text": "finished" },
                { "hold": true, "text": "never" }
            ]),
        )
        .await;

        t.vt.type_str("start turn");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        t.until_vt("turn busy", |t| t.vt.busy()).await;
        // Wait until the turn's first request is held so /compact queues instead of running
        // immediately inside that request's prepare_request.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(WAIT_SECS);
        loop {
            t.step().await;
            if eval::<bool>(&t.vt.host, "return HOLD_REQ == true").await {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for turn request held; screen:\n{}",
                t.screen()
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        t.vt.type_str("/compact keep schema");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        t.until_vt("queued widget shown", |t| {
            let s = t.screen();
            !t.vt.dispatch_pending() && s.contains("/compact keep schema") && s.contains("queued · /compact --cancel")
        })
        .await;

        t.vt.type_str("/compact --cancel");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        t.until_vt("queued widget cleared", |t| {
            let s = t.screen();
            !t.vt.dispatch_pending() && !s.contains("/compact keep schema") && !s.contains("queued · /compact --cancel")
        })
        .await;

        // Re-queue and interrupt with Esc to verify the drop notice in TUI.
        t.vt.type_str("/compact keep drop-test");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        t.until_vt("queued widget re-shown", |t| {
            !t.vt.dispatch_pending() && t.screen().contains("/compact keep drop-test")
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        t.until_vt("dropped notice shown", |t| {
            t.vt.notice_texts().iter().any(|n| n.contains("Queued compaction dropped"))
                && !t.screen().contains("/compact keep drop-test")
        })
        .await;
        assert_eq!(eval::<i64>(&t.vt.host, "return #SUMMARIES()").await, 0);
    })
    .await
}

/// A queued `/compact` still runs via the turn-end claim hand-off when the turn ends with `error`,
/// clearing `compact/queued` and leaving nothing pending for the next turn.
#[tokio::test]
async fn queued_compact_runs_when_turn_ends_with_error() {
    local(async {
        let env = TestEnv::new().await;
        let h = setup(&env, true).await;
        set_steps(
            &h,
            json!([
                { "hold": true, "error": "provider failed" },
                { "text": "next turn ok" }
            ]),
        )
        .await;

        let queue = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep error-focus").result.status == "queued")"#).await;
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["termination_reason"], "error");

        wait_until(WAIT_SECS, "compaction settled", || eval::<bool>(&h, "return #COMPACT_EVENTS == 1")).await;
        let (all_focus, q_ev): (bool, String) = eval(
            &h,
            r#"local s = SUMMARIES()
            local ok = #s > 0
            for _, r in ipairs(s) do
                if not mare.json.encode(r.messages):find("keep error-focus", 1, true) then ok = false end
            end
            return ok, mare.json.encode(QUEUED_EVENTS)"#,
        )
        .await;
        assert!(all_focus, "turn-end compaction after error must carry focus");
        assert!(q_ev.contains(r#""queued":false"#), "compact/queued must clear: {q_ev}");

        let before = eval::<i64>(&h, "return #COMPACT_EVENTS").await;
        let next = h.prompt("NEXT-TURN", json!({})).await.unwrap();
        assert_eq!(next["text"], "next turn ok");
        assert_eq!(eval::<i64>(&h, "return #COMPACT_EVENTS").await, before, "nothing stays pending after error");
        h.shutdown().await;
    })
    .await
}

/// A queued `/compact` still runs via the turn-end claim hand-off when the turn hits `turn_limit`,
/// clearing `compact/queued` and leaving nothing pending for the next turn.
#[tokio::test]
async fn queued_compact_runs_when_turn_ends_with_turn_limit() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "commands", "usage"])
            .faux(json!([]))
            .config(json!({
                "plugins": {
                    "agent": { "max_turns": 1 },
                    "compact": {
                        "auto": false,
                        "keep_recent_tokens": 1,
                        "recent_user_tokens": 0,
                        "stages": ["local"]
                    }
                }
            }))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, MODEL).await;
        exec(&h, "RELEASE_REQ = mare.task.token()").await;
        exec(&h, &long_history(3)).await;
        set_steps(&h, json!([{ "hold": true, "tool": "call-limit" }, { "text": "next turn ok" }])).await;

        let queue = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep limit-focus").result.status == "queued")"#).await;
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
        assert_eq!(res.unwrap()["termination_reason"], "turn_limit");

        wait_until(WAIT_SECS, "compaction settled", || eval::<bool>(&h, "return #COMPACT_EVENTS == 1")).await;
        let (all_focus, q_ev): (bool, String) = eval(
            &h,
            r#"local s = SUMMARIES()
            local ok = #s > 0
            for _, r in ipairs(s) do
                if not mare.json.encode(r.messages):find("keep limit-focus", 1, true) then ok = false end
            end
            return ok, mare.json.encode(QUEUED_EVENTS)"#,
        )
        .await;
        assert!(all_focus, "turn-end compaction after turn_limit must carry focus");
        assert!(q_ev.contains(r#""queued":false"#), "compact/queued must clear: {q_ev}");

        let before = eval::<i64>(&h, "return #COMPACT_EVENTS").await;
        let next = h.prompt("NEXT-TURN", json!({})).await.unwrap();
        assert_eq!(next["text"], "next turn ok");
        assert_eq!(eval::<i64>(&h, "return #COMPACT_EVENTS").await, before, "nothing stays pending after turn_limit");
        h.shutdown().await;
    })
    .await
}

/// If a turn ended while `S.busy` was already set (leaving `S.pending_manual` behind), an idle
/// `/compact` clears the leftover queued request before running so it never runs twice.
#[tokio::test]
async fn idle_compact_replaces_leftover_queued_compact() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "commands", "usage"])
            .faux(json!([]))
            .config(json!({
                "plugins": {
                    "compact": {
                        "auto": false,
                        "keep_recent_tokens": 1,
                        "recent_user_tokens": 0,
                        "stages": ["hold", "local"]
                    }
                }
            }))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, MODEL).await;
        exec(&h, "RELEASE_REQ = mare.task.token(); HOLD_STAGE = mare.task.token(); STAGE_ENTERED = false").await;
        exec(
            &h,
            r#"K:register_stage("hold", function(st)
                if st.reason == "overflow" then
                    STAGE_ENTERED = true
                    HOLD_STAGE:wait()
                    st.stop = "overflow stopped"
                    return false, "overflow stopped"
                end
                return false, "no old tool output to prune"
            end)"#,
        )
        .await;
        exec(&h, &long_history(3)).await;
        set_steps(
            &h,
            json!([
                { "hold": true, "text": "first done" },
                { "text": "next turn ok" }
            ]),
        )
        .await;

        let queue_and_hold = async {
            wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
            exec(&h, r#"assert(CMD:run("/compact keep OLD-LEFTOVER").result.status == "queued")"#).await;
            // Hold S.busy during turn/completed via an overflow compaction stage.
            exec(&h, r#"mare.task.spawn(function() C.cordis.bus:waterfall("compact/overflow", {}) end)"#).await;
            wait_until(WAIT_SECS, "hold stage entered", || eval::<bool>(&h, "return STAGE_ENTERED == true")).await;
            exec(&h, "RELEASE_REQ:cancel()").await;
        };
        let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue_and_hold);
        assert_eq!(res.unwrap()["text"], "first done");

        // Release the overflow compaction so mare is idle with OLD-LEFTOVER still pending.
        exec(&h, "HOLD_STAGE:cancel()").await;
        wait_until(WAIT_SECS, "overflow compaction settled", || {
            eval::<bool>(&h, "return K:busy() == false and #COMPACT_EVENTS == 1")
        })
        .await;

        // Now run /compact idle with a new focus: it must clear OLD-LEFTOVER and run once.
        exec(&h, "OVERFLOW_SUMS = #SUMMARIES()").await;
        exec(&h, r#"CMD:run("/compact keep NEW-IDLE")"#).await;
        wait_until(WAIT_SECS, "idle compaction settled", || eval::<bool>(&h, "return #COMPACT_EVENTS == 2")).await;
        let (all_new, has_old, q_ev): (bool, bool, String) = eval(
            &h,
            r#"local s = SUMMARIES()
            local all_new, has_old = #s > OVERFLOW_SUMS, false
            for i = OVERFLOW_SUMS + 1, #s do
                local encoded = mare.json.encode(s[i].messages)
                if not encoded:find("NEW-IDLE", 1, true) then all_new = false end
                if encoded:find("OLD-LEFTOVER", 1, true) then has_old = true end
            end
            return all_new, has_old, mare.json.encode(QUEUED_EVENTS)"#,
        )
        .await;
        assert!(all_new && !has_old, "idle /compact must replace leftover OLD-LEFTOVER with NEW-IDLE");
        assert!(q_ev.contains(r#""queued":false"#), "compact/queued must clear: {q_ev}");

        // Next turn must NOT trigger the discarded OLD-LEFTOVER request.
        let next = h.prompt("NEXT-TURN", json!({})).await.unwrap();
        assert_eq!(next["text"], "next turn ok");
        assert_eq!(eval::<i64>(&h, "return #COMPACT_EVENTS").await, 2, "OLD-LEFTOVER must never run");
        h.shutdown().await;
    })
    .await
}

/// Step-boundary queued compaction reports `nothing_to_compact` exactly once (no duplicate
/// `Compaction failed:`) and reports summary failures once.
#[tokio::test]
async fn step_boundary_queued_compact_notifies_nothing_to_compact_and_failure_once() {
    local(async {
        for fail_case in [false, true] {
            let env = TestEnv::new().await;
            let stages = if fail_case { json!(["local"]) } else { json!(["prune"]) };
            let h = env
                .host()
                .builtins(&["compact", "commands", "usage"])
                .faux(json!([]))
                .config(json!({
                    "plugins": {
                        "compact": {
                            "auto": false,
                            "keep_recent_tokens": 1,
                            "recent_user_tokens": 0,
                            "stages": stages
                        }
                    }
                }))
                .build()
                .await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "CMD", h.service_table("commands").unwrap());
            exec(&h, MODEL).await;
            exec(
                &h,
                r#"NOTIFIES = {}
                mare.ui.connected = function() return true end
                mare.ui.notify = function(msg, level)
                    NOTIFIES[#NOTIFIES + 1] = { msg = tostring(msg), level = tostring(level) }
                end
                RELEASE_REQ = mare.task.token()"#,
            )
            .await;
            if fail_case {
                exec(&h, "FAIL_SUMMARY = true").await;
                exec(&h, &long_history(3)).await;
            }
            set_steps(
                &h,
                json!([
                    { "hold": true, "tool": "call-1" },
                    { "text": "after step" }
                ]),
            )
            .await;

            let queue = async {
                wait_until(WAIT_SECS, "turn held", || eval::<bool>(&h, "return HOLD_REQ == true")).await;
                exec(&h, r#"assert(CMD:run("/compact").result.status == "queued")"#).await;
                exec(&h, "RELEASE_REQ:cancel()").await;
            };
            let (res, ()) = tokio::join!(h.prompt("START-TURN", json!({})), queue);
            assert_eq!(res.unwrap()["text"], "after step");

            let notes: String = eval(&h, "return mare.json.encode(NOTIFIES)").await;
            let parsed: Vec<serde_json::Value> = serde_json::from_str(&notes).unwrap();
            let compact_notes: Vec<&serde_json::Value> =
                parsed.iter().filter(|n| n["msg"].as_str().is_some_and(|m| m.contains("Compaction"))).collect();
            assert_eq!(compact_notes.len(), 1, "fail_case={fail_case}: expected 1 notice, got {notes}");
            let msg = compact_notes[0]["msg"].as_str().unwrap();
            if fail_case {
                assert!(
                    msg.contains("Compaction failed:") && msg.contains("summary boom"),
                    "expected failure notice: {notes}"
                );
            } else {
                assert_eq!(msg, "Compaction skipped: nothing to compact", "{notes}");
            }
            h.shutdown().await;
        }
    })
    .await
}
