//! #25 TUI e2e tests: subagent session view (live tail, independent drafts, steer receipt &
//! single-echo, sibling switching, scroll + Esc return, ephemeral vs saved finished transcripts,
//! child-scoped approval routing + reject reason modal, and cancel confirmation).

use super::*;

#[tokio::test]
async fn subagent_view_independent_drafts_steer_sibling_switch_and_agents_return() {
    local(async {
        let mut gate_a = std::path::PathBuf::new();
        let mut gate_b = std::path::PathBuf::new();
        let parent_turns = json!([
            { "tool_calls": [
                { "name": "subagent", "arguments": { "name": "worker-a", "description": "task alpha", "prompt": "do a", "wait": false } },
                { "name": "subagent", "arguments": { "name": "worker-b", "description": "task beta", "prompt": "do b", "wait": false } }
            ] },
            { "text": "parent-started-both" },
            { "text": "parent-after-a" },
            { "text": "parent-after-b" }
        ]);
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            30,
            |env| {
                gate_a = env.cwd.join("gate-a.flag");
                gate_b = env.cwd.join("gate-b.flag");
            },
        )
        .await;
        let script_a = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!("while [ ! -f '{}' ]; do sleep 0.02; done; echo a-done", gate_a.display())
            } }] },
            { "text": "child-a-after-steer" }
        ]);
        let script_b = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!("while [ ! -f '{}' ]; do sleep 0.02; done; echo b-done", gate_b.display())
            } }] },
            { "text": "child-b-done" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local sa, sb = {sa}, {sb}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    local scr = (opts.name == "worker-a") and sa or sb
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = scr }},
                            ["permissions"] = {{ enabled = false }},
                        }},
                    }}
                    return orig_start(opts)
                end
                "#,
                sa = serde_json::to_string(&script_a.to_string()).unwrap(),
                sb = serde_json::to_string(&script_b.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("spawn two").await;
        t.until("parent finished spawning both", |s| s.contains("parent-started-both")).await;

        // Keep main draft in main editor while opening /agents.
        t.vt.type_str("main-kept-draft");
        t.step().await;
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() C.cordis:get("commands"):run("/agents") end)"#,
        )
        .await;
        t.until("agents list shows both", |s| {
            s.contains("Agents") && s.contains("sessions (/resume)") && s.contains("worker-a") && s.contains("worker-b")
        })
        .await;

        // Open first worker (`worker-a`).
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("worker-a view open", |s| {
            s.contains("worker-a") && s.contains("Esc list") && !s.contains("main-kept-draft")
        })
        .await;

        // Type draft in worker-a without submitting, switch to worker-b with Alt+Right.
        t.vt.type_str("draft-only-a");
        t.step().await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("switched to worker-b with clean composer", |s| {
            s.contains("worker-b") && !s.contains("draft-only-a")
        })
        .await;

        // Type draft in worker-b, switch back to worker-a with Alt+Left and verify draft-only-a kept.
        t.vt.type_str("draft-only-b");
        t.step().await;
        t.key(KeyCode::Left, Modifiers::ALT);
        t.until("worker-a draft preserved", |s| s.contains("worker-a") && s.contains("draft-only-a")).await;

        // Clear draft-only-a and submit a real steer to worker-a.
        for _ in 0.."draft-only-a".len() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        t.vt.type_str("steer-alpha-unique");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("steer echoed once in worker-a", |s| {
            s.contains("steer-alpha-unique") && (s.contains("[queued steer]") || s.contains("child-a-after-steer"))
        })
        .await;

        // Release worker-a -> model receives steer-alpha-unique and produces child-a-after-steer.
        std::fs::write(&gate_a, "go").unwrap();
        t.until("worker-a finishes after steer with single echo", |s| {
            s.contains("child-a-after-steer") && s.contains("Read-only — subagent completed")
        })
        .await;
        let screen = t.screen();
        let steer_hits = screen.matches("steer-alpha-unique").count();
        assert_eq!(steer_hits, 1, "steer prompt must render once without duplicate echo:\n{screen}");

        // Esc returns to /agents list (not straight to main screen), second Esc returns to main chat.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc returns to /agents list", |s| s.contains("sessions (/resume)") && s.contains("worker-b")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("second Esc returns to main chat with main draft", |s| s.contains("main-kept-draft")).await;
        assert_eq!(t.vt.editor_text(), "main-kept-draft");
        let main_hist = t.history();
        assert!(
            !main_hist.contains("child-a-after-steer") && !main_hist.contains("steer-alpha-unique"),
            "child transcript content must not leak into parent scrollback:\n{main_hist}"
        );

        std::fs::write(&gate_b, "go").unwrap();
        t.idle().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_view_scroll_ephemeral_and_saved_finished_children() {
    local(async {
        let mut gate_scroll = std::path::PathBuf::new();
        let parent_turns = json!([
            { "tool_calls": [
                { "name": "subagent", "arguments": { "name": "ephem-w", "description": "ephemeral worker", "prompt": "say ephem", "wait": true } },
                { "name": "subagent", "arguments": { "name": "saved-w", "description": "saved worker", "prompt": "say saved", "wait": true } },
                { "name": "subagent", "arguments": { "name": "long-w", "description": "long worker", "prompt": "do long", "wait": false } }
            ] },
            { "text": "parent-order-check" },
            { "text": "parent-after-long" }
        ]);
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            24,
            |env| {
                gate_scroll = env.cwd.join("gate-scroll.flag");
            },
        )
        .await;
        let script_ephem = json!([{ "text": "ephemeral-final-text" }]);
        let script_saved = json!([{ "text": "saved-final-text" }]);
        let script_long = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": "for i in $(seq 1 45); do printf 'CHILD_SCROLL_LINE_%02d\\n' \"$i\"; done"
            } }] },
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!(
                    "echo GATE_READY; while [ ! -f '{}' ]; do sleep 0.02; done; echo BASH_TAIL_OK",
                    gate_scroll.display()
                )
            } }] },
            { "text": "CHILD_TAIL_END_MARKER" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local se, ss, sl = {se}, {ss}, {sl}
                IDS_BY_NAME = {{}}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    local scr = sl
                    if opts.name == "ephem-w" then
                        opts.no_session = true
                        scr = se
                    elseif opts.name == "saved-w" then
                        opts.no_session = false
                        scr = ss
                    else
                        opts.no_session = true
                    end
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = scr }},
                            ["permissions"] = {{ enabled = false }},
                        }},
                    }}
                    local h = orig_start(opts)
                    IDS_BY_NAME[opts.name] = h:subagent_id()
                    return h
                end
                "#,
                se = serde_json::to_string(&script_ephem.to_string()).unwrap(),
                ss = serde_json::to_string(&script_saved.to_string()).unwrap(),
                sl = serde_json::to_string(&script_long.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("run three").await;
        t.until("parent finished spawning", |s| s.contains("parent-order-check")).await;

        // Open finished ephemeral child via tasks service (`no_session = true` -> retained_messages).
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(IDS_BY_NAME["ephem-w"]))"#).await;
        t.until("ephemeral finished view shows retained answer", |s| {
            s.contains("ephemeral-final-text") && s.contains("Read-only — subagent completed")
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back on parent", |s| s.contains("parent-order-check")).await;

        // Open finished saved child (`no_session = false` -> saved file transcript).
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(IDS_BY_NAME["saved-w"]))"#).await;
        t.until("saved finished view shows saved answer", |s| {
            s.contains("saved-final-text") && s.contains("Read-only — subagent completed")
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back on parent", |s| s.contains("parent-order-check")).await;

        // Open live long child, wait for first bash + live gated bash, scroll up away from bottom, release gate.
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(IDS_BY_NAME["long-w"]))"#).await;
        t.until("long child bash gate ready", |s| s.contains("GATE_READY")).await;
        t.key(KeyCode::PageUp, Modifiers::NONE);
        t.key(KeyCode::PageUp, Modifiers::NONE);
        t.until("scrolled up shows earlier lines", |s| {
            !s.contains("GATE_READY") && !s.contains("CHILD_SCROLL_LINE_45")
        })
        .await;

        std::fs::write(&gate_scroll, "go").unwrap();
        t.until("child reaches completed while user stays scrolled up", |s| {
            s.contains("Read-only — subagent completed") && !s.contains("CHILD_TAIL_END_MARKER")
        })
        .await;

        t.key(KeyCode::End, Modifiers::NONE);
        t.until("End jumps back to bottom showing tail marker", |s| s.contains("CHILD_TAIL_END_MARKER")).await;

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.idle().await;
        let hist = t.history();
        let p_prompt = hist.find("❯ run three").expect("parent prompt in scrollback");
        let p_reply = hist.find("● parent-order-check").expect("parent reply in scrollback");
        assert!(p_prompt < p_reply, "parent scrollback order preserved:\n{hist}");
        assert!(!hist.contains("CHILD_SCROLL_LINE_"), "child lines must not enter parent scrollback:\n{hist}");
    })
    .await;
}

#[tokio::test]
async fn subagent_view_multi_child_approval_scoping_and_reject_reason() {
    local(async {
        let parent_turns = json!([
            { "tool_calls": [
                { "name": "subagent", "arguments": { "name": "ap-a", "description": "alpha ap", "prompt": "write a", "wait": false } },
                { "name": "subagent", "arguments": { "name": "ap-b", "description": "beta ap", "prompt": "write b", "wait": false } }
            ] },
            { "text": "parent-watching" },
            { "text": "parent-done-a" },
            { "text": "parent-done-b" }
        ]);
        let mut cwd = std::path::PathBuf::new();
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } }),
            json!({}),
            100,
            30,
            |env| {
                cwd = env.cwd.clone();
            },
        )
        .await;
        let script_a = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "approved-a.txt", "content": "ok-a" } }] },
            { "text": "alpha-wrote" }
        ]);
        let script_b = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "rejected-b.txt", "content": "no-b" } }] },
            { "text": "beta-after-deny" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local sa, sb = {sa}, {sb}
                AP_IDS = {{}}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    opts.no_session = true
                    opts.permission = "read-only"
                    local scr = (opts.name == "ap-a") and sa or sb
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = scr }},
                        }},
                    }}
                    local h = orig_start(opts)
                    AP_IDS[opts.name] = h:subagent_id()
                    return h
                end
                "#,
                sa = serde_json::to_string(&script_a.to_string()).unwrap(),
                sb = serde_json::to_string(&script_b.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("start ap").await;
        t.until("first child approval arrives", |s| {
            (s.contains("approved-a.txt") || s.contains("rejected-b.txt")) && s.contains("Allow once")
        })
        .await;

        // Identify which child owns the active approval vs the queued sibling.
        let (active_name, other_name, active_label): (String, String, String) = eval(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            local ap = ts:active_approval()
            if ap and ap.subagent_id == AP_IDS["ap-a"] then
                return "ap-a", "ap-b", tostring(ap.label)
            end
            return "ap-b", "ap-a", tostring(ap and ap.label or "")
            "#,
        )
        .await;

        // Open the NON-asking sibling: active approval dialog must stay hidden and footer warns.
        exec(
            &t.vt.host,
            &format!(r#"assert(C.cordis:get("tasks"):open_subagent(AP_IDS["{other_name}"]))"#),
        )
        .await;
        t.until("non-asking sibling hides foreign approval modal and shows footer warning", |s| {
            s.contains(&format!("Approval needed on {active_label}")) && !s.contains("Allow once")
        })
        .await;

        // Switch to the asking child: its own approval modal overlays cleanly.
        exec(
            &t.vt.host,
            &format!(r#"assert(C.cordis:get("tasks"):open_subagent(AP_IDS["{active_name}"]))"#),
        )
        .await;
        t.until("asking child view shows its approval modal", |s| s.contains("Allow once")).await;

        if active_name == "ap-a" {
            t.key(KeyCode::Char('y'), Modifiers::NONE);
            t.until("ap-a completes after allow", |s| {
                s.contains("alpha-wrote") && s.contains("Read-only — subagent completed")
            })
            .await;
            exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(AP_IDS["ap-b"]))"#).await;
            t.until("ap-b approval overlays ap-b", |s| s.contains("rejected-b.txt") && s.contains("Allow once")).await;
            t.key(KeyCode::Char('n'), Modifiers::NONE);
            t.until("reason input modal overlays ap-b", |s| s.contains("Tell the sub-agent why")).await;
            t.vt.type_str("unsafe path");
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until("ap-b finishes after deny reason", |s| {
                s.contains("beta-after-deny") && s.contains("Read-only — subagent completed")
            })
            .await;
            assert!(
                t.screen().contains("denied by the user: unsafe path"),
                "ap-b must be told the user's reason:\n{}",
                t.screen()
            );
        } else {
            t.key(KeyCode::Char('n'), Modifiers::NONE);
            t.until("reason input modal overlays ap-b", |s| s.contains("Tell the sub-agent why")).await;
            t.vt.type_str("unsafe path");
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until("ap-b finishes after deny reason", |s| {
                s.contains("beta-after-deny") && s.contains("Read-only — subagent completed")
            })
            .await;
            assert!(
                t.screen().contains("denied by the user: unsafe path"),
                "ap-b must be told the user's reason:\n{}",
                t.screen()
            );
            exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(AP_IDS["ap-a"]))"#).await;
            t.until("ap-a approval overlays ap-a", |s| s.contains("approved-a.txt") && s.contains("Allow once")).await;
            t.key(KeyCode::Char('y'), Modifiers::NONE);
            t.until("ap-a completes after allow", |s| {
                s.contains("alpha-wrote") && s.contains("Read-only — subagent completed")
            })
            .await;
        }

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("approved-a.txt").exists(), "approved child write must succeed");
        assert!(!cwd.join("rejected-b.txt").exists(), "rejected child write must not execute");
    })
    .await;
}

#[tokio::test]
async fn subagent_view_cancel_confirmation_decline_and_accept_readonly() {
    local(async {
        let mut gate = std::path::PathBuf::new();
        let parent_turns = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "name": "cancel-w",
                "description": "cancellable task",
                "prompt": "wait on gate",
                "wait": false
            } }] },
            { "text": "parent-idle" },
            { "text": "parent-after-cancel-notice" },
            { "text": "parent-still-usable" }
        ]);
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            30,
            |env| {
                gate = env.cwd.join("cancel-never.flag");
            },
        )
        .await;
        let child_turns = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!("while [ ! -f '{}' ]; do sleep 0.05; done", gate.display())
            } }] },
            { "text": "should-not-finish" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local scr = {scr}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    opts.no_session = true
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = scr }},
                            ["permissions"] = {{ enabled = false }},
                        }},
                    }}
                    local h = orig_start(opts)
                    CANCEL_ID = h:subagent_id()
                    return h
                end
                "#,
                scr = serde_json::to_string(&child_turns.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("spawn cancellable").await;
        t.until("parent idle after spawn", |s| s.contains("parent-idle")).await;

        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(CANCEL_ID))"#).await;
        t.until("cancellable view open", |s| s.contains("cancel-w") && s.contains("bash")).await;

        // Trigger Alt+x cancel confirmation, then decline with Esc -> keeps running.
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirmation dialog appears", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("declining cancel keeps child running with live composer", |s| {
            !s.contains("Cancel task?") && !s.contains("Read-only")
        })
        .await;

        // Trigger Alt+x again: Enter defaults to No (keeps running), then Alt+x + 'y' cancels.
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirmation dialog reappears", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("Enter on cancel confirm defaults to No", |s| !s.contains("Cancel task?") && !s.contains("Read-only"))
            .await;

        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirmation dialog opens for y", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("cancelled child becomes read-only", |s| {
            s.contains("Read-only — subagent cancelled") || s.contains("Cancelling subagent")
        })
        .await;
        t.until("finished cancelled reason settled", |s| s.contains("Read-only — subagent cancelled")).await;

        // Return to parent and verify parent composer remains usable.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("returned to parent and cancel notice settled", |s| {
            !s.contains("Read-only — subagent") && s.contains("parent-after-cancel-notice")
        })
        .await;
        t.idle().await;
        t.submit("after cancel").await;
        t.until("parent still responds", |s| s.contains("parent-still-usable")).await;

        // Non-cancellable workflow must neither enter Cancelling nor open cancel confirmation,
        // and a failing cancel callback must revert Cancelling rather than wedging the task.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "wf-nocancel", kind = "workflow", label = "nocancel-wf", phase = "scan" })
            ts:register({
                task_id = "wf-failcancel",
                kind = "workflow",
                label = "failcancel-wf",
                phase = "apply",
                callbacks = {
                    cancel = function()
                        error("cancel-boom")
                    end,
                },
            })
            assert(C.cordis:get("tasks"):open_task("wf-nocancel"))
            "#,
        )
        .await;
        t.until("nocancel-wf open", |s| s.contains("nocancel-wf")).await;
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("non-cancellable task warns without Cancelling", |s| {
            s.contains("cannot be stopped") && !s.contains("Cancel task?") && !s.contains("Cancelling")
        })
        .await;
        let nc_status: String = eval(&t.vt.host, r#"return C.cordis:get("tasks"):get("wf-nocancel").status"#).await;
        assert_eq!(nc_status, "running");

        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_task("wf-failcancel"))"#).await;
        t.until("failcancel-wf open", |s| s.contains("failcancel-wf")).await;
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirm shown for failcancel-wf", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("failed cancel reverts Cancelling and reports error", |s| {
            s.contains("Could not stop") && !s.contains("Cancelling")
        })
        .await;
        let fc_status: String = eval(&t.vt.host, r#"return C.cordis:get("tasks"):get("wf-failcancel").status"#).await;
        assert_eq!(fc_status, "running");

        // Also cover the `mare.subagent.cancel` returning `false` branch (no `callbacks.cancel`).
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            FAIL_CANCEL_SEEN = nil
            mare.subagent.cancel = function(sid)
                FAIL_CANCEL_SEEN = sid
                return false
            end
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() mare.task.sleep(60000); return nil end,
                    close = function() end,
                }
            end
            local ts = C.cordis:get("tasks")
            ts:register({
                task_id = "sub-failcancel",
                kind = "subagent",
                label = "failcancel-sub",
                subagent_id = "sid-failcancel",
            })
            assert(C.cordis:get("tasks"):open_task("sub-failcancel"))
            "#,
        )
        .await;
        t.until("failcancel-sub view open", |s| s.contains("Steer failcancel-sub")).await;
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirm shown for failcancel-sub", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("subagent.cancel=false reverts Cancelling and keeps view live", |s| {
            s.contains(r#"Could not stop "failcancel-sub""#)
                && s.contains("Steer failcancel-sub")
                && !s.contains("Cancelling")
        })
        .await;
        let seen_sid: String = eval(&t.vt.host, "return tostring(FAIL_CANCEL_SEEN)").await;
        assert_eq!(seen_sid, "sid-failcancel");
        let sc_status: String = eval(&t.vt.host, r#"return C.cordis:get("tasks"):get("sub-failcancel").status"#).await;
        assert_eq!(sc_status, "running");
        t.vt.type_str("still-steerable");
        t.until("child composer remains operable after cancel=false", |s| s.contains("still-steerable")).await;
    })
    .await;
}

#[tokio::test]
async fn subagent_view_live_streaming_before_completion_and_midstream_attach() {
    local(async {
        let mut t = Term::new(json!([]), 100, 28).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            local open_ev_tx, open_ev_rx = mare.task.channel()
            OPEN_EV_TX = open_ev_tx
            local fake_snap = {
                live = true,
                status = "running",
                messages = {},
                active_items = {
                    {
                        item_id = "msg-attach-1",
                        item = { type = "assistant_message", role = "assistant" },
                        content = { { kind = "text", text = "MIDSTREAM_ATTACH_PARTIAL" } },
                    },
                },
                queue = {},
            }
            mare.subagent.open_transcript = function(sub_id)
                return {
                    snapshot = function() return fake_snap end,
                    next_event = function()
                        local ev = open_ev_rx:recv()
                        return ev
                    end,
                    close = function() open_ev_tx:send(nil) end,
                }
            end
            C.cordis:emit("subagent/started", { subagent_id = "stream-sub-1", label = "stream-worker" })
            assert(C.cordis:get("tasks"):open_subagent("stream-sub-1"))
            "#,
        )
        .await;
        t.until("midstream baseline partial text visible immediately on open", |s| {
            s.contains("stream-worker") && s.contains("MIDSTREAM_ATTACH_PARTIAL")
        })
        .await;

        // Now emit live `item/started` (envelope item_id, nested item without inner item_id) + `item/delta` BEFORE `item/completed`.
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 1,
                name = "item/started",
                payload = {
                    item_id = "live-msg-2",
                    item = { type = "assistant_message", message = { role = "assistant" } },
                },
            })
            OPEN_EV_TX:send({
                kind = "event",
                seq = 2,
                name = "item/delta",
                payload = {
                    item_id = "live-msg-2",
                    kind = "text",
                    delta = "STREAM_PARTIAL_LIVE",
                },
            })
            "#,
        )
        .await;
        t.until("live streaming delta visible BEFORE item/completed", |s| s.contains("STREAM_PARTIAL_LIVE")).await;

        // Structured partial.content tool output for two concurrent tools must render BEFORE item/completed,
        // and item/completed must clean up the finished tool without disturbing the sibling live tool.
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 3,
                name = "item/started",
                payload = {
                    item_id = "tool-item-a",
                    item = { type = "tool_call", tool_call_id = "call-a", name = "bash", arguments = { command = "echo a" } },
                },
            })
            OPEN_EV_TX:send({
                kind = "event",
                seq = 4,
                name = "item/started",
                payload = {
                    item_id = "tool-item-b",
                    item = { type = "tool_call", tool_call_id = "call-b", name = "bash", arguments = { command = "echo b" } },
                },
            })
            OPEN_EV_TX:send({
                kind = "event",
                seq = 5,
                name = "item/delta",
                payload = {
                    item_id = "tool-item-a",
                    tool_call_id = "call-a",
                    kind = "tool_output",
                    delta = "",
                    partial = { content = { { type = "text", text = "STRUCTURED_OUT_A1" }, { type = "text", text = "STRUCTURED_OUT_A2" } } },
                },
            })
            OPEN_EV_TX:send({
                kind = "event",
                seq = 6,
                name = "item/delta",
                payload = {
                    item_id = "tool-item-b",
                    tool_call_id = "call-b",
                    kind = "tool_output",
                    delta = "DELTA_OUT_B1",
                },
            })
            "#,
        )
        .await;
        t.until("both live structured and delta tool outputs visible before completion", |s| {
            s.contains("STRUCTURED_OUT_A1") && s.contains("STRUCTURED_OUT_A2") && s.contains("DELTA_OUT_B1")
        })
        .await;

        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 7,
                name = "item/completed",
                payload = {
                    item_id = "tool-item-a",
                    item = { type = "tool_call", tool_call_id = "call-a", name = "bash" },
                },
            })
            "#,
        )
        .await;
        t.until("completed tool-a active streaming body removed while tool-b stays live", |s| {
            !s.contains("STRUCTURED_OUT_A1") && s.contains("DELTA_OUT_B1")
        })
        .await;

        // Consecutive cumulative raw-string partials where upstream provides delta MUST NOT duplicate output,
        // delta-less raw-string partial replaces cumulatively, and item/completed removes the active body.
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 8,
                name = "item/started",
                payload = {
                    item_id = "tool-item-c",
                    item = { type = "tool_call", tool_call_id = "call-c", name = "bash", arguments = { command = "run-stream" } },
                },
            })
            OPEN_EV_TX:send({
                kind = "event",
                seq = 9,
                name = "item/delta",
                payload = {
                    item_id = "tool-item-c",
                    tool_call_id = "call-c",
                    kind = "tool_output",
                    delta = "alpha-one",
                    partial = "alpha-one",
                },
            })
            "#,
        )
        .await;
        t.until("stage 1 raw-string partial streams live", |s| s.contains("alpha-one")).await;
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 10,
                name = "item/delta",
                payload = {
                    item_id = "tool-item-c",
                    tool_call_id = "call-c",
                    kind = "tool_output",
                    delta = "-two",
                    partial = "alpha-one-two",
                },
            })
            "#,
        )
        .await;
        t.until("stage 2 cumulative raw-string partial renders single alpha-one-two", |s| {
            s.contains("alpha-one-two")
        })
        .await;
        let s_raw = t.screen();
        assert_eq!(
            s_raw.matches("alpha-one-two").count(),
            1,
            "cumulative raw-string partial must appear once:\n{s_raw}"
        );
        assert!(
            !s_raw.contains("alpha-onealpha-one-two"),
            "cumulative raw-string partial must not duplicate prefix:\n{s_raw}"
        );
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 11,
                name = "item/delta",
                payload = {
                    item_id = "tool-item-c",
                    tool_call_id = "call-c",
                    kind = "tool_output",
                    partial = "alpha-replaced",
                },
            })
            "#,
        )
        .await;
        t.until("delta-less raw-string partial replaces cumulative output cleanly", |s| {
            s.contains("alpha-replaced") && !s.contains("alpha-one-two")
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            OPEN_EV_TX:send({
                kind = "event",
                seq = 12,
                name = "item/completed",
                payload = {
                    item_id = "tool-item-c",
                    item = { type = "tool_call", tool_call_id = "call-c", name = "bash", status = "completed" },
                },
            })
            "#,
        )
        .await;
        t.until("completed tool-c active streaming body removed while tool-b stays live", |s| {
            !s.contains("alpha-replaced") && s.contains("DELTA_OUT_B1")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn subagent_view_steer_correlation_event_first_duplicate_enter_and_mid_edit() {
    local(async {
        let mut t = Term::new(json!([]), 100, 28).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local orig_clear = mare.ui.transcript_clear_draft
            DEFER_CLEAR = false
            PENDING_CLEARS = {}
            mare.ui.transcript_clear_draft = function(vid, rev)
                if DEFER_CLEAR then
                    PENDING_CLEARS[#PENDING_CLEARS + 1] = { vid, rev }
                    return
                end
                return orig_clear(vid, rev)
            end
            FLUSH_DEFERRED_CLEARS = function()
                DEFER_CLEAR = false
                for _, item in ipairs(PENDING_CLEARS) do
                    orig_clear(item[1], item[2])
                end
                PENDING_CLEARS = {}
            end
            STEER_LOG = {}
            NEXT_ACCEPT = true
            local ev_tx, ev_rx = mare.task.channel()
            EV_TX = ev_tx
            RECEIPT_TX, RECEIPT_RX = mare.task.channel()
            local ts = C.cordis:get("tasks")
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() return ev_rx:recv() end,
                    close = function() ev_tx:send(nil) end,
                }
            end
            ts:register({
                task_id = "t-steer-race",
                kind = "subagent",
                label = "steer-race-w",
                subagent_id = "sub-steer-race",
                cancellable = true,
                callbacks = {
                    steer = function(tid, text, opts)
                        local cid = opts and opts.client_id or nil
                        STEER_LOG[#STEER_LOG + 1] = { text = text, client_id = cid }
                        if not NEXT_ACCEPT then
                            NEXT_ACCEPT = true
                            return { accepted = false, error = "transient error" }
                        end
                        if #STEER_LOG == 1 then
                            -- Case 1: event-first (`queue/changed` arrives BEFORE receipt returns!).
                            EV_TX:send({
                                kind = "event",
                                seq = 10,
                                name = "queue/changed",
                                payload = {
                                    items = { { input_id = "inp-1", client_id = cid, lane = "steer", text = text } },
                                    action = "enqueued",
                                },
                            })
                        end
                        return RECEIPT_RX:recv()
                    end,
                },
            })
            assert(C.cordis:get("tasks"):open_task("t-steer-race"))
            "#,
        )
        .await;
        t.until("steer-race-w open", |s| s.contains("Steer steer-race-w")).await;

        // Type first steer and press Enter TWICE before receipt resolves (duplicate Enter guard).
        t.vt.type_str("race-steer-one");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("event-first queued steer shown without duplicate sending block", |s| {
            s.contains("[queued steer]") && s.contains("race-steer-one")
        })
        .await;
        let s1 = t.screen();
        let body1 = s1.split("Parent: idle").next().unwrap_or(&s1);
        assert!(!body1.contains("[sending…]"), "event-first queue/changed must clear [sending…] via client_id:\n{s1}");
        assert_eq!(body1.matches("race-steer-one").count(), 1, "event-first steer must render only once in transcript:\n{s1}");
        let log_n: usize = eval(&t.vt.host, "return #STEER_LOG").await;
        assert_eq!(log_n, 1, "duplicate Enter on same draft revision must not re-submit");

        // Mid-submit edit while steer #1 receipt is still unreturned -> new revision submits independently.
        t.vt.type_str(" edited-two");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("edited second revision submits and shows sending state", |s| {
            s.contains("[sending…]") && s.contains("race-steer-one edited-two")
        })
        .await;
        let log_n2: usize = eval(&t.vt.host, "return #STEER_LOG").await;
        assert_eq!(log_n2, 2, "edited draft revision must submit independently");

        // Resolve both receipts cleanly (receipt-first for #2, followed by queue/changed).
        exec(
            &t.vt.host,
            r#"
            RECEIPT_TX:send({ accepted = true, input_id = "inp-1", client_id = STEER_LOG[1].client_id })
            RECEIPT_TX:send({ accepted = true, input_id = "inp-2", client_id = STEER_LOG[2].client_id })
            "#,
        )
        .await;
        t.step().await;
        exec(
            &t.vt.host,
            r#"
            EV_TX:send({
                kind = "event",
                seq = 11,
                name = "queue/changed",
                payload = {
                    items = {
                        { input_id = "inp-1", client_id = STEER_LOG[1].client_id, lane = "steer", text = "race-steer-one" },
                        { input_id = "inp-2", client_id = STEER_LOG[2].client_id, lane = "steer", text = "race-steer-one edited-two" },
                    },
                    action = "enqueued",
                },
            })
            "#,
        )
        .await;
        t.until("receipt-first #2 reconciles cleanly to single [queued steer]", |s| {
            !s.contains("[sending…]") && s.contains("race-steer-one edited-two")
        })
        .await;

        // Post-receipt / pre-clear duplicate Enter race: defer draft clear, submit steer #3,
        // wait until receipt #3 returns BEFORE draft clears, then press Enter again with same revision.
        exec(&t.vt.host, "DEFER_CLEAR = true").await;
        t.vt.type_str("post-receipt-pre-clear");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("steer #3 sending state shown before receipt", |s| {
            s.contains("[sending…]") && s.contains("post-receipt-pre-clear")
        })
        .await;
        exec(
            &t.vt.host,
            "RECEIPT_TX:send({ accepted = true, input_id = 'inp-3', client_id = STEER_LOG[3].client_id })",
        )
        .await;
        t.until_vt("deferred clear captured", |t| {
            t.vt.host.lua().load("return #PENDING_CLEARS == 1").eval::<bool>().unwrap_or(false)
        })
        .await;
        // Same draft revision is STILL in composer -> second Enter must NOT submit again!
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let log_n3: usize = eval(&t.vt.host, "return #STEER_LOG").await;
        assert_eq!(log_n3, 3, "same revision must not re-submit between receipt and editor clear");

        // Applying the clear allows subsequent edited/new submission, and a failed receipt releases retry.
        exec(&t.vt.host, "FLUSH_DEFERRED_CLEARS()").await;
        t.until("deferred clear empties composer", |s| !s.contains("› post-receipt-pre-clear")).await;
        exec(&t.vt.host, "NEXT_ACCEPT = false").await;
        t.vt.type_str("retry-after-fail");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("failed steer #4 rejected and cleared pending guard", |t| {
            t.vt.host
                .lua()
                .load("return #STEER_LOG == 4 and NEXT_ACCEPT == true")
                .eval::<bool>()
                .unwrap_or(false)
        })
        .await;
        assert!(t.screen().contains("› retry-after-fail"), "failed steer must preserve draft:\n{}", t.screen());
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("retry #5 logged", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 5").eval::<bool>().unwrap_or(false)
        })
        .await;
        exec(
            &t.vt.host,
            "RECEIPT_TX:send({ accepted = true, input_id = 'inp-5', client_id = STEER_LOG[5].client_id })",
        )
        .await;
        t.until("retry on preserved same revision succeeds after prior rejection", |s| {
            s.contains("Steer steer-race-w")
        })
        .await;
        let log_n5: usize = eval(&t.vt.host, "return #STEER_LOG").await;
        assert_eq!(log_n5, 5, "failed receipt must release revision guard so retry submits");

        // Session reset with child view CLOSED must still clear submitted_revisions_by_view,
        // and reset with child view OPEN must close the view and clear per-view state.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({
                task_id = "t-reset-same",
                kind = "subagent",
                label = "reset-w",
                subagent_id = "sub-reset-same",
                callbacks = {
                    steer = function(tid, text, opts)
                        STEER_LOG[#STEER_LOG + 1] = { text = text, client_id = opts and opts.client_id }
                        return { accepted = true, input_id = "inp-reset-" .. #STEER_LOG }
                    end,
                },
            })
            assert(C.cordis:get("tasks"):open_task("t-reset-same"))
            "#,
        )
        .await;
        t.until("reset-w view open", |s| s.contains("Steer reset-w")).await;
        exec(&t.vt.host, "DEFER_CLEAR = true").await;
        t.vt.type_str("pre-reset-steer");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("pre-reset steer logged", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 6").eval::<bool>().unwrap_or(false)
        })
        .await;
        // Close child view via Esc BEFORE resetting session (M.current() == nil).
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("closed reset-w before session reset", |s| !s.contains("Steer reset-w")).await;
        exec(
            &t.vt.host,
            r#"
            DEFER_CLEAR = false
            PENDING_CLEARS = {}
            C.cordis:emit("session/new", {})
            local ts = C.cordis:get("tasks")
            ts:register({
                task_id = "t-reset-same",
                kind = "subagent",
                label = "reset-w",
                subagent_id = "sub-reset-same",
                callbacks = {
                    steer = function(tid, text, opts)
                        STEER_LOG[#STEER_LOG + 1] = { text = text, client_id = opts and opts.client_id }
                        return { accepted = true, input_id = "inp-reset-" .. #STEER_LOG }
                    end,
                },
            })
            assert(C.cordis:get("tasks"):open_task("t-reset-same"))
            "#,
        )
        .await;
        t.until("re-opened reset-w after closed-view reset", |s| {
            s.contains("reset-w · running") && s.contains("pre-reset-steer")
        })
        .await;
        // Re-submit on the exact same view_id and same un-cleared revision after closed-view reset!
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("reset while closed cleared revision guard", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 7").eval::<bool>().unwrap_or(false)
        })
        .await;
        // Now trigger session/new while child view IS OPEN -> view closes and state resets.
        exec(&t.vt.host, r#"C.cordis:emit("session/new", {})"#).await;
        t.until("open child view closes on session reset", |s| !s.contains("reset-w · running")).await;

        // Cross-reset in-flight steering receipts (both rejected and accepted) must be discarded by session_gen
        // so they neither clear the new session's revision guard nor wipe its draft.
        exec(
            &t.vt.host,
            r#"
            OLD_FAIL_TX, OLD_FAIL_RX = mare.task.channel()
            NEW_FAIL_TX, NEW_FAIL_RX = mare.task.channel()
            OLD_OK_TX, OLD_OK_RX = mare.task.channel()
            NEW_OK_TX, NEW_OK_RX = mare.task.channel()
            ACTIVE_RX = OLD_FAIL_RX
            function REGISTER_INFLIGHT_RESET_TASK()
                local ts = C.cordis:get("tasks")
                ts:register({
                    task_id = "t-reset-same",
                    kind = "subagent",
                    label = "reset-w",
                    subagent_id = "sub-reset-same",
                    callbacks = {
                        steer = function(tid, text, opts)
                            STEER_LOG[#STEER_LOG + 1] = { text = text, client_id = opts and opts.client_id }
                            return ACTIVE_RX:recv()
                        end,
                    },
                })
                assert(C.cordis:get("tasks"):open_task("t-reset-same"))
            end
            REGISTER_INFLIGHT_RESET_TASK()
            "#,
        )
        .await;
        t.until("re-opened reset-w for cross-reset in-flight receipt test", |s| s.contains("Steer reset-w")).await;
        t.vt.type_str("stale-fail-draft");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("old session steer #8 in flight", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 8").eval::<bool>().unwrap_or(false)
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            C.cordis:emit("session/new", {})
            ACTIVE_RX = NEW_FAIL_RX
            REGISTER_INFLIGHT_RESET_TASK()
            "#,
        )
        .await;
        t.until("new session opened same view_id with preserved draft", |s| {
            s.contains("reset-w · running") && s.contains("stale-fail-draft")
        })
        .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("new session steer #9 in flight with same view_id and revision", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 9").eval::<bool>().unwrap_or(false)
        })
        .await;
        exec(
            &t.vt.host,
            r#"OLD_FAIL_TX:send({ accepted = false, error = "stale reject from prior session" })"#,
        )
        .await;
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let log_n9: usize = eval(&t.vt.host, "return #STEER_LOG").await;
        assert_eq!(
            log_n9, 9,
            "stale rejected receipt from previous session must not clear new session revision guard"
        );
        exec(
            &t.vt.host,
            r#"NEW_FAIL_TX:send({ accepted = true, input_id = "inp-new-9", client_id = STEER_LOG[9].client_id })"#,
        )
        .await;
        t.until("new session steer #9 receipt clears composer", |s| {
            s.contains("Steer reset-w") && !s.contains("› stale-fail-draft")
        })
        .await;

        // Also ensure a stale accepted receipt from a prior session cannot clear the new session's draft.
        exec(
            &t.vt.host,
            r#"
            C.cordis:emit("session/new", {})
            ACTIVE_RX = OLD_OK_RX
            REGISTER_INFLIGHT_RESET_TASK()
            "#,
        )
        .await;
        t.until("re-opened reset-w for stale accepted receipt test", |s| s.contains("Steer reset-w")).await;
        t.vt.type_str("stale-ok-draft");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("old session steer #10 in flight", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 10").eval::<bool>().unwrap_or(false)
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            C.cordis:emit("session/new", {})
            ACTIVE_RX = NEW_OK_RX
            REGISTER_INFLIGHT_RESET_TASK()
            "#,
        )
        .await;
        t.until("new session opened same view_id preserving stale-ok-draft", |s| {
            s.contains("reset-w · running") && s.contains("stale-ok-draft")
        })
        .await;
        exec(
            &t.vt.host,
            r#"OLD_OK_TX:send({ accepted = true, input_id = "inp-stale-ok", client_id = STEER_LOG[10].client_id })"#,
        )
        .await;
        t.step().await;
        assert!(
            t.screen().contains("› stale-ok-draft"),
            "stale accepted receipt from prior session must not clear new session draft:\n{}",
            t.screen()
        );
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("new session submits stale-ok-draft after discarding stale ok receipt", |t| {
            t.vt.host.lua().load("return #STEER_LOG == 11").eval::<bool>().unwrap_or(false)
        })
        .await;
        exec(
            &t.vt.host,
            r#"NEW_OK_TX:send({ accepted = true, input_id = "inp-new-11", client_id = STEER_LOG[11].client_id })"#,
        )
        .await;
        t.until("new session steer #11 receipt clears stale-ok-draft", |s| {
            s.contains("Steer reset-w") && !s.contains("› stale-ok-draft")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn subagent_view_composer_cursor_movement_and_modal_cursor_suppression() {
    local(async {
        let mut t = Term::new(json!([]), 100, 28).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() mare.task.sleep(60000); return nil end,
                    close = function() end,
                }
            end
            ts:register({ task_id = "t-cur", kind = "subagent", label = "cursor-w", subagent_id = "sub-cur", cancellable = true })
            assert(C.cordis:get("tasks"):open_task("t-cur"))
            "#,
        )
        .await;
        t.until("cursor-w view open", |s| s.contains("Steer cursor-w")).await;

        t.vt.type_str("abcd");
        t.until("abcd typed in child composer", |s| s.contains("abcd")).await;
        let (r0, c0) = t.parser.screen().cursor_position();

        // Moving Left/Right inside composer without changing line text must update terminal cursor coordinates.
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        let (r_left, c_left) = t.parser.screen().cursor_position();
        assert_eq!((r_left, c_left), (r0, c0 - 2), "Left arrow must move terminal cursor left");

        t.key(KeyCode::Right, Modifiers::NONE);
        t.step().await;
        let (r_right, c_right) = t.parser.screen().cursor_position();
        assert_eq!((r_right, c_right), (r0, c0 - 1), "Right arrow must move terminal cursor right");

        // Opening a non-input Confirm modal (`Alt+x`) focuses the selected button instead of
        // leaking the composer cursor position.
        t.key(KeyCode::Char('x'), Modifiers::ALT);
        t.until("cancel confirm modal opens", |s| s.contains("Cancel task?")).await;
        assert!(
            !t.parser.screen().hide_cursor() && t.parser.screen().cursor_position() != (r_right, c_right),
            "Confirm modal must focus the selected button rather than leaking composer cursor"
        );

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("modal dismissed", |s| !s.contains("Cancel task?")).await;
        assert!(!t.parser.screen().hide_cursor(), "cursor must become visible again after modal closes");
        assert_eq!(t.parser.screen().cursor_position(), (r_right, c_right));
    })
    .await;
}

/// Issue #779: custom child headers in `tasks/view.lua` render live generated key help below the
/// header row, hiding composer-captured printable keys (`g`/`G`/`/`) while editable and keeping
/// child composer text input functional, then revealing read-only shortcuts once finished.
#[tokio::test]
async fn subagent_view_dynamic_header_keys_and_editable_typing_repro_779() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 120, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            mare.subagent = mare.subagent or {}
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() mare.task.sleep(60000); return nil end,
                    close = function() end,
                }
            end
            ts:register({ task_id = "t-hdr", kind = "subagent", label = "hdr-worker", subagent_id = "sub-hdr", cancellable = true })
            assert(ts:open_task("t-hdr"))
            "#,
        )
        .await;

        t.until("custom header + dynamic key help render together", |s| {
            s.contains("hdr-worker")
                && s.contains("Esc/Alt+↑ parent")
                && s.contains("Alt+←/Alt+→ sibling")
                && s.contains("Alt+X cancel")
                && s.contains("↑/↓ PgUp/PgDn Home/End")
        })
        .await;
        let editable_screen = t.screen();
        assert!(
            !editable_screen.contains("g/G") && !editable_screen.contains("/ search"),
            "editable composer captures printable g/G// so help must not advertise them:\n{editable_screen}"
        );

        // Printable keys (`g`, `/`, `q`) type into the child composer cleanly rather than running view actions.
        t.vt.type_str("g/qhello");
        t.until("printable text enters child composer", |s| s.contains("g/qhello")).await;

        // Rebinding `tasks.cancel` and `tasks.parent` to reachable non-text keys updates child header help.
        exec(
            &t.vt.host,
            r#"
            mare.keymap.set("transcript", "<M-c>", "tasks.cancel")
            mare.keymap.set("transcript", "<M-p>", "tasks.parent")
            "#,
        )
        .await;
        t.until("header updates for custom cancel/parent bindings", |s| {
            s.contains("Alt+C cancel") && s.contains("Alt+P parent")
        })
        .await;

        // Once the child finishes, read-only mode reveals `g/G` and `/ search`.
        exec(&t.vt.host, r#"C.cordis:get("tasks"):finish("t-hdr", "completed")"#).await;
        t.until("read-only view reveals g/G and / search", |s| {
            s.contains("Read-only — subagent completed") && s.contains("g/G") && s.contains("/ search")
        })
        .await;
    })
    .await;
}

/// Issue #780: `Alt+Left` / `Alt+Right` outside `/agents` scopes siblings to the active parent
/// context in active dock order (including workflows, excluding finished tasks and unrelated parents),
/// and ignores stale `/agents` history when opened from the dock.
#[tokio::test]
async fn subagent_view_alt_arrow_scopes_siblings_and_dock_order_repro_780() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 120, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            mare.subagent = mare.subagent or {}
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() mare.task.sleep(60000); return nil end,
                    close = function() end,
                }
            end
            ts:register({ task_id = "t-old", kind = "subagent", label = "old-finished", subagent_id = "sub-old" })
            ts:finish("t-old", "completed")

            ts:register({ task_id = "solo-1", kind = "subagent", label = "solo-one", subagent_id = "s-solo-1" })
            ts:register({ task_id = "wf-a", kind = "workflow", label = "wf-alpha", phase = "plan" })
            ts:register({ task_id = "wf-a1", kind = "subagent", label = "a-first", subagent_id = "s-a1", parent_id = "wf-a" })
            ts:register({ task_id = "wf-a2", kind = "subagent", label = "a-waiting", subagent_id = "s-a2", parent_id = "wf-a", waiting = true, waiting_reason = "Waiting" })
            ts:register({ task_id = "wf-a-done", kind = "subagent", label = "a-finished", subagent_id = "s-ad", parent_id = "wf-a" })
            ts:finish("wf-a-done", "completed")

            ts:register({ task_id = "wf-b", kind = "workflow", label = "wf-beta", phase = "run" })
            ts:register({ task_id = "wf-b1", kind = "subagent", label = "b-only", subagent_id = "s-b1", parent_id = "wf-b" })
            ts:register({ task_id = "solo-2", kind = "subagent", label = "solo-two", subagent_id = "s-solo-2" })
            "#,
        )
        .await;

        // 1. Children inside `wf-a` cycle ONLY between active `wf-a1` and `wf-a2`.
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_task("wf-a1", { from_agents = false }))"#).await;
        t.until("wf-a1 opens", |s| s.contains("Steer a-first")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("Alt+Right moves to sibling a-waiting inside wf-a", |s| s.contains("Steer a-waiting")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("Alt+Right wraps back to a-first without crossing to wf-b, solo, or finished", |s| {
            s.contains("Steer a-first")
        })
        .await;

        // 2. Single active child inside `wf-b` stays scoped to `wf-b`.
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_task("wf-b1", { from_agents = false }))"#).await;
        t.until("wf-b1 opens", |s| s.contains("Steer b-only")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.step().await;
        assert!(t.screen().contains("Steer b-only"), "single workflow child must stay scoped:\n{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("wf-b1 closes", |s| !s.contains("Steer b-only")).await;

        // 3. Root tasks step in dock root order (`wf-alpha` -> `wf-beta` -> `solo-one` -> `solo-two`),
        // never descending into children or finished `old-finished`.
        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_task("wf-a", { from_agents = false }))"#).await;
        t.until("wf-alpha workflow opens", |s| s.contains("Workflow overview") && s.contains("wf-alpha")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("steps to wf-beta", |s| s.contains("Workflow overview") && s.contains("wf-beta")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("steps to solo-one", |s| s.contains("Steer solo-one")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("steps to solo-two", |s| s.contains("Steer solo-two")).await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("wraps back to wf-alpha", |s| s.contains("Workflow overview") && s.contains("wf-alpha")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("root view closes", |s| !s.contains("Workflow overview")).await;

        // 4. Stale /agents visit on `solo-one` closed with Ctrl+T must not hijack Esc when later
        // opened from the dock.
        exec(&t.vt.host, r#"C.cordis:emit("subagent/started", { subagent_id = "s-solo-1", label = "solo-one" })"#).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("/agents opens", |s| s.contains("Agents") && s.contains("solo-one")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("solo-one opens from /agents", |s| s.contains("Esc list") && s.contains("Steer solo-one")).await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("Ctrl+T closes /agents child view", |s| !s.contains("Steer solo-one")).await;

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused", |s| s.contains("Enter to view")).await;
        // Navigate to `solo-one` in dock and open it.
        for _ in 0..8 {
            if t.screen().lines().any(|l| l.contains("▸") && l.contains("solo-one")) {
                break;
            }
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        assert!(t.screen().lines().any(|l| l.contains("▸") && l.contains("solo-one")), "{}", t.screen());
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("solo-one opens from dock", |s| s.contains("parent") && s.contains("Steer solo-one")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc returns focus to dock instead of reopening /agents", |s| {
            !s.contains("Steer solo-one")
                && !s.contains("sessions (/resume)")
                && s.lines().any(|l| l.contains("▸") && l.contains("solo-one"))
        })
        .await;
    })
    .await;
}
