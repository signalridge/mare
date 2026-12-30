//! Background summaries: close to the threshold the summary is written ahead of time and held;
//! automatic compaction swaps it in. Behaviour follows opencode's precomputed compaction
//! (packages/core/test/session-compaction.test.ts:1384-1775) and Codex's async compaction
//! (codex-rs/core/src/session/async_compaction_tests.rs,
//! codex-rs/core/src/compact_remote_v2_installation_tests.rs).

use super::*;
use mare_host::Host;
use std::sync::Arc;

/// Tokens between the fixed request overhead and the threshold.
const ROOM: i64 = 40_000;

/// A provider that answers from `STEPS` (`text` or a `tool` call to `ls`, reporting `used` context
/// tokens) and records every request in `REQS`. Summary requests wait while `HOLD` is set, and
/// end as aborted when their token is cancelled.
const MODEL: &str = r###"
    REQS, STEPS, EVENTS, HOLD, ABORTED, FAIL_SUMMARY, SUMMARY = {}, {}, {}, nil, 0, false, "## Summary\nHELD-SUMMARY"
    L:provider("faux").stream = function(req, sink)
        local messages = require("mare_lib").copy_deep(req.messages)
        for _, m in ipairs(messages) do m.turn_id = nil end
        REQS[#REQS + 1] = { purpose = req.purpose, system = req.system,
            tools = mare.json.encode(req.tools), messages = messages }
        if req.purpose == "compact" then
            if FAIL_SUMMARY then
                return { role = "assistant", stop_reason = "error", error = "summary provider down", content = {} }
            end
            if HOLD and mare.task.select(function() HOLD:wait() end, function() req.cancel:wait() end) == 2 then
                ABORTED = ABORTED + 1
                return { role = "assistant", stop_reason = "aborted", content = {} }
            end
            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = SUMMARY } },
                usage = { input = 700, output = 77, cache_read = 0, cache_write = 0 } }
        end
        local step = assert(table.remove(STEPS, 1), "unexpected request")
        if step.wait then
            req.cancel:wait()
            return { role = "assistant", stop_reason = "aborted", content = {} }
        end
        if not step.tool then sink({ type = "text_delta", delta = step.text }) end
        return { role = "assistant", stop_reason = step.tool and "tool_use" or "stop",
            content = { step.tool and { type = "tool_call", id = step.tool, name = "ls", arguments = { path = "." } }
                or { type = "text", text = step.text } },
            usage = { input = step.used - 10, output = 10, cache_read = 0, cache_write = 0 } }
    end
    function SUMMARIES()
        local out = {}
        for _, r in ipairs(REQS) do if r.purpose == "compact" then out[#out + 1] = r end end
        return out
    end
    C.cordis:on("compact/stage", function(ev)
        if ev.phase == "after" then EVENTS[#EVENTS + 1] = ev.stage .. ":" .. tostring(ev.changed) end
    end)
    C.cordis:on("compact/completed", function(ev)
        EVENTS[#EVENTS + 1] = ev.status .. ":" .. tostring(ev.precomputed)
    end)
    C.cordis:on("item/completed", function(ev)
        if ev.item.type == "compaction" then ITEM_PRECOMPUTED = ev.item.precomputed end
    end)
"###;

struct Fixture {
    h: Arc<Host>,
    /// The compaction threshold.
    limit: i64,
}

impl Fixture {
    async fn new(env: &TestEnv, compact: serde_json::Value) -> Self {
        Self::with(env, compact, mare_shared::ui::Mode::Print).await
    }

    async fn with(env: &TestEnv, compact: serde_json::Value, mode: mare_shared::ui::Mode) -> Self {
        Self::with_extra(env, compact, json!({}), mode).await
    }

    async fn with_extra(
        env: &TestEnv,
        compact: serde_json::Value,
        extra: serde_json::Value,
        mode: mare_shared::ui::Mode,
    ) -> Self {
        let limit = super::stages::overhead(env).await + ROOM;
        let mut b =
            env.host().builtins(&["compact", "usage"]).faux(json!([])).config(json!({ "plugins": { "compact": {
            "threshold_tokens": limit, "keep_recent_tokens": 1, "recent_user_tokens": 0, "stages": ["local"]
        } } }));
        b = b.config(json!({ "plugins": { "compact": compact } }));
        if !extra.as_object().is_none_or(|o| o.is_empty()) {
            b = b.config(extra);
        }
        b.opts.mode = mode;
        let h = b.build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        exec(&h, MODEL).await;
        Self { h, limit }
    }

    /// One turn that answers `reply` and reports `used` context tokens.
    async fn turn(&self, prompt: &str, reply: &str, used: i64) {
        let step = json!({ "text": reply, "used": used });
        self.steps(json!([step])).await;
        let res = self.h.prompt(prompt, json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{prompt}: {res}");
    }

    async fn steps(&self, steps: serde_json::Value) {
        global(&self.h, "NEXT", steps.to_string());
        exec(&self.h, "STEPS = mare.json.decode(NEXT)").await;
    }

    /// Two turns: the second reply reports a context close to the threshold.
    async fn near(&self) {
        self.turn(&format!("FIRST {}", "words ".repeat(3000)), "first answer", self.limit - ROOM + 3000).await;
        self.turn("SECOND", "second answer", self.limit - 4000).await;
    }

    async fn summaries(&self) -> i64 {
        eval(&self.h, "return #SUMMARIES()").await
    }

    /// The held summary is ready once its usage is counted.
    async fn summary_written(&self, requests: i64) {
        wait_until(WAIT_SECS, "background summary", || async {
            eval::<i64>(&self.h, "return U:totals().side_requests").await == requests
        })
        .await;
    }

    async fn events(&self) -> String {
        eval(&self.h, "return table.concat(EVENTS, ' ')").await
    }

    /// Text of the conversation the model saw last.
    async fn last_request(&self) -> String {
        eval(&self.h, "return mare.json.encode(REQS[#REQS].messages)").await
    }
}

/// opencode `session-compaction.test.ts:1401` (swaps in the background summary without another
/// model call); Codex `compact_remote_v2_installation_tests.rs:52` (live suffix kept verbatim).
#[tokio::test]
async fn auto_compaction_swaps_in_the_background_summary_without_another_request() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        f.near().await;
        assert_eq!(f.summaries().await, 0, "far from the threshold nothing is summarized");
        f.turn("THIRD", "third answer", f.limit - 3000).await;
        f.summary_written(1).await;
        f.turn("FOURTH", "fourth answer", f.limit + 1000).await;
        assert_eq!(f.events().await, "", "a held summary is not applied before compaction is due");
        assert_eq!(f.summaries().await, 1, "one summary is held per cycle");

        f.turn("FIFTH", "fifth answer", 2000).await;
        assert_eq!(f.summaries().await, 1, "compaction must reuse the held summary");
        assert_eq!(f.events().await, "precomputed:true completed:true");
        assert!(eval::<bool>(&f.h, "return ITEM_PRECOMPUTED == true").await, "the compaction item says so too");
        let sent = f.last_request().await;
        assert!(sent.contains("HELD-SUMMARY") && !sent.contains("FIRST") && !sent.contains("SECOND"), "{sent}");
        for kept in ["second answer", "THIRD", "third answer", "FOURTH", "fourth answer", "FIFTH"] {
            assert!(sent.contains(kept), "{kept} came after the summarized prefix and stays verbatim: {sent}");
        }
        let (context, path): (String, String) =
            eval(&f.h, "return mare.json.encode(A:list_messages().data), S:info().path").await;
        f.h.shutdown().await;

        let entries: Vec<serde_json::Value> =
            std::fs::read_to_string(&path).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let id_of = |text: &str| {
            entries.iter().find(|e| e["type"] == "message" && e.to_string().contains(text)).unwrap()["entry_id"].clone()
        };
        let c = entries.iter().find(|e| e["type"] == "compaction").expect("compaction entry");
        assert_eq!(c["method"], "local", "{c}");
        assert_eq!(c["first_kept_entry_id"], id_of("second answer"), "{c}");
        assert_eq!(c["range"]["from_entry_id"], id_of("FIRST"), "{c}");
        assert_eq!(c["range"]["to_entry_id"], id_of("SECOND"), "{c}");
        assert_eq!(c["details"]["raw_summary"], "## Summary\nHELD-SUMMARY", "{c}");

        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).resume().build_exposed().await;
        let resumed: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
        for text in ["HELD-SUMMARY", "second answer", "FIFTH", "fifth answer"] {
            assert!(context.contains(text) && resumed.contains(text), "{text}: {resumed}");
        }
        assert!(!resumed.contains("words words"), "{resumed}");
        h.shutdown().await;
    })
    .await
}

/// opencode `session-compaction.test.ts:1452` (waits for a background summary still being written).
#[tokio::test]
async fn auto_compaction_waits_for_a_background_summary_still_being_written() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        f.near().await;
        exec(&f.h, "HOLD = mare.task.token()").await;
        f.turn("THIRD", "third answer", f.limit + 1000).await;
        exec(&f.h, r#"C.cordis:on("compact/started", function() STARTED = true end)"#).await;
        let release = async {
            wait_until(WAIT_SECS, "compaction started", || eval::<bool>(&f.h, "return STARTED == true")).await;
            assert_eq!(f.events().await, "", "compaction waits for the held request");
            exec(&f.h, "HOLD:cancel()").await;
        };
        tokio::join!(f.turn("FOURTH", "fourth answer", 2000), release);
        assert_eq!(f.summaries().await, 1, "the request in flight is the only one");
        assert_eq!(f.events().await, "precomputed:true completed:true");
        assert!(f.last_request().await.contains("HELD-SUMMARY"));
        f.h.shutdown().await;
    })
    .await
}

/// A history change before the cut voids the held summary; compaction then summarizes what is there
/// now. opencode `session-compaction.test.ts:1619`; Codex `async_compaction.rs:162-181`.
#[tokio::test]
async fn a_change_before_the_cut_discards_the_background_summary() {
    local(async {
        for (change, before_cut) in [
            ("edit", r#"A:messages()[1].content[1].text = "CHANGED " .. string.rep("words ", 3000)"#),
            (
                "prune",
                r#"local m = A:messages()[1]
                A:set_messages(assert(S:append_prune({ [m] = { { type = "text",
                    text = "CHANGED " .. string.rep("words ", 3000) } } }, { tokens_before = 2, tokens_after = 1 })))"#,
            ),
            (
                "tree",
                r#"local id
                for _, e in ipairs(S:entries()) do
                    if e.type == "message" and mare.json.encode(e):find("first answer", 1, true) then id = e.entry_id end
                end
                assert(S:set_leaf(id))"#,
            ),
        ] {
            let env = TestEnv::new().await;
            let f = Fixture::new(&env, json!({})).await;
            f.near().await;
            f.turn("THIRD", "third answer", f.limit - 3000).await;
            f.summary_written(1).await;
            exec(&f.h, before_cut).await;
            exec(&f.h, r###"SUMMARY = "## Summary\nFRESH-SUMMARY""###).await;
            f.turn("FOURTH", "fourth answer", f.limit + 1000).await;
            f.turn("FIFTH", "fifth answer", 2000).await;
            let sent = f.last_request().await;
            assert!(sent.contains("FRESH-SUMMARY") && !sent.contains("HELD-SUMMARY"), "{change}: {sent}");
            let (last, count): (String, i64) =
                eval(&f.h, "local s = SUMMARIES() return mare.json.encode(s[#s].messages), #s").await;
            assert_eq!(count, 2, "{change}");
            match change {
                "tree" => assert!(!last.contains("SECOND"), "{change}: the branch left behind is not summarized"),
                _ => assert!(last.contains("CHANGED"), "{change}: {last}"),
            }
            f.h.shutdown().await;
        }
    })
    .await
}

/// The prompt-cache contract: the background request is the conversation's own request up to the
/// cut plus the instruction, in one request, also inside a long tool loop (dsh
/// `packages/compaction/compaction-basic/README.md:265-267`; opencode `compaction.ts:416`).
#[tokio::test]
async fn the_background_request_is_a_prefix_of_the_conversation_request_mid_turn() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        exec(
            &f.h,
            r#"C.cordis:on("request/build", function(req, next)
                req.system = req.system .. "\nHOOK-SYSTEM"
                req.tools[1].description = "HOOK-TOOL"
                return next()
            end)"#,
        )
        .await;
        f.steps(json!([
            { "tool": "call-1", "used": f.limit - ROOM + 3000 },
            { "tool": "call-2", "used": f.limit - 4000 },
            { "tool": "call-3", "used": f.limit + 1000 },
            { "text": "done", "used": 2000 }
        ]))
        .await;
        let res = f.h.prompt(&format!("FIRST {}", "words ".repeat(3000)), json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        assert_eq!(f.events().await, "precomputed:true completed:true");
        assert_eq!(f.summaries().await, 1, "the turn's start is part of the one summary, not a request of its own");
        let (system, tools, prefix, roles): (bool, bool, bool, String) = eval(
            &f.h,
            r#"local chat = {}
            for _, r in ipairs(REQS) do if r.purpose ~= "compact" then chat[#chat + 1] = r end end
            local summary, asked = SUMMARIES()[1], chat[3]
            local n = #summary.messages - 1
            local same = n == 3
            for i = 1, n do
                same = same and mare.json.encode(summary.messages[i]) == mare.json.encode(asked.messages[i])
            end
            local roles = {}
            for _, m in ipairs(chat[4].messages) do roles[#roles + 1] = m.role end
            return summary.system == asked.system and asked.system:find("HOOK-SYSTEM", 1, true) ~= nil,
                summary.tools == asked.tools and asked.tools:find("HOOK-TOOL", 1, true) ~= nil,
                same, table.concat(roles, ",")"#,
        )
        .await;
        assert!(system, "the summary request must replay the conversation request's system prompt");
        assert!(tools, "the summary request must replay the conversation request's tools");
        assert!(prefix, "the summary request must send the conversation's messages up to the cut");
        assert_eq!(roles, "user,assistant,tool_result,assistant,tool_result", "the tail stays verbatim mid-turn");
        f.h.shutdown().await;
    })
    .await
}

/// opencode `session-compaction.test.ts:1480`: cancelling stops a summary still being written, a
/// finished one is kept. (Codex keeps running work instead, `async_compaction_tests.rs:21`.)
#[tokio::test]
async fn an_interrupt_stops_a_running_background_summary_and_keeps_a_finished_one() {
    local(async {
        for finished in [false, true] {
            let env = TestEnv::new().await;
            let f = Fixture::new(&env, json!({})).await;
            f.near().await;
            if !finished {
                exec(&f.h, "HOLD = mare.task.token()").await;
            }
            f.steps(json!([{ "wait": true }])).await;
            let interrupt = async {
                wait_until(WAIT_SECS, "both requests", || eval::<bool>(&f.h, "return #REQS == 4")).await;
                if finished {
                    f.summary_written(1).await;
                }
                exec(&f.h, "A:cancel()").await;
            };
            let (res, ()) = tokio::join!(f.h.prompt("THIRD", json!({})), interrupt);
            assert_eq!(res.unwrap()["termination_reason"], "interrupted");
            if !finished {
                wait_until(WAIT_SECS, "aborted summary", || eval::<bool>(&f.h, "return ABORTED == 1")).await;
            }
            assert_eq!(f.summaries().await, 1, "an interrupt starts nothing new");
            exec(&f.h, r###"HOLD, SUMMARY = nil, "## Summary\nFRESH-SUMMARY""###).await;
            // over the threshold right away: compaction is due at the next request
            let big = format!("FOURTH {}", "words ".repeat(5000));
            f.turn(&big, "fourth answer", 2000).await;
            let sent = f.last_request().await;
            assert_eq!(sent.contains("HELD-SUMMARY"), finished, "finished={finished}: {sent}");
            assert_eq!(sent.contains("FRESH-SUMMARY"), !finished, "finished={finished}: {sent}");
            assert_eq!(f.summaries().await, if finished { 1 } else { 2 });
            f.h.shutdown().await;
        }
    })
    .await
}

/// A model switch discards the held summary, and the next one waits for the new model's first
/// reply: nothing is cached for it before (opencode `session-compaction.test.ts:1541`). The tokens
/// of the discarded one stay counted (Codex `async_compaction.rs:1-3`).
#[tokio::test]
async fn a_model_switch_discards_the_background_summary_but_keeps_its_usage() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        f.near().await;
        f.turn("THIRD", "third answer", f.limit - 3000).await;
        f.summary_written(1).await;
        exec(&f.h, r###"L:set_model("faux/echo2", { save = false }) SUMMARY = "## Summary\nFRESH-SUMMARY""###).await;
        let grown = format!("FOURTH {}", "words ".repeat(17_000));
        f.turn(&grown, "fourth answer", f.limit - 3000).await;
        assert_eq!(f.summaries().await, 1, "the new model has answered nothing yet");
        f.turn("FIFTH", "fifth answer", f.limit + 1000).await;
        f.summary_written(2).await;
        f.turn("SIXTH", "sixth answer", 2000).await;
        let sent = f.last_request().await;
        assert!(sent.contains("FRESH-SUMMARY") && !sent.contains("HELD-SUMMARY"), "{sent}");
        assert_eq!(f.summaries().await, 2);
        let output: i64 = eval(&f.h, "return U:totals().output").await;
        assert_eq!(output, 6 * 10 + 2 * 77, "both summaries are counted, the discarded one included");
        f.h.shutdown().await;
    })
    .await
}

/// No model call is made ahead of time while pruning can do the job.
#[tokio::test]
async fn no_background_summary_starts_while_pruning_would_suffice() {
    local(async {
        for (protect, expected) in [(100, 0), (1_000_000, 1)] {
            let env = TestEnv::new().await;
            let f = Fixture::new(
                &env,
                json!({ "stages": ["prune", "local"], "prune_protect_tokens": protect, "prune_min_saving_tokens": 1000 }),
            )
            .await;
            exec(
                &f.h,
                r#"A:set_messages({
                    { role = "user", content = { { type = "text", text = "look" } } },
                    { role = "assistant", content = { { type = "tool_call", id = "old", name = "ls", arguments = {} } } },
                    { role = "tool_result", tool_call_id = "old", tool_name = "ls",
                        content = { { type = "text", text = string.rep("output ", 6000) } } },
                    { role = "assistant", content = { { type = "text", text = "seen" } } },
                })"#,
            )
            .await;
            f.turn("SECOND", "second answer", f.limit - 4000).await;
            f.turn("THIRD", "third answer", f.limit - 3000).await;
            if expected > 0 {
                f.summary_written(expected).await;
            }
            assert_eq!(f.summaries().await, expected, "prune_protect_tokens={protect}");
            f.h.shutdown().await;
        }
    })
    .await
}

/// Codex `compact_remote_v2_installation.rs:54-73`: when the tail kept beside the held summary is
/// too long, the configured stages run in the same compaction.
#[tokio::test]
async fn a_held_summary_that_does_not_fit_falls_back_to_the_configured_stages() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        f.near().await;
        f.turn("THIRD", "third answer", f.limit - 3000).await;
        f.summary_written(1).await;
        exec(&f.h, r###"SUMMARY = "## Summary\nFRESH-SUMMARY""###).await;
        let burst = format!("BURST {}", "words ".repeat(27_000));
        f.turn("FOURTH", &burst, f.limit + 1000).await;
        f.turn("FIFTH", "fifth answer", 2000).await;
        assert_eq!(f.events().await, "precomputed:false local:true completed:nil");
        assert_eq!(f.summaries().await, 2);
        let sent = f.last_request().await;
        assert!(sent.contains("FRESH-SUMMARY") && !sent.contains("words words"), "the burst is summarized");
        f.h.shutdown().await;
    })
    .await
}

/// Codex `async_compaction_tests.rs:229` (`root_only_controls_child_eligibility`): subagents do not
/// summarize ahead.
#[tokio::test]
async fn a_subagent_sends_no_background_summary() {
    local(async {
        use mare_shared::ui::Mode;
        for (mode, expected) in [(Mode::Child, 0), (Mode::Print, 1)] {
            let env = TestEnv::new().await;
            let f = Fixture::with(&env, json!({}), mode).await;
            f.near().await;
            f.turn("THIRD", "third answer", f.limit - 3000).await;
            if expected > 0 {
                f.summary_written(expected).await;
            }
            assert_eq!(f.summaries().await, expected, "{mode:?}");
            f.h.shutdown().await;
        }
    })
    .await
}

/// opencode `session-compaction.test.ts:1659`: overflow compaction swaps in the held summary.
#[tokio::test]
async fn overflow_compaction_swaps_in_the_background_summary() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        f.near().await;
        f.turn("THIRD", "third answer", f.limit - 3000).await;
        f.summary_written(1).await;
        let ok: bool = eval(
            &f.h,
            r#"local res = C.cordis.bus:waterfall("compact/overflow", {})
            return res and res.handled == true and res.succeeded == true"#,
        )
        .await;
        assert!(ok, "overflow compaction must succeed");
        assert_eq!(f.summaries().await, 1, "overflow must reuse the held summary");
        assert_eq!(f.events().await, "precomputed:true completed:true");
        let msgs: String = eval(&f.h, "return mare.json.encode(A:list_messages().data)").await;
        assert!(msgs.contains("HELD-SUMMARY") && msgs.contains("third answer") && !msgs.contains("FIRST"), "{msgs}");
        f.h.shutdown().await;
    })
    .await
}

/// Codex `async_compaction_tests.rs:19` ("manual ready reuse"); opencode `compaction.ts:318`:
/// focus-free manual `/compact` reuses the held summary, while a focused one skips it.
#[tokio::test]
async fn focus_free_manual_compact_reuses_background_summary_and_focus_skips_it() {
    local(async {
        for focus in [None, Some("keep ids")] {
            let env = TestEnv::new().await;
            let f = Fixture::new(&env, json!({})).await;
            global(&f.h, "K", f.h.service_table("compact").unwrap());
            f.near().await;
            f.turn("THIRD", "third answer", f.limit - 3000).await;
            f.summary_written(1).await;
            exec(&f.h, r###"SUMMARY = "## Summary\nFRESH-SUMMARY""###).await;
            let lua = match focus {
                None => "return K:run().status",
                Some(instr) => &format!(r#"return K:run({instr:?}).status"#),
            };
            let status: String = eval(&f.h, lua).await;
            assert_eq!(status, "compacted");
            let msgs: String = eval(&f.h, "return mare.json.encode(A:list_messages().data)").await;
            if focus.is_none() {
                assert_eq!(f.summaries().await, 1, "focus-free manual must reuse held summary");
                assert_eq!(f.events().await, "precomputed:true completed:true");
                assert!(msgs.contains("HELD-SUMMARY") && !msgs.contains("FRESH-SUMMARY"), "{msgs}");
            } else {
                // Without a fixed cut, the local stage may add a split-turn request beside the main one.
                assert!(f.summaries().await >= 2, "focused manual must send a fresh summary request");
                assert_eq!(f.events().await, "local:true completed:nil");
                assert!(msgs.contains("FRESH-SUMMARY") && !msgs.contains("HELD-SUMMARY"), "{msgs}");
                let has_focus: bool = eval(
                    &f.h,
                    r#"local s = SUMMARIES()
                    for i = 2, #s do
                        if mare.json.encode(s[i].messages):find("keep ids", 1, true) then return true end
                    end
                    return false"#,
                )
                .await;
                assert!(has_focus, "focused manual request must include the focus text");
            }
            f.h.shutdown().await;
        }
    })
    .await
}

/// opencode `session-compaction.test.ts:1562`: once the verbatim tail after a ready summary
/// exceeds 40% of the message budget, discard it and summarize again from the newer anchor.
#[tokio::test]
async fn a_background_summary_that_fell_behind_is_replaced_from_a_newer_anchor() {
    local(async {
        let env = TestEnv::new().await;
        let overhead = super::stages::overhead(&env).await;
        // Message budget ≈ overhead + 46k, so 40% is ≈ 19-20k tokens.
        // Keep headroom explicit so limit stays at overhead + ROOM (40k).
        let window = overhead + 50_000;
        let f = Fixture::with_extra(
            &env,
            json!({ "headroom_tokens": 1_000 }),
            json!({ "models": { "faux/echo": { "context_window": window, "max_output": 4_000 } } }),
            mare_shared::ui::Mode::Print,
        )
        .await;
        f.near().await;
        f.turn("THIRD", "third answer", f.limit - 3000).await;
        f.summary_written(1).await;

        // Put the burst in an assistant reply so the cumulative provider usage on the next
        // prepare_request stays below the 40k threshold while the verbatim tail exceeds 40%
        // of the message budget (window = overhead + 50k, max_output = 4k).
        let msg_budget = overhead + 46_000;
        let target = (msg_budget as f64 * 0.48) as i64;
        global(&f.h, "BURST_TARGET", target);
        let burst: String = eval(
            &f.h,
            r#"local unit = string.rep("chunk ", 500)
            local per = mare.text.tokens(unit)
            local n = math.ceil(BURST_TARGET / per)
            return "BURST-BODY " .. string.rep(unit, n)"#,
        )
        .await;
        f.turn("ASK-BURST", &burst, f.limit - 2000).await;
        f.turn("FOURTH", "fourth answer", f.limit + 1000).await;
        f.summary_written(2).await;

        assert_eq!(f.events().await, "", "no compaction happened before crossing the threshold");
        assert_eq!(f.summaries().await, 2, "tail past 40% of message budget must replace the held summary");
        let last_sum: String = eval(&f.h, "local s = SUMMARIES() return mare.json.encode(s[#s].messages)").await;
        assert!(
            last_sum.contains("third answer") && last_sum.contains("ASK-BURST"),
            "new summary covers earlier turns: {last_sum}"
        );
        assert!(!last_sum.contains("BURST-BODY"), "new summary ends before the newer anchor");

        f.turn("FIFTH", "fifth answer", 2000).await;
        assert_eq!(f.summaries().await, 2, "compaction swaps in the replacement without another request");
        assert_eq!(f.events().await, "precomputed:true completed:true");
        assert!(f.last_request().await.contains("BURST-BODY"), "the anchor reply stays verbatim");
        f.h.shutdown().await;
    })
    .await
}

/// opencode `session-compaction.test.ts:1586`: two failures stop background starts until the next
/// compaction completes and resets the failure count.
#[tokio::test]
async fn two_background_failures_stop_starts_until_the_next_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let f = Fixture::new(&env, json!({})).await;
        global(&f.h, "K", f.h.service_table("compact").unwrap());
        f.near().await;
        exec(&f.h, "FAIL_SUMMARY = true").await;

        f.turn("THIRD", "third answer", f.limit - 3000).await;
        wait_until(WAIT_SECS, "first failure", || eval::<bool>(&f.h, "return #SUMMARIES() == 1")).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        f.turn("FOURTH", "fourth answer", f.limit - 2000).await;
        wait_until(WAIT_SECS, "second failure", || eval::<bool>(&f.h, "return #SUMMARIES() == 2")).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        f.turn("FIFTH", "fifth answer", f.limit - 1000).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(f.summaries().await, 2, "two failures in a row stop further background starts");

        // A completed compaction resets the failure counter so the next cycle can start again.
        exec(&f.h, "FAIL_SUMMARY = false").await;
        let status: String = eval(&f.h, "return K:run().status").await;
        assert_eq!(status, "compacted");
        let after_manual = f.summaries().await;
        assert!(after_manual > 2, "manual compaction must send summary request(s)");
        let side_before: i64 = eval(&f.h, "return U:totals().side_requests").await;
        f.turn(&format!("SIXTH {}", "words ".repeat(3000)), "sixth answer", f.limit - 4000).await;
        f.turn("SEVENTH", "seventh answer", f.limit - 3000).await;
        f.summary_written(side_before + 1).await;
        assert_eq!(f.summaries().await, after_manual + 1, "after a completed compaction, background summaries resume");
        f.h.shutdown().await;
    })
    .await
}

/// Turn-end starts a background summary in interactive modes (even when the reply crossed the
/// threshold, opencode `session-compaction.test.ts:1676`), but never in one-shot `print`/`json`.
#[tokio::test]
async fn turn_end_starts_a_background_summary_only_outside_headless_modes() {
    local(async {
        use mare_shared::ui::Mode;
        for (mode, expected) in [(Mode::Tui, 1), (Mode::Print, 0), (Mode::Json, 0)] {
            let env = TestEnv::new().await;
            let f = Fixture::with(&env, json!({}), mode).await;
            // Reply pushes context past threshold on turn 2: prepare_request was far below, so
            // only turn/completed can start the summary.
            f.turn(&format!("FIRST {}", "words ".repeat(3000)), "first answer", f.limit - ROOM + 3000).await;
            f.turn("SECOND", "second answer", f.limit + 1000).await;
            if expected > 0 {
                f.summary_written(expected).await;
                assert_eq!(f.summaries().await, 1, "{mode:?}: turn end starts background summary");
                f.turn("THIRD", "third answer", 2000).await;
                assert_eq!(f.summaries().await, 1, "{mode:?}: next request swaps it in");
                assert_eq!(f.events().await, "precomputed:true completed:true");
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                assert_eq!(f.summaries().await, 0, "{mode:?}: headless mode skips turn-end background start");
            }
            f.h.shutdown().await;
        }
    })
    .await
}
