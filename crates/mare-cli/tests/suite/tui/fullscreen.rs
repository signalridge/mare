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

        // Opening and closing Ctrl+T transcript overlay must stay in alt-screen and restore composer.
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("transcript overlay opens", |s| s.contains("Transcript")).await;
        assert!(t.parser.screen().alternate_screen());

        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("fullscreen composer restored after Ctrl+T close", |s| {
            composer_bottom_row(s).is_some() && s.contains("beta-line-32")
        })
        .await;
        assert!(t.parser.screen().alternate_screen(), "closing Ctrl+T in fullscreen must keep alt-screen active");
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
        t.until("clear empties old transcript", |s| !s.contains("delta-line-01")).await;
        assert!(!t.vt.fullscreen_scrolled_up(), "/clear should reset scroll to follow-bottom");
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
