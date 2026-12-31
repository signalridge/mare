//! Keyboard focus for expandable fullscreen transcript blocks (`<F4>` and the `blocks` context).

use super::fullscreen::find_on_screen;
use super::*;

const FIXTURE: &str = r#"
    IDS = {}
    function block(name, opts)
        opts = opts or {}
        local U = mare.ui
        local rows = { U.Line(name .. "-header open") }
        for i = 1, opts.rows or 3 do rows[#rows + 1] = U.Line(("%s-detail-%02d"):format(name, i)) end
        IDS[name] = U.push("tool", {
            node = U.Lines({ U.Line(name .. "-header"), U.Line(name .. "-preview") }),
            expanded = U.Lines(rows),
        })
        if not opts.live then U.finish(IDS[name]) end
    end
    function filler(name, n)
        local rows = {}
        for i = 1, n do rows[i] = mare.ui.Line(("%s-%02d"):format(name, i)) end
        mare.ui.finish(mare.ui.push("info", { node = mare.ui.Lines(rows) }))
    end
"#;

async fn fullscreen_with(script: Value, config: Value, lua: &str, w: u16, h: u16) -> Term {
    let mut cfg = json!({ "terminal": { "alternate_screen": "always" } });
    if let (Some(dst), Some(src)) = (cfg.as_object_mut(), config.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let mut t = Term::with(script, cfg, w, h).await;
    t.vt.dismiss_notices();
    exec(&t.vt.host, FIXTURE).await;
    exec(&t.vt.host, lua).await;
    t.step().await;
    t
}

/// Ported from Codex `codex-rs/tui/src/transcript_view_tests.rs:1661` `tool_disclosure_hides_output`:
/// `<F4>` focuses an expandable block, `<Up>`/`<Down>` (and `<Tab>`/`<S-Tab>`) move between them,
/// `<CR>`/`<Space>` toggle the focused block, and `<F4>` again leaves focus.
#[tokio::test]
async fn f4_moves_and_toggles_focused_block_then_leaves() {
    local(async {
        let mut t = fullscreen_with(json!([]), json!({}), r#"block("aa") block("bb")"#, 80, 24).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("bb focused", |s| s.contains("bb-header") && s.contains("◂") && s.contains("toggle")).await;
        assert!(t.screen().contains("aa-preview") && t.screen().contains("bb-preview"), "{}", t.screen());

        // Up moves to aa; staying at top end keeps aa focused
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        let aa_row = find_on_screen(&t.screen(), "aa-header").0;
        let marker_row = find_on_screen(&t.screen(), "◂").0;
        assert_eq!(marker_row, aa_row, "focus moved to aa:\n{}", t.screen());

        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        assert_eq!(find_on_screen(&t.screen(), "◂").0, aa_row, "stays put at first expandable block");

        // Enter toggles aa open, leaving bb compact
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("aa open", |s| s.contains("aa-detail-01")).await;
        assert!(t.screen().contains("bb-preview") && !t.screen().contains("bb-detail"), "{}", t.screen());

        // Tab moves to bb; Space toggles bb open
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(find_on_screen(&t.screen(), "◂").0, find_on_screen(&t.screen(), "bb-header").0);
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("bb open", |s| s.contains("bb-detail-01")).await;

        // Shift+Tab moves back to aa; Enter collapses it again
        t.key(KeyCode::BackTab, Modifiers::SHIFT);
        t.step().await;
        assert_eq!(find_on_screen(&t.screen(), "◂").0, find_on_screen(&t.screen(), "aa-header").0);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("aa closed", |s| s.contains("aa-preview")).await;

        // F4 again leaves focus and removes marker
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focus left", |s| !s.contains("◂")).await;
        assert!(!t.screen().contains("◂"), "{}", t.screen());
    })
    .await;
}

/// Ported from Codex `codex-rs/tui/src/transcript_view_tests.rs:1695`
/// `collapsing_tool_group_refills_viewport`: closing a focused block in a parked view refills the
/// viewport, keeps focus on that block, and does not resume following new output.
#[tokio::test]
async fn collapsing_focused_block_refills_viewport_and_stays_parked() {
    local(async {
        let mut t =
            fullscreen_with(json!([]), json!({}), r#"filler("top", 30) block("aa", { rows = 14 })"#, 80, 24).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused", |s| s.contains("◂")).await;
        let initial_rows = t.screen();
        let initial_without_marker = initial_rows.replace("◂", " ");

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("aa open", |s| s.contains("aa-detail-01")).await;
        // Scroll down so the view is parked above the bottom
        t.vt.mouse(mare_tui::tty::MouseEventKind::ScrollDown, 10, 4);
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up(), "parked above bottom:\n{}", t.screen());

        // Collapse in place with Enter
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("aa closed", |s| s.contains("aa-preview")).await;
        assert!(t.screen().contains("◂"), "focus remains on aa:\n{}", t.screen());
        assert_eq!(
            t.screen().replace("◂", " ").lines().take(18).collect::<Vec<_>>(),
            initial_without_marker.lines().take(18).collect::<Vec<_>>(),
            "viewport refilled from above:\n{}",
            t.screen()
        );

        exec(&t.vt.host, r#"filler("new", 3)"#).await;
        t.until("new output pill", |s| s.contains("New output")).await;
        assert!(!t.screen().contains("new-01"), "parked view does not follow:\n{}", t.screen());
    })
    .await;
}

/// Unbound keys (`q`, `y`, `/`, letters), bracketed paste, `Ctrl+O`, `PageUp`, and `Ctrl+C` leave
/// block focus without losing their own meaning.
#[tokio::test]
async fn other_keys_paste_and_ctrl_c_leave_focus_without_being_lost() {
    local(async {
        let mut t = fullscreen_with(json!([]), json!({}), r#"filler("top", 25) block("aa") block("bb")"#, 80, 24).await;
        // q, y, / must not trigger transcript overlay actions and must land in the editor
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused", |s| s.contains("◂")).await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("◂") && !t.screen().contains("Transcript"), "{}", t.screen());
        assert_eq!(t.vt.editor_text(), "q");

        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused again", |s| s.contains("◂")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "qy");

        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused for /", |s| s.contains("◂")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "qy/");

        // Bracketed paste leaves focus and lands in the editor
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused for paste", |s| s.contains("◂")).await;
        t.vt.paste(" pasted");
        t.step().await;
        assert!(!t.screen().contains("◂"));
        assert_eq!(t.vt.editor_text(), "qy/ pasted");

        // Ctrl+C with a draft clears the draft and leaves focus
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused for ctrl+c draft", |s| s.contains("◂")).await;
        t.ctrl('c');
        t.step().await;
        assert!(!t.screen().contains("◂"));
        assert_eq!(t.vt.editor_text(), "");

        // Ctrl+O leaves focus and expands all blocks
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused for ctrl+o", |s| s.contains("◂")).await;
        t.ctrl('o');
        t.until("all expanded", |s| s.contains("aa-detail-01") && s.contains("bb-detail-01")).await;
        assert!(!t.screen().contains("◂"));

        // PageUp leaves focus and scrolls up
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused for pageup", |s| s.contains("◂")).await;
        t.key(KeyCode::PageUp, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("◂"));
        assert!(t.vt.fullscreen_scrolled_up(), "{}", t.screen());
    })
    .await;
}

/// Ctrl+C while working and a block is focused interrupts the turn (not just leaving focus).
#[tokio::test]
async fn ctrl_c_while_working_interrupts_turn_and_leaves_focus() {
    local(async {
        let script = json!([{ "text": "slow reply", "delay_ms": 5000 }]);
        let mut t = fullscreen_with(script, json!({}), r#"block("aa")"#, 80, 24).await;
        t.submit("start slow turn").await;
        t.until_vt("working", |t| t.vt.busy()).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("focused during turn", |s| s.contains("◂")).await;

        t.ctrl('c');
        t.until_vt("interrupted", |t| !t.vt.busy() && !t.screen().contains("◂")).await;
        assert!(!t.screen().contains("◂"));
    })
    .await;
}

/// Inline declines `<F4>` so the binding falls through.
#[tokio::test]
async fn f4_declines_inline() {
    local(async {
        let mut inline = Term::new(json!([]), 80, 24).await;
        exec(
            &inline.vt.host,
            r#"
            INLINE_F4 = false
            mare.keymap.set("global", "<F4>", function() INLINE_F4 = true end, { desc = "inline f4" })
            "#,
        )
        .await;
        inline.key(KeyCode::Function(4), Modifiers::NONE);
        inline.step().await;
        assert!(eval::<bool>(&inline.vt.host, "return INLINE_F4").await, "F4 declined inline");
        assert!(!inline.screen().contains("◂"));
    })
    .await;
}

/// Fullscreen with no expandable blocks shows a notice and does not swallow the next key.
#[tokio::test]
async fn f4_with_no_expandable_blocks_notifies_without_swallowing_keys() {
    local(async {
        let mut empty = fullscreen_with(json!([]), json!({}), r#"filler("only", 3)"#, 80, 24).await;
        empty.key(KeyCode::Function(4), Modifiers::NONE);
        empty.until("no expandable notice", |s| s.contains("No expandable blocks")).await;
        empty.key(KeyCode::Char('x'), Modifiers::NONE);
        empty.step().await;
        assert_eq!(empty.vt.editor_text(), "x");
    })
    .await;
}

/// `<F4>` during a completion popup closes the popup and focuses a block.
#[tokio::test]
async fn f4_closes_completion_popup_and_focuses_block() {
    local(async {
        let mut comp = fullscreen_with(json!([]), json!({}), r#"block("aa")"#, 80, 24).await;
        comp.vt.type_str("/");
        comp.until("completion open", |s| s.contains("/commands")).await;
        comp.key(KeyCode::Function(4), Modifiers::NONE);
        comp.until("focused and completion closed", |s| s.contains("◂") && !s.contains("/commands")).await;
        comp.key(KeyCode::Escape, Modifiers::NONE);
        comp.until("left focus", |s| !s.contains("◂")).await;
    })
    .await;
}

/// `<F4>` works in shell mode (`!`) and typing a letter returns to the `!` prompt.
#[tokio::test]
async fn f4_works_in_shell_mode() {
    local(async {
        let mut sh = fullscreen_with(json!([]), json!({}), r#"block("aa")"#, 80, 24).await;
        sh.vt.type_str("!");
        sh.step().await;
        sh.key(KeyCode::Function(4), Modifiers::NONE);
        sh.until("focused in shell mode", |s| s.contains("◂")).await;
        sh.key(KeyCode::Char('l'), Modifiers::NONE);
        sh.step().await;
        assert!(!sh.screen().contains("◂"));
        assert_eq!(sh.vt.editor_text(), "!l");
    })
    .await;
}

/// An approval arriving while a block has focus takes the keyboard, clears focus, and returns to
/// the editor afterwards.
#[tokio::test]
async fn approval_arriving_while_focused_takes_keyboard_and_clears_focus() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "ok\n" } }] },
            { "text": "done" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut ap = fullscreen_with(script, cfg, r#"block("aa")"#, 80, 30).await;
        ap.submit("write a").await;
        ap.key(KeyCode::Function(4), Modifiers::NONE);
        ap.until_vt("approval over transcript", |t| t.vt.has_modal() && t.screen().contains("1 of 5")).await;
        assert!(!ap.screen().contains("◂"), "focus cleared when approval arrived:\n{}", ap.screen());
        ap.key(KeyCode::Escape, Modifiers::NONE);
        ap.idle().await;
        assert!(!ap.screen().contains("◂"), "focus stays cleared after approval");
        ap.key(KeyCode::Char('z'), Modifiers::NONE);
        ap.step().await;
        assert_eq!(ap.vt.editor_text(), "z", "editor has focus after approval");
    })
    .await;
}

/// Focused block id stays accurate across streaming and resize, and clears cleanly on removal,
/// rewrite to non-expandable, `/clear`, and leaving fullscreen (`/tui inline`).
#[tokio::test]
async fn focus_survives_streaming_and_resize_and_clears_when_gone_or_inline() {
    local(async {
        let mut t = fullscreen_with(json!([]), json!({}), r#"block("aa") block("bb", { live = true })"#, 80, 24).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("bb focused", |s| s.contains("◂")).await;
        assert_eq!(find_on_screen(&t.screen(), "◂").0, find_on_screen(&t.screen(), "bb-header").0);

        // Streaming into a new block and resizing keeps focus on bb (never drifts to another block)
        exec(&t.vt.host, r#"mare.ui.push("assistant", { markdown = "streamed line\n" })"#).await;
        t.resize(64, 24).await;
        t.until("streamed", |s| s.contains("streamed line")).await;
        assert_eq!(find_on_screen(&t.screen(), "◂").0, find_on_screen(&t.screen(), "bb-header").0);

        // Removing the focused block clears focus without panic or moving marker to aa
        exec(&t.vt.host, r#"mare.ui.remove(IDS.bb)"#).await;
        t.until("bb removed", |s| !s.contains("bb-header")).await;
        assert!(!t.screen().contains("◂"), "marker cleared on remove:\n{}", t.screen());

        // Rewriting a focused reasoning block to non-expandable clears focus
        exec(&t.vt.host, r#"IDS.think = mare.ui.push("reasoning", { markdown = "thinking...\n" })"#).await;
        t.until("think shown", |s| s.contains("thinking...")).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("think focused", |s| s.contains("◂")).await;
        exec(&t.vt.host, r#"mare.ui.update(IDS.think, { kind = "info", node = mare.ui.Line("plain") })"#).await;
        t.until("think rewritten", |s| s.contains("plain") && !s.contains("◂")).await;
        assert!(!t.screen().contains("◂"), "focus cleared when block stopped being expandable:\n{}", t.screen());

        // /clear drops all blocks and clears focus
        exec(&t.vt.host, r#"block("cc", { live = true })"#).await;
        t.until("cc shown", |s| s.contains("cc-header")).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("cc focused", |s| s.contains("◂")).await;
        exec(&t.vt.host, r#"mare.ui.clear()"#).await;
        t.until("cleared", |s| !s.contains("cc-header")).await;
        assert!(!t.screen().contains("◂"));

        // Leaving fullscreen clears focus
        exec(&t.vt.host, r#"block("dd")"#).await;
        t.until("dd shown", |s| s.contains("dd-header")).await;
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("dd focused", |s| s.contains("◂")).await;
        exec(&t.vt.host, r#"mare.task.spawn(function() mare.ui.set_fullscreen(false) end)"#).await;
        t.until_vt("inline", |t| !t.vt.is_fullscreen()).await;
        assert!(!t.screen().contains("◂"));
    })
    .await;
}

/// Marker uses non-color `◂` and reverse+bold under `NO_COLOR`.
#[tokio::test]
async fn marker_in_no_color() {
    local(async {
        let prev_nc = std::env::var_os("NO_COLOR");
        unsafe { std::env::set_var("NO_COLOR", "1") };
        let mut nc = fullscreen_with(json!([]), json!({}), r#"block("aa")"#, 80, 24).await;
        nc.key(KeyCode::Function(4), Modifiers::NONE);
        nc.until("focused under NO_COLOR", |s| s.contains("◂")).await;
        let row = find_on_screen(&nc.screen(), "aa-header").0;
        let cell = nc.parser.screen().cell(row, 0).expect("header cell");
        assert!(cell.inverse() && cell.bold(), "NO_COLOR focused row must use reverse+bold");
        match prev_nc {
            Some(v) => unsafe { std::env::set_var("NO_COLOR", v) },
            None => unsafe { std::env::remove_var("NO_COLOR") },
        }
    })
    .await;
}

/// ASCII icons use `<` as the non-color focus marker.
#[tokio::test]
async fn marker_in_ascii_icons() {
    local(async {
        let mut ascii = fullscreen_with(json!([]), json!({ "icons": "ascii" }), r#"block("aa")"#, 80, 24).await;
        ascii.key(KeyCode::Function(4), Modifiers::NONE);
        ascii.until("ascii marker", |s| s.contains("aa-header") && s.contains(" <")).await;
    })
    .await;
}

/// In `screen_reader` mode the focused row spells out kind, state, and position, and the hardware
/// cursor lands on the focused row.
#[tokio::test]
async fn marker_in_screen_reader_mode() {
    local(async {
        let sr_cfg = json!({
            "terminal_caps": [{ "caps": { "screen_reader": true } }]
        });
        let mut sr = fullscreen_with(json!([]), sr_cfg, r#"block("aa") block("bb")"#, 80, 24).await;
        sr.key(KeyCode::Function(4), Modifiers::NONE);
        sr.until("sr collapsed", |s| s.contains("tool, collapsed (2 of 2)")).await;
        let bb_row = find_on_screen(&sr.screen(), "bb-header").0;
        assert_eq!(sr.parser.screen().cursor_position().0, bb_row, "cursor sits on focused row:\n{}", sr.screen());

        sr.key(KeyCode::Enter, Modifiers::NONE);
        sr.until("sr expanded", |s| s.contains("tool, expanded (2 of 2)")).await;
    })
    .await;
}

/// Reveal scrolls only as far as needed to show the focused block header, keeps `FollowBottom`
/// when already visible, and resumes following once revealed back to the bottom.
#[tokio::test]
async fn reveal_scrolls_minimally_and_preserves_or_resumes_following() {
    local(async {
        let mut t =
            fullscreen_with(json!([]), json!({}), r#"block("first") filler("mid", 30) block("last")"#, 80, 16).await;
        assert!(!t.vt.fullscreen_scrolled_up());
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until("last focused", |s| s.contains("◂")).await;
        assert!(!t.vt.fullscreen_scrolled_up(), "visible block keeps FollowBottom:\n{}", t.screen());

        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("first revealed", |s| s.contains("first-header")).await;
        assert_eq!(find_on_screen(&t.screen(), "first-header").0, 0, "scrolled only to row 0:\n{}", t.screen());
        assert!(t.vt.fullscreen_scrolled_up());

        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("last revealed", |s| s.contains("last-header")).await;
        assert!(!t.vt.fullscreen_scrolled_up(), "revealing bottommost resumes FollowBottom:\n{}", t.screen());
    })
    .await;
}

/// `?` help lists `transcript.focus_blocks`.
#[tokio::test]
async fn help_lists_focus_blocks_binding() {
    local(async {
        let mut help = fullscreen_with(json!([]), json!({}), r#"block("aa")"#, 80, 24).await;
        help.key(KeyCode::Char('?'), Modifiers::NONE);
        help.until("help open", |s| s.contains("Shortcuts")).await;
        help.vt.type_str("blocks");
        help.until("focus binding listed", |s| {
            s.to_ascii_lowercase().contains("f4") && s.contains("focus transcript blocks")
        })
        .await;
    })
    .await;
}

/// Disabling `<F4>` in `editor` prevents entering block focus.
#[tokio::test]
async fn disabling_focus_blocks_binding_prevents_focus() {
    local(async {
        let mut off =
            fullscreen_with(json!([]), json!({}), r#"block("aa") mare.keymap.set("editor", "<F4>", false)"#, 80, 24)
                .await;
        off.key(KeyCode::Function(4), Modifiers::NONE);
        off.step().await;
        assert!(!off.screen().contains("◂"));
    })
    .await;
}

/// Rebinding `blocks.toggle` to `t` and masking `<CR>` prevents `<CR>` from toggling or submitting.
#[tokio::test]
async fn rebinding_and_masking_blocks_actions_works() {
    local(async {
        let mut rebind = fullscreen_with(
            json!([]),
            json!({}),
            r#"
            block("aa")
            mare.keymap.set("blocks", "<CR>", false)
            mare.keymap.set("blocks", "t", "blocks.toggle")
            "#,
            80,
            24,
        )
        .await;
        rebind.key(KeyCode::Function(4), Modifiers::NONE);
        rebind.until("focused", |s| s.contains("◂")).await;
        rebind.key(KeyCode::Enter, Modifiers::NONE);
        rebind.step().await;
        assert!(rebind.screen().contains("aa-preview") && rebind.screen().contains("◂"), "{}", rebind.screen());
        rebind.key(KeyCode::Char('t'), Modifiers::NONE);
        rebind.until("toggled via rebind", |s| s.contains("aa-detail-01")).await;
    })
    .await;
}
