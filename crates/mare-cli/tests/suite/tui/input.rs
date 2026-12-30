//! The input box: typing, paste, history, shell mode and refused prompts.

use super::*;

#[cfg(unix)]
async fn capture_shell_spill_refs(host: &mare_host::Host) {
    global(host, "SHELL_353_SPILL", host.service_table("spill").expect("built-in spill service"));
    global(host, "SHELL_353_SESSION", host.service_table("session").expect("session service"));
    exec(
        host,
        r#"
        SHELL_353_SPILLS = {}
        SHELL_353_SAVE_ATTEMPTS = 0
        SHELL_353_SAVE_ERROR = nil
        SHELL_353_SAVE_STARTED = false
        SHELL_353_SAVE_DONE = false
        local save_owned = SHELL_353_SPILL.save_owned
        SHELL_353_SPILL.save_owned = function(self, owner, content, opts)
            SHELL_353_SAVE_ATTEMPTS = SHELL_353_SAVE_ATTEMPTS + 1
            if SHELL_353_SAVE_WAIT then
                SHELL_353_SAVE_STARTED = true
                SHELL_353_SAVE_WAIT:recv()
            end
            local ok, ref = pcall(save_owned, self, owner, content, opts)
            SHELL_353_SAVE_DONE = true
            if not ok then
                SHELL_353_SAVE_ERROR = tostring(ref)
                error(ref)
            end
            SHELL_353_SPILLS[#SHELL_353_SPILLS + 1] = { owner = owner, ref = ref }
            return ref
        end
        "#,
    )
    .await;
}

/// Shifted delete keys retain normal character deletion.
#[tokio::test]
async fn web_command_completion_still_executes_on_first_enter() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 30, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.vt.type_str("/web");
        t.until("web command hint", |screen| screen.contains("mode|search|fetch")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "selecting /web must execute on the first Enter");
        assert_eq!(t.vt.turns_ended(), 0, "the command must not reach the model");
    })
    .await
}

#[tokio::test]
async fn shifted_delete_keys_reach_the_editor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.vt.type_str("abc");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::SHIFT);
        assert_eq!(t.vt.editor_text(), "ac", "Shift+Backspace deletes before the cursor");
        t.vt.type_str("b");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Delete, Modifiers::SHIFT);
        assert_eq!(t.vt.editor_text(), "ac", "Shift+Delete deletes after the cursor");
    })
    .await
}

#[tokio::test]
async fn double_bang_backspace_leaves_each_shell_level() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.vt.type_str("!!");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "!!", "!! enters shell mode level 2");
        let s = t.screen();
        assert!(
            s.contains("!!") && s.contains("Shell command, output kept out of the context"),
            "shell level 2 prompt shown:\n{s}"
        );
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "!", "first Backspace steps back to level 1");
        let s = t.screen();
        assert!(!s.contains("!!") && s.contains("! Shell command"), "single-bang shell prompt:\n{s}");
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "second Backspace exits shell mode");
        assert!(t.screen().contains("Ask mare"), "second Backspace exits shell mode:\n{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn select_vim_count_is_consumed_after_movement_and_paging() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                local items = {}
                for i = 1, 20 do items[i] = ("item%02d"):format(i) end
                COUNT_RESULT = { mare.ui.select({ title = "CountSelect", items = items, vim = true }) }
            end)"#,
        )
        .await;
        t.until("counted select", |s| s.contains("CountSelect")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Char('3'), Modifiers::NONE);
        t.key(KeyCode::PageDown, Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("counted select closes", |s| !s.contains("CountSelect")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return COUNT_RESULT and COUNT_RESULT[1]").await, Some(15));
    })
    .await
}

#[tokio::test]
async fn configured_freeform_description_is_isolated_from_returned_tool_definitions() {
    local(async {
        let config = json!({ "tool_descriptions": { "apply_patch": "user patch description" } });
        let t = Term::with(json!([]), config, 80, 24).await;
        expose(&t.vt.host);
        let (first, again): (String, String) = eval(
            &t.vt.host,
            r#"local definition = assert(T:get("apply_patch"))
               local first = definition.freeform.description
               definition.freeform.description = "changed by caller"
               return first, T:get("apply_patch").freeform.description"#,
        )
        .await;
        assert_eq!(first, "user patch description");
        assert_eq!(again, first, "mutating a returned freeform table must not alter the registered tool");
    })
    .await
}

#[tokio::test]
async fn typing_shows_in_the_input_box_and_submit_streams_the_answer() {
    local(async {
        let mut t = Term::new(json!([{ "text": "Hello from the model." }]), 60, 16).await;
        t.vt.type_str("hi there");
        t.until("the typed text", |s| s.contains("hi there")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("Hello from the model.")).await;
        assert_eq!(t.vt.editor_text(), "", "the input box is cleared after submit");
        // the prompt and the answer are in the transcript, the input box stays at the bottom
        let screen = t.screen();
        assert!(screen.contains("hi there"), "{screen}");
        let last = trimmed(&screen).lines().count();
        assert!(last >= 3, "{screen}");
    })
    .await
}

#[tokio::test]
async fn bracketed_and_large_pastes_land_in_the_input_box() {
    local(async {
        let mut t = Term::new(json!([]), 60, 14).await;
        t.vt.paste("short paste");
        t.until("the small paste", |s| s.contains("short paste")).await;
        assert_eq!(t.vt.editor_text(), "short paste");
        let big: String = (0..30).map(|i| format!("row {i}\n")).collect();
        t.vt.paste(&big);
        t.until("the folded paste", |s| s.contains("[Pasted text #1 +")).await;
        assert!(!t.screen().contains("row 29"), "a large paste is folded, not drawn:\n{}", t.screen());
    })
    .await
}

/// Up/Down: moves through multiline drafts, enters history at the top-start boundary while
/// saving the draft, and restores that draft on Down past the newest entry.
#[tokio::test]
async fn history_needs_an_empty_input_or_the_untouched_recalled_entry() {
    local(async {
        let mut t = Term::new(json!([{ "text": "a" }, { "text": "b" }]), 70, 16).await;
        t.submit("first prompt").await;
        t.idle().await;
        t.submit("second prompt").await;
        t.idle().await;
        // single-line draft: first Up moves to col 0 (stays in draft), second Up enters history
        // while preserving the draft, and Down restores it.
        t.vt.type_str("my draft");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "my draft");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first prompt");
        t.key(KeyCode::Down, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Down, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "my draft");

        // multiline draft: Up navigates between lines before reaching (0, 0) and entering history.
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.vt.type_str("line one");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line two");
        t.key(KeyCode::Up, Modifiers::NONE); // (0, 8)
        assert_eq!(t.vt.editor_text(), "line one\nline two");
        t.key(KeyCode::Up, Modifiers::NONE); // (0, 0)
        assert_eq!(t.vt.editor_text(), "line one\nline two");
        t.key(KeyCode::Up, Modifiers::NONE); // history
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Down, Modifiers::NONE); // restore multiline draft
        assert_eq!(t.vt.editor_text(), "line one\nline two");

        // wrapped single-line draft (width 70): Up moves to wrapped top visual row, then (0, 0),
        // then enters history while preserving the wrapped draft, and Down restores it.
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        let wrapped = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi";
        assert!(wrapped.len() > 70);
        t.vt.type_str(wrapped);
        t.key(KeyCode::Up, Modifiers::NONE); // visual row 0, non-zero col (stays in wrapped draft)
        assert_eq!(t.vt.editor_text(), wrapped);
        t.key(KeyCode::Up, Modifiers::NONE); // (0, 0) (stays in wrapped draft)
        assert_eq!(t.vt.editor_text(), wrapped);
        t.key(KeyCode::Up, Modifiers::NONE); // history
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Down, Modifiers::NONE); // restore wrapped draft
        assert_eq!(t.vt.editor_text(), wrapped);

        // empty input: Up recalls, and the next Up keeps going back
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first prompt");
        t.key(KeyCode::Down, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        // while browsing, Ctrl+R searches the history (outside it, Ctrl+R is the review page):
        // type to filter, Enter puts the entry in the input
        t.ctrl('r');
        t.until("the history search", |s| s.contains("Search history")).await;
        t.vt.type_str("firs");
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the picked entry", |t| t.vt.editor_text() == "first prompt").await;
        assert!(!t.screen().contains("Search history"));
    })
    .await
}

#[tokio::test]
async fn history_search_uses_the_live_keymap_in_idle_and_browsing_states() {
    local(async {
        let mut t = Term::new(json!([{ "text": "answer" }]), 90, 20).await;
        t.ctrl('r');
        t.until("the empty history hint", |s| s.contains("No history yet")).await;
        t.vt.dismiss_notices();
        t.submit("remember this").await;
        t.idle().await;
        t.ctrl('r');
        t.until("history search from idle", |s| s.contains("Search history") && s.contains("remember this")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("history search closed", |s| !s.contains("Search history")).await;
        exec(
            &t.vt.host,
            r#"mare.keymap.set('editor', '<C-r>', false); mare.keymap.set('editor', '<C-x>', 'history-search')"#,
        )
        .await;
        t.step().await;
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "remember this");
        t.ctrl('r');
        t.step().await;
        assert!(!t.screen().contains("Search history"), "the removed binding must not search while browsing");
        t.ctrl('x');
        t.until("history search on the rebound key", |s| s.contains("Search history")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("history search closed again", |s| !s.contains("Search history")).await;
        t.key(KeyCode::End, Modifiers::NONE);
        t.ctrl('u');
        assert_eq!(t.vt.editor_text(), "");
        t.vt.type_str("draft text");
        t.ctrl('x');
        t.until("history search with a draft", |s| s.contains("Search history")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("draft restored", |s| !s.contains("Search history")).await;
        assert_eq!(t.vt.editor_text(), "draft text");
    })
    .await
}

/// Several large pastes: each placeholder expands to its own content, once.
#[tokio::test]
async fn several_paste_placeholders_submit_their_own_content() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 16).await;
        let a: String = (0..15).map(|i| format!("alpha {i}\n")).collect();
        let b: String = (0..15).map(|i| format!("beta {i}\n")).collect();
        t.vt.paste(&a);
        t.vt.type_str(" and ");
        t.vt.paste(&b);
        let text = t.vt.editor_text();
        assert!(text.contains("[Pasted text #1") && text.contains("[Pasted text #2"), "{text}");
        // past the window in which an Enter right after a paste is ignored (Windows Terminal)
        tokio::time::sleep(mare_tui::paste::GUARD_WINDOW + Duration::from_millis(50)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let h = t.history();
        assert!(h.contains("alpha 14") && h.contains("beta 14"), "{h}");
        assert!(!h.contains("[Pasted text"), "{h}");
    })
    .await
}

/// select mode turns mouse reporting on; a drag in the live area selects
/// text (reverse video) and releasing copies it through the clipboard primitive (OSC 52 here),
/// then the mouse goes back to the terminal.
#[tokio::test]
async fn select_mode_copies_a_drag_in_the_live_area() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        // the terminal path of the clipboard primitive, on any machine (debug-build seam)
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 7, row as u16);
        t.step().await;
        assert!(t.parser.screen().cell(row as u16, col).unwrap().inverse(), "the selection shows reversed");
        let _ = t.vt.output();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col + 7, row as u16);
        let immediate = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(immediate.contains("\x1b[?1002l"), "the mouse is the terminal's again");
        assert!(!t.vt.selecting());
        let want = mare_binding::clipboard::osc52_sequence("Ask mare", false).unwrap();
        let mut saw_osc52 = immediate.contains(&want);
        let end = Instant::now() + WAIT;
        loop {
            t.vt.frame().await;
            let raw = t.vt.output();
            if String::from_utf8_lossy(&raw).contains(&want) {
                saw_osc52 = true;
            }
            t.parser.process(&raw);
            if saw_osc52 && t.screen().contains("Selection sent to the") {
                break;
            }
            assert!(Instant::now() < end, "timed out waiting for OSC 52 + report:\n{}", t.screen());
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: bounded poll waiting for background copy
        }
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

#[tokio::test]
async fn select_mode_copy_does_not_block_event_loop() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "slow:400") };
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.action("select-mode");
        t.step().await;
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 7, row as u16);
        t.step().await;
        let _ = t.vt.output();

        // Releasing the mouse must return immediately without blocking the current-thread loop.
        let started = Instant::now();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col + 7, row as u16);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(150), "mouse-release copy blocked the event loop for {elapsed:?}");
        assert!(!t.vt.selecting());

        // While the slow backend runs off-thread, the UI event loop stays responsive and later
        // delivers the OSC 52 fallback + completion notice.
        let want = mare_binding::clipboard::osc52_sequence("Ask mare", false).unwrap();
        let mut saw_osc52 = false;
        let end = Instant::now() + WAIT;
        loop {
            t.vt.frame().await;
            let raw = t.vt.output();
            if String::from_utf8_lossy(&raw).contains(&want) {
                saw_osc52 = true;
            }
            t.parser.process(&raw);
            if saw_osc52 && t.screen().contains("Selection sent to the") {
                break;
            }
            assert!(Instant::now() < end, "timed out waiting for async selection copy:\n{}", t.screen());
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: bounded poll waiting for background copy
        }
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// Issue #255: `terminal.clipboard` configures `UiShared::clipboard_backend` at startup and
/// updates live via `mare.o.terminal.clipboard`.
#[tokio::test]
async fn terminal_clipboard_option_syncs_and_hot_reloads_ui_preference() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "clipboard": "terminal" } }), 80, 20).await;
        expose(&t.vt.host);
        assert_eq!(
            t.vt.ui().clipboard_backend(),
            mare_shared::ui::ClipboardBackend::Terminal,
            "startup terminal.clipboard = \"terminal\" must sync to UiShared"
        );

        exec(&t.vt.host, r#"mare.o.terminal.clipboard = "auto""#).await;
        assert_eq!(
            t.vt.ui().clipboard_backend(),
            mare_shared::ui::ClipboardBackend::Auto,
            "runtime write to mare.o.terminal.clipboard = \"auto\" must update UiShared synchronously"
        );

        exec(&t.vt.host, r#"mare.o.terminal.clipboard = "terminal""#).await;
        assert_eq!(
            t.vt.ui().clipboard_backend(),
            mare_shared::ui::ClipboardBackend::Terminal,
            "runtime write to mare.o.terminal.clipboard = \"terminal\" must update UiShared synchronously"
        );
        t.vt.shutdown().await;
    })
    .await
}

/// Issue #255: config reload syncs `terminal.clipboard` atomically at config commit (before
/// plugin reload runs) and never overwrites a newer runtime `mare.o.terminal.clipboard` write.
#[tokio::test]
async fn terminal_clipboard_reload_syncs_before_plugin_apply_and_preserves_mid_reload_writes() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/clip_probe.lua"),
            r#"return {
                name = "clip_probe",
                config_schema = { seq = { type = "integer", default = 1 } },
                apply = function(_, opts)
                    if mare._on_reload_apply then
                        mare._on_reload_apply(opts and opts.seq or 0)
                    end
                end,
            }"#,
        )
        .unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', terminal = { clipboard = 'auto' } }\nmare.plugin('clip_probe', { seq = 1 })\n",
        )
        .unwrap();

        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);
        let ui_for_lua = h.ui.clone();
        let read_ui_fn = mare_shared::lua::reg::test_sync_fn(h.lua(), move |_, ()| {
            Ok(ui_for_lua.clipboard_backend() == mare_shared::ui::ClipboardBackend::Terminal)
        })
        .unwrap();
        h.lua()
            .globals()
            .get::<mlua::Table>("mare")
            .unwrap()
            .set("_read_ui_clip", read_ui_fn)
            .unwrap();
        assert_eq!(h.ui.clipboard_backend(), mare_shared::ui::ClipboardBackend::Auto);

        // 1) Reload to `terminal`: reloaded plugin `apply` immediately sees `Terminal` mid-reload.
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', terminal = { clipboard = 'terminal' } }\nmare.plugin('clip_probe', { seq = 2 })\n",
        )
        .unwrap();
        exec(
            &h,
            "MID_RELOAD_TERM = nil; mare._on_reload_apply = function() MID_RELOAD_TERM = mare._read_ui_clip() end",
        )
        .await;
        let report1 = h.reload_config().await.unwrap();
        assert_eq!(report1["reloaded"], serde_json::json!(["clip_probe"]), "{report1}");
        let mid_term: bool = eval(&h, "return MID_RELOAD_TERM").await;
        assert!(mid_term, "reloaded plugin apply must observe new terminal.clipboard mid-reload");
        assert_eq!(h.ui.clipboard_backend(), mare_shared::ui::ClipboardBackend::Terminal);

        // 2) Reload from `auto` to `terminal` while plugin `apply` writes `mare.o.terminal.clipboard = 'auto'`:
        //    `finish_reevaluate` must preserve the mid-reload runtime write instead of clobbering it.
        exec(&h, "mare.o.terminal.clipboard = 'auto'").await;
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', terminal = { clipboard = 'terminal' } }\nmare.plugin('clip_probe', { seq = 3 })\n",
        )
        .unwrap();
        exec(
            &h,
            r#"
            MID_RELOAD_WAS_TERM = nil
            mare._on_reload_apply = function()
                MID_RELOAD_WAS_TERM = mare._read_ui_clip()
                mare.o.terminal.clipboard = "auto"
            end
            "#,
        )
        .await;
        let report2 = h.reload_config().await.unwrap();
        assert_eq!(report2["reloaded"], serde_json::json!(["clip_probe"]), "{report2}");
        let mid_was_term: bool = eval(&h, "return MID_RELOAD_WAS_TERM").await;
        assert!(mid_was_term, "config commit must set Terminal before async plugin reload");
        assert_eq!(
            h.ui.clipboard_backend(),
            mare_shared::ui::ClipboardBackend::Auto,
            "finish_reevaluate must not overwrite mid-reload runtime mare.o.terminal.clipboard write"
        );
        h.shutdown().await;
    })
    .await
}

/// Paste-burst detection (on by default on Windows, whose console may not bracket pastes) with
/// keys arriving at paste speed: the Enters inside the burst are newlines, not submits; an Enter
/// typed after a pause submits the whole text.
#[tokio::test]
async fn an_unbracketed_paste_keeps_its_newlines() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 20).await;
        t.vt.set_paste_burst(true);
        t.ended = t.vt.turns_ended();
        exec(
            &t.vt.host,
            r#"
            PASTE_SUPER_HITS = 0
            mare.keymap.set("global", "<D-k>", function()
                PASTE_SUPER_HITS = PASTE_SUPER_HITS + 1
            end, { desc = "paste burst super test", when = "!paste_burst" })
            "#,
        )
        .await;
        // one key event after another, as fast as a terminal delivers a paste
        t.vt.type_str("first line\nsecond line\nthird");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "first line\nsecond line\nthird", "a pasted Enter submitted");
        assert!(!t.vt.busy());
        t.vt.key(KeyEvent::new(KeyCode::Char('k'), Modifiers::SUPER));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return PASTE_SUPER_HITS").await, 1);
        assert_eq!(t.vt.editor_text(), "first line\nsecond line\nthird", "Super shortcut must not enter paste text");
        // a person's Enter, after the burst window (120 ms) closed
        tokio::time::sleep(Duration::from_millis(250)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("got it")).await;
        assert!(t.history().contains("third"), "{}", t.history());
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn windows_altgr_paste_burst_char_keeps_enter_as_newline() {
    local(async {
        let mut t = Term::new(json!([]), 80, 20).await;
        t.vt.set_paste_burst(true);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        tokio::time::pause();
        t.vt.type_str("first");
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "first@\n", "AltGr is text inside an unbracketed paste burst");
        assert_eq!(t.vt.turns_ended(), 0, "Enter inside the burst must not submit");
        exec(&t.vt.host, r#"ALTGR_BURST_HITS = 0; mare.keymap.set("global", "<C-M-@>", function() ALTGR_BURST_HITS = ALTGR_BURST_HITS + 1 end, { desc = "AltGr shortcut", when = "!paste_burst" })"#).await;
        t.vt.type_str("second");
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_BURST_HITS").await, 1);
        assert_eq!(t.vt.editor_text(), "first@\nsecond");
        t.key(KeyCode::Enter, Modifiers::NONE);
        assert!(t.vt.editor_text().is_empty(), "shortcut cleared burst before Enter");
    })
    .await
}

/// Ctrl+S runs a shell line while idle; Alt+Enter inserts a newline before a slash command runs.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_s_runs_shell_and_alt_enter_adds_an_idle_newline() {
    local(async {
        let mut t = Term::new(json!([]), 100, 40).await;
        t.vt.type_str("!echo steered-$((40+2))");
        t.ctrl('s');
        t.until("the shell output", |s| s.contains("steered-42")).await;
        t.vt.type_str("/hotkeys");
        t.key(KeyCode::Enter, Modifiers::ALT);
        assert_eq!(t.vt.editor_text(), "/hotkeys\n");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the /hotkeys overlay", |s| s.contains("Key bindings")).await;
        assert_eq!(t.vt.turns_ended(), 0, "nothing went to the model");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        // `shell-mode.lua` renders `!cmd` output to the TUI before `agent:append` finishes
        // persisting it to the session journal; wait for the append to commit.
        wait_until(WAIT_SECS, "shell output appended to context", || {
            let h = t.vt.host.clone();
            async move {
                eval::<String>(&h, "return mare.json.encode(AG:list_messages().data)").await.contains("steered-42")
            }
        })
        .await;
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(!messages.contains("/hotkeys") && !messages.contains("!echo"), "{messages}");
        assert!(messages.contains("steered-42"), "the !cmd output is context: {messages}");
    })
    .await
}

/// the host's durable-start gate covers tool calls only. With the session journal
/// open, a user's `!` command and a plugin's own process (statusline / review style
/// `mare.proc.run`, outside any tool call) still run.
#[cfg(unix)]
#[tokio::test]
async fn shell_lines_and_plugin_processes_run_while_the_session_is_saved() {
    local(async {
        let mut t = Term::new(json!([{ "text": "noted" }]), 100, 40).await;
        t.submit("hello").await;
        t.idle().await;
        global(&t.vt.host, "SS", t.vt.host.service_table("session").unwrap());
        let journal: bool = eval(&t.vt.host, "return SS:info(nil).path ~= nil").await;
        assert!(journal, "the session journal is open");
        t.vt.type_str("!echo bang-$((40+2))");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the shell output", |s| s.contains("bang-42")).await;
        let out: String =
            eval(&t.vt.host, r#"return mare.proc.run({ cmd = "sh", args = { "-c", "echo plugin-ok" } }).stdout"#).await;
        assert_eq!(out.trim(), "plugin-ok");
    })
    .await
}

/// `!` shell mode: `!` on an empty input becomes the prompt (never shown twice), a
/// `/path` after it opens no command menu, Backspace on the empty line leaves the mode.
#[tokio::test]
async fn entering_shell_with_unchanged_raw_text_invalidates_pending_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            mare.ui.editor_config({shell=false})
            SAME_GATE, SAME_WAIT = mare.task.channel()
            SAME_STARTED, SAME_FINISHED = false, false
            mare.ui.completion.register({name='same-text', triggers={'!'}, min_prefix=2, timeout_ms=10000,
                complete=function()
                    SAME_STARTED=true; SAME_WAIT:recv(); SAME_FINISHED=true
                    return {{label='STALE-SAME-TEXT',insert='STALE'}}
                end})
        "#,
        )
        .await;
        t.step().await;
        t.vt.type_str("!@x");
        t.until_vt("completion started", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SAME_STARTED")).unwrap_or(false)
        })
        .await;
        exec(&t.vt.host, "mare.ui.editor_config({shell={placeholder='shell'}})").await;
        t.step().await;
        exec(&t.vt.host, "mare.ui.set_editor('!@x')").await;
        tokio::time::timeout(Duration::from_secs(5), t.until("same text in shell mode", |s| s.contains("! @x")))
            .await
            .expect("shell mode was not entered");
        exec(&t.vt.host, "SAME_GATE:send(true)").await;
        t.until_vt("completion settled", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SAME_FINISHED")).unwrap_or(false)
        })
        .await;
        t.step().await;
        assert!(!t.screen().contains("STALE-SAME-TEXT"), "{}", t.screen());
    })
    .await
}

#[cfg(unix)]
fn shell_backing(node: &mare_shared::ui::Node) -> Option<&std::sync::Arc<mare_shared::ui::Node>> {
    use mare_shared::ui::Node;
    match node {
        Node::Shared(body) => Some(body),
        Node::Lines(nodes) => nodes.iter().find_map(shell_backing),
        Node::Indent { child, .. } | Node::Clip { child, .. } => shell_backing(child),
        _ => None,
    }
}

#[cfg(unix)]
fn shell_body_text(node: &mare_shared::ui::Node) -> String {
    use mare_shared::ui::Node;
    match node {
        Node::Paragraph { line, .. } | Node::Line(line) => line.plain(),
        Node::Lines(nodes) => nodes.iter().map(shell_body_text).collect::<Vec<_>>().join("\n"),
        Node::Indent { child, .. } | Node::Clip { child, .. } => shell_body_text(child),
        Node::Shared(body) => shell_body_text(body),
        _ => String::new(),
    }
}

#[cfg(unix)]
fn shared_shell_body(nodes: &(mare_shared::ui::Node, mare_shared::ui::Node)) -> String {
    let collapsed = shell_backing(&nodes.0).expect("collapsed backing");
    let expanded = shell_backing(&nodes.1).expect("expanded backing");
    assert!(std::sync::Arc::ptr_eq(collapsed, expanded), "actual Rust nodes must share the output");
    shell_body_text(collapsed)
}

/// Repro #217: inspect actual committed Rust block data, before and after eviction.
#[cfg(unix)]
#[tokio::test]
async fn repro_217_shell_mode_shares_output_backing_and_keeps_visual_clipping() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": { "shell-mode": { "retained_blocks": 1, "expanded_max_bytes": 4096, "preview_lines": 5 } }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("!!echo share-small");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("short output block", |t| t.vt.tool_block_nodes().len() == 1).await;
        assert_eq!(shared_shell_body(&t.vt.tool_block_nodes()[0]), "share-small");

        t.vt.type_str(r#"!!awk 'BEGIN{for(i=1;i<=100;i++) printf "multi-%03d\n", i}'"#);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("multiline output", |s| s.contains("95 more lines")).await;
        let before = shared_shell_body(&t.vt.tool_block_nodes()[1]);
        assert!(before.contains("multi-100"));

        t.vt.type_str(r#"!!awk 'BEGIN{for(i=1;i<=3000;i++) printf "界"}'"#);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("bounded UTF-8 output and evicted older block", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 3
                && shell_body_text(&nodes[1].0).contains("multi-001")
                && !shell_body_text(&nodes[1].0).contains("multi-100")
        })
        .await;
        let nodes = t.vt.tool_block_nodes();
        let old = shared_shell_body(&nodes[1]);
        let recent = shared_shell_body(&nodes[2]);
        assert!(old.contains("multi-001") && !old.contains("multi-100") && old.len() < before.len() / 2);
        assert!(recent.starts_with("界") && recent.len() <= 4096, "retained UTF-8 body: {} bytes", recent.len());
        let lines = mare_tui::render::render_node(&nodes[1].0, 100, &mare_shared::style::Theme::default(), 0);
        assert!(lines.iter().any(|l| l.plain().contains("95 output lines omitted")));
        for node in [&nodes[2].0, &nodes[2].1] {
            let lines = mare_tui::render::render_node(node, 100, &mare_shared::style::Theme::default(), 0);
            assert!(lines.iter().skip(1).any(|l| l.plain().contains("界")), "UTF-8 text must be visible");
        }

        // Evict the already bounded single-line output, keeping its nonempty UTF-8 preview.
        t.vt.type_str("!!seq 1 100");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let prior = shell_backing(&nodes[2].0).unwrap().clone();
        drop(nodes);
        t.until_vt("third large block committed and prior backing replaced", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 4 && shell_backing(&nodes[2].0).is_some_and(|now| !std::sync::Arc::ptr_eq(&prior, now))
        })
        .await;
        let nodes = t.vt.tool_block_nodes();
        let retained = shared_shell_body(&nodes[2]);
        assert!(retained.starts_with("界") && retained.len() <= 4096);
    })
    .await
}

/// Wrapped screen rows and omitted original lines are different units after eviction.
#[cfg(unix)]
#[tokio::test]
async fn shell_mode_evicted_wrapped_output_separates_folded_rows_and_omitted_lines() {
    use mare_shared::ui::Node;
    fn find_clip(node: &Node) -> Option<&Node> {
        match node {
            Node::Clip { .. } => Some(node),
            Node::Indent { child, .. } => find_clip(child),
            Node::Lines(items) => items.iter().find_map(find_clip),
            _ => None,
        }
    }
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({"plugins": {"shell-mode": {"retained_blocks": 1, "expanded_max_bytes": 16384, "preview_lines": 5}}}),
            json!({}), 44, 30, |_| {},
        ).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str(r#"!!awk 'BEGIN{for(i=1;i<=100;i++) printf "wrapped-%03d alpha beta gamma delta epsilon zeta eta theta iota kappa\n", i}'"#);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("long output committed", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 1 && shell_body_text(&nodes[0].0).contains("wrapped-100")
        }).await;
        let theme = mare_shared::style::Theme::default();
        let width = 50;
        let render = |node: &Node| mare_tui::render::render_node(node, width, &theme, 0);
        let nodes = t.vt.tool_block_nodes();
        let before = find_clip(&nodes[0].0).unwrap();
        let Node::Clip { max, omitted, child, .. } = before else { unreachable!() };
        let folded = render(child).len().saturating_sub(*max);
        assert!(*omitted == 0 && folded > 95, "long lines must wrap");
        assert!(render(before).iter().any(|l| l.plain() == format!("… {folded} more lines (ctrl+o to expand)")));
        drop(nodes);

        t.vt.type_str("!!seq 1 100");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("wrapped output eviction applied", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 2 && !shell_body_text(&nodes[0].0).contains("wrapped-100")
        }).await;
        let nodes = t.vt.tool_block_nodes();
        let after = find_clip(&nodes[0].0).unwrap();
        let Node::Clip { max, omitted, child, .. } = after else { unreachable!() };
        let folded = render(child).len().saturating_sub(*max);
        assert_eq!(*omitted, 95, "five logical output lines remain");
        assert!(folded > 0, "the remaining logical lines still wrap");
        let hints = render(after).iter().map(|l| l.plain()).collect::<Vec<_>>();
        assert!(hints.contains(&format!("… {folded} more lines (ctrl+o to expand)")), "{hints:?}");
        assert!(hints.contains(&"… 95 output lines omitted (ctrl+o for details)".into()), "{hints:?}");
        let retained = shared_shell_body(&nodes[0]);
        assert_eq!(retained.lines().count(), 5);
        assert!(!retained.contains("wrapped-100"));
    }).await
}

#[cfg(unix)]
#[tokio::test]
async fn shell_mode_spills_older_large_outputs_and_keeps_recent_expandable() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": {
                    "shell-mode": {
                        "retained_blocks": 2,
                        "preview_lines": 5,
                        "expanded_max_bytes": 16 * 1024
                    }
                }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        capture_shell_spill_refs(&t.vt.host).await;

        exec(
            &t.vt.host,
            r#"
            SHELL_353_PUSHES, SHELL_353_UPDATES = {}, {}
            local orig_push = mare.ui.push
            mare.ui.push = function(kind, opts)
                local id = orig_push(kind, opts)
                if kind == "tool" and type(opts) == "table" and opts.expanded then
                    SHELL_353_PUSHES[#SHELL_353_PUSHES + 1] = mare.json.encode(opts.expanded)
                end
                return id
            end
            local orig_update = mare.ui.update
            mare.ui.update = function(id, opts)
                if type(opts) == "table" and opts.expanded then
                    SHELL_353_UPDATES[#SHELL_353_UPDATES + 1] = mare.json.encode(opts.expanded)
                end
                return orig_update(id, opts)
            end
            "#,
        )
        .await;

        for run in 1..=3 {
            let cmd = format!("!awk 'BEGIN{{for(i=1;i<=120;i++) printf \"run{run}-line-%03d %080d\\n\", i, i}}'");
            t.vt.type_str(&cmd);
            t.key(KeyCode::Enter, Modifiers::NONE);
            let marker = format!("run{run}-line-001");
            t.until("shell output committed", |s| s.contains(&marker)).await;
        }

        t.until_vt("oldest shell output eviction update", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #SHELL_353_UPDATES")).unwrap_or(0)
                == 1
        })
        .await;

        t.until_vt("oldest Rust block replaced", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 3 && !shell_body_text(&nodes[0].0).contains("run1-line-120")
        })
        .await;
        let nodes = t.vt.tool_block_nodes();
        let first = shared_shell_body(&nodes[0]);
        assert!(first.len() <= 4096 && first.contains("run1-line-001") && !first.contains("run1-line-120"));
        assert!(shared_shell_body(&nodes[1]).contains("run2-line-120"));
        assert!(shared_shell_body(&nodes[2]).contains("run3-line-120"));

        let (updates, spill_id, owner, path, content, evicted, second, third): (
            i64,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &t.vt.host,
            r#"
            local saved = assert(
                SHELL_353_SPILLS[1],
                ("old output must be saved on eviction (attempts=%d, error=%s)"):format(
                    SHELL_353_SAVE_ATTEMPTS,
                    tostring(SHELL_353_SAVE_ERROR)
                )
            )
            local ref = saved.ref
            local output = SHELL_353_SPILL:read_owned(saved.owner, ref.spill_id).content
            return #SHELL_353_UPDATES, ref.spill_id, saved.owner, ref.path or "", output,
                SHELL_353_UPDATES[1] or "", SHELL_353_PUSHES[2] or "", SHELL_353_PUSHES[3] or ""
            "#,
        )
        .await;
        assert_eq!(updates, 1, "the oldest large block should be compacted once");
        assert!(!owner.is_empty());
        assert!(!spill_id.is_empty(), "eviction must retain a real mare.spill locator");
        assert!(path.contains("/spill-results/"), "spill must use Mare's session-owned storage: {path}");
        assert!(content.contains("run1-line-001") && content.contains("run1-line-120"), "{content}");
        assert!(evicted.contains(&path), "evicted expanded output must retain the retrieval path: {evicted}");
        assert!(evicted.contains("run1-line-001") && !evicted.contains("run1-line-120"), "{evicted}");
        assert!(second.contains("run2-line-120"), "recent output remains expandable: {second}");
        assert!(third.contains("run3-line-120"), "recent output remains expandable: {third}");
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn shell_mode_evicts_already_spilled_backing_without_saving_again() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": { "shell-mode": { "retained_blocks": 1, "expanded_max_bytes": 4096, "preview_lines": 5 } }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        capture_shell_spill_refs(&t.vt.host).await;
        for run in 1..=2 {
            let cmd = format!("!!awk 'BEGIN{{for(i=1;i<=120;i++) printf \"spilled{run}-%03d %080d\\n\", i, i}}'");
            t.vt.type_str(&cmd);
            t.key(KeyCode::Enter, Modifiers::NONE);
            let marker = format!("spilled{run}-001");
            t.until("spill output committed", |s| s.contains(&marker)).await;
            if run == 1 {
                let body = shared_shell_body(&t.vt.tool_block_nodes()[0]);
                assert!(body.len() <= 4096 && body.contains("spilled1-020") && !body.contains("spilled1-120"));
            }
        }
        t.until_vt("already-spilled block eviction applied", |t| {
            let nodes = t.vt.tool_block_nodes();
            nodes.len() == 2 && !shell_body_text(&nodes[0].0).contains("spilled1-020")
        })
        .await;
        let nodes = t.vt.tool_block_nodes();
        let old = shared_shell_body(&nodes[0]);
        let recent = shared_shell_body(&nodes[1]);
        assert!(old.contains("spilled1-001") && !old.contains("spilled1-020") && old.len() < recent.len());
        assert!(recent.contains("spilled2-020") && !recent.contains("spilled2-120") && recent.len() <= 4096);
        assert_eq!(
            eval::<i64>(&t.vt.host, "return SHELL_353_SAVE_ATTEMPTS").await,
            2,
            "eviction must reuse the original spill"
        );
        let (old_path, content): (String, String) = eval(
            &t.vt.host,
            r#"
            local saved = assert(SHELL_353_SPILLS[1], tostring(SHELL_353_SAVE_ERROR))
            assert(SHELL_353_SPILLS[2], tostring(SHELL_353_SAVE_ERROR))
            return saved.ref.path,
                SHELL_353_SPILL:read_owned(saved.owner, saved.ref.spill_id).content
        "#,
        )
        .await;
        assert!(shell_body_text(&nodes[0].1).contains(&old_path));
        assert!(content.contains("spilled1-001") && content.contains("spilled1-120"));
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn shell_mode_spill_failure_falls_back_to_truncated_output() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": {
                    "shell-mode": {
                        "expanded_max_bytes": 4096,
                        "retained_blocks": 1,
                        "preview_lines": 5
                    }
                }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        capture_shell_spill_refs(&t.vt.host).await;
        exec(
            &t.vt.host,
            r#"
            SHELL_353_SAVE_ATTEMPTS = 0
            SHELL_353_FAILURE_PUSHES = {}
            SHELL_353_SPILL.save_owned = function()
                SHELL_353_SAVE_ATTEMPTS = SHELL_353_SAVE_ATTEMPTS + 1
                error("injected spill write failure")
            end
            local orig_push = mare.ui.push
            mare.ui.push = function(kind, opts)
                local id = orig_push(kind, opts)
                if kind == "tool" and type(opts) == "table" and opts.expanded then
                    SHELL_353_FAILURE_PUSHES[#SHELL_353_FAILURE_PUSHES + 1] = mare.json.encode(opts.expanded)
                end
                return id
            end
            "#,
        )
        .await;

        t.vt.type_str("!!awk 'BEGIN{for(i=1;i<=120;i++) printf \"spill-fail-%03d %080d\\n\", i, i}'");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("shell output after spill failure", |s| s.contains("spill-fail-001")).await;
        let (attempts, expanded): (i64, String) = eval(
            &t.vt.host,
            r#"return SHELL_353_SAVE_ATTEMPTS, SHELL_353_FAILURE_PUSHES[#SHELL_353_FAILURE_PUSHES] or """#,
        )
        .await;
        assert_eq!(attempts, 1, "oversized output should attempt one spill save");
        assert!(expanded.contains("output truncated"), "spill failure must show a bounded fallback: {expanded}");
        assert!(!expanded.contains("/spill-results/"), "failed save must not claim a retrievable file: {expanded}");
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn shell_mode_discards_output_if_session_changes_during_spill_save() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": {
                    "shell-mode": {
                        "expanded_max_bytes": 4096,
                        "retained_blocks": 1,
                        "preview_lines": 5
                    }
                }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        capture_shell_spill_refs(&t.vt.host).await;
        global(&t.vt.host, "SHELL_353_AGENT", t.vt.host.service_table("agent").unwrap());
        let original_owner: String = eval(&t.vt.host, "return SHELL_353_SESSION:info().session_id").await;
        exec(
            &t.vt.host,
            r#"
            SHELL_353_SAVE_GATE, SHELL_353_SAVE_WAIT = mare.task.channel()
            SHELL_353_STALE_PUSHES, SHELL_353_APPEND_CALLS = 0, 0
            local orig_push = mare.ui.push
            mare.ui.push = function(kind, opts)
                if kind == "tool" and type(opts) == "table" and opts.node
                    and mare.json.encode(opts.node):find("stale-output-001", 1, true)
                then
                    SHELL_353_STALE_PUSHES = SHELL_353_STALE_PUSHES + 1
                end
                return orig_push(kind, opts)
            end
            local orig_append = SHELL_353_AGENT.append
            SHELL_353_AGENT.append = function(...)
                SHELL_353_APPEND_CALLS = SHELL_353_APPEND_CALLS + 1
                return orig_append(...)
            end
            "#,
        )
        .await;

        t.vt.type_str("!awk 'BEGIN{for(i=1;i<=120;i++) printf \"stale-output-%03d %080d\\n\", i, i}'");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("real spill save is suspended", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SHELL_353_SAVE_STARTED"))
                .unwrap_or(false)
        })
        .await;

        t.submit("/new").await;
        let current_owner: String = eval(&t.vt.host, "return SHELL_353_SESSION:info().session_id").await;
        assert_ne!(original_owner, current_owner, "the test must switch sessions while save_owned is pending");
        exec(&t.vt.host, "SHELL_353_SAVE_GATE:send(true)").await;
        t.until_vt("real spill save resumes", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SHELL_353_SAVE_DONE"))
                .unwrap_or(false)
        })
        .await;

        let (spill_attempts, stale_pushes, append_calls, current_messages): (i64, i64, i64, String) = eval(
            &t.vt.host,
            r#"
            return SHELL_353_SAVE_ATTEMPTS, SHELL_353_STALE_PUSHES, SHELL_353_APPEND_CALLS,
                mare.json.encode(SHELL_353_AGENT:list_messages().data)
            "#,
        )
        .await;
        assert_eq!(spill_attempts, 1, "the test must exercise the real spill service path");
        assert_eq!(stale_pushes, 0, "old-session output must not create a block after switching sessions");
        assert_eq!(append_calls, 0, "old-session output must not append to the new session context");
        assert!(!current_messages.contains("stale-output-001"), "new session messages: {current_messages}");
    })
    .await
}

/// A command typed after `/new` but before the switch has ended runs in the new session; the
/// switch cancels only what ran in the old one.
#[cfg(unix)]
#[tokio::test]
async fn shell_command_typed_during_a_session_switch_runs_after_it() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 100, 30, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            OLD, GATE, WAIT = S:info().session_id, mare.task.channel()
            -- after the new session is published, before the switch announces it
            C.cordis:on("agent/messages-replaced", function() WAIT:recv() end)
            "#,
        )
        .await;
        t.vt.type_str("/new");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the switch to begin", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return S:switching()")).unwrap_or(false)
        })
        .await;
        // still running when the switch ends, if it started at once
        t.vt.type_str("!!sleep 1; echo ran in $((40 + 2))");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the command to leave the input box", |t| t.vt.editor_text().is_empty()).await;
        exec(&t.vt.host, "GATE:send(true)").await;
        t.until("the command's output", |screen| screen.contains("ran in 42")).await;
        assert!(eval::<bool>(&t.vt.host, "return S:info().session_id ~= OLD").await, "/new must have switched");
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn shell_mode_spill_ownership_survives_reload_and_session_change() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([]),
            json!({
                "plugins": {
                    "shell-mode": {
                        "preview_lines": 5,
                        "retained_blocks": 1,
                        "expanded_max_bytes": 4096
                    }
                }
            }),
            json!({}),
            100,
            30,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        capture_shell_spill_refs(&t.vt.host).await;
        let owner_a: String = eval(&t.vt.host, "return SHELL_353_SESSION:info().session_id").await;

        t.vt.type_str("!!awk 'BEGIN{for(i=1;i<=120;i++) printf \"owner-a-%03d %080d\\n\", i, i}'");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("session A spill output", |screen| screen.contains("owner-a-001")).await;
        let (saved_owner, spill_id, path, content_a): (String, String, String, String) = eval(
            &t.vt.host,
            r#"
            local saved = assert(
                SHELL_353_SPILLS[1],
                ("large session A output should spill immediately (attempts=%d, error=%s)"):format(
                    SHELL_353_SAVE_ATTEMPTS,
                    tostring(SHELL_353_SAVE_ERROR)
                )
            )
            return saved.owner, saved.ref.spill_id, saved.ref.path or "",
                SHELL_353_SPILL:read_owned(saved.owner, saved.ref.spill_id).content
            "#,
        )
        .await;
        assert_eq!(saved_owner, owner_a);
        assert!(!spill_id.is_empty());
        assert!(path.contains("/spill-results/"), "expected the session-owned spill path: {path}");
        assert!(content_a.contains("owner-a-001") && content_a.contains("owner-a-120"));

        t.submit("/reload shell-mode").await;
        t.until("targeted shell-mode reload", |screen| screen.contains("Reloaded 1 plugin(s)")).await;
        assert!(t.screen().contains("owner-a-001"), "the old shell block remains in the transcript after reload");
        let after_reload: String = eval(
            &t.vt.host,
            "return SHELL_353_SPILL:read_owned(SHELL_353_SPILLS[1].owner, SHELL_353_SPILLS[1].ref.spill_id).content",
        )
        .await;
        assert!(after_reload.contains("owner-a-120"), "reload must not invalidate the block's spill reference");

        t.submit("/new").await;
        // The new session id is visible before the switch ends; a command typed in between belongs to
        // the old session, and the switch cancels it.
        t.until("the switch to the new session", |screen| screen.contains("New session")).await;
        let owner_b: String = eval(&t.vt.host, "return SHELL_353_SESSION:info().session_id").await;
        assert_ne!(owner_a, owner_b, "/new must switch to a new spill owner");
        let (old_output, owner_b_can_read_a): (String, bool) = eval(
            &t.vt.host,
            r#"
            local saved = SHELL_353_SPILLS[1]
            local output = SHELL_353_SPILL:read_owned(saved.owner, saved.ref.spill_id).content
            local ok = pcall(SHELL_353_SPILL.read_owned, SHELL_353_SPILL, SHELL_353_SESSION:info().session_id, saved.ref.spill_id)
            return output, ok
            "#,
        )
        .await;
        assert!(old_output.contains("owner-a-120"), "session change must leave session A's spill retrievable");
        assert!(!owner_b_can_read_a, "session B must not read a session A spill_id");

        t.vt.type_str("!!awk 'BEGIN{for(i=1;i<=120;i++) printf \"owner-b-%03d %080d\\n\", i, i}'");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("session B spill output", |screen| screen.contains("owner-b-001")).await;
        let (saved_owner_b, spill_id_b, content_b, owner_a_can_read_b): (String, String, String, bool) = eval(
            &t.vt.host,
            r#"
            local saved_a, saved_b = SHELL_353_SPILLS[1], SHELL_353_SPILLS[2]
            local output = SHELL_353_SPILL:read_owned(saved_b.owner, saved_b.ref.spill_id).content
            local ok = pcall(SHELL_353_SPILL.read_owned, SHELL_353_SPILL, saved_a.owner, saved_b.ref.spill_id)
            return saved_b.owner, saved_b.ref.spill_id, output, ok
            "#,
        )
        .await;
        assert_eq!(saved_owner_b, owner_b);
        assert!(!spill_id_b.is_empty());
        assert!(content_b.contains("owner-b-001") && content_b.contains("owner-b-120"));
        assert!(!owner_a_can_read_b, "session A must not read a session B spill_id");
    })
    .await
}

#[tokio::test]
async fn shell_entry_invalidates_inflight_completion_and_tab_reports_mode() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(&t.vt.host, r#"
            GATE, WAIT = mare.task.channel()
            STARTED, FINISHED, FORCE_CTX = false, false, nil
            mare.ui.completion.register({name='shell-probe', triggers={'@'}, min_prefix=0, timeout_ms=3000,
                enabled=function(ev) return not ev.shell_mode or ev.force end,
                complete=function(ev)
                    if ev.shell_mode then FORCE_CTX={ev.force,ev.shell_level}; return {{label='@forced',insert='@forced'}} end
                    STARTED=true; WAIT:recv(); FINISHED=true
                    return {{label='@STALE',insert='@stale'}}
                end})
        "#).await;
        t.vt.type_str("@a");
        t.until_vt("completion started", |t| futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return STARTED")).unwrap_or(false)).await;
        exec(&t.vt.host, "mare.ui.set_editor('!@x')").await;
        t.until("shell mode", |s| s.contains("! @x")).await;
        exec(&t.vt.host, "GATE:send(true)").await;
        t.until_vt("stale completion finished", |t| futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return FINISHED")).unwrap_or(false)).await;
        assert!(!t.screen().contains("@STALE"));
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("explicit completion", |s| s.contains("@forced")).await;
        let (force, level): (bool, i64) = eval(&t.vt.host, "return FORCE_CTX[1], FORCE_CTX[2]").await;
        assert!(force);
        assert_eq!(level, 1);
    }).await
}

#[tokio::test]
async fn whitespace_paste_preserves_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.vt.type_str("a");
        t.vt.paste(" ");
        assert_eq!(t.vt.editor_text(), "a ");
    })
    .await
}

#[tokio::test]
async fn shell_at_argument_does_not_steal_enter_for_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(&t.vt.host, r#"mare.ui.completion.register({name='at-test', triggers={'@'}, min_prefix=0, enabled=function(ev) return not ev.shell_mode or ev.force end, complete=function() return {{label='@data.json', insert='@wrong'}} end})"#).await;
        t.vt.type_str("!curl -d @data.json");
        for _ in 0..20 { t.step().await; }
        t.key(KeyCode::Enter, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "", "Enter must submit the shell command");
    }).await
}

#[tokio::test]
async fn shell_aware_completion_can_automatically_offer_candidates() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            mare.ui.completion.register({name='shell-only', triggers={'@'}, min_prefix=0,
                enabled=function(ev) return ev.shell_mode and not ev.force end,
                complete=function() return {{label='@shell-candidate',insert='@shell-candidate'}} end})
        "#,
        )
        .await;
        t.vt.type_str("!@x");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !t.screen().contains("@shell-candidate") && std::time::Instant::now() < deadline {
            t.step().await;
            tokio::task::yield_now().await;
        }
        assert!(t.screen().contains("@shell-candidate"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn bang_on_an_empty_input_turns_the_prompt_into_shell_mode() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("!");
        t.until("the shell prompt", |s| s.contains("! Shell command")).await;
        assert!(t.screen().contains("Esc to leave shell mode"), "{}", t.screen());
        t.vt.type_str("/bin/ls");
        t.step().await;
        let s = t.screen();
        assert!(s.contains("! /bin/ls") && !s.contains("!/bin") && !s.contains("/compact"), "{s}");
        assert_eq!(t.vt.editor_text(), "!/bin/ls");
        while t.vt.editor_text().len() > 1 {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.until("the normal prompt", |s| s.contains("Ask mare")).await;
        assert_eq!(t.vt.editor_text(), "");
    })
    .await
}

/// Shell mode belongs to whoever sets `editor_config{ shell }` (the shell-mode plugin): once it
/// is switched off, `!` is an ordinary character.
#[tokio::test]
async fn shell_mode_exists_only_while_a_plugin_enables_it() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(&t.vt.host, "mare.ui.editor_config({ shell = false })").await;
        t.step().await;
        t.vt.type_str("!");
        t.step().await;
        let s = t.screen();
        assert!(!s.contains("Shell command"), "{s}");
        t.vt.type_str("x");
        assert_eq!(t.vt.editor_text(), "!x");
    })
    .await
}

/// `editor_config{ suggestion }` stands in the empty idle composer until text or a turn takes
/// its place; `false` gives the configured placeholder back.
#[tokio::test]
async fn a_suggestion_is_a_transient_placeholder() {
    local(async {
        let mut t = Term::new(json!([{ "text": "ok", "delay_ms": 3000 }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(&t.vt.host, "mare.ui.editor_config({ placeholder = 'CONFIGURED' })").await;
        exec(&t.vt.host, "mare.ui.editor_config({ suggestion = 'SUGGESTED' })").await;
        t.until("suggestion", |s| s.contains("SUGGESTED") && !s.contains("CONFIGURED")).await;
        t.vt.type_str("x");
        t.until("typing hides it", |s| !s.contains("SUGGESTED")).await;
        t.vt.key(KeyEvent::new(KeyCode::Backspace, Modifiers::NONE));
        t.until("shown again on the empty editor", |s| s.contains("SUGGESTED")).await;
        t.vt.type_str("go");
        t.vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        t.until("busy", |s| s.contains("Queue a message") && !s.contains("SUGGESTED")).await;
        t.until("idle again", |s| s.contains("SUGGESTED")).await;
        exec(&t.vt.host, "mare.ui.editor_config({ suggestion = false })").await;
        t.until("placeholder restored", |s| s.contains("CONFIGURED") && !s.contains("SUGGESTED")).await;
    })
    .await
}

/// A prompt a hook refuses is "not sent:
/// <reason>" in the transcript, is not added to the conversation, and its text goes back into the
/// input box — in front of what was typed since.
#[tokio::test]
async fn a_refused_prompt_goes_back_into_the_input_box() {
    local(async {
        let mut t = Term::new(json!([{ "text": "answered" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare._veto = true
               C.cordis:get("policy"):voter("request/ready", function()
                 if mare._veto then return { decision = "deny", reason = "held by the test hook" } end
               end)"#,
        )
        .await;
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the refusal", |s| s.contains("not sent: held by the test hook")).await;
        assert_eq!(t.vt.editor_text(), "please refactor");
        let messages: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
        assert!(!messages.contains("please refactor"), "a refused prompt is not in the conversation: {messages}");
        // typed meanwhile: the refused text goes in front of it
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.ended = t.vt.turns_ended();
        exec(&t.vt.host, r#"A:prompt("from a plugin")"#).await;
        t.vt.type_str("new draft");
        t.idle().await;
        assert_eq!(t.vt.editor_text(), "from a plugin\n\nnew draft");
        exec(&t.vt.host, "mare._veto = false").await;
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("answered")).await;
    })
    .await
}

/// Select mode freezes the live snapshot at drag start so streaming or notice shifts during the
/// drag do not copy wrong rows; releasing above the live area still finishes selection and turns
/// mouse reporting off; opening a transcript or modal overlay exits select mode.
#[tokio::test]
async fn select_mode_freezes_drag_snapshot_clamps_up_and_exits_on_overlay() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };

        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.until_vt("startup settled", |t| t.vt.startup_finished()).await;
        t.vt.dismiss_notices();
        t.step().await;
        t.submit("fill the screen").await;
        t.idle().await;

        // 1. Releasing the mouse above the live area's top row still ends selection and disables mouse mode.
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        assert!(row > 0, "expected live area below row 0 after scrollback fill:\n{screen}");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        let _ = t.vt.output();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col, 0);
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(!t.vt.selecting(), "releasing above live area must exit select mode");
        assert!(out.contains("\x1b[?1002l"), "mouse reporting must disable on out-of-bounds release: {out:?}");
        t.vt.dismiss_notices();
        t.step().await;

        // 2. Live-area shift during an active drag must still copy what was under the pointer at press.
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 7, row as u16);
        t.step().await;
        // Shift live area while left button is still held (working spinner + multi-line notice).
        exec(
            &t.vt.host,
            r#"mare.ui.working("Streaming", "busy detail")
               mare.ui.notify("Notice row one\nNotice row two\nNotice row three")"#,
        )
        .await;
        t.step().await;
        let _ = t.vt.output();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col + 7, row as u16);
        let immediate = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(immediate.contains("\x1b[?1002l"), "mouse reporting must turn off after release");
        assert!(!t.vt.selecting());
        let want = mare_binding::clipboard::osc52_sequence("Ask mare", false).unwrap();
        let mut saw_osc52 = immediate.contains(&want);
        let end = Instant::now() + WAIT;
        loop {
            t.vt.frame().await;
            let raw = t.vt.output();
            if String::from_utf8_lossy(&raw).contains(&want) {
                saw_osc52 = true;
            }
            t.parser.process(&raw);
            if saw_osc52 && t.screen().contains("Selection sent to the") {
                break;
            }
            assert!(
                Instant::now() < end,
                "copied text drifted or timed out after live-area shift (row={row} col={col} selecting={}): saw_osc52={saw_osc52}\nscreen:\n{}",
                t.vt.selecting(),
                t.screen()
            );
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: bounded poll waiting for background copy
        }
        exec(&t.vt.host, "mare.ui.working(nil)").await;
        t.vt.dismiss_notices();
        t.step().await;

        // 3. Opening a plugin transcript view or modal while in select mode exits select mode.
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        let _ = t.vt.output();
        exec(&t.vt.host, r#"mare.ui.transcript("View", mare.ui.Line("transcript line"))"#).await;
        t.vt.frame().await;
        let bytes = t.vt.output();
        t.parser.process(&bytes);
        let out = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!t.vt.selecting(), "TranscriptView must exit select mode");
        assert!(out.contains("\x1b[?1002l"), "mouse reporting must disable when TranscriptView opens: {out:?}");
        exec(&t.vt.host, r#"mare.ui.transcript_close("View")"#).await;
        t.step().await;

        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        exec(&t.vt.host, r#"mare.ui.overlay("Info", "modal body")"#).await;
        t.step().await;
        assert!(!t.vt.selecting(), "opening an overlay modal must exit select mode");

        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// A notification suppressed by `only_unfocused` while the terminal is focused must not poison the
/// `dedupe_ms` window, so a subsequent blocked event with the same text after the terminal loses
/// focus still emits the OS notification.
#[tokio::test]
async fn notify_suppressed_while_focused_does_not_poison_dedupe_window() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().builtins(&["status", "notify"]).faux(json!([])).config(json!({
            "logo": false,
            "plugins": {
                "permissions": { "enabled": true },
                "onboarding": { "plugins": false },
                "notify": {
                    "enabled": true,
                    "only_unfocused": true,
                    "protocol": "osc9",
                    "dedupe_ms": 60000
                }
            }
        }));
        b.opts.mode = Mode::Tui;
        let owned = OwnedVt::new(env, b.opts, 80, 16).await;
        let mut t = Term::from_vt(owned, vt100::Parser::new(nz(16), nz(80), 2000));
        t.step().await;
        t.until_vt("startup settled", |t| t.vt.startup_finished()).await;
        expose(&t.vt.host);

        // Terminal is focused: blocked notification is suppressed and must NOT consume dedupe_ms.
        t.vt.focus(true);
        t.step().await;
        let _ = t.vt.output();
        exec(&t.vt.host, r#"C.cordis:emit("status/changed", { state = "blocked", message = "Approve tool call" })"#)
            .await;
        t.vt.frame().await;
        let focused_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(!focused_out.contains("\x1b]9;"), "focused terminal must not emit OS notification: {focused_out:?}");

        // Return to idle, then lose focus, then enter blocked with the same text within dedupe_ms.
        exec(&t.vt.host, r#"C.cordis:emit("status/changed", { state = "idle", message = "" })"#).await;
        t.vt.focus(false);
        t.vt.frame().await;
        let _ = t.vt.output();
        exec(&t.vt.host, r#"C.cordis:emit("status/changed", { state = "blocked", message = "Approve tool call" })"#)
            .await;
        for _ in 0..4 {
            t.vt.frame().await;
            let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
            if out.contains("\x1b]9;") {
                assert!(out.contains("Approve tool call"), "unexpected notification payload: {out:?}");
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("expected unfocused blocked event with same text not to be swallowed by dedupe_ms");
    })
    .await
}

/// Typing past a cached completion prefix and pressing Enter while the visible popup is still
/// refreshing must dismiss the stale popup without accepting the stale candidate or prematurely
/// submitting; pressing Enter once the popup is closed then submits the current editor text.
#[tokio::test]
async fn enter_does_not_accept_stale_completion_popup_after_typing() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            GATE, WAIT = mare.task.channel()
            EXPORT_STARTED = false
            SUBMITTED = {}
            C.cordis:on("input/submit", function(ev)
                SUBMITTED[#SUBMITTED + 1] = ev.text
                ev.handled = true
            end)
            mare.ui.completion.register({
                name = "stale-enter-test",
                triggers = { "/" },
                min_prefix = 1,
                timeout_ms = 5000,
                complete = function(ev)
                    if ev.token == "/ex" then
                        return { { label = "/exit", insert = "/exit", auto_execute = true } }
                    end
                    if ev.token == "/export" then
                        EXPORT_STARTED = true
                        WAIT:recv()
                        return { { label = "late-export-result", insert = "/export", auto_execute = true } }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        // Open the completion popup for `/ex` (selecting auto-execute `/exit`).
        t.vt.type_str("/ex");
        t.until("stale completion popup opens", |s| s.contains("/exit")).await;

        // Keep typing `port` so the editor holds `/export` while `/export`'s completion is still
        // in flight, then press Enter immediately: dismiss the refreshing popup and leave `/export`
        // in the editor without accepting stale `/exit` or submitting prematurely.
        t.vt.type_str("port");
        t.until_vt("export completion started", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return EXPORT_STARTED")).unwrap_or(false)
        })
        .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            eval::<i64>(&t.vt.host, "return #SUBMITTED").await,
            0,
            "first Enter while the visible popup is refreshing must not submit or accept stale /exit"
        );
        assert_eq!(t.vt.editor_text(), "/export", "draft must stay intact for editing or explicit submit");

        // Now that the popup is closed, pressing Enter submits `/export`.
        assert!(!t.screen().contains("/exit"), "stale popup must close");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("submit recorded", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #SUBMITTED")).unwrap_or(0) >= 1
        })
        .await;
        let submitted: String = eval(&t.vt.host, "return SUBMITTED[1]").await;
        assert_eq!(submitted, "/export", "Enter after closing popup must submit /export rather than stale /exit");

        exec(&t.vt.host, "GATE:send(true)").await;
        t.until_vt("late completion processed by TUI", |t| t.vt.completion_reply_seen("late-export-result")).await;
        assert_eq!(t.vt.completion_popup_state(), (false, false));
        assert_eq!(t.vt.editor_text(), "");
        assert_eq!(eval::<i64>(&t.vt.host, "return #SUBMITTED").await, 1);
        assert!(!t.screen().contains("late-export-result"), "old response must not reopen popup");

        // Positive case: when the popup matches the current token, Enter still accepts and runs it.
        t.vt.type_str("/ex");
        t.until("fresh completion popup opens", |s| s.contains("/exit")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("second submit recorded", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #SUBMITTED")).unwrap_or(0) >= 2
        })
        .await;
        let accepted: String = eval(&t.vt.host, "return SUBMITTED[2]").await;
        assert_eq!(accepted, "/exit", "Enter on a fresh matching popup must still accept and execute /exit");
    })
    .await
}

#[tokio::test]
async fn clipped_zero_height_completion_does_not_swallow_enter() {
    local(async {
        // Small terminal height (6 rows): a 4-line multiline draft + borders + status fills max_h,
        // causing `fit_live_regions` to clip `StackRegion::Completion` to 0 lines.
        let mut t = Term::with(json!([]), json!({"plugins": {"file-ref": {"enabled": false}}}), 80, 6).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            GATE_CLIP, WAIT_CLIP = mare.task.channel()
            CLIP_REFRESH_STARTED = false
            SUBMITTED_CLIP = {}
            C.cordis:on("input/submit", function(ev)
                SUBMITTED_CLIP[#SUBMITTED_CLIP + 1] = ev.text
                ev.handled = true
            end)
            mare.ui.completion.register({
                name = "clipped-completion",
                triggers = { "@" },
                min_prefix = 1,
                timeout_ms = 5000,
                complete = function(ev)
                    if ev.token == "@s" then
                        return { { label = "@src/", insert = "@src/" } }
                    end
                    if ev.token == "@sr" then
                        CLIP_REFRESH_STARTED = true
                        WAIT_CLIP:recv()
                        return { { label = "@src/main.rs", insert = "@src/main.rs " } }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        // Build a multiline draft so the editor + status consume the full viewport height.
        t.vt.type_str("line 1");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line 2");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line 3");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("@s");
        t.until_vt("initial completion processed", |t| {
            t.vt.completion_reply_seen("@src/") && t.vt.completion_popup_state().0
        })
        .await;
        assert_eq!(t.vt.completion_popup_state(), (true, false), "popup must exist but be clipped");
        assert!(
            !t.screen().contains("@src/"),
            "completion popup should be clipped to 0 lines in small viewport:\n{}",
            t.screen()
        );

        // Type `r` so a refresh is pending while the clipped popup sits in internal state.
        t.vt.type_str("r");
        t.until_vt("clipped refresh pending", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return CLIP_REFRESH_STARTED"))
                .unwrap_or(false)
        })
        .await;
        assert_eq!(t.vt.completion_popup_state(), (true, false));

        // Because nothing is visibly rendered for completion, Enter must submit immediately.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("clipped enter submits immediately", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #SUBMITTED_CLIP")).unwrap_or(0) >= 1
        })
        .await;
        let submitted: String = eval(&t.vt.host, "return SUBMITTED_CLIP[1]").await;
        exec(&t.vt.host, "GATE_CLIP:send(true)").await;
        t.until_vt("clipped refresh processed", |t| t.vt.completion_reply_seen("@src/main.rs")).await;
        assert_eq!(t.vt.completion_popup_state(), (false, false));
        assert_eq!(eval::<i64>(&t.vt.host, "return #SUBMITTED_CLIP").await, 1);
        assert_eq!(
            submitted, "line 1\nline 2\nline 3\n@sr",
            "Enter must submit when completion popup was clipped to 0 lines"
        );
    })
    .await
}

/// Issue #486: a completion popup clipped to zero visible rows by terminal height must not
/// capture Up, Down, or Tab (each key verified independently from a fresh `(true, false)` state).
#[tokio::test]
async fn clipped_zero_height_completion_does_not_capture_up_down_or_tab_repro_486() {
    async fn setup_clipped_completion(cursor_on_third_line: bool) -> Term {
        let mut t = Term::with(json!([]), json!({"plugins": {"file-ref": {"enabled": false}}}), 80, 6).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            mare.ui.completion.register({
                name = "clipped-nav",
                triggers = { "@" },
                min_prefix = 1,
                complete = function(ev)
                    if ev.token == "@s" then
                        return {
                            { label = "@src/one.rs", insert = "@src/one.rs " },
                            { label = "@src/two.rs", insert = "@src/two.rs " },
                        }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        t.vt.type_str("line 1");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line 2");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        if cursor_on_third_line {
            t.key(KeyCode::Enter, Modifiers::SHIFT);
            t.vt.type_str("line 4");
            t.key(KeyCode::Up, Modifiers::NONE);
        } else {
            t.vt.type_str("line 3");
            t.key(KeyCode::Enter, Modifiers::SHIFT);
        }
        t.vt.type_str("@s");
        t.until_vt("clipped completion computed", |t| {
            t.vt.completion_reply_seen("@src/one.rs") && t.vt.completion_popup_state() == (true, false)
        })
        .await;
        t
    }

    local(async {
        // 1. Tab independently from fresh `(popup_open, rendered_visible) == (true, false)`.
        {
            let mut t = setup_clipped_completion(false).await;
            t.key(KeyCode::Tab, Modifiers::NONE);
            t.step().await;
            assert_eq!(
                t.vt.editor_text(),
                "line 1\nline 2\nline 3\n@s",
                "Tab must not accept an invisible 0-row clipped completion popup"
            );
        }

        // 2. Up independently from fresh `(popup_open, rendered_visible) == (true, false)`.
        {
            let mut t = setup_clipped_completion(false).await;
            t.key(KeyCode::Up, Modifiers::NONE);
            t.step().await;
            t.vt.type_str("X");
            t.step().await;
            assert_eq!(
                t.vt.editor_text(),
                "line 1\nline 2\nliXne 3\n@s",
                "Up must move cursor to previous editor line when completion popup is clipped to 0 rows"
            );
        }

        // 3. Down independently from fresh `(popup_open, rendered_visible) == (true, false)`
        //    with `@s` on line 3 above `line 4`.
        {
            let mut t = setup_clipped_completion(true).await;
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
            t.vt.type_str("Y");
            t.step().await;
            assert_eq!(
                t.vt.editor_text(),
                "line 1\nline 2\n@s\nliYne 4",
                "Down must move cursor to next editor line when completion popup is clipped to 0 rows"
            );
        }
    })
    .await
}

/// Issue #486 scope check: restricting `is_rendered_visible()` to Up/Down/Tab leaves `Esc`
/// during queue-edit and `COMPLETION_OPEN` predicates (like `<S-Tab>`) governed by `is_open()`.
#[tokio::test]
async fn queue_edit_esc_and_shift_tab_respect_open_completion_when_clipped_repro_486() {
    local(async {
        let slow = "z".repeat(4000);
        let mut t = Term::with(
            json!([{ "text": slow, "delay_ms": 20 }]),
            json!({"plugins": {"file-ref": {"enabled": false}}}),
            80,
            6,
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        global(&t.vt.host, "P", t.vt.host.service_table("permissions").unwrap());
        exec(
            &t.vt.host,
            r#"
            mare.ui.completion.register({
                name = "clipped-nav",
                triggers = { "@" },
                min_prefix = 1,
                complete = function(ev)
                    if ev.token == "@s" then
                        return {
                            { label = "@src/one.rs", insert = "@src/one.rs " },
                            { label = "@src/two.rs", insert = "@src/two.rs " },
                        }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        t.submit("go slowly").await;
        t.until_vt("turn running", |t| t.vt.busy()).await;
        t.vt.type_str("first");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("first queued", |t| t.vt.queued_count() == 1).await;

        t.key(KeyCode::Up, Modifiers::NONE);
        t.until_vt("first selected", |t| t.vt.queue_mode() == mare_tui::queue_keys::SELECTING).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("first loaded into queue edit", |t| {
            t.vt.queue_mode() == mare_tui::queue_keys::EDITING && t.vt.editor_text() == "first"
        })
        .await;

        for n in 2..=3 {
            t.key(KeyCode::Enter, Modifiers::SHIFT);
            t.vt.type_str(&format!("line {n}"));
        }
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("@s");
        t.until_vt("clipped completion computed during queue edit", |t| {
            t.vt.completion_reply_seen("@src/one.rs") && t.vt.completion_popup_state() == (true, false)
        })
        .await;

        let preset_before: String = eval(&t.vt.host, "return P:preset()").await;
        t.key(KeyCode::BackTab, Modifiers::SHIFT);
        t.step().await;
        let preset_after: String = eval(&t.vt.host, "return P:preset()").await;
        assert!(
            !t.vt.has_modal(),
            "COMPLETION_OPEN must prevent `<S-Tab>` from opening the permission picker while popup is open"
        );
        assert_eq!(
            preset_after, preset_before,
            "COMPLETION_OPEN must still suppress `<S-Tab>` permission cycling while popup is open"
        );

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.completion_popup_state(),
            (false, false),
            "Esc during queue-edit must close the open completion popup first"
        );
        assert_eq!(
            t.vt.editor_text(),
            "first\nline 2\nline 3\n@s",
            "Esc with open clipped completion must not emit queue-cancel or discard the edited draft"
        );
        assert_eq!(
            t.vt.queue_mode(),
            mare_tui::queue_keys::EDITING,
            "queue editing must remain active after Esc closes completion"
        );
    })
    .await
}

#[tokio::test]
async fn visible_completion_with_changed_cursor_does_not_submit() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
          CURSOR_SUBMITTED = 0
          C.cordis:on("input/submit", function(ev) CURSOR_SUBMITTED = CURSOR_SUBMITTED + 1; ev.handled = true end)
          mare.ui.completion.register({
            name = "cursor-completion", triggers = {"@"}, min_prefix = 1,
            complete = function(ev)
              if ev.token == "@src" then return {{label="@src/main.rs", insert="@src/main.rs "}} end
              return {}
            end
          })
        "#,
        )
        .await;
        t.vt.type_str("check @src");
        t.until("visible completion", |s| s.contains("@src/main.rs")).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        assert!(t.screen().contains("@src/main.rs"));
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "check @src");
        assert_eq!(eval::<i64>(&t.vt.host, "return CURSOR_SUBMITTED").await, 0);
        assert!(!t.screen().contains("@src/main.rs"));
    })
    .await
}

#[tokio::test]
async fn repro_249_enter_does_not_submit_draft_while_visible_completion_refreshing() {
    local(async {
        let mut t = Term::with(json!([]), json!({"plugins": {"file-ref": {"enabled": false}}}), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            GATE249, WAIT249 = mare.task.channel()
            REFRESH_STARTED = false
            SUBMITTED249 = {}
            C.cordis:on("input/submit", function(ev)
                SUBMITTED249[#SUBMITTED249 + 1] = ev.text
                ev.handled = true
            end)
            mare.ui.completion.register({
                name = "repro-249",
                triggers = { "@" },
                min_prefix = 1,
                timeout_ms = 5000,
                complete = function(ev)
                    if ev.token == "@s" then
                        return { { label = "@src/", insert = "@src/" } }
                    end
                    if ev.token == "@sr" then
                        REFRESH_STARTED = true
                        WAIT249:recv()
                        return { { label = "@src/main.rs", insert = "@src/main.rs " } }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        t.vt.type_str("check @s");
        t.until("initial popup visible", |s| s.contains("@src/")).await;
        t.vt.type_str("r");
        t.until_vt("refresh pending", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return REFRESH_STARTED")).unwrap_or(false)
        })
        .await;
        assert!(t.screen().contains("@src/"), "old popup must remain visible during refresh:\n{}", t.screen());

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "check @sr", "Enter must leave the unfinished draft in the editor");
        assert_eq!(eval::<i64>(&t.vt.host, "return #SUBMITTED249").await, 0, "draft must not submit");
        assert!(!t.screen().contains("@src/"), "stale popup must close");
        exec(&t.vt.host, "GATE249:send(true)").await;
        t.until_vt("late completion processed by TUI", |t| t.vt.completion_reply_seen("@src/main.rs")).await;
        assert_eq!(t.vt.completion_popup_state(), (false, false));
        assert_eq!(t.vt.editor_text(), "check @sr");
        assert!(!t.screen().contains("@src/main.rs"), "late response must not reopen popup");
        assert_eq!(
            eval::<i64>(&t.vt.host, "return #SUBMITTED249").await,
            0,
            "refresh completion must not submit the draft"
        );
    })
    .await
}

#[tokio::test]
async fn notify_delivers_when_focus_reporting_never_arrived_repro_280() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().builtins(&["status", "notify"]).faux(json!([])).config(json!({
            "logo": false,
            "plugins": {
                "permissions": { "enabled": true },
                "onboarding": { "plugins": false },
                "notify": {
                    "enabled": true,
                    "only_unfocused": true,
                    "protocol": "osc9",
                    "dedupe_ms": 0
                }
            }
        }));
        b.opts.mode = Mode::Tui;
        let owned = OwnedVt::new(env, b.opts, 80, 16).await;
        let mut t = Term::from_vt(owned, vt100::Parser::new(nz(16), nz(80), 2000));
        t.step().await;
        t.until_vt("startup settled", |t| t.vt.startup_finished()).await;
        t.vt.wait_startup_settled().await;
        t.vt.reset_loop_state();
        expose(&t.vt.host);

        // Simulate a terminal that never sends FocusIn/FocusOut: user presses a key only.
        t.vt.send_tty_event(mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE)));
        t.vt.run_production_loop_for(Duration::from_millis(50)).await;
        let _ = t.vt.output();

        // Trigger an eligible notification with only_unfocused=true; focus reporting never arrived.
        let sent: bool = eval(
            &t.vt.host,
            r#"return mare.ui.notify_os("Turn finished", { only_unfocused = true, protocol = "osc9" })"#,
        )
        .await;
        assert!(
            sent,
            "notify_os with only_unfocused=true must still deliver when terminal never reported FocusIn/FocusOut (focus_known={})",
            t.vt.ui().focus_known.load(std::sync::atomic::Ordering::Relaxed)
        );
    })
    .await
}

#[tokio::test]
async fn notify_delivers_turn_completion_after_input_without_focus_reports_and_suppresses_after_focus_in() {
    local(async {
        let env = TestEnv::new().await;
        let mut b =
            env.host().builtins(&["status", "notify"]).faux(json!([{ "text": "done without focus" }])).config(json!({
                "logo": false,
                "plugins": {
                    "permissions": { "enabled": true },
                    "onboarding": { "plugins": false },
                    "notify": {
                        "enabled": true,
                        "only_unfocused": true,
                        "min_turn_ms": 0,
                        "protocol": "osc9",
                        "dedupe_ms": 0
                    }
                }
            }));
        b.opts.mode = Mode::Tui;
        let owned = OwnedVt::new(env, b.opts, 80, 16).await;
        let mut t = Term::from_vt(owned, vt100::Parser::new(nz(16), nz(80), 2000));
        t.step().await;
        t.until_vt("startup settled", |t| t.vt.startup_finished()).await;
        t.vt.wait_startup_settled().await;
        t.vt.reset_loop_state();
        expose(&t.vt.host);

        // Input events alone (Key, Paste, Mouse) must not claim focus-report availability.
        t.vt.send_tty_event(mare_tui::tty::Event::Paste("hi".into()));
        t.vt.send_tty_event(mare_tui::tty::Event::Mouse(mare_tui::tty::MouseEvent {
            kind: mare_tui::tty::MouseEventKind::Moved,
            column: 1,
            row: 1,
            modifiers: Modifiers::NONE,
        }));
        t.vt.send_tty_event(mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Char('!'), Modifiers::NONE)));
        t.vt.run_production_loop_for(Duration::from_millis(50)).await;
        assert!(!t.vt.ui().focus_known.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return mare.ui.focused()").await, None);
        let _ = t.vt.output();

        // Submit the editor via Enter (still no FocusIn/FocusOut) and wait for turn completion.
        t.vt.send_tty_event(mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE)));
        let mut saw_osc9 = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            t.vt.run_production_loop_for(Duration::from_millis(30)).await;
            let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
            if out.contains("\x1b]9;") {
                saw_osc9 = true;
                break;
            }
        }
        assert!(saw_osc9, "expected OSC 9 turn-completion notification when focus reporting never arrived");
        assert!(!t.vt.ui().focus_known.load(std::sync::atomic::Ordering::Relaxed));

        // Once the terminal reports FocusIn, focus is known and only_unfocused suppresses notifications.
        t.vt.send_tty_event(mare_tui::tty::Event::FocusIn);
        t.vt.run_production_loop_for(Duration::from_millis(30)).await;
        assert!(t.vt.ui().focus_known.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return mare.ui.focused()").await, Some(true));
        let sent_while_focused: bool =
            eval(&t.vt.host, r#"return mare.ui.notify_os("Suppressed", { only_unfocused = true, protocol = "osc9" })"#)
                .await;
        assert!(!sent_while_focused, "notify_os with only_unfocused=true must suppress once FocusIn arrived");

        // After FocusOut, a subsequent keypress still restores known focused=true.
        t.vt.send_tty_event(mare_tui::tty::Event::FocusOut);
        t.vt.run_production_loop_for(Duration::from_millis(30)).await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return mare.ui.focused()").await, Some(false));
        t.vt.send_tty_event(mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE)));
        t.vt.run_production_loop_for(Duration::from_millis(30)).await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return mare.ui.focused()").await, Some(true));
    })
    .await
}

#[tokio::test]
async fn paste_sanitizes_ansi_escapes_in_select_and_help_filters() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        // 1. Open Help modal (`?`) and paste ANSI-styled text into its filter.
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help modal opens", |s| s.contains("─ Keys ─")).await;
        t.vt.paste("\x1b[31mquit\x1b[0m\r\nignored-second-line");
        t.until("sanitized help filter matches quit", |s| s.contains("/ quit") && s.contains("1 of")).await;
        let help_screen = t.screen();
        assert!(
            !help_screen.contains("[31m") && !help_screen.contains("[0m"),
            "ANSI escape fragments leaked into Help filter:\n{help_screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("help modal closes", |s| !s.contains("─ Keys ─")).await;

        // 2. Open Select modal and paste ANSI-styled text into its search filter.
        exec(
            &t.vt.host,
            r#"
            PICKED = nil
            mare.task.spawn(function()
                local idx = mare.ui.select({
                    title = "Pick Target",
                    items = {
                        { label = "alpha-item" },
                        { label = "needle-target" },
                        { label = "omega-item" },
                    },
                })
                PICKED = idx
            end)
            "#,
        )
        .await;
        t.until("select modal opens", |s| s.contains("Pick Target")).await;
        t.vt.paste("\x1b[1;32mneedle\x1b[0m\r\nsecond-line");
        t.until("sanitized select filter narrows to needle-target", |s| {
            s.contains("needle-target") && !s.contains("alpha-item")
        })
        .await;
        let sel_screen = t.screen();
        assert!(
            !sel_screen.contains("[1;32m") && !sel_screen.contains("[0m"),
            "ANSI escape fragments leaked into Select filter:\n{sel_screen}"
        );
        // Clear post-paste Enter guard (`PasteGuard`) with a non-Enter navigation key before accepting.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("select picked needle-target", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<i64>>(&t.vt.host, "return PICKED")).flatten().is_some()
        })
        .await;
        let picked: i64 = eval(&t.vt.host, "return PICKED").await;
        assert_eq!(picked, 2, "pasting ANSI-styled text into Select filter must match needle-target");
    })
    .await
}

#[tokio::test]
async fn repro_247_inline_bracketed_paste_refreshes_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        // Inline bracketed paste of `/he` (e.g. short IME commit).
        t.vt.paste("/he");
        for _ in 0..8 {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            t.screen().contains("/help"),
            "inline bracketed paste '/he' did not open /help completion popup:\n{}",
            t.screen()
        );

        // Large folded pastes (>10 lines) stay folded and do not trigger completion.
        t.ctrl('c');
        t.step().await;
        let big = format!("/he\n{}", "line\n".repeat(12));
        t.vt.paste(&big);
        for _ in 0..5 {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            t.screen().contains("[Pasted text #"),
            "large paste must still fold into a placeholder token:\n{}",
            t.screen()
        );
        assert!(!t.screen().contains("/help"), "folded large paste must not open command completion:\n{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn undecodable_image_paste_fallback_refreshes_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        let tmp = tempfile::tempdir().unwrap();
        let broken = tmp.path().join("broken.png");
        std::fs::write(&broken, b"not-a-valid-png").unwrap();
        let broken_str = broken.to_string_lossy().into_owned();

        exec(
            &t.vt.host,
            r#"
            COMPLETION_QUERIES = {}
            mare.ui.completion.register({
                name = "test-broken-img",
                triggers = { "@" },
                min_prefix = 0,
                complete = function(ev)
                    COMPLETION_QUERIES[#COMPLETION_QUERIES + 1] = ev.token
                    if ev.token:find("broken.png", 1, true) then
                        return { { label = "broken-img-match", insert = "@broken.png" } }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        t.key(KeyCode::Char('@'), Modifiers::NONE);
        t.step().await;
        t.vt.paste(&broken_str);
        t.until_vt("undecodable image fallback triggers completion", |t| {
            t.screen().contains("broken-img-match") && t.screen().contains("image:")
        })
        .await;
        let saw_query: bool = eval(
            &t.vt.host,
            r#"for _, q in ipairs(COMPLETION_QUERIES) do
                   if q:find("broken.png", 1, true) then return true end
               end
               return false"#,
        )
        .await;
        assert!(saw_query, "undecodable image fallback must refresh completion with pasted path");
    })
    .await
}

#[tokio::test]
async fn repro_248_file_completion_stays_active_after_accepting_quoted_dir() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            let dir = env.cwd.join("my dir");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("child.txt"), "hello").unwrap();
        })
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.vt.type_str("@my");
        t.until("quoted dir completion", |s| s.contains("@\"my dir/\"")).await;
        // Accept the quoted directory completion.
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        let after_accept = t.vt.editor_text();
        assert_eq!(after_accept, r#"@"my dir/""#, "accepting quoted dir leaves cursor before closing quote");
        // Continue typing `ch` to complete `child.txt` inside `my dir/`.
        t.vt.type_str("ch");
        // Wait for the reply computed for `ch`: the directory popup opened by Tab already lists
        // `child.txt` alongside `@"my dir/"`, so wait until the directory item is replaced.
        t.until("child file completion inside quoted dir", |s| s.contains("child.txt") && !s.contains(r#"@"my dir/""#))
            .await;
        // Accepting the child completion replaces the quoted token cleanly without leaving a stray quote.
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            "@\"my dir/child.txt\" ",
            "accepting child inside quoted directory must consume the closing quote cleanly"
        );
    })
    .await
}

#[tokio::test]
async fn other_completion_source_inserting_quoted_dir_literal_keeps_cursor_at_end() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r##"
            mare.ui.completion.register({
                name = "literal-quoted-dir",
                triggers = { "#" },
                min_prefix = 1,
                complete = function(ev)
                    if ev.token == "#q" then
                        return { { label = '#q -> @"foo/"', insert = '@"foo/"' } }
                    end
                    return {}
                end,
            })
            "##,
        )
        .await;

        t.vt.type_str("#q");
        t.until("custom source popup", |s| s.contains("@\"foo/\"")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        // Without explicit `cursor_offset`, cursor must remain at the end of the inserted literal.
        t.vt.type_str("x");
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            "@\"foo/\"x",
            "completion item without cursor_offset must not shift cursor inside quotes"
        );
    })
    .await
}

/// A terminal bracketed paste must not overtake an earlier clipboard paste that is still
/// encoding into the same main-editor draft.
#[tokio::test]
async fn ordinary_paste_waits_for_earlier_clipboard_paste_on_same_target() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;

        t.vt.capture_clipboard_target();
        let first = t.vt.start_clipboard_paste();
        t.vt.paste("B");
        t.vt.drain_pending();
        assert_eq!(t.vt.editor_text(), "", "terminal paste must not overtake the earlier clipboard paste");

        t.vt.send_clipboard_text_for(first, "A");
        t.vt.drain_pending();
        assert_eq!(t.vt.editor_text(), "AB", "pastes into the same draft must keep their start order");
    })
    .await
}

#[tokio::test]
async fn composed_characters_and_super_shortcuts_reach_editor_and_filters() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            GLOBAL_SUPER_K = 0
            GLOBAL_Q_HITS = 0
            mare.keymap.set("global", "<D-k>", function()
                GLOBAL_SUPER_K = GLOBAL_SUPER_K + 1
            end, { desc = "test global super+k" })
            mare.keymap.set("global", "q", function()
                GLOBAL_Q_HITS = GLOBAL_Q_HITS + 1
            end, { desc = "unmodified q stays text" })
            "#,
        )
        .await;

        // Terminal-composed Option characters arrive as ordinary text. Windows AltGr is the
        // exception: the platform reports Ctrl+Alt+Char for its composed character.
        t.vt.type_str("hiq");
        if cfg!(windows) {
            t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        } else {
            t.vt.key(KeyEvent::new(KeyCode::Char('['), Modifiers::CONTROL | Modifiers::ALT));
            t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::ALT));
            t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::NONE));
        }
        t.vt.key(KeyEvent::new(KeyCode::Char('ø'), Modifiers::NONE));
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::SUPER));
        t.vt.key(KeyEvent::new(KeyCode::Char('k'), Modifiers::SUPER));
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hiq@ø", "editor must accept composed characters and reject Super shortcuts");
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_Q_HITS").await, 0, "global must not steal unmodified text");
        let super_hits: i64 = eval(&t.vt.host, "return GLOBAL_SUPER_K").await;
        assert_eq!(super_hits, 1, "global Super+k binding must fire when editor is focused");

        // Modal Select uses the same rule for search filters.
        exec(
            &t.vt.host,
            r#"
            PICKED_360 = nil
            PICKED_FILTER_360 = nil
            mare.task.spawn(function()
                local index, _, _, filter = mare.ui.select({
                    title = "Pick Composed",
                    items = { { label = "plain-one" }, { label = "tag@ø-match" } },
                })
                PICKED_360 = index
                PICKED_FILTER_360 = filter
            end)
            "#,
        )
        .await;
        t.until("select modal opens", |s| s.contains("Pick Composed")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::CONTROL));
        if cfg!(windows) {
            t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        } else {
            t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::NONE));
        }
        t.vt.key(KeyEvent::new(KeyCode::Char('ø'), Modifiers::NONE));
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::SUPER));
        t.until("composed text filters select", |s| s.contains("tag@ø-match") && !s.contains("plain-one")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("select picked composed match", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<i64>>(&t.vt.host, "return PICKED_360"))
                .flatten()
                .is_some()
        })
        .await;
        let picked: i64 = eval(&t.vt.host, "return PICKED_360").await;
        assert_eq!(picked, 2, "Select filter must match composed @ø without stray '['");
        let filter: String = eval(&t.vt.host, "return PICKED_FILTER_360").await;
        assert_eq!(filter, "@ø", "Select must preserve the exact composed filter and ignore unbound Super chords");
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn windows_altgr_bindings_precede_editor_and_global_text_fallbacks() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            ALTGR_EDITOR_HITS = 0
            ALTGR_GLOBAL_HITS = 0
            ALTGR_EDITOR_BINDING = mare.keymap.set("editor", "<C-M-@>", function()
                ALTGR_EDITOR_HITS = ALTGR_EDITOR_HITS + 1
            end, { desc = "editor AltGr binding" })
            mare.keymap.set("global", "<C-M-@>", function()
                ALTGR_GLOBAL_HITS = ALTGR_GLOBAL_HITS + 1
            end, { desc = "global AltGr binding" })
            "#,
        )
        .await;

        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_EDITOR_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_GLOBAL_HITS").await, 0);
        assert_eq!(t.vt.editor_text(), "", "editor binding must precede AltGr insertion and global bindings");

        exec(&t.vt.host, "mare.keymap.remove(ALTGR_EDITOR_BINDING)").await;
        t.step().await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_GLOBAL_HITS").await, 1);
        assert_eq!(t.vt.editor_text(), "", "matched global binding must not insert AltGr text");

        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(t.vt.editor_text(), "€", "unbound AltGr input must remain text");
        exec(&t.vt.host, r#"mare.keymap.context("editor.altgr-normal", { parent = "editor", swallow_printable = true, active = true })"#).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_GLOBAL_HITS").await, 2);
        assert_eq!(t.vt.editor_text(), "€", "only the unbound AltGr text is swallowed");
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn windows_altgr_global_bindings_precede_transcript_and_select_search_text() {
    local(async {
        let mut t = Term::new(json!([{ "text": "needle in transcript history" }]), 80, 24).await;
        t.submit("make history").await;
        t.idle().await;
        exec(
            &t.vt.host,
            r#"
            GLOBAL_ALTGR_HITS = 0
            TRANSCRIPT_ALTGR_HITS = 0
            SELECT_ALTGR_HITS = 0
            TRANSCRIPT_ALTGR_BINDING = mare.keymap.set("transcript.search", "<C-M-@>", function()
                TRANSCRIPT_ALTGR_HITS = TRANSCRIPT_ALTGR_HITS + 1
            end, { desc = "transcript AltGr binding" })
            SELECT_ALTGR_BINDING = mare.keymap.set("select.search", "<C-M-@>", function()
                SELECT_ALTGR_HITS = SELECT_ALTGR_HITS + 1
            end, { desc = "select AltGr binding" })
            mare.keymap.set("global", "<C-M-@>", function()
                GLOBAL_ALTGR_HITS = GLOBAL_ALTGR_HITS + 1
            end, { desc = "global AltGr search shortcut" })
            "#,
        )
        .await;

        t.ctrl('t');
        t.until("transcript open", |s| s.contains("Transcript (expanded)")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return TRANSCRIPT_ALTGR_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_ALTGR_HITS").await, 0);
        assert!(!t.screen().contains("/ @"), "transcript binding must precede search text:\n{}", t.screen());

        exec(&t.vt.host, "mare.keymap.remove(TRANSCRIPT_ALTGR_BINDING)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_ALTGR_HITS").await, 1);
        assert!(!t.screen().contains("/ @"), "global binding must precede transcript search text:\n{}", t.screen());
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::CONTROL | Modifiers::ALT));
        t.until("unbound transcript AltGr text", |s| s.contains("/€")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.ctrl('c');
        t.until("transcript closed", |s| !s.contains("Transcript (expanded)")).await;

        exec(
            &t.vt.host,
            r#"
            PICKED_ALTGR_FILTER = nil
            mare.task.spawn(function()
                local _, _, _, filter = mare.ui.select({
                    title = "Select AltGr",
                    items = { { label = "plain-one" }, { label = "tagq@€-match" } },
                    filter = "q",
                })
                PICKED_ALTGR_FILTER = filter
            end)
            "#,
        )
        .await;
        t.until("select modal opens", |s| s.contains("Select AltGr")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return SELECT_ALTGR_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_ALTGR_HITS").await, 1);

        exec(&t.vt.host, "mare.keymap.remove(SELECT_ALTGR_BINDING)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_ALTGR_HITS").await, 1);
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::CONTROL | Modifiers::ALT));
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::SUPER));
        t.until("unbound composed text filters select", |s| {
            s.contains("/ q@€") && s.contains("tagq@€-match") && !s.contains("plain-one")
        })
        .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("select result has returned", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<String>>(&t.vt.host, "return PICKED_ALTGR_FILTER"))
                .flatten()
                .is_some()
        })
        .await;
        let filter: String = eval(&t.vt.host, "return PICKED_ALTGR_FILTER").await;
        assert_eq!(filter, "q@€", "Select must preserve unbound AltGr text and ignore unbound Super chords");
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn windows_altgr_help_binding_precedes_filter_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            HELP_ALTGR_HITS = 0
            HELP_GLOBAL_ALTGR_HITS = 0
            HELP_ALTGR_BINDING = mare.keymap.set("help", "<C-M-@>", function()
                HELP_ALTGR_HITS = HELP_ALTGR_HITS + 1
            end, { desc = "help AltGr binding" })
            mare.keymap.set("global", "<C-M-@>", function()
                HELP_GLOBAL_ALTGR_HITS = HELP_GLOBAL_ALTGR_HITS + 1
            end, { desc = "global AltGr shortcut" })
            "#,
        )
        .await;

        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help modal opens", |s| s.contains("─ Keys ─")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return HELP_ALTGR_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return HELP_GLOBAL_ALTGR_HITS").await, 0);
        assert!(!t.screen().contains("/ @"), "matched Help binding must not enter the filter:\n{}", t.screen());

        exec(&t.vt.host, "mare.keymap.remove(HELP_ALTGR_BINDING)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return HELP_GLOBAL_ALTGR_HITS").await, 0);
        assert!(t.screen().contains("/ @"), "global binding must remain outside Help:\n{}", t.screen());

        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::CONTROL | Modifiers::ALT));
        t.until("unbound AltGr text enters Help filter", |s| s.contains("/ @€")).await;
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn altgr_select_shortcut_precedes_paste_burst_filter_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.set_paste_burst(true);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            ALTGR_SELECT_HITS = 0
            ALTGR_SELECT_RESULT = nil
            ALTGR_SELECT_FILTER = nil
            mare.keymap.set("select.search", "<C-M-@>", function()
                ALTGR_SELECT_HITS = ALTGR_SELECT_HITS + 1
            end, { desc = "AltGr select shortcut", when = "!paste_burst" })
            mare.task.spawn(function()
                local index, _, _, filter = mare.ui.select({
                    title = "AltGr Select Burst",
                    items = { { label = "alpha" }, { label = "beta" } },
                    filter = "a",
                })
                ALTGR_SELECT_RESULT = index
                ALTGR_SELECT_FILTER = filter
            end)
            "#,
        )
        .await;
        t.until("select modal opens", |s| s.contains("AltGr Select Burst")).await;
        tokio::time::pause();

        t.vt.type_str("lpha");
        t.step().await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_SELECT_HITS").await, 1);

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("select result returned", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<i64>>(&t.vt.host, "return ALTGR_SELECT_RESULT"))
                .flatten()
                .is_some()
        })
        .await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return ALTGR_SELECT_RESULT").await, Some(1));
        assert_eq!(eval::<String>(&t.vt.host, "return ALTGR_SELECT_FILTER").await, "alpha");
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn altgr_help_shortcut_precedes_paste_burst_filter_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.set_paste_burst(true);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            ALTGR_HELP_HITS = 0
            mare.keymap.set("help", "<C-M-@>", function()
                ALTGR_HELP_HITS = ALTGR_HELP_HITS + 1
            end, { desc = "AltGr help shortcut", when = "!paste_burst" })
            "#,
        )
        .await;

        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help modal opens", |s| s.contains("─ Keys ─")).await;
        tokio::time::pause();
        t.vt.type_str("can");
        t.step().await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_HELP_HITS").await, 1);
        assert!(t.screen().contains("/ can"), "unmodified paste text should remain in Help's filter:\n{}", t.screen());
        assert!(!t.screen().contains("/ can@"), "matched shortcut must not enter Help's filter:\n{}", t.screen());
    })
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn altgr_input_shortcut_precedes_paste_burst_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.set_paste_burst(true);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            ALTGR_INPUT_HITS = 0
            ALTGR_INPUT_RESULT = nil
            mare.keymap.set("input", "<C-M-@>", function()
                ALTGR_INPUT_HITS = ALTGR_INPUT_HITS + 1
            end, { desc = "AltGr input shortcut", when = "!paste_burst" })
            mare.task.spawn(function()
                ALTGR_INPUT_RESULT = mare.ui.input({ title = "AltGr Input Burst" })
            end)
            "#,
        )
        .await;
        t.until("input modal opens", |s| s.contains("AltGr Input Burst")).await;
        tokio::time::pause();

        t.vt.type_str("seed");
        t.step().await;
        t.vt.key(KeyEvent::new(KeyCode::Char('@'), Modifiers::CONTROL | Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return ALTGR_INPUT_HITS").await, 1);

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("input result returned", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<String>>(&t.vt.host, "return ALTGR_INPUT_RESULT"))
                .flatten()
                .is_some()
        })
        .await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return ALTGR_INPUT_RESULT").await.as_deref(), Some("seed"));
    })
    .await
}

#[tokio::test]
async fn modal_search_modified_text_dispatches_text_and_ignores_unbound_super() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            MODAL_TEXT_HITS = 0
            MODAL_SEL_SEARCH_HITS = 0
            MODAL_HELP_HITS = 0
            MODAL_GLOBAL_HITS = 0
            B_GLOBAL = mare.keymap.set("global", "<M-€>", function()
                MODAL_GLOBAL_HITS = MODAL_GLOBAL_HITS + 1
            end, { desc = "global modified text" })
            B_TEXT = mare.keymap.set("text", "<M-€>", function()
                MODAL_TEXT_HITS = MODAL_TEXT_HITS + 1
            end, { desc = "text modified text" })
            B_SEL = mare.keymap.set("select.search", "<M-€>", function()
                MODAL_SEL_SEARCH_HITS = MODAL_SEL_SEARCH_HITS + 1
            end, { desc = "select.search modified text" })
            B_HELP = mare.keymap.set("help", "<M-€>", function()
                MODAL_HELP_HITS = MODAL_HELP_HITS + 1
            end, { desc = "help modified text" })
            PICKED_MOD_FILTER = nil
            mare.task.spawn(function()
                local _, _, _, filter = mare.ui.select({
                    title = "Select Modified",
                    items = { { label = "plain-one" }, { label = "tagq€-match" } },
                    filter = "q",
                })
                PICKED_MOD_FILTER = filter
            end)
            "#,
        )
        .await;
        t.until("select modal opens", |s| s.contains("Select Modified")).await;

        // 1) select.search precedes text and text insertion.
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_SEL_SEARCH_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_TEXT_HITS").await, 0);

        // 2) After removing select.search binding, text precedes text insertion.
        exec(&t.vt.host, "mare.keymap.remove(B_SEL)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_TEXT_HITS").await, 1);

        // 3) Unbound modified text inserts `€`; Super+z runs `text.undo`, re-inserting `€` + unbound
        //    Super+x preserves the filter (`"q€"`), and global never steals modal text.
        exec(&t.vt.host, "mare.keymap.remove(B_TEXT)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.until("Select inserted modified €", |s| s.contains("/ q€") && s.contains("tagq€-match")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('z'), Modifiers::SUPER));
        t.until("Super+z undid € via text.undo", |s| s.contains("/ q▏") && !s.contains("/ q€")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::SUPER));
        t.until("unbound Super+x preserved q€ filter", |s| {
            s.contains("/ q€") && s.contains("tagq€-match") && !s.contains("plain-one")
        })
        .await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_GLOBAL_HITS").await, 0);

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("select returned", |t| {
            futures_util::FutureExt::now_or_never(eval::<Option<String>>(&t.vt.host, "return PICKED_MOD_FILTER"))
                .flatten()
                .is_some()
        })
        .await;
        assert_eq!(eval::<String>(&t.vt.host, "return PICKED_MOD_FILTER").await, "q€");

        // 4) Help modal: text -> help -> modified text insertion + Super+z undo + unbound Super+x.
        exec(
            &t.vt.host,
            r#"
            MODAL_TEXT_HITS = 0
            B_TEXT = mare.keymap.set("text", "<M-€>", function()
                MODAL_TEXT_HITS = MODAL_TEXT_HITS + 1
            end, { desc = "text modified text" })
            "#,
        )
        .await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help modal opens", |s| s.contains("─ Keys ─")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_TEXT_HITS").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_HELP_HITS").await, 0);

        exec(&t.vt.host, "mare.keymap.remove(B_TEXT)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_HELP_HITS").await, 1);

        exec(&t.vt.host, "mare.keymap.remove(B_HELP)").await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.until("Help inserted modified €", |s| s.contains("/ €")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('z'), Modifiers::SUPER));
        t.until("Help Super+z undid €", |s| s.contains("/ ▏") && !s.contains("/ €")).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('€'), Modifiers::ALT));
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::SUPER));
        t.until("Help preserved € across unbound Super+x", |s| s.contains("/ €")).await;
        assert_eq!(eval::<i64>(&t.vt.host, "return MODAL_GLOBAL_HITS").await, 0);
    })
    .await
}

#[tokio::test]
async fn repro_245_alt_enter_while_working_inserts_newline_without_queuing_draft() {
    local(async {
        let mut t = Term::new(json!([{ "text": "x".repeat(400), "delay_ms": 40 }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            QUEUED_FOLLOWUPS = 0
            C.cordis:on("queue/changed", function(ev)
                if type(ev) == "table" and type(ev.items) == "table" then
                    local n = 0
                    for _, item in ipairs(ev.items) do
                        if type(item) == "table" and item.lane == "follow_up" then
                            n = n + 1
                        end
                    end
                    QUEUED_FOLLOWUPS = n
                end
            end)
            "#,
        )
        .await;

        // Start a slow turn so `working` context is active.
        t.vt.type_str("start slow turn");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("turn working", |t| t.vt.busy()).await;

        // While working, compose a draft and press Alt+Enter (what Apple Terminal sends for Shift+Enter as ESC+CR).
        t.vt.type_str("draft line 1");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.step().await;
        let draft = t.vt.editor_text();
        let queued: i64 = eval(&t.vt.host, "return QUEUED_FOLLOWUPS").await;
        assert_eq!(queued, 0, "legacy Alt+Enter must not queue a follow-up");
        assert_eq!(
            draft, "draft line 1\n",
            "Alt+Enter while working queued draft (queued={queued}) instead of inserting a newline; editor={draft:?}"
        );
    })
    .await
}

/// With Kitty keyboard support, Alt+Enter keeps its original follow-up behavior while working.
#[tokio::test]
async fn kitty_keyboard_alt_enter_queues_follow_up_while_working() {
    local(async {
        let mut t = Term::new(json!([{ "text": "x".repeat(400), "delay_ms": 40 }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            QUEUED_FOLLOWUPS = 0
            C.cordis:on("queue/changed", function(ev)
                if type(ev) == "table" and type(ev.items) == "table" then
                    local n = 0
                    for _, item in ipairs(ev.items) do
                        if type(item) == "table" and item.lane == "follow_up" then
                            n = n + 1
                        end
                    end
                    QUEUED_FOLLOWUPS = n
                end
            end)
            "#,
        )
        .await;
        if let Some(obj) = t.vt.ui().caps.write().unwrap().as_object_mut() {
            obj.insert("kitty_keyboard".into(), json!(true));
        }

        t.vt.type_str("start slow turn");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("turn working", |t| t.vt.busy()).await;
        t.vt.type_str("follow up item");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.until("follow-up queued", |s| s.contains("↳ follow up item")).await;
        assert_eq!(
            eval::<i64>(&t.vt.host, "return QUEUED_FOLLOWUPS").await,
            1,
            "Kitty Alt+Enter must queue exactly one follow-up"
        );
    })
    .await
}

/// With Kitty keyboard support, Shift+Enter stays a newline while working and does not queue.
#[tokio::test]
async fn kitty_keyboard_shift_enter_inserts_newline_while_working() {
    local(async {
        let mut t = Term::new(json!([{ "text": "x".repeat(400), "delay_ms": 40 }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            QUEUED_FOLLOWUPS = 0
            C.cordis:on("queue/changed", function(ev)
                if type(ev) == "table" and type(ev.items) == "table" then
                    local n = 0
                    for _, item in ipairs(ev.items) do
                        if type(item) == "table" and item.lane == "follow_up" then
                            n = n + 1
                        end
                    end
                    QUEUED_FOLLOWUPS = n
                end
            end)
            "#,
        )
        .await;
        if let Some(obj) = t.vt.ui().caps.write().unwrap().as_object_mut() {
            obj.insert("kitty_keyboard".into(), json!(true));
        }

        t.vt.type_str("start slow turn");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("turn working", |t| t.vt.busy()).await;
        t.vt.type_str("draft line 1");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "draft line 1\n");
        assert_eq!(
            eval::<i64>(&t.vt.host, "return QUEUED_FOLLOWUPS").await,
            0,
            "Kitty Shift+Enter must not queue a follow-up"
        );
    })
    .await
}

/// Legacy terminals use Ctrl+Q as their working-state follow-up key.
#[tokio::test]
async fn legacy_ctrl_q_queues_follow_up_while_working() {
    local(async {
        let mut t = Term::new(json!([{ "text": "x".repeat(400), "delay_ms": 40 }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            QUEUED_FOLLOWUPS = 0
            C.cordis:on("queue/changed", function(ev)
                if type(ev) == "table" and type(ev.items) == "table" then
                    local n = 0
                    for _, item in ipairs(ev.items) do
                        if type(item) == "table" and item.lane == "follow_up" then
                            n = n + 1
                        end
                    end
                    QUEUED_FOLLOWUPS = n
                end
            end)
            "#,
        )
        .await;

        t.vt.type_str("start slow turn");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("turn working", |t| t.vt.busy()).await;
        t.vt.type_str("follow up item");
        t.ctrl('q');
        t.until("follow-up queued", |s| s.contains("↳ follow up item")).await;
        assert_eq!(
            eval::<i64>(&t.vt.host, "return QUEUED_FOLLOWUPS").await,
            1,
            "legacy Ctrl+Q must queue exactly one follow-up"
        );
    })
    .await
}

/// Windows' default keymap restricts Ctrl+Q follow-up to active (`working`) turns:
/// pressing Ctrl+Q on an idle draft keeps the draft untouched, while pressing it during an
/// active turn queues a follow-up.
#[tokio::test]
async fn windows_ctrl_q_followup_only_fires_while_working() {
    local(async {
        let mut t = Term::build(
            json!([
                { "text": "x".repeat(400), "delay_ms": 40 },
                { "text": "follow up reply" }
            ]),
            json!({}),
            json!({}),
            80,
            24,
            |env| {
                let cfg = env.home.path().join("config");
                std::fs::create_dir_all(&cfg).unwrap();
                std::fs::write(cfg.join("init.lua"), "mare.os = 'windows'\n").unwrap();
            },
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            QUEUED_FOLLOWUPS = 0
            C.cordis:on("queue/changed", function(ev)
                if type(ev) == "table" and type(ev.items) == "table" then
                    local n = 0
                    for _, item in ipairs(ev.items) do
                        if type(item) == "table" and item.lane == "follow_up" then
                            n = n + 1
                        end
                    end
                    QUEUED_FOLLOWUPS = n
                end
            end)
            "#,
        )
        .await;

        // 1. Idle: Ctrl+Q must NOT clear or submit the draft.
        t.vt.type_str("windows idle draft");
        t.ctrl('q');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "windows idle draft");
        assert_eq!(t.vt.turns_ended(), 0);
        assert_eq!(eval::<i64>(&t.vt.host, "return QUEUED_FOLLOWUPS").await, 0);

        // 2. Busy: Ctrl+Q queues a follow-up.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("turn working", |t| t.vt.busy()).await;
        t.vt.type_str("windows busy followup");
        t.ctrl('q');
        t.until("follow-up queued", |s| s.contains("↳ windows busy followup")).await;
        assert_eq!(eval::<i64>(&t.vt.host, "return QUEUED_FOLLOWUPS").await, 1);
        t.until("follow-up reply rendered", |s| s.contains("follow up reply")).await;
    })
    .await
}

#[tokio::test]
async fn repro_285_unbracketed_paste_burst_keeps_tab_and_suppresses_enter() {
    local(async {
        let mut t = Term::new(json!([{ "text": "SUBMITTED_AFTER_PAUSE" }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.set_paste_burst(true);
        tokio::time::pause();

        for ch in ['a', 'b', 'c', 'd'] {
            t.vt.key(KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE));
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        t.vt.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE));
        tokio::time::advance(Duration::from_millis(1)).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE));
        tokio::time::advance(Duration::from_millis(1)).await;
        t.vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        tokio::time::advance(Duration::from_millis(1)).await;
        t.vt.key(KeyEvent::new(KeyCode::Char('y'), Modifiers::NONE));
        t.step().await;

        assert_eq!(
            t.vt.editor_text(),
            "abcd    x\ny",
            "Tab inside an unbracketed paste burst must insert a tab and preserve burst newline handling"
        );
        assert_eq!(t.vt.turns_ended(), 0, "Enter inside burst after Tab must not submit");

        // After the burst window expires, Enter submits the full draft.
        tokio::time::advance(Duration::from_millis(250)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("submitted after paste burst", |s| s.contains("SUBMITTED_AFTER_PAUSE")).await;
        assert!(t.history().contains("abcd    x"), "{}", t.history());
        assert!(t.history().contains("y"), "{}", t.history());

        // An ordinary typed Tab (after typing slowly / outside burst) still invokes completion.
        for ch in ['/', 'h', 'e', 'l'] {
            t.vt.key(KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE));
            t.step().await;
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        t.until("slash completion popup open", |s| s.contains("/help")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert!(
            t.vt.editor_text().starts_with("/help "),
            "ordinary typed Tab must still invoke completion, got {:?}",
            t.vt.editor_text()
        );
    })
    .await
}

#[tokio::test]
async fn repro_239_tui_prompt_history_bounds_startup_and_pages_older() {
    local(async {
        let mut t = Term::build(json!([{ "text": "ok" }]), json!({}), json!({}), 80, 24, |env| {
            let state = env.home.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            use std::fmt::Write as _;
            let mut raw = String::new();
            for i in 1..=5000 {
                let _ = writeln!(raw, "\"prompt-{i:04}\"");
            }
            std::fs::write(state.join("history.jsonl"), raw).unwrap();
        })
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "prompt-5000");

        // Walk past the initial 256-entry startup page to verify on-demand paging reaches earlier entries.
        for _ in 0..260 {
            t.key(KeyCode::Up, Modifiers::NONE);
        }
        t.step().await;
        assert_eq!(t.vt.editor_text(), "prompt-4740");

        // Clear with End + Ctrl+U (without recording the recalled prompt) and submit a fresh prompt,
        // which compacts the oversized history file.
        t.key(KeyCode::End, Modifiers::NONE);
        t.ctrl('u');
        t.step().await;
        t.submit("prompt-5001").await;
        t.idle().await;

        let path = t._env.home.path().join("state/history.jsonl");
        let after = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = after.lines().collect();
        assert!(lines.len() <= 2000, "history.jsonl should compact to <= 2000 lines, got {}", lines.len());
        assert_eq!(serde_json::from_str::<String>(lines.last().unwrap()).unwrap(), "prompt-5001");
    })
    .await
}

#[tokio::test]
async fn repro_256_clear_transcript_ends_live_text_selection() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;

        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting(), "select-mode must activate selection");

        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(mare_tui::tty::MouseEventKind::Down(mare_tui::tty::MouseButton::Left), col, row as u16);
        t.vt.mouse(mare_tui::tty::MouseEventKind::Drag(mare_tui::tty::MouseButton::Left), col + 7, row as u16);
        t.step().await;
        assert!(t.vt.selecting(), "active drag keeps select mode enabled");

        let _ = t.vt.output();
        exec(&t.vt.host, "mare.ui.clear()").await;
        t.vt.frame().await;
        let clear_bytes = t.vt.output();
        t.parser.process(&clear_bytes);
        let clear_out = String::from_utf8_lossy(&clear_bytes);

        assert!(!t.vt.selecting(), "mare.ui.clear() must exit live select mode");
        assert!(
            clear_out.contains("\x1b[?1002l"),
            "mare.ui.clear() must disable mouse reporting when ending selection: {clear_out:?}"
        );

        // A mouse release after clearing/switching sessions must never copy stale text.
        t.vt.mouse(mare_tui::tty::MouseEventKind::Up(mare_tui::tty::MouseButton::Left), col + 7, row as u16);
        let release_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.step().await;
        assert!(
            !release_out.contains("\x1b]52;") && !t.screen().contains("Selection sent"),
            "mouse release after clear must not copy stale selection: release={release_out:?}\n{}",
            t.screen()
        );
    })
    .await
}

/// Issue #769: when an open argument completion popup highlights an item whose `insert` already
/// equals the buffer token verbatim, pressing Enter submits the command directly rather than
/// performing a no-op replacement that forces a second Enter.
#[tokio::test]
async fn slash_exact_argument_completion_submits_on_first_enter() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            ARG_SUBMITTED = {}
            C.cordis:on("input/submit", function(ev)
                ARG_SUBMITTED[#ARG_SUBMITTED + 1] = ev.text
                ev.handled = true
            end)
            C.cordis:on("input/complete", function(ev)
                if string.find(ev.text, "/effort ", 1, true) == 1 then
                    return {
                        { label = "medium", insert = "medium" },
                        { label = "low", insert = "low" },
                    }
                end
                if string.find(ev.text, "/mode ", 1, true) == 1 then
                    return {
                        { label = "fast-extra", insert = "fast-extra" },
                        { label = "fast", insert = "fast" },
                    }
                end
                if string.find(ev.text, "/spaced ", 1, true) == 1 then
                    return {
                        { label = "alpha", insert = "alpha " },
                    }
                end
            end)
            "#,
        )
        .await;

        // 1. Highlighted item 0 equals typed argument `medium` verbatim -> single Enter submits.
        t.vt.type_str("/effort medium");
        t.until("effort argument completion opens", |s| s.contains("Completions") && s.contains("medium")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("verbatim effort command submits on first Enter", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #ARG_SUBMITTED")).unwrap_or(0) >= 1
        })
        .await;
        assert_eq!(eval::<String>(&t.vt.host, "return ARG_SUBMITTED[1]").await, "/effort medium");
        assert_eq!(t.vt.editor_text(), "");

        // 2. When item 0 (`fast-extra`) differs from `fast`, Enter completes `fast-extra` instead of submitting.
        t.vt.type_str("/mode fast");
        t.until("mode completion opens", |s| s.contains("fast-extra")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "/mode fast-extra");
        assert_eq!(eval::<i64>(&t.vt.host, "return #ARG_SUBMITTED").await, 1);

        // Moving highlight to item 1 (`fast`) makes it an exact verbatim match -> Enter submits.
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        t.step().await;
        t.vt.type_str("/mode fast");
        t.until("mode completion reopens", |s| s.contains("fast-extra")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("selected exact match submits on Enter", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return #ARG_SUBMITTED")).unwrap_or(0) >= 2
        })
        .await;
        assert_eq!(eval::<String>(&t.vt.host, "return ARG_SUBMITTED[2]").await, "/mode fast");

        // 3. Candidate appending a trailing space (`insert = "alpha "`) is not verbatim identical -> accepts.
        t.vt.type_str("/spaced alpha");
        t.until("spaced completion opens", |s| s.contains("alpha")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "/spaced alpha ");
        assert_eq!(eval::<i64>(&t.vt.host, "return #ARG_SUBMITTED").await, 2);
    })
    .await
}

/// Issue #769: bare optional-arg commands like `/config` execute cleanly on a single Enter
/// without appending a redundant trailing space, while required-arg commands still complete
/// to `"/cmd "` for typing their required argument.
#[tokio::test]
async fn slash_optional_arg_commands_execute_on_single_enter_without_trailing_space() {
    local(async {
        let mut t = Term::with_all_builtins(json!([]), json!({}), json!({}), 80, 24, |_| {}).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        global(&t.vt.host, "COMMANDS", t.vt.host.service_table("commands").unwrap());
        exec(
            &t.vt.host,
            r#"
            OPT_RUNS = 0
            REQ_RUNS = 0
            COMMANDS:register("optcmd", {
                description = "Optional-arg command without explicit auto_execute",
                args = "[filter]",
                run = function()
                    OPT_RUNS = OPT_RUNS + 1
                end,
            })
            COMMANDS:register("reqcmd", {
                description = "Required-arg command",
                args = "<name>",
                run = function()
                    REQ_RUNS = REQ_RUNS + 1
                end,
            })
            "#,
        )
        .await;

        // Builtin `/config [filter]` executes immediately on single Enter.
        t.vt.type_str("/config");
        t.until("config completion popup opens", |s| s.contains("/config") && s.contains("[filter]")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("Configuration selector opens on first Enter", |s| s.contains("Configuration")).await;
        assert_eq!(t.vt.editor_text(), "", "/config must clear editor instead of appending trailing space");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Configuration selector closes", |s| !s.contains("Configuration")).await;

        // Any optional `[...]` command without explicit `auto_execute = false` defaults to auto-execute.
        t.vt.type_str("/optcmd");
        t.until("optcmd completion opens", |s| s.contains("/optcmd") && s.contains("[filter]")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("optcmd executes on single Enter", |t| {
            futures_util::FutureExt::now_or_never(eval::<i64>(&t.vt.host, "return OPT_RUNS")).unwrap_or(0) == 1
        })
        .await;
        assert_eq!(t.vt.editor_text(), "");

        // Required `<name>` command still waits for argument input rather than auto-executing.
        t.vt.type_str("/reqcmd");
        t.until("reqcmd completion opens", |s| s.contains("/reqcmd") && s.contains("<name>")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return REQ_RUNS").await, 0);
        assert_eq!(t.vt.editor_text(), "/reqcmd ");
    })
    .await
}

/// Issue #769 / #775: replacing an already-visible completion popup with a new non-empty reply
/// clears `rendered_visible` until the replacement list is actually painted, so Enter before
/// paint cannot accept the unseen replacement item.
#[tokio::test]
async fn completion_replacement_reply_clears_rendered_visible_before_next_render() {
    local(async {
        let mut t = Term::with(json!([]), json!({"plugins": {"file-ref": {"enabled": false}}}), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            REPL_SUBMITTED = {}
            C.cordis:on("input/submit", function(ev)
                REPL_SUBMITTED[#REPL_SUBMITTED + 1] = ev.text
                ev.handled = true
            end)
            mare.ui.completion.register({
                name = "repl-test",
                triggers = { "@" },
                min_prefix = 1,
                complete = function(ev)
                    if ev.token == "@a" then
                        return { { label = "@alpha", insert = "@alpha " } }
                    end
                    if ev.token == "@ab" then
                        return { { label = "@beta-unrendered", insert = "@beta " } }
                    end
                    return {}
                end,
            })
            "#,
        )
        .await;

        // First render paints `@alpha`.
        t.vt.type_str("@a");
        t.until("initial popup rendered", |s| s.contains("@alpha")).await;
        assert_eq!(t.vt.completion_popup_state(), (true, true));

        // Typing `b` sends a replacement reply `@beta-unrendered`; drain app messages WITHOUT rendering.
        t.vt.type_str("b");
        for _ in 0..200 {
            t.vt.drain_pending();
            if t.vt.completion_reply_seen("@beta-unrendered") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(t.vt.completion_reply_seen("@beta-unrendered"), "replacement reply should arrive");
        assert_eq!(
            t.vt.completion_popup_state(),
            (true, false),
            "replacement reply must clear rendered_visible until the next paint"
        );

        // Pressing Enter before the replacement popup is painted must NOT accept unseen `@beta`.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return #REPL_SUBMITTED").await, 1);
        assert_eq!(eval::<String>(&t.vt.host, "return REPL_SUBMITTED[1]").await, "@ab");
        assert_eq!(t.vt.editor_text(), "");
    })
    .await
}

/// Issue #796 + #784 attachment chip: `@` completion quotes paths containing `"` with `'...'`
/// (and escapes `\"` when both `"` and `'` appear), attaches the file contents cleanly, and renders
/// unescaped attachment chips without raw `<file path="...">` / `&quot;` model-facing wrappers.
#[cfg(unix)]
#[tokio::test]
async fn at_completion_handles_paths_with_double_and_both_quotes_and_renders_clean_chip() {
    local(async {
        let script = json!([{ "text": "attached ok" }]);
        let mut t = Term::build(script, json!({ "reduce_motion": true }), json!({}), 110, 26, |env| {
            let emoji_dir = env.cwd.join("emoji 🚀 dir");
            std::fs::create_dir_all(&emoji_dir).unwrap();
            std::fs::write(emoji_dir.join("a \"dq\" (x).ts"), "export const FROM_DQ = 1;\n").unwrap();
            std::fs::write(env.cwd.join("mix 'sq' \"dq\".ts"), "export const FROM_MIX = 2;\n").unwrap();
        })
        .await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            CAPTURED_USER_BLOCKS = {}
            C.cordis:on("llm/request-before", function(ev)
                for _, m in ipairs((ev.request and ev.request.messages) or {}) do
                    if m.role == "user" then
                        local parts = {}
                        for _, b in ipairs(m.content or {}) do
                            if b.type == "text" then parts[#parts + 1] = b.text end
                        end
                        CAPTURED_USER_BLOCKS[#CAPTURED_USER_BLOCKS + 1] = table.concat(parts, "\n\n")
                    end
                end
            end)
            "#,
        )
        .await;

        t.vt.type_str("check @emoji");
        t.until("emoji dir completion popup opens", |s| s.contains("emoji 🚀 dir/")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            "check @\"emoji 🚀 dir/\"",
            "accepting directory quotes path and leaves cursor inside quotes"
        );
        t.vt.type_str("a");
        // Wait for the reply computed for `a`: the directory popup opened by Tab already lists the
        // file alongside `@"emoji 🚀 dir/"`, so wait until the directory item is replaced.
        t.until("dq file inside dir switches completion to single quotes", |s| {
            s.contains("emoji 🚀 dir/a \"dq\" (x).ts") && !s.contains(r#"@"emoji 🚀 dir/""#)
        })
        .await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            "check @'emoji 🚀 dir/a \"dq\" (x).ts' ",
            "path containing double quote must complete using single quotes without leaving stray quote"
        );

        t.vt.type_str("and @mix");
        t.until("mixed-quote completion popup escapes inner double quote", |s| s.contains("mix 'sq'")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            "check @'emoji 🚀 dir/a \"dq\" (x).ts' and @\"mix 'sq' \\\"dq\\\".ts\" ",
            "path containing both quote chars must complete using escaped double quotes"
        );

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("reply finished", |s| s.contains("attached ok")).await;
        t.idle().await;

        let req_text: String = eval(
            &t.vt.host,
            r#"
            local out = {}
            for _, m in ipairs(C.cordis:get('agent'):messages()) do
                if m.role == "user" then
                    for _, b in ipairs(m.content or {}) do
                        if b.type == "text" then out[#out + 1] = b.text end
                    end
                end
            end
            return table.concat(out, "\n\n")
            "#,
        )
        .await;
        assert!(req_text.contains("export const FROM_DQ = 1;"), "emoji dq file missing in model request:\n{req_text}");
        assert!(
            req_text.contains("export const FROM_MIX = 2;"),
            "mixed quote file missing in model request:\n{req_text}"
        );
        assert!(!req_text.contains("not attached"), "unexpected missing attachment:\n{req_text}");

        let hist = t.history();
        assert!(hist.contains("emoji 🚀 dir/a \"dq\" (x).ts"), "unescaped dq chip missing:\n{hist}");
        assert!(!hist.contains("<file path="), "raw <file path=...> wrapper leaked:\n{hist}");
        assert!(!hist.contains("&quot;"), "XML entity escape leaked in transcript:\n{hist}");
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn at_completion_and_refs_of_roundtrip_whitespace_and_trailing_backslash() {
    local(async {
        let script = json!([{ "text": "backslash ok" }]);
        let mut t = Term::build(script, json!({ "reduce_motion": true }), json!({}), 110, 26, |env| {
            let dir_space = env.cwd.join("dir name");
            std::fs::create_dir_all(&dir_space).unwrap();
            std::fs::write(dir_space.join(r"foo\"), "FROM_SPACE_TRAILING_BS\n").unwrap();

            let dir_dq = env.cwd.join(r#"quoted "dq""#);
            std::fs::create_dir_all(&dir_dq).unwrap();
            std::fs::write(dir_dq.join(r"bar\"), "FROM_DQ_TRAILING_BS\n").unwrap();

            let dir_mix = env.cwd.join(r#"mix 'sq' "dq""#);
            std::fs::create_dir_all(&dir_mix).unwrap();
            std::fs::write(dir_mix.join(r"baz\"), "FROM_MIX_TRAILING_BS\n").unwrap();
        })
        .await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        // `mare.fs.index` normalizes `\` to `/` for Windows paths; preserve the Unix trailing
        // backslashes from disk in the index list so `file-ref` completion sees them directly.
        exec(
            &t.vt.host,
            r#"
            local orig_index = mare.fs.index
            mare.fs.index = function(dir, opts)
                local real = orig_index(dir, opts)
                return {
                    refresh = function(_, o) return real:refresh(o) end,
                    files = function()
                        return {
                            "dir name/",
                            "dir name/foo\\",
                            'quoted "dq"/',
                            'quoted "dq"/bar\\',
                            'mix \'sq\' "dq"/',
                            'mix \'sq\' "dq"/baz\\',
                        }
                    end,
                }
            end
            "#,
        )
        .await;

        t.vt.type_str("check @dir");
        t.until("space dir completion", |s| s.contains("dir name/")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/""#,
            "accepting space dir leaves cursor before closing quote"
        );
        t.vt.type_str("foo");
        // the popup reopened by the directory accept already lists `foo\`; wait for the one computed
        // for the typed `foo`, which no longer lists the directory itself
        t.until("space + trailing backslash completion", |s| {
            s.contains(r"dir name/foo\") && !s.contains(r#"@"dir name/""#)
        })
        .await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/foo\\" "#,
            "double-quoted completion must escape trailing backslash"
        );

        t.vt.type_str("and @quoted");
        t.until("dq dir completion", |s| s.contains(r#"quoted "dq"/"#)).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/foo\\" and @'quoted "dq"/'"#,
            "accepting dq dir switches to single quotes and leaves cursor before closing quote"
        );
        t.vt.type_str("bar");
        t.until("dq + trailing backslash completion", |s| {
            s.contains(r#"quoted "dq"/bar\"#) && !s.contains(r#"@'quoted "dq"/'"#)
        })
        .await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/foo\\" and @'quoted "dq"/bar\\' "#,
            "single-quoted completion must escape trailing backslash"
        );

        t.vt.type_str("and @mix");
        t.until("mix dir completion", |s| s.contains(r#"mix 'sq' \"dq\"/"#)).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/foo\\" and @'quoted "dq"/bar\\' and @"mix 'sq' \"dq\"/""#,
            "mixed-quote dir completion must leave cursor before closing quote"
        );
        t.vt.type_str("baz");
        t.until("mix + trailing backslash completion", |s| {
            s.contains(r#"mix 'sq' \"dq\"/baz\\"#) && !s.contains(r#"@"mix 'sq' \"dq\"/""#)
        })
        .await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(
            t.vt.editor_text(),
            r#"check @"dir name/foo\\" and @'quoted "dq"/bar\\' and @"mix 'sq' \"dq\"/baz\\" "#,
            "mixed-quote completion must escape trailing backslash"
        );

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("reply finished", |s| s.contains("backslash ok")).await;
        t.idle().await;

        let req_text: String = eval(
            &t.vt.host,
            r#"
            local out = {}
            for _, m in ipairs(C.cordis:get('agent'):messages()) do
                if m.role == "user" then
                    for _, b in ipairs(m.content or {}) do
                        if b.type == "text" then out[#out + 1] = b.text end
                    end
                end
            end
            return table.concat(out, "\n\n")
            "#,
        )
        .await;
        assert!(req_text.contains("FROM_SPACE_TRAILING_BS"), "space+bs file missing:\n{req_text}");
        assert!(req_text.contains("FROM_DQ_TRAILING_BS"), "dq+bs file missing:\n{req_text}");
        assert!(req_text.contains("FROM_MIX_TRAILING_BS"), "mix+bs file missing:\n{req_text}");
        assert!(!req_text.contains("not attached"), "unexpected missing attachment:\n{req_text}");

        let hist = t.history();
        assert!(hist.contains(r"dir name/foo\"), "unescaped space+bs chip missing:\n{hist}");
        assert!(hist.contains(r#"quoted "dq"/bar\"#), "unescaped dq+bs chip missing:\n{hist}");
        assert!(hist.contains(r#"mix 'sq' "dq"/baz\"#), "unescaped mix+bs chip missing:\n{hist}");
    })
    .await
}

#[tokio::test]
async fn issue_815_legacy_ctrl_7_0x1f_undoes_input() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.vt.type_str("abc");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Right, Modifiers::NONE);
        t.vt.type_str("def");
        assert_eq!(t.vt.editor_text(), "abcdef");

        // Legacy Unix 0x1f decodes via termina as Ctrl+7 (`KeyCode::Char('7')` + CONTROL).
        t.key(KeyCode::Char('7'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "abc", "Ctrl+7 (0x1f) must undo the last input edit");
    })
    .await
}

#[tokio::test]
async fn issue_816_paste_guard_does_not_swallow_enter_when_disabled() {
    local(async {
        let mut t = Term::new(json!([{ "text": "PASTE_816_OK" }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        // Unix non-WT terminals disable PasteGuard: immediate Enter submits right after paste.
        t.vt.set_paste_guard(false);
        t.ended = t.vt.turns_ended();
        t.vt.paste("hello world");
        assert_eq!(t.vt.editor_text(), "hello world");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("submitted immediately after paste", |s| s.contains("PASTE_816_OK")).await;
        t.idle().await;

        // When PasteGuard is enabled (Windows Terminal / conhost), Enter within 150ms is swallowed.
        t.vt.set_paste_guard(true);
        t.vt.paste("held text");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "held text", "enabled PasteGuard must swallow stray Enter");
    })
    .await
}

#[tokio::test]
async fn issue_841_second_alt_s_toggles_select_off_and_ctrl_c_exits_select_cleanly() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.key(KeyCode::Char('s'), Modifiers::ALT);
        t.until("select mode active", |s| s.contains("drag select text")).await;

        t.key(KeyCode::Char('s'), Modifiers::ALT);
        t.until("second Alt+S exits select mode", |s| !s.contains("drag select text")).await;

        // Enter select mode again, then press Ctrl+C with no selection and non-empty draft.
        t.vt.type_str("keep draft");
        t.key(KeyCode::Char('s'), Modifiers::ALT);
        t.until("select mode active again", |s| s.contains("drag select text")).await;
        t.ctrl('c');
        t.until("Ctrl+C exits select mode", |s| !s.contains("drag select text")).await;
        assert_eq!(t.vt.editor_text(), "keep draft", "Ctrl+C in select mode must not clear draft");
        assert!(!t.screen().contains("Press Ctrl+C again to exit"), "must not arm quit:\n{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn issue_843_tab_accepting_directory_completion_requeries_children() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            let src = env.cwd.join("src");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
            std::fs::write(src.join("lib.rs"), "pub fn f() {}\n").unwrap();
        })
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.vt.type_str("@s");
        t.until("directory candidate shown", |s| s.contains("@src/")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("directory children shown immediately after Tab", |s| {
            s.contains("@src/main.rs") && s.contains("@src/lib.rs")
        })
        .await;
        assert_eq!(t.vt.editor_text(), "@src/");
    })
    .await
}

#[tokio::test]
async fn issue_846_unbracketed_paste_burst_starting_with_question_mark_inserts_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.vt.set_paste_burst(true);

        tokio::time::pause();
        t.vt.type_str("?abc def");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "?abc def", "fast burst starting with `?` must stay literal");
        assert!(!t.vt.has_modal(), "Keys modal must not open on unbracketed paste starting with `?`");

        // Clear and verify a single `?` still opens Keys modal once CHAR_INTERVAL elapses.
        for _ in 0..8 {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        assert!(!t.vt.has_modal(), "single `?` briefly waits to rule out paste burst");
        tokio::time::advance(Duration::from_millis(20)).await;
        t.until("lone `?` opens Keys modal after burst window", |s| s.contains("Keys")).await;
    })
    .await
}

#[tokio::test]
async fn issue_864_bare_slash_invalid_copy_and_resume_search_current_session() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([{ "text": "alpha token one\n```rust\nfn demo() {}\n```" }]),
            json!({ "plugins": { "permissions": { "enabled": false } } }),
            json!({}),
            100,
            28,
            |_| {},
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        // 1. Bare `/` + Enter must not execute `/add-dir` or send `/` to the model.
        t.vt.type_str("/");
        t.until("slash completion open", |s| s.contains("/add-dir")).await;
        let ended_before = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("bare slash notice", |s| s.contains("Type a command name after /")).await;
        assert!(!t.screen().contains("Workspace"), "bare `/` + Enter must not open /add-dir:\n{}", t.screen());
        assert_eq!(t.vt.turns_ended(), ended_before, "bare `/` must not reach the model");
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.dismiss_notices();

        // 2. Complete a turn and verify `/copy 0`, `/copy -1`, `/copy abc` reject invalid args.
        t.submit("hello").await;
        t.until("turn reply rendered", |s| s.contains("alpha token one")).await;
        t.idle().await;
        for bad in ["/copy 0", "/copy -1", "/copy abc"] {
            t.vt.dismiss_notices();
            t.submit(bad).await;
            t.until("usage warning for invalid /copy arg", |s| s.contains("Usage: /copy [N]")).await;
        }

        // 3. `/resume search alpha` must find the active session itself.
        t.vt.dismiss_notices();
        t.submit("/resume search alpha").await;
        t.until("resume search shows active session", |s| s.contains("Sessions containing \"alpha\"")).await;
        assert!(!t.screen().contains("No matching sessions"), "{}", t.screen());
    })
    .await
}

/// Issue #840: silent non-zero shell-mode (`!cmd`) commands surface `[exit N]` instead of `(no output)`,
/// and non-empty failing commands surface `(exit N)` in text, both live and on session replay.
#[cfg(unix)]
#[tokio::test]
async fn shell_mode_surfaces_non_zero_exit_code_in_text_live_and_replayed() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("!true").await;
        t.until("silent exit 0 renders (no output)", |s| s.contains("! true") && s.contains("(no output)")).await;

        t.submit("!false").await;
        t.until("silent non-zero exit renders [exit 1]", |s| s.contains("! false") && s.contains("[exit 1]")).await;
        assert!(
            !t.history().lines().skip_while(|l| !l.contains("! false")).any(|l| l.contains("(no output)")),
            "failing silent !cmd must not show (no output):\n{}",
            t.history()
        );

        t.submit("!sh -c 'echo bad; exit 2'").await;
        t.until("non-empty failing !cmd renders (exit 2)", |s| s.contains("(exit 2)") && s.contains("bad")).await;

        // Replay path (`push_shell` in transcript.lua) matches live output.
        let msgs = json!([
            { "role": "user", "shell": true, "content": [{ "type": "text", "text": "<bash command=\"false\" exit_code=\"1\">\n</bash>" }] },
            { "role": "user", "shell": true, "content": [{ "type": "text", "text": "<bash command=\"echo bad; exit 2\" exit_code=\"2\">\nbad\n</bash>" }] }
        ]);
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("replayed shell-mode exit codes", |s| s.contains("[exit 1]") && s.contains("(exit 2)")).await;
    })
    .await
}
