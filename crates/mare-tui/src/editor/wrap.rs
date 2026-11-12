//! Layout: wrapping logical rows into visual rows (cached per row) and the cursor's place in them.

use super::*;

/// Cached wrap of one logical row: its text and width when computed, and the segments.
#[derive(Default)]
pub(super) struct WrapRow {
    text: String,
    width: usize,
    segs: Vec<Range<usize>>,
    /// Width of the last segment, to decide the cursor-at-end extra row without re-measuring.
    last_w: usize,
}

impl Editor {
    /// Wrap one line at content width `w`: segments and the last segment's width.
    fn wrap_line(line: &str, w: usize) -> (Vec<Range<usize>>, usize) {
        let w = w.max(1);
        let mut segs = Vec::new();
        let mut start = 0;
        let mut cur_w = 0;
        for (i, g) in line.grapheme_indices(true) {
            let gw = grapheme_width(g);
            if cur_w + gw > w && i > start {
                segs.push(start..i);
                start = i;
                cur_w = 0;
            }
            cur_w += gw;
        }
        segs.push(start..line.len());
        (segs, cur_w)
    }

    /// All visual rows: (logical row, byte range). Each line's wrap is cached by its text and
    /// width (Codex `textarea.rs` wrap cache), so a keystroke re-measures only the edited line.
    pub(super) fn visual_rows(&self, w: usize) -> Vec<(usize, Range<usize>)> {
        let mut cache = self.wrap.borrow_mut();
        cache.resize_with(self.lines.len(), WrapRow::default);
        let mut out = Vec::new();
        for (r, line) in self.lines.iter().enumerate() {
            let c = &mut cache[r];
            if c.width != w || c.text != **line || c.segs.is_empty() {
                let (segs, last_w) = Self::wrap_line(line, w);
                c.text.clone_from(line);
                c.width = w;
                c.segs = segs;
                c.last_w = last_w;
            }
            out.extend(c.segs.iter().map(|s| (r, s.clone())));
            // Cursor at the end of a full last segment wraps onto a fresh visual row.
            if r == self.row && self.col == line.len() && c.last_w >= w.max(1) && !line.is_empty() {
                out.push((r, line.len()..line.len()));
            }
        }
        out
    }

    pub(super) fn cursor_visual(&self, rows: &[(usize, Range<usize>)]) -> (usize, usize) {
        let mut idx = 0;
        for (i, (r, s)) in rows.iter().enumerate() {
            if *r == self.row && s.start <= self.col {
                idx = i;
            }
        }
        let (r, s) = &rows[idx];
        let x = str_width(&self.lines[*r][s.start..self.col.max(s.start)]);
        (idx, x)
    }

    pub(super) fn content_width(&self, total: usize, prompt_w: usize) -> usize {
        total.saturating_sub(4 + prompt_w).max(1)
    }
}
