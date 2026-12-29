//! Opening and closing single transcript blocks in fullscreen: a click on a block's header row
//! emits `ui/block-activate`, and the `ui` plugin answers with `ui.set_expanded`.

use mare_tui::tty::{MouseButton, MouseEventKind};

use super::fullscreen::find_on_screen;
use super::*;

/// Lua helpers: `block(name, opts)` pushes a tool block with a header and one preview row that
/// expands to `opts.rows` detail rows, and `ACTIVATED` counts the activation events.
const FIXTURE: &str = r#"
    IDS, ACTIVATED = {}, 0
    mare.on("ui/block-activate", function() ACTIVATED = ACTIVATED + 1 end)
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

async fn fullscreen_with(script: Value, lua: &str) -> Term {
    let mut t = Term::fullscreen(script, 80, 24).await;
    t.vt.dismiss_notices();
    exec(&t.vt.host, FIXTURE).await;
    exec(&t.vt.host, lua).await;
    t.step().await;
    t
}

fn press(t: &mut Term, (row, col): (u16, u16)) {
    t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row);
}

fn release(t: &mut Term, (row, col): (u16, u16)) {
    t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col, row);
}

fn click(t: &mut Term, needle: &str) {
    let at = find_on_screen(&t.screen(), needle);
    press(t, at);
    release(t, at);
}

/// Let a click that must do nothing reach any listener it could reach, then count the events.
async fn activations(t: &mut Term) -> usize {
    for _ in 0..5 {
        t.step().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    eval(&t.vt.host, "return ACTIVATED").await
}

/// A header click opens that block only, in place, and a second one closes it and leaves the
/// screen as it was, following the bottom. Rows below the header do nothing.
#[tokio::test]
async fn a_header_click_opens_only_that_block_in_place_and_closes_it_again() {
    local(async {
        let mut t =
            fullscreen_with(json!([]), r#"filler("top", 30) block("aa") block("bb", { rows = 12 }) block("cc")"#).await;
        let before = t.screen();
        let header = find_on_screen(&before, "bb-header");

        click(&mut t, "bb-header");
        t.until("bb open", |s| s.contains("bb-detail-01")).await;
        let open = t.screen();
        assert_eq!(find_on_screen(&open, "bb-header"), header, "the clicked row stays put:\n{open}");
        assert!(open.contains("aa-preview") && !open.contains("aa-detail"), "aa stays compact:\n{open}");
        assert!(t.vt.fullscreen_scrolled_up(), "the opened rows push the bottom out of view:\n{open}");

        click(&mut t, "bb-detail-02");
        assert_eq!(activations(&mut t).await, 2, "a body click is reported to plugins");
        assert!(t.screen().contains("bb-detail-02"), "but the ui plugin acts on the header only:\n{}", t.screen());

        click(&mut t, "bb-header");
        t.until("bb closed", |s| s.contains("bb-preview")).await;
        assert_eq!(t.screen(), before);
        assert!(!t.vt.fullscreen_scrolled_up(), "back where it was, the view follows again");
    })
    .await;
}

/// A drag (even one that comes back), a release on another row, and a press whose row moved away
/// are no clicks. Ported from dim crates/dim-cli/src/ui/render/fullscreen.rs:3335
/// `disclosure_release_elsewhere_and_dragging_never_click` and :3901
/// `a_click_lands_where_it_was_pressed_unless_the_row_moved_meanwhile`.
#[tokio::test]
async fn drags_releases_elsewhere_and_moved_rows_are_no_clicks() {
    local(async {
        let mut t = fullscreen_with(json!([]), r#"filler("top", 30) block("aa") block("bb")"#).await;
        let (row, col) = find_on_screen(&t.screen(), "bb-header");

        press(&mut t, (row, col));
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col, row - 1);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col, row);
        release(&mut t, (row, col));
        press(&mut t, (row, col));
        release(&mut t, (row + 1, col));
        press(&mut t, (row, col));
        release(&mut t, (row, col + 3));
        assert_eq!(activations(&mut t).await, 0, "no drag or release elsewhere is a click:\n{}", t.screen());

        // new output moves the header up while the button is down
        press(&mut t, (row, col));
        exec(&t.vt.host, r#"filler("new", 3)"#).await;
        t.step().await;
        release(&mut t, (row, col));
        assert_eq!(activations(&mut t).await, 0, "the pressed row moved away:\n{}", t.screen());
        let moved = find_on_screen(&t.screen(), "bb-header");
        assert!(moved.0 < row, "the output did move the header:\n{}", t.screen());

        // new text on a row that stayed is still the pressed row
        press(&mut t, moved);
        exec(&t.vt.host, r#"mare.ui.update(IDS.bb, { node = mare.ui.Lines({ "bb-header done", "bb-preview" }) })"#)
            .await;
        t.step().await;
        release(&mut t, moved);
        t.until("bb open", |s| s.contains("bb-detail-01")).await;
    })
    .await;
}

/// Each block keeps its own choice while it streams, when it finishes and when the transcript is
/// laid out again; Ctrl+O drops every choice. Ported from dim
/// crates/dim-cli/src/ui/tui/tests/part_3.rs:2767
/// `fullscreen_tools_keep_each_level_independent_across_live_settle_and_rebuild`, :2530
/// `fullscreen_live_thinking_collapses_by_mouse_and_keeps_choices_when_settled` and :2425
/// `switching_sessions_resets_expand_all_and_member_choices_but_keeps_other_sessions`.
#[tokio::test]
async fn block_choices_survive_streaming_settling_and_resize_until_ctrl_o() {
    local(async {
        let mut t = fullscreen_with(
            json!([]),
            r#"
            block("aa", { live = true })
            block("bb", { live = true })
            local text = {}
            for i = 1, 9 do text[i] = ("- thought-%02d"):format(i) end
            IDS.think = mare.ui.push("reasoning", { markdown = table.concat(text, "\n") .. "\n" })
            "#,
        )
        .await;
        t.until("the live thinking tail", |s| s.contains("thought-09") && !s.contains("thought-01")).await;
        click(&mut t, "◇");
        t.until("the whole thinking", |s| s.contains("thought-01")).await;
        click(&mut t, "aa-header");
        t.until("aa open", |s| s.contains("aa-detail-01")).await;

        exec(
            &t.vt.host,
            r#"
            local U = mare.ui
            U.append(IDS.think, "- thought-10\n")
            U.update(IDS.aa, { node = U.Lines({ "aa-header", "aa-preview" }), expanded = U.Lines({ "aa-header", "aa-result" }) })
            for _, id in pairs(IDS) do U.finish(id) end
            "#,
        )
        .await;
        t.until("the settled result", |s| s.contains("aa-result")).await;
        t.resize(70, 24).await;
        let s = t.screen();
        assert!(s.contains("thought-01") && s.contains("thought-10") && s.contains("aa-result"), "{s}");
        assert!(s.contains("bb-preview") && !s.contains("bb-detail"), "bb was never opened:\n{s}");

        click(&mut t, "◇");
        t.until("the thinking closed", |s| s.contains("Thought for") && !s.contains("thought-01")).await;

        // Ctrl+O opens the closed thinking too, and closes the opened tool with the rest
        t.key(KeyCode::Char('o'), Modifiers::CONTROL);
        t.until("everything open", |s| s.contains("thought-01") && s.contains("bb-detail-01")).await;
        t.key(KeyCode::Char('o'), Modifiers::CONTROL);
        t.until("everything compact", |s| {
            s.contains("aa-preview") && s.contains("bb-preview") && !s.contains("thought-01")
        })
        .await;

        // the flag clears the choices as well, even when the view itself stays compact
        click(&mut t, "bb-header");
        t.until("bb open", |s| s.contains("bb-detail-01")).await;
        exec(&t.vt.host, r#"mare.ui.flag("expand_all", false)"#).await;
        t.until("bb follows the view", |s| s.contains("bb-preview")).await;
    })
    .await;
}

/// A real tool block opens from its header, and the resumed session shows it compact again: a
/// choice belongs to the block on screen, not to the session. Ported from dim
/// crates/dim-cli/src/ui/tui/tests/part_3.rs:2425 (the session-switch half).
#[tokio::test]
async fn a_tool_call_opens_by_click_and_a_resumed_session_starts_compact() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "read it" }
        ]);
        let mut t = Term::fullscreen(script, 80, 24).await;
        t.vt.dismiss_notices();
        let body: String = (1..=30).map(|i| format!("note line {i}\n")).collect();
        std::fs::write(t._env.cwd.join("notes.txt"), body).unwrap();
        t.submit("read the notes").await;
        t.idle().await;
        t.until("the compact tool", |s| s.contains("read it") && s.contains("Read 1 file")).await;
        click(&mut t, "Read 1 file");
        t.until("the open tool", |s| s.contains("Read 30 lines")).await;

        global(&t.vt.host, "S", t.vt.host.service_table("session").unwrap());
        exec(&t.vt.host, "PATH = S:info().path S:create()").await;
        t.until("a new session", |s| !s.contains("Read 30 lines")).await;
        exec(&t.vt.host, "S:load({ path = PATH })").await;
        t.until("the resumed session", |s| s.contains("read it")).await;
        assert!(t.screen().contains("Read 1 file"), "{}", t.screen());
    })
    .await;
}

/// Clicks never reach the transcript under a dialog, so an approval stays a keyboard decision.
#[tokio::test]
async fn a_click_under_an_approval_does_nothing() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "new\n" } }] },
            { "text": "wrote a" }
        ]);
        let cfg = json!({
            "terminal": { "alternate_screen": "always" },
            "plugins": { "permissions": { "enabled": true, "preset": "read-only" } }
        });
        let mut t = Term::with(script, cfg, 80, 36).await;
        t.vt.dismiss_notices();
        exec(&t.vt.host, FIXTURE).await;
        exec(&t.vt.host, r#"block("aa")"#).await;
        t.submit("write a").await;
        t.until("the approval", |s| s.contains("1 of 5") && s.contains("aa-header")).await;
        click(&mut t, "aa-header");
        assert_eq!(activations(&mut t).await, 0);
        assert!(t.vt.has_modal() && t.screen().contains("aa-preview"), "{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.idle().await;
    })
    .await;
}

/// An opened block that is still running animates its expanded form.
#[tokio::test]
async fn an_opened_running_block_keeps_animating() {
    local(async {
        let mut t = fullscreen_with(
            json!([]),
            r#"
            local U = mare.ui
            U.push("tool", { node = U.Line("run-header"), expanded = U.Lines({ U.Line("run-open"), U.Spinner("busy") }) })
            "#,
        )
        .await;
        assert!(!t.vt.animating(), "the compact form is static:\n{}", t.screen());
        click(&mut t, "run-header");
        t.until("the open form", |s| s.contains("run-open")).await;
        assert!(t.vt.animating(), "the open form has a spinner:\n{}", t.screen());
    })
    .await;
}

/// The Ctrl+T transcript shows everything expanded, also a block closed on its own.
#[tokio::test]
async fn the_transcript_overlay_ignores_a_closed_block() {
    local(async {
        let mut t = fullscreen_with(json!([]), r#"block("aa") block("bb")"#).await;
        t.key(KeyCode::Char('o'), Modifiers::CONTROL);
        t.until("everything open", |s| s.contains("aa-detail-01") && s.contains("bb-detail-01")).await;
        click(&mut t, "bb-header");
        t.until("bb closed", |s| s.contains("bb-preview") && s.contains("aa-detail-01")).await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("the overlay", |s| s.contains("Transcript")).await;
        assert!(t.screen().contains("bb-detail-01"), "{}", t.screen());
    })
    .await;
}

/// Closing a block near the end fills the viewport again without making a parked view follow new
/// output. Ported from Codex codex-rs/tui/src/transcript_view_tests.rs:1695
/// `collapsing_tool_group_refills_viewport`.
#[tokio::test]
async fn closing_a_block_refills_the_viewport_without_following() {
    local(async {
        let mut t = fullscreen_with(json!([]), r#"filler("top", 30) block("aa", { rows = 14 })"#).await;
        let initial = t.screen();
        click(&mut t, "aa-header");
        t.until("aa open", |s| s.contains("aa-detail-01")).await;
        t.vt.mouse(MouseEventKind::ScrollDown, 10, 4);
        t.step().await;
        assert!(t.vt.fullscreen_scrolled_up(), "still above the last detail row:\n{}", t.screen());

        click(&mut t, "aa-header");
        t.until("aa closed", |s| s.contains("aa-preview")).await;
        assert_eq!(t.screen(), initial, "the rows above fill the viewport, with nothing to jump to");

        exec(&t.vt.host, r#"filler("new", 3)"#).await;
        t.until("the new output pill", |s| s.contains("New output")).await;
        assert!(!t.screen().contains("new-01"), "the view was parked and stays there:\n{}", t.screen());
    })
    .await;
}

/// `ui.set_expanded` from a plugin: a change below the viewport counts as new output, and
/// `nil` follows Ctrl+O again.
#[tokio::test]
async fn set_expanded_marks_unseen_output_and_nil_follows_the_view() {
    local(async {
        let mut t = fullscreen_with(json!([]), r#"filler("top", 30) block("aa") filler("end", 2)"#).await;
        t.key(KeyCode::Char('<'), Modifiers::ALT);
        t.until("the top, nothing new", |s| s.contains("top-01") && s.contains("Back to bottom")).await;
        exec(&t.vt.host, "mare.ui.set_expanded(IDS.aa, true)").await;
        t.until("the new output pill", |s| s.contains("New output")).await;
        t.key(KeyCode::End, Modifiers::CONTROL);
        t.until("aa open", |s| s.contains("aa-detail-01")).await;
        exec(&t.vt.host, "mare.ui.set_expanded(IDS.aa, nil)").await;
        t.until("aa compact", |s| s.contains("aa-preview")).await;
    })
    .await;
}

/// Inline, a finished block is in the scrollback, so a single block has no choice of its own.
#[tokio::test]
async fn set_expanded_does_nothing_inline() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(&t.vt.host, FIXTURE).await;
        exec(&t.vt.host, r#"block("aa", { live = true }) mare.ui.set_expanded(IDS.aa, true)"#).await;
        t.until("the inline block", |s| s.contains("aa-header")).await;
        assert!(t.screen().contains("aa-preview"), "{}", t.screen());
    })
    .await;
}
