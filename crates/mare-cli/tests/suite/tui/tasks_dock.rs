//! TUI tests for #24 (task dock, scrollback summaries, coalescing, layout),
//! #25 (open child session view, steer, approval routing, cancel, read-only, Esc return),
//! and #427 (post-turn background child approval working line & queue isolation).

use super::*;

#[tokio::test]
async fn foreground_subagent_renders_in_dock_and_commits_single_summary_line() {
    local(async {
        let mut gate_file = std::path::PathBuf::new();
        let parent_turns = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "name": "explorer",
                "type": "general",
                "description": "map the crate layout",
                "prompt": "inspect layout",
                "wait": true
            } }] },
            { "text": "parent-done" }
        ]);
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            30,
            |env| {
                gate_file = env.cwd.join("fg-release.flag");
            },
        )
        .await;
        let child_turns = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!("while [ ! -f '{}' ]; do sleep 0.02; done; echo fg-released", gate_file.display())
            } }] },
            { "text": "child-answer" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local child_script = {child_script}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    opts.no_session = true
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = child_script }},
                            ["permissions"] = {{ enabled = false }},
                        }},
                    }}
                    return orig_start(opts)
                end
                "#,
                child_script = serde_json::to_string(&child_turns.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("go").await;
        t.until("dock shows live foreground subagent with tool count and action", |s| {
            s.contains("explorer") && s.contains("bash") && s.contains("1 tool")
        })
        .await;
        assert!(
            !t.screen().contains("Subagent("),
            "foreground subagent must not render raw Subagent( card:\n{}",
            t.screen()
        );

        std::fs::write(&gate_file, "go").unwrap();
        t.idle().await;
        let hist = t.history();
        assert!(hist.contains("✓ Agent map the crate layout"), "scrollback must contain single summary line:\n{hist}");
        assert!(!hist.contains("Subagent("), "scrollback must not contain Subagent(:\n{hist}");
        assert!(!hist.contains("[subagent"), "scrollback must not contain [subagent notice:\n{hist}");
    })
    .await;
}

#[tokio::test]
async fn opening_child_from_dock_steers_and_returns_cleanly() {
    local(async {
        let mut gate_file = std::path::PathBuf::new();
        let parent_turns = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "name": "worker-a",
                "description": "background task",
                "prompt": "do work",
                "wait": false
            } }] },
            { "text": "parent-continued" },
            { "text": "parent-noted" }
        ]);
        let mut t = Term::with_all_builtins(
            parent_turns,
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            30,
            |env| {
                gate_file = env.cwd.join("steer-release.flag");
            },
        )
        .await;
        let child_turns = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": format!("while [ ! -f '{}' ]; do sleep 0.02; done; echo steer-released", gate_file.display())
            } }] },
            { "text": "child-after-steer" }
        ]);
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local child_script = {child_script}
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = child_script }},
                            ["permissions"] = {{ enabled = false }},
                        }},
                    }}
                    return orig_start(opts)
                end
                "#,
                child_script = serde_json::to_string(&child_turns.to_string()).unwrap(),
            ),
        )
        .await;

        t.submit("start worker").await;
        t.until("dock shows worker-a", |s| s.contains("worker-a") && s.contains("bash")).await;

        // Keep a draft in main editor, cross bottom edge with <Down> into dock, open worker-a.
        t.vt.type_str("main draft");
        t.step().await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused from bottom line of editor", |s| s.contains("Enter to view")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("child session view open with composer", |s| {
            s.contains("worker-a") && s.contains("bash") && !s.contains("main draft")
        })
        .await;

        // Type steer in child view and submit.
        t.vt.type_str("focus on tests");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("steer echoed in child view", |s| s.contains("focus on tests")).await;

        std::fs::write(&gate_file, "go").unwrap();
        t.until("child view shows read-only reason once finished", |s| {
            s.contains("child-after-steer") && s.contains("Read-only — subagent completed")
        })
        .await;

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("main screen restored with main draft intact", |s| s.contains("main draft")).await;
        assert_eq!(t.vt.editor_text(), "main draft");
    })
    .await;
}

#[tokio::test]
async fn below_editor_placement_coexists_with_above_editor_todo_and_fallback_when_tasks_disabled() {
    local(async {
        let mut t = Term::new(json!([]), 100, 28).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_widget("todo-strip", "above-editor", mare.ui.Line("ABOVE_TODO_ITEM_1"))
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "wf-1", kind = "workflow", label = "deploy workflow", phase = "plan", cancellable = true })
            ts:register({ task_id = "wf-m1", parent_id = "wf-1", kind = "subagent", label = "scanner", subagent_id = "sub-m1", cancellable = true })
            "#,
        )
        .await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "sub-alone", "label": "lone-worker" })).await;
        t.until("above todo and below dock both visible", |s| {
            s.contains("ABOVE_TODO_ITEM_1")
                && s.contains("deploy workflow")
                && s.contains("scanner")
                && s.contains("lone-worker")
        })
        .await;
        let screen = t.screen();
        let todo_row = screen.lines().position(|l| l.contains("ABOVE_TODO_ITEM_1")).unwrap();
        let editor_top = screen.lines().position(|l| l.contains("│ ❯ ")).unwrap().saturating_sub(1);
        let editor_bot = screen
            .lines()
            .enumerate()
            .skip(editor_top + 1)
            .find(|(_, l)| l.contains("╰─"))
            .map(|(i, _)| i)
            .unwrap();
        let dock_wf = screen.lines().position(|l| l.contains("deploy workflow")).unwrap();
        let dock_lone = screen.lines().position(|l| l.contains("lone-worker")).unwrap();
        let status_row = screen.lines().position(|l| l.contains("Faux Echo")).unwrap();
        assert!(todo_row < editor_top, "todo strip stays above editor:\n{screen}");
        assert!(
            editor_bot < status_row && status_row < dock_wf && dock_wf < dock_lone,
            "status renders between editor and task dock:\n{screen}"
        );
        drop(t);

        // With `tasks` disabled, `agent-approvals` renders its fallback line below editor.
        let mut fb = Term::with(
            json!([]),
            json!({ "reduce_motion": true, "plugins": { "tasks": { "enabled": false } } }),
            90,
            24,
        )
        .await;
        fb.vt.host.emit_json("agent/approval-queue", json!({ "pending": [{ "subagent_id": "f1", "label": "fallback-worker" }] })).await;
        fb.until("fallback line renders below editor", |s| s.contains("approval needed: fallback-worker")).await;
        let fb_screen = fb.screen();
        let fb_top = fb_screen.lines().position(|l| l.contains("│ ❯ ")).unwrap().saturating_sub(1);
        let fb_bot = fb_screen
            .lines()
            .enumerate()
            .skip(fb_top + 1)
            .find(|(_, l)| l.contains("╰─"))
            .map(|(i, _)| i)
            .unwrap();
        let fb_line = fb_screen.lines().position(|l| l.contains("approval needed: fallback-worker")).unwrap();
        let fb_status = fb_screen.lines().position(|l| l.contains("Faux Echo")).unwrap();
        assert!(
            fb_bot < fb_status && fb_status < fb_line,
            "fallback line sits below status row:\n{fb_screen}"
        );
        drop(fb);

        // Live reload toggling `tasks` on -> off -> on preserves active subtasks and queued waiting approvals across handoff.
        let mut rel = Term::build(json!([]), json!({}), json!({}), 90, 24, |env| {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(
                env.config_dir().join("init.lua"),
                r#"mare.setup { plugins = { tasks = { enabled = true } } }"#,
            )
            .unwrap();
        })
        .await;
        exec(
            &rel.vt.host,
            r#"
            REL_CHILD = mare.subagent.start({
                prompt = "hold",
                name = "active-worker",
                config = {
                    model = "faux/echo",
                    plugins = {
                        ["provider-faux"] = { script_json = '[{"text":"done","delay_ms":15000}]' },
                        ["permissions"] = { enabled = false },
                    },
                },
            })
            "#,
        )
        .await;
        rel.vt
            .host
            .emit_json(
                "agent/approval-queue",
                json!({ "pending": [{ "subagent_id": "r1", "label": "reload-worker" }] }),
            )
            .await;
        rel.until("tasks dock shows active-worker and reload-worker while fallback stays hidden", |s| {
            s.contains("! reload-worker")
                && s.contains("active-worker")
                && !s.contains("approval needed: reload-worker")
        })
        .await;

        let init_path = rel._env.config_dir().join("init.lua");
        std::fs::write(&init_path, r#"mare.setup { plugins = { tasks = { enabled = false } } }"#).unwrap();
        rel.vt.host.reload_config().await.unwrap();
        rel.until("unloading tasks exposes agent-approvals fallback immediately", |s| {
            s.contains("approval needed: reload-worker") && !s.contains("active-worker")
        })
        .await;

        // Enqueue an additional waiting approval strictly while `tasks` is disabled.
        rel.vt
            .host
            .emit_json(
                "agent/approval-queue",
                json!({ "pending": [
                    { "subagent_id": "r1", "label": "reload-worker" },
                    { "subagent_id": "r2", "label": "queued-while-off" }
                ] }),
            )
            .await;
        rel.until("fallback line counts second queued approval while tasks is off", |s| {
            s.contains("approval needed: reload-worker (+1)")
        })
        .await;

        std::fs::write(&init_path, r#"mare.setup { plugins = { tasks = { enabled = true } } }"#).unwrap();
        rel.vt.host.reload_config().await.unwrap();
        rel.until(
            "re-enabling tasks restores active-worker and both waiting approvals in dock and clears fallback",
            |s| {
                s.contains("! reload-worker")
                    && s.contains("! queued-while-off")
                    && s.contains("active-worker")
                    && !s.contains("approval needed:")
            },
        )
        .await;
        exec(&rel.vt.host, "if REL_CHILD then REL_CHILD:cancel() end").await;

        // Real session switch (`/new`, whose `session/new` / `session/changed` omit `session_epoch`) while
        // `tasks` is disabled clears retained origins AND updates `agent-approvals`'s `cur_epoch` so
        // post-switch approvals carrying the new live kernel epoch are accepted and handed off on reload.
        expose(&rel.vt.host);
        let (s1, e1): (String, String) =
            eval(&rel.vt.host, r#"local i = C.cordis:get("session"):info(); return i.session_id, i.session_epoch"#)
                .await;
        std::fs::write(&init_path, r#"mare.setup { plugins = { tasks = { enabled = false } } }"#).unwrap();
        rel.vt.host.reload_config().await.unwrap();
        rel.until("tasks unloaded again leaving fallback approvals", |s| {
            s.contains("approval needed: reload-worker (+1)")
        })
        .await;
        exec(
            &rel.vt.host,
            r#"
            NEW_SEEN = 0
            local unsub
            unsub = C.cordis:on("session/new", function()
                NEW_SEEN = NEW_SEEN + 1
                if unsub then unsub() end
            end)
            "#,
        )
        .await;
        rel.submit("/new").await;
        rel.until("real /new clears agent-approvals fallback", |s| !s.contains("approval needed:")).await;
        rel.until_vt("real /new finishes emitting session/new", |t| {
            t.vt.host.lua().load("return NEW_SEEN >= 1").eval::<bool>().unwrap_or(false)
        })
        .await;
        let (s2, e2): (String, String) =
            eval(&rel.vt.host, r#"local i = C.cordis:get("session"):info(); return i.session_id, i.session_epoch"#)
                .await;
        assert_ne!(s2, s1, "real /new must switch session_id");
        assert_ne!(e2, e1, "real /new must advance kernel session_epoch");

        rel.vt
            .host
            .emit_json(
                "agent/approval-queue",
                json!({ "pending": [
                    { "subagent_id": "stale-1", "label": "stale-e1-worker", "parent_session_id": s1, "parent_session_epoch": e1 },
                    { "subagent_id": "new-2", "label": "post-switch-e2-worker", "parent_session_id": s2, "parent_session_epoch": e2 }
                ] }),
            )
            .await;
        rel.until("fallback accepts new live epoch E2 while rejecting stale E1", |s| {
            s.contains("approval needed: post-switch-e2-worker")
                && !s.contains("stale-e1-worker")
                && !s.contains("(+1)")
        })
        .await;

        std::fs::write(&init_path, r#"mare.setup { plugins = { tasks = { enabled = true } } }"#).unwrap();
        rel.vt.host.reload_config().await.unwrap();
        rel.until("reloading tasks hands off post-switch E2 approval without stale entries", |s| {
            s.contains("! post-switch-e2-worker")
                && !s.contains("stale-e1-worker")
                && !s.contains("reload-worker")
                && !s.contains("queued-while-off")
                && !s.contains("approval needed:")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn below_editor_scrolls_seven_tasks_preserves_pinned_approval_and_pure_down_navigation() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "wf-fold", kind = "workflow", label = "fold-group", phase = "verify", cancellable = true })
            ts:register({ task_id = "wf-child-wait", parent_id = "wf-fold", kind = "subagent", label = "wait-in-wf", subagent_id = "s-wait", cancellable = true })
            for i = 1, 5 do
                ts:register({ task_id = "s-" .. i, kind = "subagent", label = "bg-task-" .. i, subagent_id = "sub-" .. i, cancellable = true })
            end
            "#,
        )
        .await;
        t.vt.host.emit_json("agent/approval-queue", json!({ "pending": [{ "subagent_id": "s-wait", "label": "wait-in-wf" }] })).await;
        t.until("unfocused dock caps to 5 task rows plus down-more bar", |s| {
            s.contains("! wait-in-wf") && s.contains("↓ 2 more · ↓ to scroll")
        })
        .await;
        let unfocus = t.screen();
        assert!(unfocus.contains("fold-group"), "{unfocus}");
        assert!(!unfocus.contains("bg-task-5"), "7th task should start below viewport:\n{unfocus}");

        // Pure <Down> from empty editor enters dock (`Alt+T` is unbound / does not focus).
        t.key(KeyCode::Char('t'), Modifiers::ALT);
        t.step().await;
        assert!(!t.screen().contains("x to stop"), "Alt+T must not focus dock:\n{}", t.screen());

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused at top row", |s| s.contains("▸ ! wait-in-wf") && s.contains("↓ 2 more") && s.contains("Esc")).await;

        // Scroll down past the 5th visible row; pinned `! wait-in-wf` stays pinned at top!
        for _ in 0..6 {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.until("scrolling reveals bg-task-5 and ↑ 2 more while keeping pinned !", |s| {
            s.contains("! wait-in-wf") && s.contains("bg-task-5") && s.contains("↑ 2 more")
        })
        .await;

        // Fold `fold-group` with <Space> -> pinned waiting child still stays visible!
        for _ in 0..5 {
            t.key(KeyCode::Up, Modifiers::NONE);
            t.step().await;
        }
        t.until("selected fold-group", |s| s.contains("▸ ▾ fold-group")).await;
        assert!(
            !t.screen().contains("x to stop"),
            "non-cancellable workflow without cancel callback or subagent_id must not advertise x to stop:\n{}",
            t.screen()
        );
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.step().await;
        assert!(
            !t.screen().contains("Cancel task?") && !t.screen().contains("Cancelling"),
            "pressing x on non-cancellable workflow must not open confirm or enter Cancelling:\n{}",
            t.screen()
        );
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("collapsed workflow still keeps waiting child pinned", |s| {
            s.contains("▸ ▸ fold-group") && s.contains("! wait-in-wf")
        })
        .await;

        // `j`/`k` are NOT dock nav bindings: pressing `k` unfocuses dock and inserts `k` into editor!
        t.key(KeyCode::Char('k'), Modifiers::NONE);
        t.until("pressing k while focused unfocuses and types k into editor", |s| {
            !s.contains("x to stop") && s.contains("❯ k")
        })
        .await;
        assert_eq!(t.vt.editor_text(), "k");

        // Clear `k`, re-enter with <Down>, move to row 1 (`! wait-in-wf`), <Up> from top row unfocuses back to editor.
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused at row 1", |s| s.contains("▸ ! wait-in-wf") && s.contains("x to stop")).await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("Up from top dock row exits back to editor", |s| !s.contains("x to stop")).await;

        // Short 16-row terminal with active working line still keeps pinned `! wait-in-wf`.
        exec(&t.vt.host, r#"mare.ui.working("Compacting conversation", "working")"#).await;
        t.vt.resize(80, 16);
        t.until("short terminal preserves pinned !", |s| s.contains("! wait-in-wf")).await;

        // 60 cols and narrow 36 cols render compactly, and `hidden = true` hides dock & auto-unfocuses.
        t.vt.resize(60, 24);
        t.until("60-col layout keeps wait-in-wf", |s| s.contains("! wait-in-wf")).await;
        t.vt.resize(36, 24);
        t.until("36-col compact layout keeps wait-in-wf", |s| s.contains("! wait-in-wf")).await;
        t.vt.resize(100, 30);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused before hide", |s| s.contains("x to stop")).await;
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { hidden = true } } })"#).await;
        t.until("hidden below-editor hides dock and auto-unfocuses", |s| {
            !s.contains("wait-in-wf") && !s.contains("x to stop")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn below_editor_multiline_draft_crossing_guards_and_non_swallowing_typing_and_paste() {
    local(async {
        let mut t = Term::new(json!([]), 100, 26).await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "g1", "label": "guard-worker" })).await;
        t.until("guard-worker visible", |s| s.contains("guard-worker")).await;

        // Multi-line draft: <Down> from line 1 moves to line 2 WITHOUT focusing dock; <Down> from line 2 enters dock.
        t.vt.type_str("top line");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("bot line");
        t.step().await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("x to stop"), "Down within multiline draft must not focus dock:\n{}", t.screen());

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down on last visual line enters dock preserving draft", |s| {
            s.contains("x to stop") && s.contains("top line") && s.contains("bot line")
        })
        .await;

        // Non-swallowing typing (`hx`, including `x`!) unfocuses immediately on `h` and inserts both `h` and `x`.
        t.vt.type_str("hx");
        t.until("typing hx while focused inserts both chars and blurs dock", |s| {
            !s.contains("x to stop") && s.contains("bot linehx")
        })
        .await;
        assert_eq!(t.vt.editor_text(), "top line\nbot linehx");

        // Re-focus dock and test bracketed paste delivery directly into editor.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused before paste", |s| s.contains("x to stop")).await;
        t.vt.paste("[PASTED_OK]");
        t.until("bracketed paste unfocuses dock and inserts full paste", |s| {
            !s.contains("x to stop") && s.contains("bot linehx[PASTED_OK]")
        })
        .await;
        assert_eq!(t.vt.editor_text(), "top line\nbot linehx[PASTED_OK]");

        // Re-focus dock and press `!` on empty editor: `!` switches to shell mode and unfocuses dock.
        while !t.vt.editor_text().is_empty() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
            t.step().await;
        }
        assert!(t.vt.editor_text().is_empty());
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on empty editor", |s| s.contains("x to stop")).await;
        t.vt.type_str("!echo");
        t.until("! while focused unfocuses dock and types shell command", |s| {
            !s.contains("x to stop") && s.contains("echo")
        })
        .await;

        // Guard checks: shell mode (`!`), completion open (`/`), and `?` help modal all prevent <Down> dock focus.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("x to stop"), "shell mode must guard <Down> dock entry");

        // Clear shell line via Backspace, open `/` completion, verify <Down> navigates completion/text, not dock.
        for _ in 0..5 {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        t.vt.type_str("/");
        t.until("completion popup open", |s| s.contains("/help") || s.contains("/agents") || s.contains("/clear"))
            .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("x to stop"), "completion menu must guard <Down> dock entry");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;

        // Help modal `?` guards <Down>.
        t.vt.type_str("?");
        t.until("help modal open", |s| s.contains("Shortcuts") || s.contains("keymap-help") || s.contains("Help"))
            .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("▸ ● guard-worker"), "help modal must guard <Down> dock entry");
        t.key(KeyCode::Escape, Modifiers::NONE);

        // Prompt history guard: submit a prompt, recall via Up, confirm Down stays in history/draft.
        t.submit("hist-one").await;
        t.idle().await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("recalled hist-one", |s| s.contains("hist-one")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("x to stop"), "history navigation Down back to draft must not jump into dock");
    })
    .await;
}

#[tokio::test]
async fn post_turn_child_approval_and_queued_main_isolation_427() {
    local(async {
        let env = TestEnv::new().await;
        let gate_parent = env.cwd.join("p-gate.flag");
        let gate_child = env.cwd.join("c-gate.flag");
        let gate_turn2 = env.cwd.join("t2-gate.flag");
        let wait_script = env.cwd.join("wait_flag.py");
        std::fs::write(
            &wait_script,
            "import os, sys, time\nflag = sys.argv[1]\nwhile not os.path.exists(flag):\n    time.sleep(0.02)\nprint('ok')\n",
        )
        .unwrap();
        let py_wait = |flag: &std::path::Path| format!("python3 wait_flag.py '{}'", flag.display());
        let parent_turns = json!([
            { "tool_calls": [
                { "name": "subagent", "arguments": { "name": "bg-427", "description": "post-turn child", "prompt": "write after parent", "wait": false } },
                { "name": "bash", "arguments": { "command": py_wait(&gate_parent) } }
            ] },
            { "text": "parent-turn-ended" },
            { "text": "queued-main-ran" },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": py_wait(&gate_turn2) } }] },
            { "text": "turn2-overlap-done" }
        ]);
        let child_turns = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": py_wait(&gate_child) } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "post-turn.txt", "content": "ok" } }] },
            { "text": "child-427-done" }
        ]);
        let mut t = Term::in_env_inner(
            env,
            parent_turns,
            json!({
                "reduce_motion": true,
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "untrusted_preset": "auto",
                        "network": true,
                        "rules": [{ "argv": ["python3"], "decision": "allow" }]
                    }
                }
            }),
            json!({}),
            100,
            28,
            true,
        )
        .await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                local orig_start = mare.subagent.start
                local cs = {cs}
                ID_427 = nil
                mare.subagent.start = function(opts)
                    opts = opts or {{}}
                    opts.no_session = true
                    opts.permission = "auto"
                    opts.config = {{
                        model = "faux/echo",
                        plugins = {{
                            ["provider-faux"] = {{ script_json = cs }},
                            ["permissions"] = {{
                                enabled = true,
                                preset = "auto",
                                untrusted_preset = "auto",
                                network = true,
                                rules = {{
                                    {{ argv = {{ "python3" }}, decision = "allow" }},
                                    {{ tool = "write", decision = "prompt" }},
                                }},
                            }},
                        }},
                    }}
                    local h = orig_start(opts)
                    ID_427 = h:subagent_id()
                    return h
                end
                "#,
                cs = serde_json::to_string(&child_turns.to_string()).unwrap(),
            ),
        )
        .await;

        // While parent turn 1 is held open by `gate_parent`, queue a main prompt and verify
        // entering subagent view <Up> never pulls main queued messages into child composer.
        t.submit("start 427").await;
        t.until("bg-427 running during parent turn", |s| s.contains("bg-427")).await;
        t.vt.type_str("QUEUED_MAIN_PROMPT");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("queued main prompt appears above editor", |s| {
            s.contains("QUEUED_MAIN_PROMPT") && !s.contains("❯ QUEUED_MAIN_PROMPT")
        })
        .await;

        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_subagent(ID_427))"#).await;
        t.until("bg-427 view open", |s| s.contains("Steer bg-427")).await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        assert!(
            !t.screen().contains("QUEUED_MAIN_PROMPT"),
            "Up in subagent view must never recall main queued message:\n{}",
            t.screen()
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("returned to parent", |s| !s.contains("Steer bg-427")).await;

        // Release parent barrier -> parent finishes Turn 1 AND the queued Turn 2, becoming idle.
        std::fs::write(&gate_parent, "go").unwrap();
        t.until("parent + queued turn finished and idle", |s| s.contains("queued-main-ran")).await;
        t.idle().await;

        // Now release child barrier so real child `write` approval arrives while parent is IDLE (#427).
        std::fs::write(&gate_child, "go").unwrap();
        t.until("real post-turn child approval surfaces on working line and below-editor dock", |s| {
            s.contains("bg-427 · Waiting for approval") && s.contains("! bg-427") && s.contains("Allow write")
        })
        .await;

        // Answer child approval (Deny -> Enter to skip optional reason), confirm child finishes terminal
        // without writing `post-turn.txt`, and working line clears cleanly.
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("deny reason prompt", |s| s.contains("Tell the sub-agent why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("post-turn child finishes and working line clears", |s| {
            !s.contains("bg-427 · Waiting for approval") && !s.contains("Allow write")
        })
        .await;
        t.until_vt("bg-427 reaches terminal task status", |t| {
            t.vt.host
                .lua()
                .load(
                    r#"local t = C.cordis:get("tasks"):get("subagent:" .. ID_427)
                       return t ~= nil and (t.status == "completed" or t.status == "failed" or t.status == "cancelled")"#,
                )
                .eval::<bool>()
                .unwrap_or(false)
        })
        .await;
        assert!(
            !t._env.cwd.join("post-turn.txt").exists(),
            "denying child write approval must prevent post-turn.txt creation"
        );

        // Overlapping working-line ownership (#427 + #66):
        // During an active parent turn, set external working, trigger child approval/progress,
        // then finish parent turn -> external working must be restored (not stale turn working).
        t.submit("start turn2 overlap").await;
        t.until("turn 2 waiting on gate_turn2", |s| {
            s.contains("start turn2 overlap") && s.contains("Esc to interrupt")
        })
        .await;
        exec(&t.vt.host, r#"mare.ui.working("Compacting conversation", "25%")"#).await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "post-ap", "label": "late-ap" })).await;
        t.vt.host
            .emit_json(
                "agent/child-approval",
                json!({ "request_id": "req-overlap-1", "origin": { "subagent_id": "post-ap", "label": "late-ap" } }),
            )
            .await;
        std::fs::write(&gate_turn2, "go").unwrap();
        t.until("turn2 finishes and external working is restored", |s| {
            s.contains("turn2-overlap-done")
                && s.contains("Compacting conversation")
                && !s.contains("Running wait_flag")
        })
        .await;
        t.until_vt("parent agent idle with external working preserved", |t| {
            !t.vt.host.lua().load("return C.cordis:get('agent'):get().busy").eval::<bool>().unwrap_or(true)
        })
        .await;
        assert!(
            t.screen().contains("Compacting conversation"),
            "external working line must remain restored after turn ends:\n{}",
            t.screen()
        );

        // Clearing external working while active asking child approval exists restores approval working line.
        exec(&t.vt.host, r#"mare.ui.working(nil)"#).await;
        t.until("active asking child approval surfaces once external working clears", |s| {
            s.contains("late-ap · Waiting for approval")
        })
        .await;
        t.vt.host
            .emit_json("pipeline/approval-decided", json!({ "child_approval_id": "req-overlap-1", "decision": "deny" }))
            .await;
        t.until("clearing child approval clears approval working line", |s| {
            !s.contains("late-ap · Waiting for approval")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn waiting_rows_at_or_above_dock_cap_and_narrow_viewport_never_select_hidden_tasks() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            OPENED_IDS = {}
            CANCELLED_IDS = {}
            local ts = C.cordis:get("tasks")
            for i = 1, 6 do
                local id = "wait-" .. i
                ts:register({
                    task_id = id,
                    kind = "subagent",
                    label = id,
                    cancellable = true,
                    callbacks = {
                        open = function(tid) OPENED_IDS[#OPENED_IDS + 1] = tid end,
                        cancel = function(tid) CANCELLED_IDS[#CANCELLED_IDS + 1] = tid end,
                    },
                })
                ts:update({ task_id = id, waiting = true, waiting_reason = "Waiting for approval" })
            end
            ts:register({
                task_id = "hidden-scroll-7",
                kind = "subagent",
                label = "hidden-scroll-7",
                cancellable = true,
                callbacks = {
                    open = function(tid) OPENED_IDS[#OPENED_IDS + 1] = tid end,
                },
            })
            "#,
        )
        .await;
        t.until("5 pinned rows + extra waiting hint visible", |s| {
            s.contains("! wait-1")
                && s.contains("! wait-5")
                && !s.contains("! wait-6")
                && !s.contains("hidden-scroll-7")
        })
        .await;

        // Focus dock and press Down past bottom (10 times); selection must clamp at visible wait-5.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on wait-1", |s| s.contains("▸ ! wait-1")).await;
        for _ in 0..10 {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        let s = t.screen();
        assert!(s.contains("▸ ! wait-5"), "selection must stop at last visible pinned row wait-5:\n{s}");
        assert!(!s.contains("wait-6") && !s.contains("hidden-scroll-7"), "clipped tasks stay hidden:\n{s}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened: String = eval(&t.vt.host, r#"return OPENED_IDS[#OPENED_IDS] or """#).await;
        assert_eq!(opened, "wait-5", "Enter must open visible wait-5, never clipped wait-6/hidden-scroll-7");

        // Tighter slot max_height = 2 reduces visible pinned cap to 1 (+1 footer): clamping moves selection to wait-1.
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 2 } } })"#).await;
        t.until("max_height=2 renders only wait-1 + overflow footer", |s| {
            s.contains("! wait-1") && !s.contains("! wait-2") && s.contains("more")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on wait-1 under max_height=2", |s| s.contains("▸ ! wait-1")).await;
        for _ in 0..5 {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened2: String = eval(&t.vt.host, r#"return OPENED_IDS[#OPENED_IDS] or """#).await;
        assert_eq!(opened2, "wait-1", "under max_height=2 only wait-1 is visible and selectable");

        // Ultra-short narrow viewport (40x11) shows only compact summary (`● 7 agents · ↓ 7 more`)
        // with zero visible task rows: focus_down must NOT select or open any hidden task.
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })"#).await;
        let opened_before: usize = eval(&t.vt.host, r#"return #OPENED_IDS"#).await;
        t.vt.resize(40, 11);
        t.until("ultra-short 40x11 compact summary renders", |s| s.contains("● 7 agents") && !s.contains("! wait-1"))
            .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened_after_40x11: usize = eval(&t.vt.host, r#"return #OPENED_IDS"#).await;
        assert_eq!(
            opened_after_40x11,
            opened_before,
            "40x11 summary-only dock must never focus or open hidden tasks:\n{}",
            t.screen()
        );

        // Narrow 40x14 viewport renders visible pinned row(s) + waiting overflow footer and clamps navigation.
        t.vt.resize(40, 14);
        t.until("narrow 40x14 renders wait-1/wait-2 + waiting overflow", |s| {
            s.contains("! wait-1") && s.contains("! wait-2") && !s.contains("! wait-3") && s.contains("+4 waiting")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on wait-1 at 40x14", |s| s.contains("▸ ! wait-1")).await;
        for _ in 0..5 {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened3: String = eval(&t.vt.host, r#"return OPENED_IDS[#OPENED_IDS] or """#).await;
        assert_eq!(opened3, "wait-2", "narrow 40x14 must clamp selection at last visible row wait-2 (got {opened3})");
    })
    .await;
}

/// With `max_height = 2` (one task row plus the footer) and a single waiting row, the other task
/// stays reachable: <Down> scrolls past the waiting row instead of stopping at it.
#[tokio::test]
async fn single_waiting_row_at_one_row_cap_keeps_other_tasks_reachable() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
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
            ts:register({ task_id = "wait-one", kind = "subagent", label = "wait-one", subagent_id = "sub-wait-one" })
            ts:register({ task_id = "run-two", kind = "subagent", label = "run-two", subagent_id = "sub-run-two" })
            ts:update({ task_id = "wait-one", waiting = true, waiting_reason = "Waiting for approval" })
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 2 } } })
            "#,
        )
        .await;
        t.until("max_height=2 shows the waiting row", |s| {
            s.contains("! wait-one") && !s.contains("run-two") && s.contains("1 more")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on wait-one", |s| s.contains("▸ ! wait-one")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down reaches run-two", |s| s.lines().any(|l| l.contains("▸") && l.contains("run-two"))).await;

        // Unfocused, the waiting row is shown again and the footer still advertises `1 more`.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("blurred dock shows the waiting row", |s| s.contains("! wait-one") && !s.contains("▸")).await;
        assert!(
            t.screen().contains("1 more"),
            "blurred dock after scrolling to run-two must still show `1 more`:\n{}",
            t.screen()
        );

        // Opening run-two and returning via Esc (`on_back` -> `restore_focus("run-two")`) keeps run-two selected.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock refocused on wait-one", |s| s.contains("▸ ! wait-one")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down reaches run-two again", |s| s.lines().any(|l| l.contains("▸") && l.contains("run-two"))).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("run-two view opens", |s| s.contains("Steer run-two")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("returning from run-two restores dock focus", |s| !s.contains("Steer run-two") && s.contains("▸")).await;
        assert!(
            t.screen().lines().any(|l| l.contains("▸") && l.contains("run-two")),
            "restore_focus('run-two') must preserve selection on run-two:\n{}",
            t.screen()
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("blurred dock shows the waiting row again", |s| s.contains("! wait-one") && !s.contains("▸")).await;
        assert!(
            t.screen().contains("1 more"),
            "blurred dock after restore_focus must still show `1 more`:\n{}",
            t.screen()
        );

        // The narrow short layout reaches the other task the same way and preserves `1 more` on blur.
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })"#).await;
        t.vt.resize(40, 12);
        t.until("narrow dock shows the waiting row", |s| s.contains("! wait-one")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("narrow dock focused on wait-one", |s| s.contains("▸ ! wait-one")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("narrow Down reaches run-two", |s| s.lines().any(|l| l.contains("▸") && l.contains("run-two"))).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("blurred narrow dock shows the waiting row", |s| s.contains("! wait-one") && !s.contains("▸")).await;
        assert!(t.screen().contains("1 more"), "blurred narrow dock must keep `1 more`:\n{}", t.screen());
    })
    .await;
}

#[tokio::test]
async fn below_editor_dock_respects_global_clip_and_competing_widgets() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            COMP_OPENED = {}
            COMP_CANCELLED = {}
            local ts = C.cordis:get("tasks")
            for i = 1, 3 do
                local id = "comp-" .. i
                ts:register({
                    task_id = id,
                    kind = "subagent",
                    label = id,
                    cancellable = true,
                    callbacks = {
                        open = function(tid) COMP_OPENED[#COMP_OPENED + 1] = tid end,
                        cancel = function(tid) COMP_CANCELLED[#COMP_CANCELLED + 1] = tid end,
                    },
                })
            end
            -- Competing protected below-editor widget + max_height=3 leaves tasks only 1 line.
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 3 } } })
            mare.ui.set_widget(
                "competing-below",
                "below-editor",
                mare.ui.Lines({
                    mare.ui.Protect(mare.ui.Line("COMPETING_PIN_1"), 2),
                    mare.ui.Protect(mare.ui.Line("COMPETING_PIN_2"), 2),
                }),
                100
            )
            "#,
        )
        .await;
        t.until("competing widget reduces tasks dock to 1-line compact summary", |s| {
            s.contains("COMPETING_PIN_1")
                && s.contains("COMPETING_PIN_2")
                && s.contains("3 agents")
                && !s.contains("comp-1")
        })
        .await;

        // With tasks clipped to 1-line summary (zero reachable task rows), Down+Enter must NOT open hidden tasks.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened_comp: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        assert_eq!(opened_comp, 0, "clipped 1-row dock must never open hidden tasks:\n{}", t.screen());

        // Remove competing widget and expand max_height -> tasks dock expands back cleanly.
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_widget("competing-below", "below-editor", nil)
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })
            "#,
        )
        .await;
        t.until("tasks dock expands back after competing widget removed", |s| {
            s.contains("comp-1") && s.contains("comp-2") && s.contains("comp-3")
        })
        .await;

        // Focus dock on comp-1, then shrink terminal height to 4 rows where global clip_regions drops below-editor completely.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused on comp-1", |s| s.contains("▸") && s.contains("comp-1")).await;
        t.vt.resize(100, 4);
        t.until("extreme short terminal drops tasks dock from frame", |s| !s.contains("comp-1")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened_short: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        assert_eq!(opened_short, 0, "global clip dropping dock must blur focus so Enter never opens vanished task");
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.step().await;
        let cancelled_short: usize = eval(&t.vt.host, "return #COMP_CANCELLED").await;
        assert_eq!(cancelled_short, 0, "global clip dropping dock must also prevent cancel");
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);

        // Restore terminal height to 24, make all 3 tasks waiting, select comp-3, then clip via competing
        // widget leaving only 2 waiting rows (partial clip drops selected comp-3): Enter & cancel must NOT act.
        t.vt.resize(100, 24);
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            for i = 1, 3 do
                ts:update({ task_id = "comp-" .. i, waiting = true, waiting_reason = "Waiting for approval" })
            end
            "#,
        )
        .await;
        t.until("all 3 waiting tasks rendered", |s| s.contains("! comp-1") && s.contains("! comp-3")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("comp-3 selected", |s| s.contains("▸ ! comp-3")).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 4 } } })
            mare.ui.set_widget(
                "competing-below",
                "below-editor",
                mare.ui.Lines({
                    mare.ui.Protect(mare.ui.Line("TAKE_2_A"), 3),
                    mare.ui.Protect(mare.ui.Line("TAKE_2_B"), 3),
                }),
                100
            )
            "#,
        )
        .await;
        t.until("partial clip drops selected comp-3 while keeping comp-1/comp-2", |s| {
            s.contains("TAKE_2_A") && s.contains("! comp-1") && !s.contains("! comp-3")
        })
        .await;
        let open_before_partial: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        let cancel_before_partial: usize = eval(&t.vt.host, "return #COMP_CANCELLED").await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.step().await;
        let open_after_partial: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        let cancel_after_partial: usize = eval(&t.vt.host, "return #COMP_CANCELLED").await;
        assert_eq!(open_after_partial, open_before_partial, "partial clip dropping selected comp-3 must block Enter");
        assert_eq!(
            cancel_after_partial, cancel_before_partial,
            "partial clip dropping selected comp-3 must block cancel"
        );
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);

        // Constant row-count priority drop recovery:
        // At max_height=1, competing prio-3 row keeps tasks at 0; lowering competing widget to prio-0
        // (same 1-row count) lets waiting task reclaim the slot cleanly.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:finish("comp-2", "completed")
            ts:finish("comp-3", "completed")
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 1 } } })
            mare.ui.set_widget("competing-below", "below-editor", mare.ui.Protect(mare.ui.Line("PRIO3_ONE"), 3), 100)
            "#,
        )
        .await;
        t.until("prio-3 widget claims max_height=1", |s| s.contains("PRIO3_ONE") && !s.contains("! comp-1")).await;
        exec(&t.vt.host, r#"mare.ui.set_widget("competing-below", "below-editor", mare.ui.Line("PRIO0_ONE"), 100)"#)
            .await;
        t.until("waiting comp-1 reclaims row when competing row drops to prio-0 at same row count", |s| {
            s.contains("! comp-1") && !s.contains("PRIO0_ONE")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("reclaimed comp-1 focusable", |s| s.contains("▸ ! comp-1")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opened_reclaimed: String = eval(&t.vt.host, r#"return COMP_OPENED[#COMP_OPENED] or """#).await;
        assert_eq!(opened_reclaimed, "comp-1", "reclaimed comp-1 must be selectable and openable");

        // Constant competing widget (1 row, prio-1) + task self-promotion (running prio-0 -> waiting prio-2):
        // task reclaims visible slot AND clears zero-line budget without any competing widget change.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:update({ task_id = "comp-1", waiting = false })
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 1 } } })
            mare.ui.set_widget("competing-below", "below-editor", mare.ui.Protect(mare.ui.Line("PRIO1_CONST"), 1), 100)
            "#,
        )
        .await;
        t.until("prio-1 competing widget suppresses non-waiting comp-1 at max_height=1", |s| {
            s.contains("PRIO1_CONST") && !s.contains("comp-1")
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:update({ task_id = "comp-1", waiting = true, waiting_reason = "Waiting for approval" })
            "#,
        )
        .await;
        t.until("waiting promotion reclaims slot from constant prio-1 competing widget", |s| {
            s.contains("! comp-1") && !s.contains("PRIO1_CONST")
        })
        .await;
        let opens_before_promote: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("promoted waiting comp-1 becomes focusable without competing widget change", |s| {
            s.contains("▸ ! comp-1")
        })
        .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let opens_after_promote: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        let last_promote_opened: String = eval(&t.vt.host, r#"return COMP_OPENED[#COMP_OPENED] or """#).await;
        assert_eq!(opens_after_promote, opens_before_promote + 1);
        assert_eq!(last_promote_opened, "comp-1", "promoted comp-1 must open on Enter");

        // Custom layout.order omitting `below-editor` treats dock as absent/hidden and blocks focus_down.
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_widget("competing-below", "below-editor", nil)
            mare.ui.set_layout({ "live", "editor", "status" })
            "#,
        )
        .await;
        t.until("omitting below-editor removes dock from screen", |s| !s.contains("! comp-1")).await;
        let open_before_omit: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        let open_after_omit: usize = eval(&t.vt.host, "return #COMP_OPENED").await;
        assert_eq!(open_after_omit, open_before_omit, "omitting below-editor from layout.order must block dock focus");
    })
    .await;
}

/// Issue #776: unfocused footer hints appear without overflow, focus footer never evicts a row at
/// `max_height = 2`, summary/narrow `scroll_cap == 0` views never advertise unreachable `↓`, grey
/// argument hint allows `<Down>` dock entry, and returning from a dock-opened child view restores
/// selection and focus.
#[tokio::test]
async fn dock_unfocused_hints_tight_budget_no_eviction_grey_hint_and_focus_restore_repro_776() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        // 1. Single openable non-cancellable workflow (`below_n == 0`): unfocused footer shows `↓ focus · Enter view`
        // without advertising `x stop` or `x to stop`.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "wf-solo", kind = "workflow", label = "solo-wf", phase = "scan" })
            "#,
        )
        .await;
        t.until("unfocused single-row workflow shows helpful footer", |s| {
            s.contains("solo-wf") && s.contains("↓ focus · Enter view")
        })
        .await;
        assert!(!t.screen().contains("x stop") && !t.screen().contains("x to stop"), "{}", t.screen());

        // 2. Tight `max_height = 2` with 2 active subagents: footer stays visible (`cap = 1` + 1 footer),
        // focusing via <Down> does not shrink visible slots, and <Down> scrolls cleanly to `dock-two`.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:finish("wf-solo", "completed")
            mare.subagent = mare.subagent or {}
            mare.subagent.open_transcript = function()
                return {
                    snapshot = function() return { live = true, status = "running", messages = {}, active_items = {}, queue = {} } end,
                    next_event = function() mare.task.sleep(60000); return nil end,
                    close = function() end,
                }
            end
            ts:register({ task_id = "t-one", kind = "subagent", label = "dock-one", subagent_id = "sub-1", cancellable = true })
            ts:register({ task_id = "t-two", kind = "subagent", label = "dock-two", subagent_id = "sub-2", cancellable = true })
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 2 } } })
            "#,
        )
        .await;
        t.until("max_height=2 renders dock-one + overflow footer", |s| {
            s.contains("dock-one") && !s.contains("dock-two") && s.contains("↓ 1 more")
        })
        .await;

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focusing dock under max_height=2 keeps dock-one and footer visible", |s| {
            s.contains("▸") && s.contains("dock-one") && s.contains("Enter to view")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down scrolls to dock-two under max_height=2", |s| {
            s.lines().any(|l| l.contains("▸") && l.contains("dock-two")) && s.contains("↑ 1 more")
        })
        .await;

        // 3. Opening `dock-two` via dock Enter and closing with Esc restores dock focus on `dock-two`.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("dock-two child view opens", |s| s.contains("Steer dock-two")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc returns focus to dock with dock-two selected", |s| {
            !s.contains("Steer dock-two") && s.lines().any(|l| l.contains("▸") && l.contains("dock-two"))
        })
        .await;

        // Also test Ctrl+T (`view.close`) restores dock focus, while direct `open_task` does NOT focus dock on Esc.
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })"#).await;
        t.until("footer visible at max_height=6", |s| s.contains("Enter to view")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("dock-two reopens", |s| s.contains("Steer dock-two")).await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("Ctrl+T restores dock focus on dock-two", |s| {
            !s.contains("Steer dock-two") && s.lines().any(|l| l.contains("▸") && l.contains("dock-two"))
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc blurs dock", |s| !s.contains("Enter to view")).await;

        exec(&t.vt.host, r#"assert(C.cordis:get("tasks"):open_task("t-two"))"#).await;
        t.until("direct open_task view opens", |s| s.contains("Steer dock-two")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("direct open_task closes back to unfocused dock", |s| {
            !s.contains("Steer dock-two") && s.contains("↓ focus · Enter view · x stop")
        })
        .await;
        assert!(!t.screen().contains("▸") && !t.screen().contains("Enter to view"), "{}", t.screen());

        // 4. Grey argument hint (`/config `) with closed popup must allow <Down> into dock.
        t.vt.type_str("/config ");
        t.until("grey argument hint shown", |s| s.contains("[filter]")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down enters dock despite grey argument hint", |s| {
            s.contains("▸") && s.contains("Enter to view")
        })
        .await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        t.step().await;

        // 5. Unreachable `↓` suppression when `scroll_cap == 0` under waiting overflow / summary / narrow.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:update({ task_id = "t-one", waiting = true, waiting_reason = "Waiting for approval" })
            ts:update({ task_id = "t-two", waiting = true, waiting_reason = "Waiting for approval" })
            ts:register({ task_id = "t-three", kind = "subagent", label = "dock-three", subagent_id = "sub-3", cancellable = true })
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 2 } } })
            "#,
        )
        .await;
        t.until("max_height=2 waiting overflow omits unreachable ↓", |s| {
            s.contains("! dock-one") && s.contains("more")
        })
        .await;
        let overflow_screen = t.screen();
        assert!(
            !overflow_screen.contains("↓ 1 more") && !overflow_screen.contains("↓ to scroll"),
            "scroll_cap==0 footer must not advertise unreachable ↓:\n{overflow_screen}"
        );

        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })"#).await;
        t.vt.resize(40, 11);
        t.until("summary_only 40x11 omits ↓", |s| s.contains("● 3 agents")).await;
        assert!(!t.screen().contains("↓"), "summary_only must not show ↓:\n{}", t.screen());

        t.vt.resize(42, 12);
        t.until("narrow_ultra_short 42x12 with waiting rows omits unreachable ↓", |s| {
            s.contains("● 3 agents") && !s.contains("↓")
        })
        .await;
    })
    .await;
}

/// Issue #799: in default layout order, `status` sits directly under the editor above
/// `below-editor`, so starting and finishing background agents never shifts the status line row,
/// and <Down> from the editor still focuses the dock cleanly (even at 24 rows).
#[tokio::test]
async fn default_order_keeps_status_row_constant_above_tasks_dock_across_agent_lifecycle() {
    local(async {
        let mut t = Term::new(json!([]), 90, 24).await;
        t.vt.wait_startup_settled().await;
        t.until("initial prompt and status ready", |s| s.contains("Faux Echo")).await;
        t.vt.dismiss_notices();
        t.step().await;
        let baseline_screen = t.screen();
        let baseline_editor_bot =
            baseline_screen.lines().collect::<Vec<_>>().into_iter().rposition(|l| l.contains("╰─")).unwrap();
        let baseline_status_row = baseline_screen.lines().position(|l| l.contains("Faux Echo")).unwrap();
        assert_eq!(baseline_status_row, baseline_editor_bot + 1, "{baseline_screen}");

        // Start 3 background tasks sequentially and ensure the status line row stays constant.
        for (id, label) in [("s1", "bg-worker-1"), ("s2", "bg-worker-2"), ("s3", "bg-worker-3")] {
            t.vt.host.emit_json("subagent/started", json!({ "subagent_id": id, "label": label })).await;
            t.until("task visible", |s| s.contains(label)).await;
            let screen = t.screen();
            let editor_bot = screen.lines().collect::<Vec<_>>().into_iter().rposition(|l| l.contains("╰─")).unwrap();
            let status_row = screen.lines().position(|l| l.contains("Faux Echo")).unwrap();
            let dock_row = screen.lines().position(|l| l.contains(label)).unwrap();
            assert_eq!(status_row, baseline_status_row, "status row jumped on {id}:\n{screen}");
            assert_eq!(status_row, editor_bot + 1, "{screen}");
            assert!(status_row < dock_row, "dock must sit below status row:\n{screen}");
        }

        // <Down> from editor focuses the dock below the status bar, and Esc blurs it.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down focuses dock below status", |s| s.contains("▸") && s.contains("Enter to view")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc unfocuses dock", |s| !s.contains("Enter to view")).await;

        // Finish all 3 tasks sequentially and confirm the status row stays fixed throughout.
        for (id, label) in [("s3", "bg-worker-3"), ("s2", "bg-worker-2"), ("s1", "bg-worker-1")] {
            t.vt.host.emit_json("subagent/completed", json!({ "subagent_id": id, "status": "completed" })).await;
            t.until("task removed", |s| !s.contains(label)).await;
            let screen = t.screen();
            let status_row = screen.lines().position(|l| l.contains("Faux Echo")).unwrap();
            assert_eq!(status_row, baseline_status_row, "status row jumped when {id} finished:\n{screen}");
        }
    })
    .await;
}

/// Workflow folding UX: `<Left>` from a child row or workflow row collapses the workflow (showing
/// folded child count), `<Right>` and `<Tab>` expand it, and `<Space>` from a child row collapses
/// its parent workflow and focuses the workflow row.
#[tokio::test]
async fn dock_workflow_fold_left_right_tab_and_child_collapse() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 26, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "wf-fold-ux", kind = "workflow", label = "wf-fold-ux", phase = "running" })
            ts:register({ task_id = "sub-c1", kind = "subagent", label = "child-alpha", parent_id = "wf-fold-ux" })
            ts:register({ task_id = "sub-c2", kind = "subagent", label = "child-beta", parent_id = "wf-fold-ux" })
            "#,
        )
        .await;
        t.until("workflow and children render in dock", |s| {
            s.contains("▾ wf-fold-ux")
                && s.contains("child-alpha")
                && s.contains("child-beta")
                && s.contains("↓ focus")
                && !s.contains("Space/←→ fold")
        })
        .await;

        // Focus dock -> move down onto the second child row -> <Left> collapses workflow & focuses it.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused on wf-fold-ux", |s| {
            s.contains("▸ ▾ wf-fold-ux") && s.contains("Space/←→ fold") && s.contains("Esc")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("selected child-beta", |s| s.lines().any(|l| l.contains("▸") && l.contains("child-beta"))).await;

        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("Left on child collapses parent workflow and shows count", |s| {
            s.contains("▸ ▸ wf-fold-ux")
                && s.contains("2 agents")
                && !s.contains("child-alpha")
                && !s.contains("child-beta")
        })
        .await;

        // <Right> on collapsed workflow expands children back out.
        t.key(KeyCode::Right, Modifiers::NONE);
        t.until("Right re-expands workflow children", |s| {
            s.contains("▸ ▾ wf-fold-ux") && s.contains("child-alpha") && s.contains("child-beta")
        })
        .await;

        // <Left> directly on expanded workflow row collapses it again.
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("Left on workflow row collapses it", |s| {
            s.contains("▸ ▸ wf-fold-ux") && s.contains("2 agents") && !s.contains("child-alpha")
        })
        .await;

        // <Tab> toggles collapsed workflow open again, and <Space> on a child row collapses parent.
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("Tab expands collapsed workflow", |s| {
            s.contains("▸ ▾ wf-fold-ux") && s.contains("child-alpha") && s.contains("child-beta")
        })
        .await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("selected child-alpha", |s| s.lines().any(|l| l.contains("▸") && l.contains("child-alpha"))).await;
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("Space on child row collapses parent workflow and focuses it", |s| {
            s.contains("▸ ▸ wf-fold-ux") && s.contains("2 agents") && !s.contains("child-alpha")
        })
        .await;

        // <C-[> unfocuses the dock without triggering interrupt or opening agents.
        t.key(KeyCode::Char('['), Modifiers::CONTROL);
        t.until("<C-[> blurs dock back to editor", |s| {
            s.contains("▸ wf-fold-ux") && !s.contains("▸ ▸ wf-fold-ux") && !s.contains("Space/←→ fold")
        })
        .await;

        // Standalone leaf row: <Left> is NOT swallowed and opens agents; `subagent/started` with
        // `run_id` automatically nests under matching active workflow.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "solo-leaf", kind = "subagent", label = "solo-leaf" })
            ts:register({ task_id = "wf-auto", kind = "workflow", label = "wf-auto", run_id = "run-nest-1", phase = "running" })
            C.cordis:get("bus"):emit("subagent/started", {
                subagent_id = "sid-nest-1",
                label = "nested-by-run-id",
                run_id = "run-nest-1",
                seq = 1,
            })
            "#,
        )
        .await;
        t.until("auto-nested subagent and standalone leaf render", |s| {
            s.contains("nested-by-run-id") && s.contains("solo-leaf")
        })
        .await;
        let auto_nested_ok: bool = eval(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            for _, item in ipairs(ts:list().data) do
                if item.subagent_id == "sid-nest-1" then
                    return item.parent_id == "wf-auto"
                end
            end
            return false
            "#,
        )
        .await;
        assert!(auto_nested_ok, "subagent/started with run_id must auto-nest under active workflow");

        // Navigate onto standalone leaf `solo-leaf` and press <Left> -> opens Agents overlay.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focus dock for leaf check", |s| s.contains("▸ ") && s.contains("Esc")).await;
        for _ in 0..8 {
            if t.screen().lines().any(|l| l.contains("▸") && l.contains("solo-leaf")) {
                break;
            }
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.until("selected solo-leaf", |s| s.lines().any(|l| l.contains("▸") && l.contains("solo-leaf"))).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("Left on standalone leaf falls through to Agents selector", |s| {
            s.contains("Agents") && !s.contains("Cancel task")
        })
        .await;
    })
    .await;
}

/// Closing completion (or shrinking chrome) while Live fills the remaining viewport must relax
/// `reconcile_tasks_dock_clip` from a clipped `Some(1)` budget so the dock leaves `summary_only`
/// and `<Down>` can focus it again.
#[tokio::test]
async fn dock_budget_recovers_from_completion_shrink_while_live_fills_viewport() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 18, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "rec-1", kind = "subagent", label = "rec-alpha" })
            ts:register({ task_id = "rec-2", kind = "subagent", label = "rec-beta" })
            local lines = {}
            for i = 1, 20 do
                lines[i] = ui.Line({ ui.Span("live fill row " .. tostring(i)) })
            end
            mare.ui.push("info", { node = ui.Lines(lines) })
            "#,
        )
        .await;
        t.until("both dock tasks render initially", |s| s.contains("rec-alpha") && s.contains("rec-beta")).await;

        // Open `/` command completion popup -> clips dock to summary_only (`● 2 agents`).
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.until("completion clips dock to 1-line summary", |s| s.contains("● 2 agents") && !s.contains("rec-alpha"))
            .await;

        // Clear `/` to close completion while Live still fills the remaining rows.
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        t.until("dock recovers from summary_only after completion closes", |s| {
            s.contains("rec-alpha") && s.contains("rec-beta")
        })
        .await;

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("Down enters recovered dock", |s| s.contains("▸") && s.contains("rec-alpha") && s.contains("Esc"))
            .await;
    })
    .await;
}

/// Dock fold/focus/cancellation regression checks:
/// - Rapid `"xy"` / `"x\n"` burst on a focused cancellable dock task must not auto-confirm stop.
/// - `<Space>` on a standalone leaf row unfocuses and types space into the editor.
/// - Double `<Left>` on an already-collapsed workflow keeps dock focus; `<Left>` on leaf opens Agents.
/// - `tasks.register` of a workflow after `subagent/started` backfills child `parent_id`.
#[tokio::test]
async fn dock_burst_cancel_guard_leaf_space_collapsed_left_and_parent_backfill() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            local bus = C.cordis:get("bus")
            -- Emit subagent/started BEFORE registering workflow with matching run_id -> backfill check.
            bus:emit("subagent/started", { subagent_id = "sid-bf-1", run_id = "run-bf-1", label = "bf-child" })
            mare.task.sleep(30)
            ts:register({ task_id = "wf-bf", kind = "workflow", run_id = "run-bf-1", label = "bf-wf", cancellable = true })
            ts:register({ task_id = "leaf-solo", kind = "subagent", label = "leaf-solo", subagent_id = "sid-solo", cancellable = true })
            "#,
        )
        .await;
        t.until("backfilled workflow renders", |s| s.contains("bf-wf") && s.contains("leaf-solo")).await;
        let bf_ok: bool = eval(
            &t.vt.host,
            r#"
            for _, item in ipairs(C.cordis:get("tasks"):list().data) do
                if item.subagent_id == "sid-bf-1" then
                    return item.parent_id == "wf-bf"
                end
            end
            return false
            "#,
        )
        .await;
        assert!(bf_ok, "registering workflow after subagent/started must backfill child parent_id");

        // Enter dock onto `bf-wf`, collapse it twice with `<Left>`: second `<Left>` stays in dock (not Agents).
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused bf-wf", |s| s.contains("▸ ▾ bf-wf") && s.contains("Esc")).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("bf-wf collapsed", |s| s.contains("▸ ▸ bf-wf")).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        assert!(
            !t.screen().contains("Agents") && t.screen().contains("▸ ▸ bf-wf"),
            "second Left on already-collapsed workflow must stay on dock:\n{}",
            t.screen()
        );

        // Move to standalone `leaf-solo`, test rapid `"x\n"` and `"xy"` do not confirm stop!
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused leaf-solo", |s| s.lines().any(|l| l.contains("▸") && l.contains("leaf-solo"))).await;
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("confirm dialog opened", |s| s.contains("Cancel task?")).await;
        let still_running_after_xn: bool = eval(
            &t.vt.host,
            r#"return C.cordis:get("tasks"):get("leaf-solo").status == "running""#,
        )
        .await;
        assert!(still_running_after_xn, "rapid x + Enter burst must not stop running task");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("confirm closed", |s| !s.contains("Cancel task?")).await;

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("refocused dock", |s| s.contains("▸ ") && s.contains("Esc")).await;
        while !t.screen().lines().any(|l| l.contains("▸") && l.contains("leaf-solo")) {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("confirm opened without accepting y", |s| s.contains("Cancel task?")).await;
        let still_running_after_xy: bool = eval(
            &t.vt.host,
            r#"return C.cordis:get("tasks"):get("leaf-solo").status == "running""#,
        )
        .await;
        assert!(still_running_after_xy, "rapid xy burst must not stop running task");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("confirm closed again", |s| !s.contains("Cancel task?")).await;
        // Clear any stray character typed while confirm was opening, then verify `<Space>` on leaf.
        if !t.vt.editor_text().is_empty() {
            t.key(KeyCode::Char('u'), Modifiers::CONTROL);
            t.step().await;
        }

        // `<Space>` on standalone leaf passes through to editor instead of being swallowed.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        while !t.screen().lines().any(|l| l.contains("▸") && l.contains("leaf-solo")) {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("Space on leaf unfocuses dock", |s| !s.contains("x to stop")).await;
        assert_eq!(t.vt.editor_text(), " ", "Space on standalone leaf must insert space into editor");

        // Clear space, refocus leaf, `<Left>` opens Agents selector.
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        while !t.screen().lines().any(|l| l.contains("▸") && l.contains("leaf-solo")) {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
        }
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("Left on standalone leaf opens Agents", |s| s.contains("Agents")).await;
    })
    .await;
}

/// Issues #848, #849, #851:
/// - #848: `summary_only` at `max_height = 1` / `40x10` includes an accurate `/agents` hint without `↓`.
/// - #849: `x` + `Enter` on `Cancel task?` defaults to `No` and keeps the workflow running; `x` + `y` stops it.
/// - #851: Cancelling a workflow while children remain running keeps the workflow grouping row (`✗` / `cancelled · stopping`)
///   until all active children finish, rather than promoting active children to top-level rows.
#[tokio::test]
async fn dock_summary_hint_safe_cancel_default_and_cancelled_workflow_grouping() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 26, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            WF_CANCEL_CALLED = 0
            local ts = C.cordis:get("tasks")
            ts:register({
                task_id = "wf-pipe",
                kind = "workflow",
                type = "pipeline",
                label = "build-pipeline",
                phase = "running",
                cancellable = true,
                callbacks = {
                    cancel = function()
                        WF_CANCEL_CALLED = WF_CANCEL_CALLED + 1
                        ts:finish("wf-pipe", "cancelled")
                    end,
                },
            })
            ts:register({ task_id = "ch-alpha", kind = "subagent", type = "coder", label = "child-alpha", parent_id = "wf-pipe" })
            ts:register({ task_id = "ch-beta", kind = "subagent", type = "tester", label = "child-beta", parent_id = "wf-pipe" })
            "#,
        )
        .await;
        t.until("workflow and children render", |s| {
            s.contains("▾ build-pipeline") && s.contains("child-alpha") && s.contains("child-beta")
        })
        .await;

        // #848: `max_height = 1` summary_only shows `/agents` hint and no unreachable `↓`.
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 1 } } })"#).await;
        t.until("max_height=1 summary shows /agents hint", |s| s.contains("● 3 agents · /agents")).await;
        assert!(!t.screen().contains("↓"), "summary_only must not show ↓:\n{}", t.screen());

        // #848: `max_height = 2` with 2 tasks and `max_height = 3` with 3 tasks both reserve 1 row
        // for the footer hint bar instead of dropping it, and `max_height = 3` with 2 tasks shows
        // the `↓ focus · Enter view · x stop` hint.
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 3 } } })
            "#,
        )
        .await;
        t.until("max_height=3 with 3 rows reserves footer (2 rows + ↓ 1 more)", |s| {
            s.contains("build-pipeline") && s.contains("child-alpha") && !s.contains("child-beta") && s.contains("↓ 1 more")
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:finish("ch-beta", "completed")
            mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 2 } } })
            "#,
        )
        .await;
        t.until("max_height=2 with 2 rows reserves footer (1 row + ↓ 1 more)", |s| {
            s.contains("build-pipeline") && !s.contains("child-alpha") && s.contains("↓ 1 more")
        })
        .await;
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 3 } } })"#).await;
        t.until("max_height=3 with 2 rows shows unfocused key hints", |s| {
            s.contains("build-pipeline")
                && s.contains("child-alpha")
                && s.contains("↓ focus · Enter view · x stop")
        })
        .await;
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:register({ task_id = "ch-gamma", kind = "subagent", type = "tester", label = "child-beta", parent_id = "wf-pipe" })
            "#,
        )
        .await;

        // Restore normal height, focus workflow, and verify `x` + `Enter` defaults to No (#849).
        exec(&t.vt.host, r#"mare.ui.set_layout({ regions = { ["below-editor"] = { max_height = 6 } } })"#).await;
        t.until("workflow rows restored", |s| s.contains("▾ build-pipeline") && s.contains("child-beta")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("focused on build-pipeline", |s| s.contains("▸ ▾ build-pipeline")).await;
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.until("cancel confirm opens", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("Enter defaults to No and closes modal", |s| !s.contains("Cancel task?")).await;
        let cancel_count_after_enter: i64 = eval(&t.vt.host, "return WF_CANCEL_CALLED").await;
        assert_eq!(cancel_count_after_enter, 0, "x + Enter must default to No without cancelling");

        // Explicit `x` + `y` cancels the workflow while children remain running (#851).
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("refocused on build-pipeline", |s| s.contains("▸ ▾ build-pipeline")).await;
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.until("cancel confirm reopens", |s| s.contains("Cancel task?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("workflow marked cancelled/stopping while children stay grouped", |s| {
            s.contains("✗ build-pipeline")
                && s.contains("cancelled · stopping")
                && s.contains("child-alpha")
                && s.contains("child-beta")
        })
        .await;
        let screen = t.screen();
        let wf_row = screen.lines().find(|l| l.contains("build-pipeline")).unwrap();
        let child_row = screen.lines().find(|l| l.contains("child-alpha")).unwrap();
        let wf_indent = wf_row.find("✗").unwrap_or(0);
        let child_indent = child_row.find("child-alpha").unwrap_or(0);
        assert!(
            child_indent > wf_indent,
            "active child must stay indented under cancelled workflow row:\n{screen}"
        );

        // Once all active children finish, the cancelled workflow row clears from the dock.
        exec(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            ts:finish("ch-alpha", "cancelled")
            ts:finish("ch-gamma", "cancelled")
            "#,
        )
        .await;
        t.until("cancelled workflow disappears once all children terminate", |s| {
            !s.contains("build-pipeline") && !s.contains("child-alpha") && !s.contains("child-beta")
        })
        .await;
    })
    .await;
}

/// Issue #852: idle `/reload` must preserve running subagent dock timer (`started_at_ms`) and
/// accumulated metrics (`tool_count`, `tokens`, `last_action`) instead of resetting them on session replay.
#[tokio::test]
async fn idle_reload_preserves_running_subagent_dock_timer_and_metrics() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        let (sid, started_ms, tc0, tok0, act0): (String, i64, i64, i64, String) = eval(
            &t.vt.host,
            r#"
            local bus = C.cordis:get("bus")
            local ts = C.cordis:get("tasks")
            local sa = C.cordis:get("subagent")
            local first_tx, first_rx = mare.task.channel()
            local target_sid, seen, notified = nil, {}, false
            local off_progress = C.cordis:on("subagent/progress", function(ev)
                if type(ev) == "table" and ev.subagent_id then
                    seen[ev.subagent_id] = true
                    if target_sid and ev.subagent_id == target_sid and not notified then
                        notified = true
                        first_tx:send(true)
                    end
                end
            end)
            local _unsub <close> = setmetatable({}, { __close = function() pcall(off_progress) end })
            local started = sa:start({
                prompt = "slow reload worker",
                name = "reload-worker",
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"slow","delay_ms":60000}]' } } },
            })
            local sid = started.subagent_id
            target_sid = sid
            if not seen[sid] then
                assert(
                    mare.task.timeout(15000, function() return first_rx:recv() end),
                    "timed out waiting for child's first subagent/progress"
                )
            end
            pcall(off_progress)
            assert(pcall(ts.get, ts, "subagent:" .. sid), "subagent missing from tasks store after first progress")
            bus:emit("subagent/progress", {
                subagent_id = sid,
                progress = {
                    tool_count = 4,
                    tokens = 1234,
                    last_action = "read notes.md",
                },
            })
            local item = ts:get("subagent:" .. sid)
            return sid, item.started_at_ms, item.tool_count, item.tokens, item.last_action
            "#,
        )
        .await;
        assert_eq!(tc0, 4);
        assert_eq!(tok0, 1234);
        assert_eq!(act0, "read notes.md");

        t.until("dock shows running worker metrics before reload", |s| {
            s.contains("reload-worker") && s.contains("4 tools")
        })
        .await;

        let after: (i64, i64, i64, String) = eval(
            &t.vt.host,
            &format!(
                r#"
                local sid = {sid:?}
                assert(mare.reload())
                local ts = C.cordis:get("tasks")
                local item = ts:get("subagent:" .. sid)
                assert(item ~= nil, "running subagent vanished from tasks store after reload")
                return item.started_at_ms or -1, item.tool_count or -1, item.tokens or -1, tostring(item.last_action)
                "#
            ),
        )
        .await;
        assert_eq!(after.0, started_ms, "started_at_ms must not reset across reload");
        assert_eq!(after.1, 4, "tool_count must survive reload");
        assert_eq!(after.2, 1234, "tokens must survive reload");
        assert_eq!(after.3, "read notes.md", "last_action must survive reload");
        t.until("dock still renders preserved metrics after reload", |s| {
            s.contains("reload-worker") && s.contains("4 tools")
        })
        .await;
        exec(&t.vt.host, &format!("pcall(mare.subagent.cancel, {sid:?})")).await;
    })
    .await;
}
