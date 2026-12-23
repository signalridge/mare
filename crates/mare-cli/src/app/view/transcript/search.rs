//! Transcript search: re-deriving matches as the lines change, and stepping between them.

use super::TranscriptLines;
use crate::app::*;

impl App {
    pub(super) fn refresh_transcript_search(&mut self, lines: &TranscriptLines) {
        let width = self.width;
        let tgen = mare_shared::style::theme_gen();
        let len = lines.len();
        if let Some(se) = self.transcript.search.as_mut()
            && !se.typing
            && (se.dirty || se.width != width || se.theme_gen != tgen || se.lines_len != len)
        {
            let matches = lines.find(&se.query);
            let reflowed = se.width != width || se.theme_gen != tgen;
            se.active = remap_active(&se.matches, se.active, &matches, reflowed);
            se.matches = matches;
            se.dirty = false;
            se.width = width;
            se.theme_gen = tgen;
            se.lines_len = len;
        }
    }
}

/// Where a search with no active match starts: the line a selected match is scrolled to (a third
/// down the page from the clamped viewport `top`).
pub(super) fn search_anchor(top: usize, page: usize) -> usize {
    top + page / 3
}

/// The match index `n` / `N` / Enter lands on: the neighbour of the `active` match (wrapping), or
/// with none active the first match at/after `anchor` (forward) or the last one before it. The first
/// press sets `active`, so a clamped viewport cannot stall the stepping.
pub(super) fn step_active(matches: &[usize], active: Option<usize>, anchor: usize, back: bool) -> Option<usize> {
    let len = matches.len();
    match active.filter(|&i| i < len) {
        Some(i) if back => Some((i + len - 1) % len),
        Some(i) => Some((i + 1) % len),
        None => mare_tui::search::step(matches, anchor, back).map(|m| matches.partition_point(|&x| x < m)),
    }
}

/// The active match in re-derived `new` matches: it follows its line while lines are only appended;
/// a reflow (width or theme change) renumbers every line, so the old line means nothing and the
/// search restarts from the viewport.
fn remap_active(old: &[usize], active: Option<usize>, new: &[usize], reflowed: bool) -> Option<usize> {
    if reflowed {
        return None;
    }
    let line = active.and_then(|i| old.get(i).copied())?;
    Some(new.partition_point(|&m| m < line)).filter(|&i| i < new.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presses `n` (or `N`) `times` like `view_action` does, returning the lines landed on.
    fn press(matches: &[usize], total: usize, page: usize, back: bool, times: usize) -> Vec<usize> {
        let max_top = total.saturating_sub(page);
        let (mut active, mut top, mut seen) = (None, 0, vec![]);
        for _ in 0..times {
            active = step_active(matches, active, top, back);
            let m = matches[active.unwrap()];
            top = m.saturating_sub(page / 3).min(max_top);
            seen.push(m);
        }
        seen
    }

    #[test]
    fn search_steps_past_matches_in_the_clamped_top_third() {
        assert_eq!(press(&[2, 5], 100, 30, false, 3), [2, 5, 2]);
        assert_eq!(press(&[2, 5], 100, 30, true, 3), [5, 2, 5]);
    }

    #[test]
    fn search_steps_past_matches_in_the_clamped_bottom_third() {
        assert_eq!(press(&[90, 95], 100, 30, false, 3), [90, 95, 90]);
        assert_eq!(press(&[10, 90, 95], 100, 30, true, 4), [95, 90, 10, 95]);
    }

    #[test]
    fn search_wraps_both_ways_and_starts_at_the_viewport() {
        let m = [3, 40, 80];
        assert_eq!(step_active(&m, Some(2), 0, false), Some(0), "n wraps past the last match");
        assert_eq!(step_active(&m, Some(0), 99, true), Some(2), "N wraps before the first match");
        assert_eq!(step_active(&m, None, 40, false), Some(1), "none active: first match at/after the anchor");
        assert_eq!(step_active(&m, None, 90, false), Some(0), "Enter past the last match wraps");
        assert_eq!(step_active(&m, None, 40, true), Some(0), "N with none active: last before the anchor");
        assert_eq!(step_active(&[], None, 0, false), None);
    }

    #[test]
    fn reflow_resets_the_active_match_and_none_steps_from_the_status_anchor() {
        // appended lines: the active match follows its line
        assert_eq!(remap_active(&[10, 50], Some(1), &[10, 50, 70], false), Some(1));
        // a reflow renumbers lines (50 -> 80 at a narrower width): restart instead of guessing
        assert_eq!(remap_active(&[10, 50], Some(1), &[15, 80, 110], true), None);
        // with none active, the status line's "i of N" is where `n` lands: from the anchor a third
        // down the page, not from `top`
        let (m, top, page) = ([5, 12, 40], 0, 30);
        assert_eq!(step_active(&m, None, search_anchor(top, page), false), Some(1));
    }
}
