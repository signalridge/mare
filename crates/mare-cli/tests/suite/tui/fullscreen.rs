use mare_tui::tty::{MouseButton, MouseEventKind};

use super::*;

fn long_reply(prefix: &str, lines: usize) -> String {
    (1..=lines).map(|i| format!("- {prefix}-line-{i:02}")).collect::<Vec<_>>().join("\n")
}

/// Find the 0-based screen row containing the bottom border of the pinned composer box.
fn composer_bottom_row(screen: &str) -> Option<usize> {
    screen.lines().enumerate().filter(|(_, l)| l.contains('╰') && l.contains('╯')).map(|(i, _)| i).last()
}

#[tokio::test]
async fn fullscreen_pins_composer_at_bottom_and_scrolls_transcript() {
    local(async {
        let reply = long_reply("alpha", 36);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        assert!(t.vt.is_fullscreen(), "fullscreen mode should be active");
        assert!(t.parser.screen().alternate_screen(), "vt100 should be on alternate screen");

        t.submit("first prompt").await;
        t.idle().await;
        t.until("tail of long reply visible", |s| s.contains("alpha-line-36")).await;

        let initial_screen = t.screen();
        let bottom_before = composer_bottom_row(&initial_screen).expect("composer bottom border visible");
        assert!(
            bottom_before >= 12,
            "composer must stay pinned near the bottom of the 16-row screen (got row {bottom_before}):\n{initial_screen}"
        );
        assert!(
            !initial_screen.contains("alpha-line-01"),
            "earliest lines should have scrolled above the 16-row viewport:\n{initial_screen}"
        );

        // PageUp scrolls the transcript upward while keeping the composer pinned on the exact same row.
        for _ in 0..5 {
            t.key(KeyCode::PageUp, Modifiers::NONE);
            t.step().await;
        }
        assert!(t.vt.fullscreen_scrolled_up(), "PageUp should enter scrolled-up state");
        let scrolled_screen = t.screen();
        assert!(
            scrolled_screen.contains("alpha-line-01"),
            "scrolling up should reveal the top of the transcript:\n{scrolled_screen}"
        );
        let bottom_after = composer_bottom_row(&scrolled_screen).expect("composer still visible while scrolled up");
        assert_eq!(
            bottom_before, bottom_after,
            "composer bottom row must remain pinned while scrolling:\n{scrolled_screen}"
        );

        // Ctrl+End jumps back to the bottom.
        t.key(KeyCode::End, Modifiers::CONTROL);
        t.until("Ctrl+End returns to bottom", |s| s.contains("alpha-line-36")).await;
        assert!(!t.vt.fullscreen_scrolled_up(), "Ctrl+End should re-enable follow-bottom");
    })
    .await;
}

#[tokio::test]
async fn fullscreen_scroll_lock_shows_unseen_pill_and_click_jumps_to_bottom() {
    local(async {
        let reply1 = long_reply("turn1", 32);
        let mut t = Term::fullscreen(json!([{ "text": reply1 }, { "text": "LIVE_NEW_OUTPUT_MARKER" }]), 80, 16).await;
        t.submit("first").await;
        t.idle().await;
        t.until("turn1 tail visible", |s| s.contains("turn1-line-32")).await;

        // Scroll to the top via mouse wheel and verify the jump pill appears.
        for _ in 0..12 {
            t.vt.mouse(MouseEventKind::ScrollUp, 10, 4);
        }
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up(), "mouse wheel up should lock scroll");
        let scrolled = t.screen();
        assert!(
            scrolled.contains("turn1-line-01") && scrolled.contains("↓"),
            "scrolled-up screen should show early lines and jump pill:\n{scrolled}"
        );

        // New transcript output arriving while scrolled up must keep scroll locked and switch
        // the pill to "New output".
        t.submit("second").await;
        t.idle().await;
        t.until("unseen output pill appears while staying anchored", |s| {
            s.contains("New output") && s.contains("turn1-line-01")
        })
        .await;
        assert!(t.vt.fullscreen_scrolled_up(), "new output must not yank viewport away from scrolled position");

        // Clicking the pill jumps back to bottom and reveals the new output.
        let (pill_row, pill_col) = t.vt.fullscreen_jump_pill_pos().expect("jump pill hit rect recorded");
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), pill_col, pill_row);
        t.until("clicking jump pill reveals new output", |s| s.contains("LIVE_NEW_OUTPUT_MARKER")).await;
        assert!(!t.vt.fullscreen_scrolled_up(), "clicking jump pill must re-enable follow-bottom");
    })
    .await;
}

#[tokio::test]
async fn fullscreen_esc_returns_to_bottom_and_ctrl_t_stays_in_alt_screen() {
    local(async {
        let reply = long_reply("beta", 32);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.submit("hello").await;
        t.idle().await;
        t.until("beta tail visible", |s| s.contains("beta-line-32")).await;

        // Scroll to top with Alt+< then press Esc to jump back to bottom (not opening /undo).
        t.key(KeyCode::Char('<'), Modifiers::ALT);
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up(), "Alt+< should jump to top");
        assert!(t.screen().contains("beta-line-01"));

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc returns to bottom", |s| s.contains("beta-line-32")).await;
        assert!(!t.vt.fullscreen_scrolled_up());
        assert!(!t.vt.has_modal(), "Esc while scrolled up should not open a modal");

        // Opening and closing Ctrl+T transcript overlay must stay in alt-screen, hide the cursor
        // on the read-only view, and restore the composer and cursor on close.
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("transcript overlay opens", |s| s.contains("Transcript")).await;
        assert!(t.parser.screen().alternate_screen());
        assert!(
            t.parser.screen().hide_cursor(),
            "read-only Ctrl+T transcript overlay must hide the fullscreen composer cursor"
        );

        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("fullscreen composer restored after Ctrl+T close", |s| {
            composer_bottom_row(s).is_some() && s.contains("beta-line-32")
        })
        .await;
        assert!(t.parser.screen().alternate_screen(), "closing Ctrl+T in fullscreen must keep alt-screen active");
        assert!(!t.parser.screen().hide_cursor(), "closing Ctrl+T should restore the composer cursor");
    })
    .await;
}

#[tokio::test]
async fn fullscreen_single_click_does_not_copy_and_modal_consumes_wheel() {
    local(async {
        let reply = long_reply("gamma", 30);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.submit("go").await;
        t.idle().await;
        t.until("gamma tail visible", |s| s.contains("gamma-line-30")).await;

        // Single click (press + release on the exact same cell) must NOT trigger a clipboard copy.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 4, 2);
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 4, 2);
        t.step().await;
        assert!(!t.vt.selecting(), "single click must leave selection inactive");
        assert!(
            !t.screen().contains("Copied") && !t.screen().contains("clipboard"),
            "single click must not copy text:\n{}",
            t.screen()
        );

        // Multi-cell drag selects and leaves fullscreen wheel scrolling working afterwards.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 2, 2);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 14, 2);
        t.step().await;
        assert!(t.vt.selecting(), "drag should keep selection active while mouse button is down");
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 14, 2);
        t.step().await;
        assert!(!t.vt.selecting(), "mouse release should finish selection");

        // Open shortcut help modal (`?` on empty editor): mouse wheel must scroll the modal, not
        // the underlying transcript.
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("keymap help modal opens", |s| s.contains("1 of")).await;
        let before_modal = t.screen();
        t.vt.mouse(MouseEventKind::ScrollDown, 20, 6);
        t.vt.mouse(MouseEventKind::ScrollDown, 20, 6);
        t.step().await;
        assert!(!t.vt.fullscreen_scrolled_up(), "wheel inside modal must not scroll transcript");
        assert_ne!(t.screen(), before_modal, "wheel inside modal should move modal selection");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("modal closes", |s| !s.contains("1 of") && composer_bottom_row(s).is_some()).await;
    })
    .await;
}

#[tokio::test]
async fn fullscreen_resize_and_clear_keep_layout_consistent() {
    local(async {
        let reply = long_reply("delta", 30);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.submit("start").await;
        t.idle().await;
        t.until("delta tail visible", |s| s.contains("delta-line-30")).await;

        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up());

        // Resizing narrows width while keeping scroll locked and composer pinned near the bottom.
        t.resize(56, 16).await;
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up(), "resize while scrolled up should keep scroll locked");
        let resized = t.screen();
        let bottom = composer_bottom_row(&resized).expect("composer visible after resize");
        assert!(bottom >= 12, "composer stays pinned after resize (row {bottom}):\n{resized}");

        // `/clear` resets the viewport back to follow-bottom.
        t.submit("/clear").await;
        t.until_vt("/clear resets scroll to follow-bottom", |t| {
            !t.vt.fullscreen_scrolled_up() && !t.screen().contains("delta-line-01")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn fullscreen_resize_cancels_active_drag_selection() {
    local(async {
        let reply = long_reply("drag", 30);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.submit("start").await;
        t.idle().await;
        t.until("drag tail visible", |s| s.contains("drag-line-30")).await;

        // Start a multi-cell drag selection.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 2, 2);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 16, 2);
        t.step().await;
        assert!(t.vt.selecting(), "drag should keep selection active before resize");

        // Resizing mid-drag cancels the selection cleanly while keeping fullscreen mouse active.
        t.resize(56, 16).await;
        t.step().await;
        assert!(!t.vt.selecting(), "resize during active drag must cancel selection");

        // Releasing the mouse button afterwards must not copy stale snapshot text.
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 16, 2);
        t.step().await;
        assert!(!t.vt.selecting(), "release after resize-cancelled drag must leave selection inactive");
        assert!(
            !t.screen().contains("Copied") && !t.screen().contains("clipboard"),
            "release after resize-cancelled drag must not copy stale text:\n{}",
            t.screen()
        );
    })
    .await;
}

#[tokio::test]
async fn fullscreen_scroll_views_external_output_without_snapping_past() {
    local(async {
        let reply = long_reply("extblk", 30);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.vt.push_fullscreen_external_lines(&["EXT_STDOUT_FIRST_01", "EXT_STDOUT_FIRST_02", "EXT_STDOUT_FIRST_03"]);
        t.submit("after external output").await;
        t.idle().await;
        t.until("extblk tail visible", |s| s.contains("extblk-line-30")).await;

        // Ctrl+Home should land on row 0 and display the external lines before the first block.
        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.step().await;
        let at_top = t.screen();
        assert!(
            at_top.contains("EXT_STDOUT_FIRST_01") && at_top.contains("EXT_STDOUT_FIRST_02"),
            "Ctrl+Home must not snap past leading external output lines:\n{at_top}"
        );

        // Scrolling down and back up via mouse wheel must also reach and hold row 0.
        t.vt.mouse(MouseEventKind::ScrollDown, 10, 4);
        t.step().await;
        t.vt.mouse(MouseEventKind::ScrollUp, 10, 4);
        t.step().await;
        let back_at_top = t.screen();
        assert!(
            back_at_top.contains("EXT_STDOUT_FIRST_01"),
            "ScrollUp must not snap past leading external output lines:\n{back_at_top}"
        );
    })
    .await;
}

#[tokio::test]
async fn fullscreen_resize_keeps_short_line_block_pinned_without_jumping() {
    local(async {
        let reply = long_reply("short", 40);
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 80, 16).await;
        t.submit("list").await;
        t.idle().await;
        t.until("short tail visible", |s| s.contains("short-line-40")).await;

        // Scroll up to mid-block (so row_in_block > 0) and record the exact top visible line.
        for _ in 0..6 {
            t.vt.mouse(MouseEventKind::ScrollUp, 10, 4);
        }
        t.vt.dismiss_notices();
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up());
        let top_before = t.screen().lines().next().unwrap_or("").trim().to_string();
        assert!(
            top_before.contains("short-line-") && !top_before.contains("short-line-01"),
            "expected mid-block short line at viewport top, got: {top_before:?}\n{}",
            t.screen()
        );

        // Narrowing twice without causing any short line to rewrap must keep the exact same line
        // pinned at the top of the viewport and must not falsely trigger "New output".
        t.resize(60, 16).await;
        t.step().await;
        let after_first = t.screen();
        let top_after_first = after_first.lines().next().unwrap_or("").trim().to_string();
        assert_eq!(
            top_before, top_after_first,
            "narrowing terminal must not jump a pinned short-line block:\n{after_first}"
        );
        assert!(!after_first.contains("New output"), "width shrink must not falsely show New output:\n{after_first}");

        t.resize(48, 16).await;
        t.step().await;
        let after_second = t.screen();
        let top_after_second = after_second.lines().next().unwrap_or("").trim().to_string();
        assert_eq!(
            top_before, top_after_second,
            "consecutive narrow resizes must not drift a pinned short-line block:\n{after_second}"
        );
    })
    .await;
}

#[tokio::test]
async fn fullscreen_ascii_height_resize_does_not_falsely_show_new_output() {
    local(async {
        let mut t = Term::with(
            json!([{ "text": long_reply("ascii", 32) }]),
            json!({ "icons": "ascii", "terminal": { "alternate_screen": "always" } }),
            80,
            16,
        )
        .await;
        t.submit("list").await;
        t.idle().await;
        t.until("ascii tail visible", |s| s.contains("ascii-line-32")).await;

        for _ in 0..6 {
            t.vt.mouse(MouseEventKind::ScrollUp, 10, 4);
        }
        t.vt.dismiss_notices();
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up());
        let before = t.screen();
        assert!(!before.contains("New output"), "scroll-up alone must not show New output:\n{before}");

        t.resize(80, 17).await;
        t.step().await;
        t.step().await;
        let after = t.screen();
        assert!(!after.contains("New output"), "ASCII height-only resize must not falsely show New output:\n{after}");
    })
    .await;
}

#[tokio::test]
async fn fullscreen_drag_selection_excludes_floating_notices_and_jump_pill() {
    local(async {
        let mut t = Term::fullscreen(json!([{ "text": long_reply("copy", 32) }]), 90, 18).await;
        t.submit("show lines").await;
        t.idle().await;
        t.until("tail visible", |s| s.contains("copy-line-32")).await;

        // Scroll up so the jump-to-bottom pill sits on the bottom viewport row, and push a
        // floating notice toast (matching the post-copy clipboard confirmation toast).
        for _ in 0..6 {
            t.vt.mouse(MouseEventKind::ScrollUp, 10, 4);
        }
        t.vt.push_aged_notice("Selection sent to the terminal clipboard", std::time::Duration::ZERO);
        t.step().await;

        let before = t.screen();
        assert!(before.contains("Back to bottom"), "jump pill must be rendered while scrolled up:\n{before}");
        assert!(before.contains("Selection sent"), "floating notice toast must be rendered on the viewport:\n{before}");

        let (pill_row, _) = t.vt.fullscreen_jump_pill_pos().expect("jump pill rect must be recorded");
        // Drag across the full viewport from row 0 through the row carrying the jump pill
        // (spanning the floating notice toast on the right side as well).
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 0, 0);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 89, pill_row);
        t.step().await;

        let selected = t.vt.selection_text().expect("active drag must produce selection text");
        assert!(selected.contains("copy-line-"), "selection should still capture transcript lines:\n{selected}");
        assert!(
            !selected.contains("Selection sent") && !selected.contains("╭─"),
            "drag-selection must not copy floating notice toast text or borders:\n{selected}"
        );
        assert!(
            !selected.contains("Back to bottom"),
            "drag-selection must not copy the floating jump-to-bottom pill:\n{selected}"
        );

        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 89, pill_row);
        t.step().await;
    })
    .await;
}

#[tokio::test]
async fn fullscreen_skips_inline_reflow_and_hides_cursor_on_full_redraw_without_input() {
    local(async {
        let mut t = Term::fullscreen(json!([{ "text": long_reply("reflow", 24) }]), 80, 16).await;
        t.submit("show").await;
        t.idle().await;
        t.until("tail visible", |s| s.contains("reflow-line-24")).await;

        // Trigger a reflow invalidation in fullscreen mode (`Ctrl+O` toggle-expand) and ensure
        // inline `rebuild_history_with_mode` stays a no-op (never staging an inline replay).
        t.vt.action("toggle-expand");
        t.step().await;
        assert!(
            !t.vt.flush_reflow_and_has_inline_replay(),
            "fullscreen mode must not stage an inline scrollback replay on toggle-expand"
        );
        t.step().await;
        assert!(t.screen().contains("reflow-line-24"), "fullscreen viewport must stay intact after toggle-expand");

        // Open a cursorless info modal (`/help`), force a full redraw (which resets `fs.cursor`
        // to `None`), and verify the full redraw still emits DECRST 25 (`\x1b[?25l`) so a
        // cursor left visible by a prior shell/editor handoff is hidden.
        t.submit("/help").await;
        t.until("help modal visible", |s| s.contains("Help") || s.contains("Shortcuts") || s.contains("Commands"))
            .await;
        // Simulate a shell/editor handoff leaving the hardware cursor visible before full redraw.
        t.parser.process(b"\x1b[?25h");
        assert!(!t.parser.screen().hide_cursor(), "precondition: cursor starts visible");
        t.vt.action("redraw");
        t.step().await;
        assert!(t.parser.screen().hide_cursor(), "full redraw with cursor=None must hide terminal cursor");
    })
    .await;
}

#[tokio::test]
async fn inline_fallback_opt_out_stays_off_alternate_screen() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "alternate_screen": "never" } }), 80, 16).await;
        assert!(!t.vt.is_fullscreen(), "alternate_screen=never must disable fullscreen mode");
        assert!(!t.parser.screen().alternate_screen(), "inline mode must stay on the primary screen");
        t.step().await;
    })
    .await;
}

/// #1175: the dock changing height (the `/` completion popup) and captured external output must
/// reuse the rendered rows of finished blocks instead of re-rendering the whole session, while the
/// transcript tail stays on the dock as it grows and shrinks (ported from dim
/// `crates/dim-cli/src/ui/render/fullscreen.rs:3830` `a_dock_that_grows_or_shrinks_keeps_the_transcript_on_it`).
#[tokio::test]
async fn fullscreen_dock_height_change_and_external_output_reuse_finished_block_rows() {
    local(async {
        let mut t = Term::fullscreen(json!([{ "text": long_reply("cached", 30) }]), 80, 20).await;
        t.submit("first").await;
        t.idle().await;
        t.until("reply tail visible", |s| s.contains("cached-line-30")).await;
        t.step().await;
        let before = t.vt.fullscreen_cached_prefix().expect("finished blocks cached");
        assert!(before.iter().any(|l| l.plain().contains("cached-line-30")), "reply must be in the cached rows");

        t.vt.type_str("/");
        t.until("completion popup open", |s| s.contains("/agents")).await;
        assert!(t.screen().contains("cached-line-30"), "tail must sit on the grown dock:\n{}", t.screen());
        let after_popup = t.vt.fullscreen_cached_prefix().expect("finished blocks cached");
        assert!(std::sync::Arc::ptr_eq(&before, &after_popup), "dock height change must not re-render finished blocks");

        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.until("popup closed, tail on the shrunk dock", |s| !s.contains("/agents") && s.contains("cached-line-30"))
            .await;
        t.vt.capture_external_output(&["EXT_AFTER_CACHE_01"]);
        t.until("external output visible", |s| s.contains("EXT_AFTER_CACHE_01")).await;
        let after_ext = t.vt.fullscreen_cached_prefix().expect("finished blocks cached");
        assert!(std::sync::Arc::ptr_eq(&before, &after_ext), "external output must not re-render finished blocks");
    })
    .await;
}

/// The wheel over an approval scrolls its diff and never moves the highlighted decision, so the
/// next Enter still answers with the choice the user saw (and a typed-ahead guard stays armed).
/// Ported from Kimi apps/kimi-code/test/tui/components/dialogs/approval-panel-element.test.ts:480-500
/// (the wheel scrolls, the choice stays) and dim crates/dim-cli/src/ui/render/fullscreen.rs:3749
/// (an overlay owns the wheel).
#[tokio::test]
async fn fullscreen_wheel_over_an_approval_scrolls_the_diff_not_the_decision() {
    local(async {
        let content: String = (1..=60).map(|i| format!("wheel-row-{i:02}\n")).collect();
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": content } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": content } }] },
            { "text": "wrote b" }
        ]);
        let cfg = json!({
            "reduce_motion": true,
            "terminal": { "alternate_screen": "always" },
            "plugins": { "permissions": { "enabled": true, "preset": "read-only" } }
        });
        let mut t = Term::with(script, cfg, 80, 30).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the approval with its diff", |s| s.contains("1 of 5") && s.contains("wheel-row-01")).await;
        for _ in 0..3 {
            t.vt.mouse(MouseEventKind::ScrollDown, 20, 10);
        }
        t.step().await;
        let scrolled = t.screen();
        assert!(scrolled.contains("1 of 5"), "the wheel must not move the decision:\n{scrolled}");
        assert!(!scrolled.contains("wheel-row-01"), "the wheel must scroll the diff:\n{scrolled}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("a.txt").exists(), "Enter answers with \"Allow once\"");

        // a typed key arms the approval guard; the wheel must not disarm it
        t.submit("write b").await;
        t.until("the second approval", |s| s.contains("1 of 5") && s.contains("b.txt")).await;
        t.key(KeyCode::Char('z'), Modifiers::NONE);
        t.step().await;
        for _ in 0..3 {
            t.vt.mouse(MouseEventKind::ScrollDown, 20, 10);
        }
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        t.step().await;
        assert!(t.screen().contains("1 of 5"), "a guarded Enter must not answer:\n{}", t.screen());
        assert!(!cwd.join("b.txt").exists(), "nothing was decided yet");
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("b.txt").exists(), "y still answers the approval");
    })
    .await;
}

/// Fullscreen owns every row, so a fenced code line wider than the pane is wrapped instead of cut
/// with `…`: its tail stays on screen (inline mode leaves it to the terminal's soft-wrap).
/// Ported from dim crates/dim-cli/src/ui/render/markdown.rs:896-901 and Codex
/// codex-rs/tui/src/transcript_view/text_tests.rs:18-50 (a wrapped code block in the owned view).
#[tokio::test]
async fn fullscreen_wraps_a_code_line_wider_than_the_pane() {
    local(async {
        let reply = format!("Run this:\n\n```sh\nprintf {}TAILMARKER42\n```\n\ndone", "a".repeat(70));
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 60, 16).await;
        t.submit("show me").await;
        t.idle().await;
        t.until("the reply", |s| s.contains("done")).await;
        t.vt.dismiss_notices();
        t.step().await;
        let screen = t.screen();
        let joined: String = screen
            .lines()
            .map(|l| l.strip_suffix('┃').unwrap_or(l))
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(joined.contains(&format!("printf{}TAILMARKER42", "a".repeat(70))), "{screen}");
        assert!(!screen.lines().any(|l| l.contains("aaaa") && l.contains('…')), "no code row may be cut:\n{screen}");
    })
    .await;
}

/// Screen `(row, col)` of the first occurrence of `needle` (columns in cells; ASCII screens).
pub(super) fn find_on_screen(screen: &str, needle: &str) -> (u16, u16) {
    let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains(needle)).expect(needle);
    (row as u16, line[..line.find(needle).unwrap()].chars().count() as u16)
}

/// A drag across a soft-wrapped paragraph, a hard-broken path and a wrapped code line copies each
/// as the line it came from, not with a newline at every screen row. Ported from Codex
/// codex-rs/tui/src/transcript_view/text_tests.rs:18-31 and Kimi
/// packages/pi-tui/test/tui-dom-selection.test.ts:245.
#[tokio::test]
async fn fullscreen_drag_copies_wrapped_rows_without_hard_newlines() {
    local(async {
        let sentence = "Startwrap alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima endwrap";
        let path = "/srv/data/very-long-directory-name/another-long-segment/file-endpath.txt";
        let code = format!("printf '%s'  {}  endcode", "--opt=val ".repeat(5));
        let reply = format!("{sentence}\n\n{path}\n\n```sh\n{code}\n```\n");
        let mut t = Term::fullscreen(json!([{ "text": reply }]), 41, 30).await;
        t.submit("wrap").await;
        t.idle().await;
        t.until("the reply", |s| s.contains("endwrap") && s.contains("endcode")).await;
        let screen = t.screen();
        for (first, last, want) in
            [("Startwrap", "endwrap", sentence), ("/srv", "endpath.txt", path), ("printf", "endcode", code.as_str())]
        {
            let (r0, c0) = find_on_screen(&screen, first);
            let (r1, c1) = find_on_screen(&screen, last);
            assert!(r1 > r0, "{first} must wrap:\n{screen}");
            t.vt.mouse(MouseEventKind::Down(MouseButton::Left), c0, r0);
            t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), c1 + last.len() as u16 - 1, r1);
            t.step().await;
            assert_eq!(t.vt.selection_text().as_deref(), Some(want), "screen:\n{screen}");
            t.vt.mouse(MouseEventKind::Up(MouseButton::Left), c1 + last.len() as u16 - 1, r1);
            t.step().await;
        }
    })
    .await;
}

/// The screen row of the composer's top border (the first dock row below the transcript).
fn composer_top_row(screen: &str) -> u16 {
    screen.lines().enumerate().filter(|(_, l)| l.contains('╭') && l.contains('╮')).map(|(i, _)| i).last().unwrap()
        as u16
}

/// A drag held past the transcript's last row scrolls it and keeps extending the selection, so
/// more than one screen can be copied; dragging along an edge row without leaving it does not
/// scroll. Ported from Codex codex-rs/tui/src/transcript_view_tests.rs:940
/// (`selecting_within_an_edge_row_does_not_start_selection_autoscroll`) and dim
/// crates/dim-cli/src/ui/render/fullscreen.rs:1038-1042 (an edge drag scrolls one row).
#[tokio::test]
async fn fullscreen_drag_past_the_viewport_edge_scrolls_and_selects_beyond_one_screen() {
    local(async {
        let mut t = Term::fullscreen(json!([{ "text": long_reply("sel", 60) }]), 80, 16).await;
        t.submit("long").await;
        t.idle().await;
        t.until("tail visible", |s| s.contains("sel-line-60")).await;
        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.until("top visible", |s| s.contains("sel-line-05")).await;
        let screen = t.screen();
        assert!(!screen.contains("sel-line-25"), "{screen}");
        let dock = composer_top_row(&screen);

        // along the viewport's last row only: no scroll
        let edge = screen.lines().enumerate().filter(|(_, l)| l.contains("sel-line-")).last().unwrap().0 as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 2, edge);
        for col in 3..12 {
            t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col, edge);
        }
        t.step().await;
        assert!(t.screen().contains("sel-line-01"), "an edge-row drag must not scroll:\n{}", t.screen());
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 12, edge);
        t.step().await;

        let (r5, c5) = find_on_screen(&screen, "sel-line-05");
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), c5, r5);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 10, r5 + 1);
        for _ in 0..25 {
            t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 20, dock);
            t.step().await;
        }
        let copied = t.vt.selection_text().expect("a held selection");
        assert!(copied.starts_with("sel-line-05"), "{copied}");
        for i in 6..=25 {
            assert!(copied.contains(&format!("sel-line-{i:02}\n")), "line {i} missing:\n{copied}");
        }
        assert!(t.screen().contains("sel-line-30"), "the drag scrolled the transcript:\n{}", t.screen());
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 20, dock);
        t.step().await;
        assert!(!t.vt.selecting(), "release copies and ends the selection");
    })
    .await;
}

/// The wheel during a held drag scrolls the transcript and keeps the selection; the next drag
/// extends it to the row then under the pointer. Ported from Kimi
/// packages/pi-tui/test/tui-dom-selection.test.ts:1394 and Codex
/// codex-rs/tui/src/transcript_view_tests.rs:1028 (the wheel pauses autoscroll until the next drag).
#[tokio::test]
async fn fullscreen_wheel_during_a_held_drag_keeps_the_selection() {
    local(async {
        let mut t = Term::fullscreen(json!([{ "text": long_reply("whl", 60) }]), 80, 16).await;
        t.submit("long").await;
        t.idle().await;
        t.until("tail visible", |s| s.contains("whl-line-60")).await;
        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.until("top visible", |s| s.contains("whl-line-03")).await;
        let screen = t.screen();
        let (r3, c3) = find_on_screen(&screen, "whl-line-03");
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), c3, r3);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 20, r3 + 2);
        t.step().await;
        let before = t.vt.selection_text().expect("a held selection");
        t.vt.mouse(MouseEventKind::ScrollDown, 20, r3 + 2);
        t.step().await;
        assert!(t.vt.selecting(), "the wheel must not cancel a held drag");
        assert_eq!(t.vt.selection_text().as_deref(), Some(before.as_str()), "the head waits for the next drag");
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 20, r3 + 2);
        t.step().await;
        let after = t.vt.selection_text().expect("a held selection");
        assert!(after.starts_with("whl-line-03") && after.contains("whl-line-07"), "{after}");
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), 20, r3 + 2);
        t.step().await;
    })
    .await;
}
