//! Fullscreen scrollbar in the reserved last column: dragging the thumb moves the view without
//! selecting, pressing the track centres the thumb, content wraps at `w - 1`, and selection copy
//! excludes the scrollbar column.

use mare_tui::tty::{MouseButton, MouseEventKind};

use super::*;

const BAR_COL: u16 = 59;

fn rows_fixture(n: usize) -> String {
    format!(
        r#"
        local U = mare.ui
        local nodes = {{}}
        for i = 0, {n} - 1 do nodes[i + 1] = U.Line(("row-%02d"):format(i)) end
        U.finish(U.push("info", {{ node = U.Lines(nodes) }}))
    "#
    )
}

async fn fullscreen_with(lua: &str) -> Term {
    let mut t = Term::fullscreen(json!([]), 60, 16).await;
    t.vt.dismiss_notices();
    exec(&t.vt.host, lua).await;
    t.step().await;
    t
}

fn thumb_rows(t: &Term) -> Vec<u16> {
    let s = t.parser.screen();
    (0..16).filter(|&r| s.cell(r, BAR_COL).is_some_and(|c| c.contents() == "┃")).collect()
}

fn viewport_h(t: &Term) -> u16 {
    t.screen().lines().enumerate().find(|(_, l)| l.contains('╭') && l.contains('╮')).map(|(i, _)| i as u16).unwrap()
}

/// Ported from dim `crates/dim-cli/src/ui/render/fullscreen.rs:4006`
/// (`dragging_the_scrollbar_thumb_moves_the_view_with_the_pointer`).
#[tokio::test]
async fn dragging_the_scrollbar_thumb_moves_the_view_with_the_pointer() {
    local(async {
        let mut t = fullscreen_with(&rows_fixture(40)).await;
        let vh = viewport_h(&t);
        let thumbs = thumb_rows(&t);
        assert!(!thumbs.is_empty(), "thumb drawn in last column:\n{}", t.screen());
        let grab = *thumbs.last().unwrap();
        let before = t.screen();

        // Grabbing the thumb does not move the view and never starts a text selection.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), BAR_COL, grab);
        t.step().await;
        assert!(!t.vt.selecting(), "grabbing the thumb must not start a selection");
        assert_eq!(t.screen(), before, "grabbing does not move the view");

        // Dragging to row 0 moves to the top.
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), BAR_COL, 0);
        t.step().await;
        assert!(t.screen().contains("row-00"), "drag to top:\n{}", t.screen());
        assert!(!t.vt.selecting());

        // Dragging horizontally away from the scrollbar column still drags vertically.
        let mid = vh / 2;
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), 10, mid);
        t.step().await;
        let mid_screen = t.screen();
        assert!(!mid_screen.contains("row-00") && !mid_screen.contains("row-39"), "mid drag:\n{mid_screen}");
        assert!(!t.vt.selecting());

        // Dragging to the bottom row returns to following the bottom; release ends the drag.
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), BAR_COL, vh - 1);
        t.step().await;
        assert!(!t.vt.fullscreen_scrolled_up(), "drag to bottom follows again");
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), BAR_COL, vh - 1);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), BAR_COL, 0);
        t.step().await;
        assert!(!t.vt.fullscreen_scrolled_up(), "release ends the drag:\n{}", t.screen());
    })
    .await;
}

/// Ported from dim `crates/dim-cli/src/ui/render/fullscreen.rs:4041`
/// (`a_track_press_centres_the_thumb_and_a_lost_release_ends_the_drag`).
#[tokio::test]
async fn a_track_press_centres_the_thumb_and_a_lost_release_ends_the_drag() {
    local(async {
        let mut t = fullscreen_with(&rows_fixture(120)).await;
        let vh = viewport_h(&t);
        assert!(t.screen().contains("row-119"));

        // Pressing every track row moves the thumb so it covers the pressed row.
        for row in 0..vh {
            t.vt.mouse(MouseEventKind::Down(MouseButton::Left), BAR_COL, row);
            t.step().await;
            let thumbs = thumb_rows(&t);
            assert!(thumbs.contains(&row), "track press at row {row} drew thumb at {thumbs:?}:\n{}", t.screen());
            t.vt.mouse(MouseEventKind::Up(MouseButton::Left), BAR_COL, row);
        }

        // Pressing track row 0 jumps to the top.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), BAR_COL, 0);
        t.step().await;
        assert!(t.screen().contains("row-00"), "first track row is the top:\n{}", t.screen());
        assert!(thumb_rows(&t).contains(&0), "thumb moved to top:\n{}", t.screen());
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), BAR_COL, 0);

        // Press on the thumb, then send a Moved event (lost release): subsequent drag is ignored.
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), BAR_COL, 0);
        t.vt.mouse(MouseEventKind::Moved, 5, 1);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), BAR_COL, 5);
        t.step().await;
        assert!(t.screen().contains("row-00"), "lost release ends the drag:\n{}", t.screen());
    })
    .await;
}

/// Short content fits in the viewport, so no scrollbar thumb is drawn and pressing the last
/// column does nothing.
#[tokio::test]
async fn scrollbar_is_absent_when_content_fits() {
    local(async {
        let mut short = fullscreen_with(&rows_fixture(1)).await;
        assert!(thumb_rows(&short).is_empty(), "bar absent when content fits:\n{}", short.screen());
        short.vt.mouse(MouseEventKind::Down(MouseButton::Left), BAR_COL, 2);
        short.step().await;
        assert!(!short.vt.fullscreen_scrolled_up());
    })
    .await;
}

/// External lines and transcript content wrap at `w - 1`, wide CJK glyphs never sit in the
/// scrollbar column, selection copy excludes the scrollbar glyph, and the jump pill stays left of
/// the bar column.
#[tokio::test]
async fn scrollbar_reserves_last_column_for_wrap_copy_and_pill() {
    local(async {
        let mut t = fullscreen_with(&rows_fixture(30)).await;
        let ext = format!("{}WRAPTAIL", "x".repeat(59));
        let cjk = "你".repeat(30); // 60 cells: 30th glyph must wrap at content_w = 59
        t.vt.push_fullscreen_external_lines(&[&ext, &cjk]);
        t.step().await;

        let screen = t.screen();
        let ext_row = screen.lines().enumerate().find(|(_, l)| l.contains("xxxxxxxx")).unwrap().0 as u16;
        assert!(
            t.parser.screen().cell(ext_row, BAR_COL).is_some_and(|c| c.contents() != "W"),
            "external line must wrap before scrollbar column:\n{screen}"
        );
        assert!(screen.contains("WRAPTAIL"), "wrapped external tail visible:\n{screen}");

        let cjk_row = screen.lines().enumerate().find(|(_, l)| l.contains("你你你")).unwrap().0 as u16;
        assert!(
            t.parser.screen().cell(cjk_row, BAR_COL).is_some_and(|c| c.contents() != "你"),
            "wide CJK glyph must wrap before scrollbar column:\n{screen}"
        );

        // Selecting across to the bar column excludes the scrollbar glyph and never reverses it.
        let thumb_row = *thumb_rows(&t).last().expect("thumb drawn");
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), 0, thumb_row);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), BAR_COL, thumb_row);
        t.step().await;
        let copied = t.vt.selection_text().expect("selection text");
        assert!(!copied.contains('┃'), "selection copy must exclude scrollbar: {copied:?}");
        assert!(
            t.parser.screen().cell(thumb_row, BAR_COL).is_some_and(|c| !c.inverse()),
            "scrollbar cell must not be highlighted by selection"
        );
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), BAR_COL, thumb_row);
        t.step().await;

        // When scrolled up, the jump pill stays strictly to the left of the scrollbar column.
        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.step().await;
        let (pill_row, pill_col) = t.vt.fullscreen_jump_pill_pos().expect("pill visible");
        assert!(pill_col < BAR_COL);
        let pill_line = t.screen().lines().nth(pill_row as usize).unwrap_or_default().to_string();
        assert!(pill_line.contains("Back to bottom"), "{pill_line:?}");
        assert!(
            t.parser.screen().cell(pill_row, BAR_COL).is_some_and(|c| c.contents() != "↓" && !c.inverse()),
            "pill must not cover scrollbar column: {pill_line:?}"
        );
    })
    .await;
}
