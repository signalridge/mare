//! Overlays and pickers: transcript, keys, tree, trust, info, model picker and Lua shells.

use super::*;

/// `/lua` must work in the real plugin environment, where the debug library is not exposed.
#[tokio::test]
async fn lua_console_evaluates_and_reports_errors_without_the_debug_library() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        t.submit("/lua 6 * 7").await;
        t.until_vt("the Lua expression result", |t| t.history().lines().any(|line| line.trim() == "42")).await;
        t.submit("/lua error('console-' .. 'fault')").await;
        t.until_vt("the Lua error", |t| t.history().contains("console-fault")).await;
        assert!(!t.history().contains("attempt to index a nil value (global 'debug')"));
    })
    .await
}

#[tokio::test]
async fn the_transcript_overlay_opens_searches_and_closes() {
    local(async {
        let mut t = Term::new(json!([{ "text": "needle in the haystack" }]), 60, 14).await;
        t.submit("find it").await;
        t.idle().await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("the transcript", |s| s.contains("needle in the haystack") && s.contains("find it")).await;
        // `/` search inside the overlay
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("needle");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("a match count", |s| s.contains("/needle  1 of")).await;
        insta::assert_snapshot!("transcript_search", t.snap().await);
        // Esc clears the search, a second Esc closes the overlay
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| s.contains('╰')).await;
    })
    .await
}

#[tokio::test]
async fn the_key_menu_lists_keys() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("─ Keys ─") && s.contains(" of ")).await;
        insta::assert_snapshot!("key_menu", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the menu to close", |s| !s.contains("─ Keys ─")).await;
    })
    .await
}

#[tokio::test]
async fn the_tree_overlay_lists_the_conversation() {
    local(async {
        let mut t = Term::new(json!([{ "text": "first answer" }, { "text": "second answer" }]), 80, 24).await;
        t.submit("question one").await;
        t.idle().await;
        t.submit("question two").await;
        t.idle().await;
        t.submit("/tree").await;
        t.until("the tree overlay", |s| s.contains("question one") && s.contains("question two") && s.contains('╭'))
            .await;
        insta::assert_snapshot!("tree_overlay", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// The trust overlay (SPEC §3.3 part four): a workspace with project resources and no saved
/// decision asks after the first frame; Esc means "Not now".
#[tokio::test]
async fn the_trust_overlay_asks_about_a_folder_with_project_resources() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({ "trust_pending": true }), 80, 24, |env| {
            let skill = env.cwd.join(".mare/skills/demo");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: d\n---\nbody\n").unwrap();
        })
        .await;
        t.until("the trust overlay", |s| s.contains("Trust this folder?") && s.contains("Trust and load")).await;
        insta::assert_snapshot!("trust_overlay", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| !s.contains("Trust this folder?")).await;
        drop(t);
        // a git repository without project resources is asked too (Codex onboarding): the
        // question is about the read-only start
        let mut t = Term::build(json!([]), json!({}), json!({ "trust_pending": true }), 80, 24, |env| {
            std::fs::create_dir_all(env.cwd.join(".git/objects")).unwrap();
            std::fs::create_dir_all(env.cwd.join(".git/refs")).unwrap();
            std::fs::write(env.cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        })
        .await;
        t.until("the trust overlay", |s| s.contains("Trust this folder?") && s.contains("start each session")).await;
        assert!(!t.screen().contains("project resources"), "{}", t.screen());
    })
    .await
}

/// SPEC §6.8: Ctrl+O on a tool call that is already in the scrollback (which an inline UI can't
/// redraw) opens the transcript, expanded and scrolled to that call, saying why.
#[tokio::test]
async fn ctrl_o_on_committed_tool_output_opens_the_transcript_at_it() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "read it" }
        ]);
        let mut t = Term::new(script, 80, 20).await;
        let body: String = (1..=30).map(|i| format!("note line {i}\n")).collect();
        std::fs::write(t._env.cwd.join("notes.txt"), body).unwrap();
        t.submit("read the notes").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("read it")).await;
        t.key(KeyCode::Char('o'), Modifiers::CONTROL);
        t.until("the transcript", |s| s.contains("Transcript")).await;
        let s = t.screen();
        assert!(s.contains("already in the scrollback"), "the header says why it opened:\n{s}");
        assert!(!s.contains("Tool output: expanded"), "no claim that the scrollback was expanded:\n{s}");
        assert!(s.contains("notes.txt"), "scrolled to the tool call:\n{s}");
        // Esc returns to the main screen
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// Scrolling an info overlay past its end doesn't pile up: one Up moves back at once.
#[tokio::test]
async fn info_overlay_scroll_stops_at_the_end() {
    local(async {
        let mut t = Term::new(json!([]), 70, 14).await;
        t.submit("/help").await;
        t.until("the help overlay", |s| s.contains(" of ")).await;
        let footer = |s: &str| {
            let l = s.lines().find(|l| l.contains(" of ") && l.contains('╯')).unwrap_or_default().to_string();
            let words: Vec<&str> = l.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "of").unwrap();
            (words[at - 1].trim_start_matches('─').parse::<usize>().unwrap(), words[at + 1].parse::<usize>().unwrap())
        };
        for _ in 0..200 {
            t.key(KeyCode::Down, Modifiers::NONE);
        }
        t.step().await;
        let (shown, total) = footer(&t.screen());
        assert_eq!(shown, total, "at the end");
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        let (shown, _) = footer(&t.screen());
        assert_eq!(shown, total - 1, "one Up moves back one line");
    })
    .await
}

/// SPEC §6.3.1 "都是 Lua 组件": the key hint line, the select frame (search line, empty text) and
/// the confirm dialog come from `mare.ui.KeyHints` / `Select` / `Confirm`; overriding them in Lua
/// changes what the core draws.
#[tokio::test]
async fn overlay_shell_pieces_are_overridable_lua_components() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.KeyHints.sep = " ~ "
            mare.ui.Select.empty = "(nothing here)"
            function mare.ui.Confirm:render(c)
                return mare.ui.Block(mare.ui.Line({ mare.ui.Span("custom " .. c.prompt) }), { title = "Sure?" })
            end
            "#,
        )
        .await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("─ Keys ─") && s.contains(" of ")).await;
        t.until("the hint line from KeyHints", |s| s.contains("run ~ type search ~ Esc back")).await;
        t.vt.type_str("zzzzqq");
        t.until("the empty text from Select", |s| s.contains("(nothing here)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the menu to close", |s| !s.contains("(nothing here)")).await;
        // a confirm dialog drawn by the replaced Confirm:render
        let h = t.vt.host.clone();
        let answer =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('Delete it?')").await });
        t.until("the custom dialog", |s| s.contains("custom Delete it?") && s.contains("Sure?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(answer.await.unwrap(), "y answers yes");
    })
    .await
}

/// SPEC §6.8: in the model picker Tab edits the highlighted model's reasoning effort; Alt+M
/// cycles the favorite models without the picker.
#[tokio::test]
async fn model_picker_tab_edits_effort_and_alt_m_cycles_favorites() {
    local(async {
        let cfg = json!({ "favorite_models": ["faux/echo", "faux/echo2"], "effort": "low" });
        let mut t = Term::with(json!([]), cfg, 100, 24).await;
        t.key(KeyCode::Char('p'), Modifiers::ALT);
        t.until("the model picker", |s| s.contains("Select model") && s.contains("Tab parameters")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("the effort picker", |s| s.contains("Reasoning effort · faux/echo")).await;
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("effort high", |s| s.contains("Faux Echo thinking: high")).await;
        t.key(KeyCode::Char('m'), Modifiers::ALT);
        t.until("the next favorite", |s| s.contains("Model: faux/echo2 (2/2)")).await;
        t.key(KeyCode::Char('m'), Modifiers::ALT);
        t.until("back to the first", |s| s.contains("Model: faux/echo (1/2)")).await;
    })
    .await
}

// --- batch U2a: command overlays (the commands half; Lua-level tests are in suite::commands) ---

/// /context is an overlay (it stayed 6 seconds as a toast before): the summary, free-space and
/// total rows stay on screen until a key closes it.
#[tokio::test]
async fn context_is_an_overlay_with_free_space_and_a_total() {
    local(async {
        let mut t = Term::new(json!([]), 90, 30).await;
        t.submit("/context").await;
        t.until("the /context overlay", |s| s.contains("Free space") && s.contains("Compaction summary")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        t.step().await;
        assert!(t.screen().contains("Free space"), "still open: {}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| !s.contains("Free space")).await;
    })
    .await
}

/// /hotkeys lists each binding's description and the editor's own keys (Ctrl+W …), not action ids.
#[tokio::test]
async fn hotkeys_list_descriptions_and_the_editor_keys() {
    local(async {
        let mut t = Term::new(json!([]), 100, 60).await;
        t.submit("/hotkeys").await;
        t.until("the key list", |s| s.contains("Input editor")).await;
        let s = t.screen();
        assert!(s.contains("Ctrl+T") && s.contains("expanded transcript"), "{s}");
        assert!(s.contains("Ctrl+W") && s.contains("delete the word before the cursor"), "{s}");
        assert!(!s.contains("<C-t>"), "keys are written out: {s}");
    })
    .await
}

/// The agents UI's child view (design note agents-ui/core-batch.md §4): a sub-session file
/// (`session:child`) opened with `session:open_transcript` follows what is appended while the
/// view is at its end, and stays put once scrolled up. `ui.transcript_close(title)` closes only
/// the view showing that title.
#[tokio::test]
async fn a_child_session_view_follows_appends_and_closes_by_title() {
    local(async {
        let config = json!({ "plugins": { "session": { "transcript_poll_ms": 20 } } });
        let mut t = Term::with(json!([]), config, 60, 12).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"CH = S:child({ run_id = "r1", seq = 1, label = "explorer" })
               function SAY(text)
                 CH.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = text } } } })
               end
               for i = 1, 8 do SAY("line " .. i) end
               mare.task.spawn(function() S:load_transcript(CH.path, "explorer") end)"#,
        )
        .await;
        t.until("the child's view at its end", |s| s.contains("line 8") && !s.contains("line 2")).await;
        exec(&t.vt.host, r#"SAY("line 9")"#).await;
        t.until("the appended message, followed", |s| s.contains("line 9")).await;
        // scrolled to the top, an append doesn't move the view
        t.key(KeyCode::Char('g'), Modifiers::NONE);
        t.until("the top", |s| s.contains("line 1") && !s.contains("line 9")).await;
        exec(&t.vt.host, r#"SAY("line 10")"#).await;
        for _ in 0..10 {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(t.screen().contains("line 1") && !t.screen().contains("line 10"), "{}", t.screen());
        // another title leaves it open; its own title closes it
        const TITLE: &str = "return mare.ui.transcript_title()";
        exec(&t.vt.host, r#"mare.ui.transcript_close("someone else")"#).await;
        t.step().await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, TITLE).await.as_deref(), Some("explorer"));
        exec(&t.vt.host, r#"mare.ui.transcript_close("explorer")"#).await;
        t.step().await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, TITLE).await, None);
        t.until("the main screen", |s| s.contains('╰') && !s.contains("line 1")).await;
    })
    .await
}

/// Modal hint bar and `?` help rows follow the live keymap bindings (SPEC §6.6 / §6.3.1).
#[tokio::test]
async fn modal_hint_bar_and_help_follow_bindings() {
    local(async {
        let mut t = Term::new(json!([]), 90, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "/", false)
               mare.task.spawn(function()
                 mare.ui.select({ title = "HintSelect", items = { "one", "two" } })
               end)"#,
        )
        .await;
        t.until("select open without search hint", |s| {
            s.contains("HintSelect") && s.contains("Enter select") && !s.contains("/ search")
        })
        .await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("modal help open", |s| s.contains("choose the selected item")).await;
        let help_screen = t.screen();
        assert!(!help_screen.contains("search (fuzzy)"), "unbound select.search omitted from ?: {help_screen}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back to select", |s| s.contains("HintSelect") && !s.contains("choose the selected item")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("HintSelect")).await;

        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "<CR>", false)
               mare.keymap.set("select", "<C-o>", "select.accept")
               mare.task.spawn(function()
                 mare.ui.select({ title = "HintAccept", items = { "one", "two" } })
               end)"#,
        )
        .await;
        t.until("hint shows Ctrl+O select", |s| s.contains("HintAccept") && s.contains("Ctrl+O select")).await;
    })
    .await
}

/// Focused custom overlay resolves `opts.context -> info` without falling through to `global`,
/// positions the terminal cursor at `opts.cursor`, and restores focus + cursor to the editor.
#[tokio::test]
async fn custom_overlay_resolves_context_chain_without_global_and_places_cursor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        t.vt.type_str("hi");
        t.until("editor text", |s| s.contains("❯ hi")).await;
        let ed_cur = t.parser.screen().cursor_position();

        exec(
            &t.vt.host,
            r#"PANEL_ACT = 0
               GLOBAL_ACT = 0
               mare.keymap.context("info.custom", { parent = "info" })
               mare.keymap.action("info.custom_act", function() PANEL_ACT = PANEL_ACT + 1 end, {
                 desc = "panel action",
                 contexts = { "info.custom" },
               })
               mare.keymap.set("info.custom", "a", "info.custom_act")
               mare.keymap.action("global.never", function() GLOBAL_ACT = GLOBAL_ACT + 1 end, {
                 desc = "global action",
                 contexts = { "global" },
               })
               mare.keymap.set("global", "<C-g>", "global.never")
               mare.ui.overlay("FocusedPanel", "zero_line\none_line\ntwo_line", {
                 context = "info.custom",
                 cursor = { row = 1, col = 3 },
               })"#,
        )
        .await;
        t.until("focused overlay open", |s| s.contains("FocusedPanel") && s.contains("one_line")).await;

        let sc = t.screen();
        let (exp_r, exp_c) = sc
            .lines()
            .enumerate()
            .find_map(|(r, line)| {
                line.find("one_line").map(|c| (r as u16, (mare_shared::style::str_width(&line[..c]) + 3) as u16))
            })
            .expect("one_line visible");
        assert!(!t.parser.screen().hide_cursor(), "overlay cursor must be visible");
        assert_eq!(t.parser.screen().cursor_position(), (exp_r, exp_c));

        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return PANEL_ACT").await, 1);

        // Unbound non-Esc key and a `global` binding must stay absorbed without closing or hitting global.
        t.key(KeyCode::Char('z'), Modifiers::NONE);
        t.key(KeyCode::Char('g'), Modifiers::CONTROL);
        t.step().await;
        assert!(t.screen().contains("FocusedPanel"), "focused overlay stays open on unbound/global keys");
        assert_eq!(eval::<i64>(&t.vt.host, "return GLOBAL_ACT").await, 0, "must not fall through to global");

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("overlay closed", |s| !s.contains("FocusedPanel")).await;
        assert_eq!(t.parser.screen().cursor_position(), ed_cur, "editor cursor restored");
        t.key(KeyCode::Char('!'), Modifiers::NONE);
        t.until("editor has focus again", |s| s.contains("❯ hi!")).await;
    })
    .await
}

/// Real modals always stack above custom overlays and take keys first; closing the modal returns
/// focus + cursor to the overlay, and closing the overlay returns to prior `transcript` or `editor`.
#[tokio::test]
async fn modal_stacks_above_custom_overlay_and_restores_focus_and_cursor() {
    local(async {
        let mut t = Term::new(json!([{ "text": "hello transcript" }]), 90, 26).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"UNDER_ACT = 0
               PICKED = nil
               mare.keymap.context("info.under", { parent = "info" })
               mare.keymap.action("info.under_act", function() UNDER_ACT = UNDER_ACT + 1 end, {
                 desc = "under action",
                 contexts = { "info.under" },
               })
               mare.keymap.set("info.under", "a", "info.under_act")
               mare.ui.overlay("PanelUnder", "u_row0\nu_row1", {
                 context = "info.under",
                 cursor = { row = 1, col = 2 },
               })"#,
        )
        .await;
        t.until("custom overlay open", |s| s.contains("PanelUnder") && s.contains("u_row1")).await;
        let ov_cur = t.parser.screen().cursor_position();

        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 PICKED = mare.ui.select({ title = "TopSelect", items = { "choice_alpha", "choice_beta" } })
               end)"#,
        )
        .await;
        t.until("select stacked over overlay", |s| s.contains("TopSelect") && s.contains("choice_alpha")).await;

        // Calling overlay() while a real modal is open must keep the modal on top taking keys.
        exec(
            &t.vt.host,
            r#"mare.ui.overlay("PanelUnderUpdated", "n_row0\nn_row1", {
                 context = "info.under",
                 cursor = { row = 1, col = 4 },
               })"#,
        )
        .await;
        t.step().await;
        assert!(t.screen().contains("TopSelect"), "modal stays on top of updated overlay");

        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("modal closed, updated overlay restored", |s| {
            !s.contains("TopSelect") && s.contains("PanelUnderUpdated") && s.contains("n_row1")
        })
        .await;
        assert_eq!(eval::<i64>(&t.vt.host, "return UNDER_ACT").await, 0, "modal took keys first");

        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return UNDER_ACT").await, 1, "overlay regained key focus");
        assert!(!t.parser.screen().hide_cursor());
        assert_eq!(t.parser.screen().cursor_position().1, ov_cur.1 + 2, "updated overlay cursor active");

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("overlay closed", |s| !s.contains("PanelUnderUpdated")).await;

        // Also verify return to Ctrl+T transcript overlay and cursor hiding.
        t.submit("ping").await;
        t.idle().await;
        t.ctrl('t');
        t.until("transcript open", |s| s.contains("hello transcript")).await;
        exec(
            &t.vt.host,
            r#"mare.ui.overlay("OverTranscript", "tr_row0\ntr_row1", {
                 context = "info.under",
                 cursor = { row = 0, col = 2 },
               })"#,
        )
        .await;
        t.until("custom overlay over transcript", |s| s.contains("OverTranscript") && s.contains("tr_row0")).await;
        assert!(!t.parser.screen().hide_cursor(), "overlay cursor shown over transcript");

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back to transcript", |s| !s.contains("OverTranscript") && s.contains("hello transcript")).await;
        assert!(t.parser.screen().hide_cursor(), "transcript restores hidden cursor");

        // CJK wide-char cursor placement + hiding cursor when scrolled out of viewport + Esc when
        // custom subcontext is removed while overlay is open.
        exec(
            &t.vt.host,
            r#"OV_CTX_H = mare.keymap.context("info.ephemeral", { parent = "info" })
               local lines = "中文x"
               for i = 1, 30 do lines = lines .. "\nline_" .. i end
               mare.ui.overlay("WideAndScroll", lines, {
                 context = "info.ephemeral",
                 cursor = { row = 0, col = 4 },
               })"#,
        )
        .await;
        t.until("wide overlay open", |s| s.contains("WideAndScroll") && s.contains("中文x")).await;
        let (exp_r, exp_c) = t
            .screen()
            .lines()
            .enumerate()
            .find_map(|(r, line)| {
                line.find("中文x").map(|c| (r as u16, (mare_shared::style::str_width(&line[..c]) + 4) as u16))
            })
            .expect("中文x visible");
        assert!(!t.parser.screen().hide_cursor());
        assert_eq!(t.parser.screen().cursor_position(), (exp_r, exp_c), "cursor after CJK chars");

        t.key(KeyCode::PageDown, Modifiers::NONE);
        t.step().await;
        assert!(t.parser.screen().hide_cursor(), "scrolled-away cursor must be hidden, not clamped");

        exec(&t.vt.host, "OV_CTX_H.remove()").await;
        t.step().await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc closes overlay even after subcontext removed", |s| !s.contains("WideAndScroll")).await;
    })
    .await
}
