//! The per-row differ both alternate-screen views (fullscreen, the transcript overlay) write with.

use mare_tui::image::{kitty_delete, kitty_ids};

/// Clear the whole alternate screen (after an SGR reset, so no background paints it).
const CLEAR: &str = "\x1b[H\x1b[0m\x1b[2J";

/// The bytes that turn the alternate screen from `prev` (rows written at `prev_width`) into
/// `next` at `width`, and whether that is a full redraw (row count or width changed: the screen
/// is cleared first). Changed rows are rewritten. A Kitty image placed by a previous row and by no
/// row of `next` (scrolled out, clipped, gone) is deleted by id, since erasing its row leaves the
/// placement; one still placed by `next` replaces its own placement where it is redrawn.
pub(super) fn diff(prev: &[String], prev_width: usize, next: &[String], width: usize) -> (String, bool) {
    let full = prev.len() != next.len() || prev_width != width;
    let mut s = String::new();
    if full {
        s.push_str(CLEAR);
    }
    let mut gone: Vec<u32> = prev.iter().flat_map(|r| kitty_ids(r)).collect();
    if !gone.is_empty() {
        let keep: Vec<u32> = next.iter().flat_map(|r| kitty_ids(r)).collect();
        gone.retain(|id| !keep.contains(id));
        gone.sort_unstable();
        gone.dedup();
        for id in gone {
            s.push_str(&kitty_delete(id));
        }
    }
    for (i, row) in next.iter().enumerate() {
        if !full && prev.get(i) == Some(row) {
            continue;
        }
        // erase after an SGR reset, so no leftover background paints the cleared cells
        let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{};1H\x1b[0m\x1b[2K", i + 1));
        s.push_str(row);
    }
    (s, full)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(id: u32) -> String {
        format!("\x1b_Ga=T,f=100,i={id},q=2;AAAA\x1b\\")
    }

    #[test]
    fn an_image_that_scrolls_out_or_disappears_is_deleted_by_id() {
        let prev = vec![format!("text{}", img(7)), "b".into(), format!("c{}", img(9))];
        // 7 scrolled off the top, 9 moved up a row and is redrawn there
        let next = vec!["b".into(), format!("c{}", img(9)), "d".into()];
        let (out, full) = diff(&prev, 80, &next, 80);
        assert!(!full);
        assert!(out.contains(&kitty_delete(7)), "{out:?}");
        assert!(!out.contains(&kitty_delete(9)), "a redrawn image replaces its own placement");
        let (out, _) = diff(&next, 80, &["b".into(), "x".into(), "d".into()], 80);
        assert!(out.contains(&kitty_delete(9)), "an image whose row is overwritten is deleted");
        let (out, _) = diff(&next, 80, &next, 80);
        assert!(out.is_empty(), "nothing changed, nothing written");
    }

    #[test]
    fn a_full_redraw_clears_the_screen_first() {
        let next = vec!["a".to_string(), "b".into()];
        let (out, full) = diff(&[], 0, &next, 80);
        assert!(full);
        assert!(out.starts_with("\x1b[H\x1b[0m\x1b[2J\x1b[1;1H\x1b[0m\x1b[2Ka"), "{out:?}");
        let (out, full) = diff(&next, 80, &next, 100);
        assert!(full && out.starts_with(CLEAR), "a width change redraws everything");
    }
}
