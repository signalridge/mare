//! Main-screen renderer. Finished content goes into the terminal's native
//! scrollback exactly once; the live area at the bottom is diff-redrawn.
//!
//! - **Scrollback insertion**: once the live area's absolute
//!   position is known, committed lines are written into a scroll region (DECSTBM) above the live
//!   area, so the top rows scroll into history and the live area is not repainted. Without a
//!   known position (before the cursor-position reply, after a resize), inside Zellij (which
//!   doesn't reflow scroll regions) or when the live area fills the screen,
//!   the commit is written at the live area's top and the live area is repainted below it.
//! - **Active-area diff** (OpenTUI `renderer.zig`): rows are compared whole, then cell by cell;
//!   unchanged rows are skipped, a changed row rewrites only its changed run (adjacent same-style
//!   cells merged into one SGR run); no change at all writes zero bytes — not even the
//!   synchronized-output brackets.
//! - Every erase (`ESC [ J`, `ESC [ K`) follows an explicit SGR reset, so a leftover background
//!   can't paint the cleared cells.
//! - Frames are built as bytes by [`Renderer::frame`] (pure: tests read them) and sent to the
//!   single write exit ([`crate::out`]).

use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;

use super::style::{ColorMode, Line, Span, Style, grapheme_width, line_to_ansi};

/// What the renderer may use from the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderCaps {
    /// synchronized output (CSI ? 2026)
    pub sync: bool,
    /// DECSTBM scroll regions can be used for scrollback insertion (false inside Zellij)
    pub scroll_region: bool,
}

impl Default for RenderCaps {
    fn default() -> Self {
        Self { sync: true, scroll_region: !mare_shared::ansi::has_zellij_session(|k| std::env::var(k).ok()) }
    }
}

/// One grapheme's bytes, stored inline (no allocation) unless it's unusually long (a long ZWJ
/// emoji sequence): a frame builds one per cell, so a `String` each was the renderer's main
/// allocation cost.
#[derive(Clone)]
enum Grapheme {
    Inline { len: u8, buf: [u8; 22] },
    Heap(Box<str>),
}

impl Grapheme {
    fn new(s: &str) -> Self {
        let mut g = Self::Inline { len: 0, buf: [0; 22] };
        g.push_str(s);
        g
    }

    fn as_str(&self) -> &str {
        match self {
            // only whole UTF-8 strings are copied in
            Self::Inline { len, buf } => std::str::from_utf8(&buf[..*len as usize]).unwrap_or(""),
            Self::Heap(s) => s,
        }
    }

    fn push_str(&mut self, s: &str) {
        match self {
            Self::Inline { len, buf } if *len as usize + s.len() <= buf.len() => {
                buf[*len as usize..*len as usize + s.len()].copy_from_slice(s.as_bytes());
                *len += s.len() as u8;
            }
            _ => {
                let mut owned = self.as_str().to_string();
                owned.push_str(s);
                *self = Self::Heap(owned.into_boxed_str());
            }
        }
    }
}

impl PartialEq for Grapheme {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for Grapheme {}

impl std::fmt::Debug for Grapheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    text: Grapheme,
    width: usize,
    style: Style,
    /// a row's raw suffix ([`Line::raw`]: a core image sequence), carried by a zero-width last
    /// cell so a changed image rewrites it and an unchanged one is left alone
    raw: Option<std::sync::Arc<str>>,
}

/// One row as cells (graphemes with their width and style), fill background expanded.
fn cells_of(line: &Line, width: usize) -> Vec<Cell> {
    let mut out: Vec<Cell> = vec![];
    let mut used = 0;
    'spans: for span in &line.spans {
        for g in span.text.graphemes(true) {
            if g.chars().any(|c| c.is_control()) {
                continue; // dropped by line_to_ansi's final check too
            }
            let w = grapheme_width(g);
            if w == 0 {
                if let Some(last) = out.last_mut() {
                    last.text.push_str(g);
                }
                continue;
            }
            if used + w > width {
                break 'spans;
            }
            used += w;
            out.push(Cell { text: Grapheme::new(g), width: w, style: span.style, raw: None });
        }
    }
    if let Some(bg) = line.fill_bg {
        let mut st = Style::new();
        st.bg = Some(bg);
        while used < width {
            out.push(Cell { text: Grapheme::new(" "), width: 1, style: st, raw: None });
            used += 1;
        }
    }
    if let Some(raw) = &line.raw {
        out.push(Cell { text: Grapheme::new(""), width: 0, style: Style::new(), raw: Some(raw.clone()) });
    }
    out
}

fn cells_width(cells: &[Cell]) -> usize {
    cells.iter().map(|c| c.width).sum()
}

/// Physical terminal rows occupied when auto-wrapping glyphs of the given column widths at
/// `width` columns. When a double-width character does not fit in the remaining 1 column at
/// the end of a row, terminals wrap it onto the next row early, leaving that column blank.
fn wrapped_rows_from_widths(widths: impl IntoIterator<Item = usize>, width: usize) -> usize {
    let w = width.max(1);
    let mut rows = 1usize;
    let mut col = 0usize;
    for gw in widths {
        if gw == 0 {
            continue;
        }
        if col > 0 && col + gw > w {
            rows += 1;
            col = 0;
        }
        col += gw.min(w);
    }
    rows
}

fn wrapped_cell_rows(cells: &[Cell], width: usize) -> usize {
    wrapped_rows_from_widths(cells.iter().map(|c| c.width), width)
}

fn wrapped_line_rows(line: &Line, width: usize) -> usize {
    wrapped_rows_from_widths(
        line.spans
            .iter()
            .flat_map(|span| span.text.graphemes(true))
            .filter(|g| !g.chars().any(|c| c.is_control()))
            .map(grapheme_width),
        width,
    )
}

/// SGR + text for a run of cells; adjacent same-style cells become one span (one SGR run).
fn cells_ansi(cells: &[Cell], mode: ColorMode) -> String {
    let mut line = Line::empty();
    let mut raws = String::new();
    for c in cells {
        if let Some(r) = &c.raw {
            raws.push_str(r);
        } else {
            match line.spans.last_mut() {
                Some(last) if last.style == c.style => last.text.push_str(c.text.as_str()),
                _ => line.push(Span::styled(c.text.as_str().to_string(), c.style)),
            }
        }
    }
    let w = cells_width(cells);
    let mut s = line_to_ansi(&line, w.max(1), mode);
    s.push_str("\x1b[0m");
    s.push_str(&raws);
    s
}

/// Before `rows` committed rows are inserted above a live area at screen rows `top..top+len`
/// (1-based) of a `height`-row screen: when the screen below it is still empty, move the live
/// area down into that room, at most `rows` (insert lines at its top: only empty rows fall off
/// the bottom). Returns how far it moved. Without this, a commit made while the screen isn't
/// full — a prompt that reaches the transcript after a resize replay, a card holding the live
/// area tall — scrolls history into the scrollback and leaves blank rows at the bottom, which no
/// later frame fills (inserts lines to scroll the viewport down to make room; IL is one CSI
/// the write exit's final check already passes, where a bare `ESC M` is dropped).
fn room_below(s: &mut String, top: usize, len: usize, height: usize, rows: usize) -> usize {
    let shift = rows.min(height.saturating_sub(top - 1 + len));
    if shift > 0 {
        let _ = write!(s, "\x1b[{top};1H\x1b[{shift}L");
    }
    shift
}

#[derive(Default)]
enum StagedOp {
    #[default]
    None,
    ResizeErase,
    Erase,
    Replay {
        rows: Vec<Line>,
        clear_scrollback: bool,
        width: usize,
        /// Present for visible-tail replays whose row count depends on viewport height.
        height: Option<usize>,
        trigger: crate::reflow::RebuildTrigger,
    },
}

/// Terminal renderer: diffed live area with scrollback commit and synchronized output.
pub struct Renderer {
    prev: Vec<Vec<Cell>>,
    prev_lines: Vec<Line>,
    prev_cell_width: usize,
    prev_theme_gen: u64,
    prev_color: ColorMode,
    prev_has_raw: bool,
    /// row (within the live area) where the terminal cursor currently sits
    cursor_row: usize,
    /// where the visible cursor is parked (None: hidden)
    cursor: Option<(usize, usize)>,
    cursor_visible: bool,
    /// absolute screen row (1-based) of the live area's top, when known
    top: Option<usize>,
    /// transient blank rows above a bottom-anchored live area after shrinking on a full screen
    gap: usize,
    /// visible committed-history rows currently occupying the viewport above the live area
    /// (retained across `resize_bytes` while `top` is cleared awaiting a fresh CPR anchor)
    visible_history_rows: Option<usize>,
    /// incremented whenever a frame or reset may shift the live area's absolute screen row
    position_epoch: u64,
    /// width at which `prev` and `cursor_row` were rendered
    rendered_width: usize,
    /// resize, replay, or erase operation staged to share the next synchronized frame update
    staged: StagedOp,
    pub color: ColorMode,
    pub width: usize,
    pub height: usize,
    pub caps: RenderCaps,
}

impl Renderer {
    pub fn new(width: usize) -> Self {
        Self {
            prev: vec![],
            prev_lines: vec![],
            prev_cell_width: 0,
            prev_theme_gen: 0,
            prev_color: ColorMode::detect(),
            prev_has_raw: false,
            cursor_row: 0,
            cursor: None,
            cursor_visible: true,
            top: None,
            gap: 0,
            visible_history_rows: None,
            position_epoch: 0,
            rendered_width: width,
            staged: StagedOp::None,
            color: ColorMode::detect(),
            width,
            height: 24,
            caps: RenderCaps::default(),
        }
    }

    /// The cursor-position reply arrived (row is 1-based): the live area's top is
    /// `row - cursor_row` as of when the query was queued (no frame is drawn in between).
    pub fn anchor(&mut self, cursor_abs_row: usize) {
        self.top = cursor_abs_row.checked_sub(self.cursor_row).filter(|t| *t >= 1);
        self.gap = self.top.map_or(0, |t| self.gap.min(t.saturating_sub(1)));
        if let Some(top) = self.top {
            self.visible_history_rows = Some(top.saturating_sub(1 + self.gap));
        }
    }

    /// Absolute screen row (1-based) of the live area's top, when known.
    pub fn top(&self) -> Option<usize> {
        self.top
    }

    /// Committed history rows currently occupying the visible viewport above the live area,
    /// derived from the renderer's anchored or pre-resize live-area boundary.
    pub fn visible_history_rows(&self) -> usize {
        if let Some(top) = self.top {
            return top.saturating_sub(1 + self.gap);
        }
        if let Some(above) = self.visible_history_rows {
            return above.min(self.height);
        }
        self.height.saturating_sub(self.prev.len())
    }

    /// Row of the live area the cursor is on now (to correlate a cursor-position query).
    pub fn cursor_row(&self) -> usize {
        self.cursor_row
    }

    /// Monotonic counter bumped whenever a frame or reset may shift the live area's absolute row.
    pub fn position_epoch(&self) -> u64 {
        self.position_epoch
    }

    /// Whether committed lines will go through a scroll region (tests, `/profile`).
    pub fn scroll_insert_ready(&self) -> bool {
        self.caps.scroll_region && self.top.is_some()
    }

    fn wrap_sync(&self, inner: String) -> Vec<u8> {
        if !self.caps.sync || inner.is_empty() {
            return inner.into_bytes();
        }
        let mut s = String::with_capacity(inner.len() + 16);
        s.push_str("\x1b[?2026h");
        s.push_str(&inner);
        s.push_str("\x1b[?2026l");
        s.into_bytes()
    }

    /// Width or height changed: the previous live area may have re-wrapped; compute how many
    /// physical rows it occupies now so we can move back to its top and clear it.
    pub fn resize(&mut self, width: usize, height: usize) {
        crate::out::write(self.resize_bytes(width, height));
    }

    /// Stage width-change live-area reset to flush inside the next synchronized frame without
    /// discarding `prev`/`cursor_row` until the final target width is rendered. Returns the
    /// interrupted replay's [`crate::reflow::RebuildTrigger`] when a pending replay is invalidated
    /// (on width change, or on height change for height-dependent visible-tail replays).
    pub fn stage_resize(&mut self, width: usize, height: usize) -> Option<crate::reflow::RebuildTrigger> {
        let changed_w = width != self.width;
        self.apply_resize_geometry(width, height, changed_w);
        let new_h = self.height;
        match &self.staged {
            // Keep a pending full replay across height-only resizes at that replay's target width;
            // visible-tail replays (`height: Some`) must match both width and height.
            StagedOp::Replay { width: replay_width, height: replay_height, .. }
                if *replay_width == width && replay_height.is_none_or(|h| h == new_h) =>
            {
                None
            }
            StagedOp::Replay { .. } => {
                let StagedOp::Replay { trigger, .. } = std::mem::replace(&mut self.staged, StagedOp::ResizeErase)
                else {
                    unreachable!();
                };
                Some(trigger)
            }
            StagedOp::None | StagedOp::ResizeErase | StagedOp::Erase => {
                if changed_w || width != self.rendered_width {
                    self.staged = StagedOp::ResizeErase;
                }
                None
            }
        }
    }

    pub fn resize_bytes(&mut self, width: usize, height: usize) -> Vec<u8> {
        let changed_w = width != self.width;
        self.apply_resize_geometry(width, height, changed_w);
        if !changed_w {
            return vec![];
        }
        let inner = self.take_resize_erase(width);
        self.rendered_width = width;
        self.wrap_sync(inner)
    }

    fn apply_resize_geometry(&mut self, width: usize, height: usize, changed_w: bool) {
        let old_height = self.height;
        let old_above = self
            .top
            .map(|t| t.saturating_sub(1 + self.gap))
            .or(self.visible_history_rows)
            .unwrap_or_else(|| old_height.saturating_sub(self.prev.len()));
        let trailing_blank = self.prev_lines.iter().rev().take_while(|l| l.spans.is_empty() && l.raw.is_none()).count();
        let non_empty_live = self.prev.len().saturating_sub(trailing_blank);
        let blank_below = old_height.saturating_sub(old_above + self.gap + non_empty_live);
        let new_height = height.max(1);
        let shrink = old_height.saturating_sub(new_height);
        let scrolled = shrink.saturating_sub(blank_below);
        let adjusted_above = old_above.saturating_sub(scrolled).min(new_height);
        self.height = new_height;
        self.visible_history_rows = Some(adjusted_above);
        self.top = None;
        self.gap = 0;
        self.position_epoch = self.position_epoch.wrapping_add(1);
        if changed_w {
            self.width = width;
        }
    }

    fn erase_live_prefix(&self, width: usize) -> String {
        let cursor_rows = if width != self.rendered_width {
            let w = width.max(1);
            self.prev[..self.cursor_row.min(self.prev.len())].iter().map(|r| wrapped_cell_rows(r, w)).sum()
        } else {
            self.cursor_row
        } + self.gap;
        let mut s = String::new();
        if cursor_rows > 0 {
            let _ = write!(s, "\x1b[{cursor_rows}A");
        }
        s.push_str("\r\x1b[0m\x1b[J");
        s
    }

    fn take_resize_erase(&mut self, width: usize) -> String {
        let s = self.erase_live_prefix(width);
        self.reset_live_area();
        s
    }

    /// Resize reflow: clear the screen and the terminal's whole scrollback,
    /// then write `rows` (committed history re-rendered at the current width) from the top; the
    /// live area is redrawn below them by the next frame. The screen is cleared from its top
    /// down (`CSI H CSI J`, which unlike `CSI 2J` doesn't push the old screen into scrollback on
    /// VTE terminals), then the scrollback (`CSI 3J`).
    pub fn replay_bytes(&mut self, rows: &[Line]) -> Vec<u8> {
        let inner = self.replay_inner_with_scrollback(rows, true);
        self.wrap_sync(inner)
    }

    /// Replay `rows` on the visible viewport without clearing terminal scrollback (no `CSI 3J`).
    /// Callers pass at most a screenful so redrawing the visible tail preserves older terminal
    /// scrollback above the viewport.
    pub fn replay_visible_bytes(&mut self, rows: &[Line]) -> Vec<u8> {
        let inner = self.replay_inner_with_scrollback(rows, false);
        self.wrap_sync(inner)
    }

    /// If an un-flushed replay is currently staged, return the [`crate::reflow::RebuildTrigger`]
    /// that produced it.
    pub fn pending_replay_trigger(&self) -> Option<crate::reflow::RebuildTrigger> {
        match &self.staged {
            StagedOp::Replay { trigger, .. } => Some(*trigger),
            _ => None,
        }
    }

    fn stage_replay_inner(&mut self, rows: &[Line], clear_scrollback: bool, trigger: crate::reflow::RebuildTrigger) {
        self.staged = StagedOp::Replay {
            rows: rows.to_vec(),
            clear_scrollback,
            width: self.width,
            height: (!clear_scrollback).then_some(self.height),
            trigger,
        };
    }

    /// Stage full-scrollback replay rows to flush inside the next synchronized frame.
    #[cfg(test)]
    pub fn stage_replay(&mut self, rows: &[Line]) {
        self.stage_replay_inner(rows, true, crate::reflow::RebuildTrigger::Resize);
    }

    /// Stage visible-tail replay rows (no `CSI 3J`) to flush inside the next synchronized frame.
    #[cfg(test)]
    pub fn stage_replay_visible(&mut self, rows: &[Line]) {
        self.stage_replay_inner(rows, false, crate::reflow::RebuildTrigger::Resize);
    }

    /// Stage a replay (full or visible-tail) tagged with the [`crate::reflow::RebuildTrigger`]
    /// that scheduled it, so any pre-flush discard can requeue the exact trigger.
    pub fn stage_replay_with_trigger(
        &mut self,
        rows: &[Line],
        preserve_scrollback: bool,
        trigger: crate::reflow::RebuildTrigger,
    ) {
        self.stage_replay_inner(rows, !preserve_scrollback, trigger);
    }

    fn replay_inner_with_scrollback(&mut self, rows: &[Line], clear_scrollback: bool) -> String {
        let w = self.width.max(1);
        let mut s = String::new();
        s.push_str(if clear_scrollback { "\x1b[0m\x1b[H\x1b[J\x1b[3J" } else { "\x1b[0m\x1b[H\x1b[J" });
        for r in rows {
            s.push_str(&line_to_ansi(r, w, self.color));
            s.push_str("\x1b[0m\r\n");
        }
        self.reset_live_area();
        self.rendered_width = self.width;
        // rows that fit on screen leave the cursor at a known row; more scroll, and the position
        // is unknown again (the next commit uses the repaint-below fallback until re-anchored)
        self.top = (rows.len() < self.height).then_some(rows.len() + 1);
        self.visible_history_rows = Some(rows.len().min(self.height));
        self.position_epoch = self.position_epoch.wrapping_add(1);
        s
    }

    fn reset_live_area(&mut self) {
        self.prev.clear();
        self.prev_lines.clear();
        self.prev_has_raw = false;
        self.gap = 0;
        self.cursor_row = 0;
        self.cursor = None;
    }

    /// Forget the live area (after leaving the alternate screen, terminal handoff, or clearing the screen).
    /// Returns any discarded pending replay's [`crate::reflow::RebuildTrigger`].
    pub fn invalidate(&mut self) -> Option<crate::reflow::RebuildTrigger> {
        let dropped = match std::mem::take(&mut self.staged) {
            StagedOp::Replay { trigger, .. } => Some(trigger),
            _ => None,
        };
        self.reset_live_area();
        // Handoffs (`modes::leave`) restore `?25h`, so treat cursor visibility as shown until hidden again.
        self.cursor_visible = true;
        self.top = None;
        self.visible_history_rows = None;
        self.position_epoch = self.position_epoch.wrapping_add(1);
        dropped
    }

    /// Erase the live area entirely (used before exit / when handing the terminal to others).
    /// Returns any pending replay's [`crate::reflow::RebuildTrigger`] discarded by the erase.
    pub fn erase(&mut self) -> Option<crate::reflow::RebuildTrigger> {
        let (inner, dropped) = self.erase_inner();
        crate::out::write(inner.into_bytes());
        dropped
    }

    /// Stage live-area erase to flush inside the next synchronized frame.
    pub fn stage_erase(&mut self) {
        if matches!(self.staged, StagedOp::None) {
            self.staged = StagedOp::Erase;
        }
    }

    fn erase_inner(&mut self) -> (String, Option<crate::reflow::RebuildTrigger>) {
        let s = self.erase_live_prefix(self.width);
        let top = self.top.map(|t| t.saturating_sub(self.gap).max(1));
        let visible_history_rows = self.visible_history_rows;
        let dropped = self.invalidate();
        self.rendered_width = self.width;
        // the cursor is back at the live area's top (above any transient gap): its absolute row is unchanged
        self.top = top;
        self.visible_history_rows = visible_history_rows;
        (s, dropped)
    }

    /// Clear the screen and reset renderer state via the same replay path as resize (no `CSI 2J`).
    pub fn clear_screen(&mut self) {
        self.staged = StagedOp::None;
        let bytes = self.replay_bytes(&[]);
        crate::out::write(bytes);
    }

    /// Draw one frame (see [`Renderer::frame`]).
    pub fn draw(&mut self, commit: &[Line], lines: &[Line], cursor: Option<(usize, usize)>) {
        let b = self.frame(commit, lines, cursor);
        crate::out::write(b);
    }

    /// Build one frame. `commit` lines go to scrollback above the live area; `lines` is the new
    /// live area; `cursor` = (row, col) to park the real cursor (for IME), or None to hide it.
    /// Returns the bytes to write — empty when nothing changed.
    pub fn frame(&mut self, commit: &[Line], lines: &[Line], cursor: Option<(usize, usize)>) -> Vec<u8> {
        let w = self.width.max(1);
        let staged_op = std::mem::take(&mut self.staged);
        let staged = match staged_op {
            StagedOp::None => String::new(),
            StagedOp::ResizeErase => self.take_resize_erase(w),
            StagedOp::Erase => self.erase_inner().0,
            StagedOp::Replay { rows, clear_scrollback, .. } => {
                self.replay_inner_with_scrollback(&rows, clear_scrollback)
            }
        };
        let tgen = super::style::theme_gen();
        let cache_valid = self.prev_cell_width == w && self.prev_theme_gen == tgen && self.prev_color == self.color;
        let all_lines_same = cache_valid
            && lines.len() == self.prev_lines.len()
            && lines.iter().zip(self.prev_lines.iter()).all(|(a, b)| a == b);
        if staged.is_empty() && commit.is_empty() && all_lines_same && cursor == self.cursor {
            return vec![];
        }
        // live rows never soft-wrap (that would break the row accounting): an over-wide line —
        // only code blocks are left unwrapped — is cut with `…`
        let mut new_rows: Vec<Option<Vec<Cell>>> = Vec::with_capacity(lines.len());
        let mut any_cell_change = false;
        let mut new_has_raw = false;
        for (i, l) in lines.iter().enumerate() {
            new_has_raw |= l.raw.is_some();
            if cache_valid && i < self.prev.len() && self.prev_lines.get(i) == Some(l) {
                new_rows.push(None);
            } else {
                let cells =
                    if l.width() > w { cells_of(&super::style::truncate_line(l, w), w) } else { cells_of(l, w) };
                if i >= self.prev.len() || cells != self.prev[i] {
                    any_cell_change = true;
                }
                new_rows.push(Some(cells));
            }
        }
        if staged.is_empty()
            && commit.is_empty()
            && !any_cell_change
            && lines.len() == self.prev.len()
            && cursor == self.cursor
        {
            self.prev_lines = lines.to_vec();
            self.prev_cell_width = w;
            self.prev_theme_gen = tgen;
            self.prev_color = self.color;
            self.prev_has_raw = new_has_raw;
            return vec![];
        }
        let mut s = String::with_capacity(4096 + staged.len());
        if self.caps.sync {
            s.push_str("\x1b[?2026h");
        }
        if self.cursor_visible {
            s.push_str("\x1b[?25l");
            self.cursor_visible = false;
        }
        if !staged.is_empty() {
            s.push_str(&staged);
        }
        // a Kitty image that changed or left the live area is deleted by id; one
        // that moved into the scrollback or was redrawn elsewhere replaces its own placement
        if self.prev_has_raw {
            let old_ids: Vec<u32> =
                self.prev.iter().flatten().filter_map(|c| c.raw.as_deref()).flat_map(super::image::kitty_ids).collect();
            if !old_ids.is_empty() {
                let mut keep: Vec<u32> = new_rows
                    .iter()
                    .enumerate()
                    .flat_map(|(i, slot)| slot.as_deref().unwrap_or_else(|| &self.prev[i]).iter())
                    .filter_map(|c| c.raw.as_deref())
                    .flat_map(super::image::kitty_ids)
                    .collect();
                keep.extend(commit.iter().filter_map(|l| l.raw.as_deref()).flat_map(super::image::kitty_ids));
                let mut gone: Vec<u32> = old_ids.into_iter().filter(|id| !keep.contains(id)).collect();
                gone.sort_unstable();
                gone.dedup();
                for id in gone {
                    s.push_str(&super::image::kitty_delete(id));
                }
            }
        }
        let mut at = self.cursor_row; // the live-area row the cursor is on
        let h = self.height.max(1);

        // Before committing or diffing: if the live area is bottom-anchored on a full screen and
        // shrinks to a smaller non-empty height, release rows from its top into `self.gap` so the
        // editor and status line stay anchored on the bottom screen row instead of rising by the
        // shrunk rows.
        if let Some(top) = self.top
            && !new_rows.is_empty()
            && new_rows.len() < h
            && self.prev.len() > new_rows.len()
            && top - 1 + self.prev.len() == h
        {
            let shift = self.prev.len() - new_rows.len();
            // Materialize cached `None` slots against the pre-drain `self.prev` before dropping
            // leading rows so Step 2 diffs against the shifted rows cleanly.
            for (i, slot) in new_rows.iter_mut().enumerate() {
                if slot.is_none() && i < self.prev.len() {
                    *slot = Some(self.prev[i].clone());
                }
            }
            let new_top = top + shift;
            for row in top..new_top {
                let _ = write!(s, "\x1b[{row};1H\x1b[0m\x1b[K");
            }
            let _ = write!(s, "\x1b[{new_top};1H");
            at = 0;
            self.prev.drain(0..shift);
            self.prev_lines.drain(0..shift);
            self.top = Some(new_top);
            self.gap += shift;
            self.position_epoch = self.position_epoch.wrapping_add(1);
        }
        let old_len = self.prev.len();

        // 1. commit into scrollback
        if !commit.is_empty() {
            self.position_epoch = self.position_epoch.wrapping_add(1);
            let max_committed_img_rows = commit
                .iter()
                .filter_map(|l| l.raw.as_deref())
                .map(|raw| {
                    raw.strip_prefix("\r\x1b[")
                        .and_then(|rest| rest.split_once('A'))
                        .and_then(|(n, _)| n.parse::<usize>().ok())
                        .unwrap_or(0)
                        + 1
                })
                .max()
                .unwrap_or(0);
            let rows: usize = commit.iter().map(|l| wrapped_line_rows(l, w)).sum();
            let fast_path = if self.caps.scroll_region && old_len > 0 {
                self.top.and_then(|top| {
                    let hist_end = top.saturating_sub(1 + self.gap);
                    let use_gap = rows.min(self.gap);
                    let rem_rows = rows - use_gap;
                    let below = h.saturating_sub(top - 1 + old_len);
                    let shift = rem_rows.min(below);
                    let scroll_bottom = hist_end + use_gap + shift;
                    (hist_end >= 1 && scroll_bottom >= 2 && max_committed_img_rows <= scroll_bottom).then_some((
                        top,
                        hist_end,
                        use_gap,
                        shift,
                        scroll_bottom,
                    ))
                })
            } else {
                None
            };
            match fast_path {
                Some((top, hist_end, use_gap, shift, scroll_bottom)) => {
                    // DECSTBM: rows 1..=scroll_bottom scroll, the live area below them stays as it
                    // is. Empty gap rows above the live area are consumed first, then empty rows
                    // below the live area move it down, and remaining rows scroll history.
                    if shift > 0 {
                        let moved = room_below(&mut s, top, old_len, h, shift);
                        self.top = Some(top + moved);
                    }
                    self.gap -= use_gap;
                    let new_top = self.top.unwrap();
                    let _ = write!(s, "\x1b[1;{scroll_bottom}r\x1b[{hist_end};1H");
                    for l in commit {
                        s.push_str("\r\n");
                        // inside the scroll region an over-wide line (an unwrapped code line,
                        // ) is written in full and the terminal wraps it there
                        s.push_str(&line_to_ansi(l, w.max(l.width()), self.color));
                        s.push_str("\x1b[0m");
                    }
                    // Back to the cursor's live row by absolute position, never DECSC/DECRC:
                    // xterm.js restores a saved cursor too high once lines have scrolled into
                    // its scrollback. Every later write sets its own column.
                    let _ = write!(s, "\x1b[r\x1b[{};1H", new_top + at);
                }
                _ => {
                    // at the live area's top (above any transient gap): commit, then repaint the live area below it
                    let old_gap = std::mem::take(&mut self.gap);
                    let up = at + old_gap;
                    if up > 0 {
                        let _ = write!(s, "\x1b[{up}A");
                    }
                    s.push_str("\r\x1b[0m\x1b[J");
                    // over-wide lines (unwrapped code, a URL that is never broken) are written
                    // whole: the terminal wraps them, the scrollback keeps every character
                    let mut rows = 0;
                    for l in commit {
                        s.push_str(&line_to_ansi(l, w.max(l.width()), self.color));
                        s.push_str("\x1b[0m\r\n");
                        rows += wrapped_line_rows(l, w);
                    }
                    at = 0;
                    if let Some(t) = self.top {
                        // the live area now starts `rows` rows lower (minus any scroll), keeping
                        // remaining unused gap rows if there is still room below
                        let base = t.saturating_sub(old_gap).max(1);
                        let commit_end = base + rows;
                        let keep_gap = if old_gap > rows && !new_rows.is_empty() {
                            (old_gap - rows).min(h.saturating_sub(commit_end.saturating_sub(1) + new_rows.len()))
                        } else {
                            0
                        };
                        for _ in 0..keep_gap {
                            s.push_str("\r\n");
                        }
                        self.gap = keep_gap;
                        let bottom = commit_end + keep_gap;
                        self.top = if bottom > h { Some(h) } else { Some(bottom) };
                    } else if let Some(above) = self.visible_history_rows {
                        self.visible_history_rows = Some((above + rows).min(h.saturating_sub(new_rows.len())));
                    }
                    for (i, slot) in new_rows.iter_mut().enumerate() {
                        if slot.is_none() && i < self.prev.len() {
                            *slot = Some(std::mem::take(&mut self.prev[i]));
                        }
                    }
                    self.prev.clear();
                }
            }
        }

        // 2. diff the live area
        let move_to = |s: &mut String, at: &mut usize, row: usize| {
            if row < *at {
                let _ = write!(s, "\x1b[{}A", *at - row);
            } else if row > *at {
                let _ = write!(s, "\x1b[{}B", row - *at);
            }
            *at = row;
        };
        let have = self.prev.len();
        if new_rows.len() > have {
            if self.gap > 0
                && let Some(top) = self.top
            {
                let reclaim = (new_rows.len() - have).min(self.gap);
                if reclaim > 0 {
                    let new_top = top - reclaim;
                    let _ = write!(s, "\x1b[0m\x1b[{new_top};1H\x1b[{reclaim}M");
                    at = 0;
                    self.top = Some(new_top);
                    self.gap -= reclaim;
                }
            }
            // Growing the live area writes newlines that may scroll the terminal and shift `top`.
            self.position_epoch = self.position_epoch.wrapping_add(1);
            if self.top.is_none()
                && let Some(above) = self.visible_history_rows
                && above + new_rows.len() > h
            {
                self.visible_history_rows = Some(h.saturating_sub(new_rows.len()));
            }
        }
        for (i, slot) in new_rows.iter().enumerate() {
            let Some(row) = slot.as_deref() else {
                continue; // identical to self.prev[i]
            };
            let filled = lines.get(i).is_some_and(|l| l.fill_bg.is_some());
            if i < have {
                let old = &self.prev[i];
                if old == row {
                    continue;
                }
                // First differing cell. Only skip EOL erase (`\x1b[K`) for a middle-only
                // ASCII edit at unchanged total width (`ow == nw`), or when the row reaches
                // the terminal width (`nw >= w`, where erasing right after painting column `w`
                // would clear that final cell under pending autowrap).
                let fc = old.iter().zip(row.iter()).take_while(|(a, b)| a == b).count();
                let (ow, nw) = (cells_width(old), cells_width(row));
                let ascii_only = old.iter().chain(row.iter()).all(|c| c.text.as_str().is_ascii());
                let mut end = row.len();
                if ow == nw && ascii_only && !filled {
                    let common = old.iter().rev().zip(row.iter().rev()).take_while(|(a, b)| a == b).count();
                    end = (row.len() - common).max(fc);
                }
                move_to(&mut s, &mut at, i);
                let col = cells_width(&row[..fc]);
                let _ = write!(s, "\r\x1b[{}G", col + 1);
                if fc < end {
                    s.push_str(&cells_ansi(&row[fc..end], self.color));
                }
                if !filled && (end == row.len() || nw != ow || !ascii_only) {
                    s.push_str("\x1b[0m");
                    if nw < w {
                        s.push_str("\x1b[K");
                    }
                }
            } else {
                // a new row below the old live area: newline from the last row (may scroll)
                if have == 0 && i == 0 {
                    move_to(&mut s, &mut at, 0);
                    s.push('\r');
                } else {
                    move_to(&mut s, &mut at, i - 1);
                    s.push_str("\r\n");
                    at = i;
                    if let Some(t) = self.top
                        && t + i > h
                    {
                        // the screen scrolled one row: the live area's top moved up
                        self.top = (t > 1).then(|| t - 1);
                    }
                }
                s.push_str(&cells_ansi(row, self.color));
                if !filled {
                    s.push_str("\x1b[0m");
                    if cells_width(row) < w {
                        s.push_str("\x1b[K");
                    }
                }
            }
        }
        if new_rows.len() < have {
            // shrink: clear the rows that are gone
            if new_rows.is_empty() {
                let old_gap = std::mem::take(&mut self.gap);
                let up = at + old_gap;
                if up > 0 {
                    let _ = write!(s, "\x1b[{up}A");
                }
                s.push_str("\r\x1b[0m\x1b[J");
                at = 0;
                self.top = self.top.map(|t| t.saturating_sub(old_gap).max(1));
            } else {
                move_to(&mut s, &mut at, new_rows.len() - 1);
                s.push_str("\r\n\x1b[0m\x1b[J");
                at = new_rows.len();
                // the cursor sits one row below the area now; step back up for accounting
                s.push_str("\x1b[1A");
                at = at.saturating_sub(1);
            }
        }
        // 3. park the cursor
        if let Some((crow, ccol)) = cursor {
            let crow = crow.min(new_rows.len().saturating_sub(1));
            move_to(&mut s, &mut at, crow);
            let _ = write!(s, "\r\x1b[{}G\x1b[?25h", ccol + 1);
            self.cursor_visible = true;
        }
        if self.caps.sync {
            s.push_str("\x1b[?2026l");
        }
        self.cursor_row = at;
        self.cursor = cursor;
        self.prev.truncate(new_rows.len());
        self.prev_lines.truncate(lines.len());
        for (i, slot) in new_rows.into_iter().enumerate() {
            if let Some(cells) = slot {
                if i < self.prev.len() {
                    self.prev[i] = cells;
                } else {
                    self.prev.push(cells);
                }
                if i < self.prev_lines.len() {
                    self.prev_lines[i] = lines[i].clone();
                } else {
                    self.prev_lines.push(lines[i].clone());
                }
            }
        }
        self.prev_cell_width = w;
        self.rendered_width = w;
        self.prev_theme_gen = tgen;
        self.prev_color = self.color;
        self.prev_has_raw = new_has_raw;
        if let Some(top) = self.top {
            self.visible_history_rows = Some(top.saturating_sub(1 + self.gap));
        }
        s.into_bytes()
    }
}

// Notifications moved to the single write exit; kept here for existing callers.
pub use crate::out::notification_sequence;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_replay_clears_the_screen_then_the_scrollback() {
        let mut r = Renderer::new(20);
        r.height = 10;
        r.caps = RenderCaps { sync: true, scroll_region: true };
        let rows = vec![Line::raw("one"), Line::raw("two")];
        let out = String::from_utf8(r.replay_bytes(&rows)).unwrap();
        // CSI H CSI J then CSI 3J; never CSI 2J (VTE pushes the old screen into scrollback)
        assert!(out.contains("\x1b[H\x1b[J\x1b[3J") && !out.contains("\x1b[2J"), "{out:?}");
        assert!(out.find("\x1b[3J").unwrap() < out.find("one").unwrap());
        assert!(out.find("one").unwrap() < out.find("two").unwrap());
        assert!(r.scroll_insert_ready(), "rows fit: the live area's position is known again");
        let many: Vec<Line> = (0..12).map(|i| Line::raw(format!("r{i}"))).collect();
        r.replay_bytes(&many);
        assert!(!r.scroll_insert_ready(), "rows scrolled: position unknown until re-anchored");
    }

    fn r(width: usize, height: usize) -> Renderer {
        let mut r = Renderer::new(width);
        r.height = height;
        r.color = ColorMode::TrueColor;
        r.caps = RenderCaps { sync: true, scroll_region: true };
        r
    }
    fn lines(v: &[&str]) -> Vec<Line> {
        v.iter().map(|s| Line::raw(*s)).collect()
    }
    fn s(b: Vec<u8>) -> String {
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn a_changed_row_rewrites_only_its_changed_run() {
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["status: idle  12s", "> hello"]), None);
        let out = s(t.frame(&[], &lines(&["status: busy  12s", "> hello"]), None));
        // row 1 untouched, row 0 rewritten from column 9 ("idle" → "busy") only
        assert!(out.contains("\x1b[9G"), "{out:?}");
        assert!(out.contains("busy") && !out.contains("status") && !out.contains("hello"), "{out:?}");
    }

    #[test]
    fn commits_go_through_a_scroll_region_once_the_position_is_known() {
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["live 1", "live 2"]), None);
        assert!(!t.scroll_insert_ready());
        t.anchor(9 + t.cursor_row()); // live area at rows 9..=10
        let out = s(t.frame(&lines(&["done A", "done B"]), &lines(&["live 1", "live 2"]), None));
        assert!(out.contains("\x1b[?2026h\x1b[1;8r\x1b[8;1H\r\n"), "{out:?}");
        assert!(out.contains("done A") && out.contains("done B") && out.contains("\x1b[r\x1b[10;1H"), "{out:?}");
        assert!(!out.contains("live"), "the live area is not repainted: {out:?}");
    }

    #[test]
    fn a_scroll_region_commit_returns_to_the_live_area_by_absolute_position() {
        // xterm.js (VS Code's terminal) restores a DECSC cursor rows too high once lines have
        // scrolled into its scrollback, so later live-area writes would land on history rows
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["live 1", "live 2"]), Some((1, 0)));
        t.anchor(9 + t.cursor_row()); // live area at rows 9..=10, cursor on its second row
        let out = s(t.frame(&lines(&["done A", "done B"]), &lines(&["live 1", "live 2"]), Some((1, 0))));
        assert!(!out.contains("\x1b7") && !out.contains("\x1b8"), "no saved cursor across the scroll: {out:?}");
        assert!(out.contains("\x1b[r\x1b[10;1H"), "back on the cursor's live row (10): {out:?}");
        // with room below, the live area moves down first and the cursor follows it there
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["live 1", "live 2"]), Some((1, 0)));
        t.anchor(4 + t.cursor_row()); // live area at rows 4..=5
        let out = s(t.frame(&lines(&["done A", "done B"]), &lines(&["live 1", "live 2"]), Some((1, 0))));
        assert!(out.contains("\x1b[r\x1b[7;1H") && !out.contains("\x1b8"), "live area now at 6..=7: {out:?}");
    }

    #[test]
    fn a_commit_uses_the_empty_rows_below_the_live_area_before_scrolling_history() {
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["live 1", "live 2"]), Some((1, 0)));
        t.anchor(4 + t.cursor_row()); // live area at rows 4..=5, rows 6..=10 empty
        let out = s(t.frame(&lines(&["done A", "done B"]), &lines(&["live 1", "live 2"]), Some((1, 0))));
        // the live area moves down two rows (two lines inserted at its top), then the commit
        // fills rows 4..=5 from row 3 on without scrolling rows 1..=3
        assert!(out.contains("\x1b[4;1H\x1b[2L\x1b[1;5r\x1b[3;1H\r\n"), "{out:?}");
        assert!(out.contains("\x1b[r\x1b[7;1H"), "the cursor follows the live area: {out:?}");
        assert_eq!(t.top(), Some(6));
        // the write exit's final check keeps every byte of it
        let bytes = out.as_bytes();
        assert_eq!(crate::out::guard(bytes, crate::out::Origin::Frame), (bytes.to_vec(), 0));
        // more rows than the room: it moves to the bottom, the rest scrolls history
        let out = s(t.frame(&lines(&["c", "d", "e", "f", "g"]), &lines(&["live 1", "live 2"]), Some((1, 0))));
        assert!(out.contains("\x1b[6;1H\x1b[3L\x1b[1;8r\x1b[5;1H"), "{out:?}");
        assert_eq!(t.top(), Some(9));
        // a full screen: no room, the plain scroll-region insert
        let out = s(t.frame(&lines(&["h"]), &lines(&["live 1", "live 2"]), Some((1, 0))));
        assert!(out.contains("\x1b[1;8r\x1b[8;1H\r\n") && !out.contains('L'), "{out:?}");
        assert_eq!(t.top(), Some(9));
    }

    #[test]
    fn without_a_position_or_in_zellij_commits_repaint_below() {
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["live"]), None);
        let out = s(t.frame(&lines(&["done"]), &lines(&["live"]), None));
        assert!(!out.contains("\x1b[1;") && out.contains("done") && out.contains("live"), "{out:?}");
        let mut z = r(20, 10);
        z.caps.scroll_region = false;
        z.frame(&[], &lines(&["live"]), None);
        z.anchor(10);
        let out = s(z.frame(&lines(&["done"]), &lines(&["live"]), None));
        assert!(!out.contains('r') || !out.contains("\x1b[1;"), "{out:?}");
    }

    #[test]
    fn without_sync_the_cursor_is_hidden_while_drawing() {
        let mut t = r(20, 10);
        t.caps.sync = false;
        let out = s(t.frame(&[], &lines(&["a"]), Some((0, 0))));
        assert!(out.starts_with("\x1b[?25l") && out.ends_with("\x1b[?25h") && !out.contains("2026"), "{out:?}");
    }

    #[test]
    fn every_erase_follows_an_sgr_reset() {
        let mut t = r(20, 10);
        let bg = |txt: &str| {
            let mut st = Style::new();
            st.bg = Some(crate::style::Color::Rgb(40, 40, 40));
            Line::styled(txt, st).with_fill(crate::style::Color::Rgb(40, 40, 40))
        };
        let mut out = String::new();
        out += &s(t.frame(&[], &[bg("a long highlighted row"), bg("x")], None));
        out += &s(t.frame(&lines(&["done"]), &lines(&["short"]), None));
        out += &s(t.frame(&[], &[], None));
        for (i, _) in out.match_indices("\x1b[J").chain(out.match_indices("\x1b[K")) {
            assert!(out[..i].ends_with("\x1b[0m"), "erase without reset at {i}: {out:?}");
        }
        t.resize_bytes(10, 10);
    }

    #[test]
    fn shrinking_styled_rows_erase_to_default_or_paint_the_fill_background() {
        let old_bg = crate::style::Color::Rgb(10, 20, 30);
        let new_bg = crate::style::Color::Rgb(40, 50, 60);
        let mut t = r(8, 10);
        t.frame(&[], &[Line::styled("long", Style::new().bg(old_bg))], None);
        let cleared = s(t.frame(&[], &[Line::styled("x", Style::new().bg(new_bg))], None));
        assert!(cleared.contains("\x1b[48;2;40;50;60mx\x1b[0m\x1b[0m\x1b[0m\x1b[K"), "{cleared:?}");

        t.frame(&[], &[Line::styled("long", Style::new().bg(old_bg)).with_fill(old_bg)], None);
        let filled = s(t.frame(&[], &[Line::styled("x", Style::new().bg(new_bg)).with_fill(new_bg)], None));
        assert!(filled.contains("\x1b[48;2;40;50;60mx       \x1b[0m"), "{filled:?}");
        assert!(!filled.contains("\x1b[K"), "filled cells must keep the requested background: {filled:?}");
    }

    #[test]
    fn clear_screen_resets_background_before_erasing() {
        let _guard = crate::out::test_lock();
        crate::out::capture(true);
        crate::out::write(b"\x1b[48;2;10;20;30mstyled".to_vec());
        r(8, 10).clear_screen();
        let out = s(crate::out::capture(false));
        assert!(!out.contains("\x1b[2J"), "clear_screen must use replay path, not CSI 2J: {out:?}");
        assert_eq!(out, "\x1b[48;2;10;20;30mstyled\x1b[?2026h\x1b[0m\x1b[H\x1b[J\x1b[3J\x1b[?2026l");
    }

    #[test]
    fn rows_grow_and_shrink() {
        let mut t = r(20, 10);
        t.frame(&[], &lines(&["a"]), None);
        let grow = s(t.frame(&[], &lines(&["a", "b", "c"]), None));
        assert_eq!(grow.matches("\r\n").count(), 2, "{grow:?}");
        let shrink = s(t.frame(&[], &lines(&["a"]), None));
        assert!(shrink.contains("\x1b[J"), "{shrink:?}");
    }

    #[test]
    fn a_kitty_image_that_changes_or_leaves_the_live_area_is_deleted_by_id() {
        let img = |id: u32| {
            let mut l = Line::empty();
            l.raw = Some(format!("\r\x1b_Ga=T,f=100,q=2,C=1,c=1,r=1,i={id},p=1;AAAA\x1b\\").into());
            l
        };
        let del = |id: u32| format!("\x1b_Ga=d,d=i,i={id},p=1,q=2\x1b\\");
        let mut t = r(20, 10);
        t.frame(&[], &[Line::raw("a"), img(7)], None);
        // redrawn one row lower: the same id replaces its placement, nothing is deleted
        let moved = s(t.frame(&[], &[Line::raw("a"), Line::raw("b"), img(7)], None));
        assert!(!moved.contains("a=d"), "{moved:?}");
        // committed into the scrollback: still shown there, not deleted
        let committed = s(t.frame(&[img(7)], &[Line::raw("c")], None));
        assert!(!committed.contains("a=d"), "{committed:?}");
        // changed to another picture, then removed: each old one is deleted once
        t.frame(&[], &[img(8)], None);
        let changed = s(t.frame(&[], &[img(9)], None));
        assert_eq!(changed.matches(&del(8)).count(), 1, "{changed:?}");
        assert!(crate::out::image_allowed(del(8).as_bytes()));
        let removed = s(t.frame(&[], &[Line::raw("done")], None));
        assert!(removed.contains(&del(9)) && !removed.contains(&del(8)), "{removed:?}");
        // Identical cached pixels can have independent occurrence ids. Removing one live
        // placement must not erase the other occurrence.
        let mut pair = r(20, 10);
        pair.frame(&[], &[img(31), img(32)], None);
        let one = s(pair.frame(&[], &[img(32)], None));
        assert_eq!(one.matches(&del(31)).count(), 1, "{one:?}");
        assert!(!one.contains(&del(32)), "{one:?}");
    }

    #[test]
    fn sparse_row_updates_cursor_moves_and_width_rule_changes_reuse_cells_correctly() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::style::set_ambiwidth_double(false);
        let mut t = r(20, 10);
        let initial = lines(&["row zero", "row one", "row two"]);
        assert!(!t.frame(&[], &initial, Some((0, 1))).is_empty());
        // Unchanged frame writes 0 bytes.
        assert!(t.frame(&[], &initial, Some((0, 1))).is_empty());
        // Cursor-only move writes cursor sequence without rewriting row text.
        let cur_only = s(t.frame(&[], &initial, Some((2, 3))));
        assert!(!cur_only.contains("row "), "{cur_only:?}");
        assert!(cur_only.contains("\x1b[4G"), "{cur_only:?}");
        // Single-row sparse change rewrites only the changed row.
        let updated = lines(&["row zero", "row ONE", "row two"]);
        let sparse = s(t.frame(&[], &updated, Some((2, 3))));
        assert!(sparse.contains("ONE") && !sparse.contains("zero") && !sparse.contains("two"), "{sparse:?}");
        // Width rule change (ambiwidth) invalidates cached cells for affected rows.
        let ambi = lines(&["• item"]);
        t.frame(&[], &ambi, Some((0, 0)));
        assert_eq!(t.prev[0][0].width, 1);

        crate::style::set_ambiwidth_double(true);
        let widened = s(t.frame(&[], &ambi, Some((0, 0))));
        assert!(!widened.is_empty(), "ambiwidth change must re-render row");
        assert_eq!(t.prev[0][0].width, 2);
        let mut fresh_double = r(20, 10);
        fresh_double.frame(&[], &ambi, Some((0, 0)));
        assert_eq!(t.prev, fresh_double.prev, "cached renderer must match fresh double-width renderer");

        crate::style::set_ambiwidth_double(false);
        let narrowed = s(t.frame(&[], &ambi, Some((0, 0))));
        assert!(!narrowed.is_empty(), "restoring ambiwidth must re-render row");
        assert_eq!(t.prev[0][0].width, 1);
        let mut fresh_single = r(20, 10);
        fresh_single.frame(&[], &ambi, Some((0, 0)));
        assert_eq!(t.prev, fresh_single.prev, "cached renderer must match fresh single-width renderer");
    }

    #[test]
    fn decstbm_fast_path_requires_valid_scroll_bottom_and_tall_enough_region() {
        let mut t = r(20, 10);
        // Live area at rows 3..=4 (`top = Some(3)`, so `r = 2`), plus a 5-row committed image
        // (`\r\x1b[4A...` => 5 rows) exceeds `scroll_bottom` when `shift` cannot fit it.
        t.frame(&[], &lines(&["", "", "live0", "live1", "live2", "live3", "live4", "live5", "live6"]), None);
        // `top` is at row 2 (`r = 1`), `old_len = 7`, `h = 10` -> `shift = min(1, 10 - 8) = 1`, `scroll_bottom = 2`.
        // A 4-row image (`\r\x1b[3A`) is taller than `scroll_bottom = 2`, so DECSTBM fast path must NOT trigger.
        let mut img_line = Line::empty();
        let seq = "\x1b_Ga=T,f=100,q=2;AAAA\x1b\\";
        crate::out::allow_image(seq.as_bytes());
        img_line.raw = Some(format!("\r\x1b[3A{seq}\x1b[3B").into());
        let out = s(t.frame(&[img_line], &lines(&["live"]), None));
        assert!(!out.contains("\x1b[1;2r"), "must fall back from DECSTBM when image > scroll_bottom: {out:?}");
    }

    #[test]
    fn double_width_trailing_wrap_counts_physical_rows_on_resize_and_commit() {
        // "aa中中" has total display width 6, which at terminal width 3 occupies 3 physical rows:
        // row 1: "aa " (1 col left, '中' does not fit -> wraps early)
        // row 2: "中 " (1 col left, second '中' does not fit -> wraps early)
        // row 3: "中"
        // `width.div_ceil(3)` would undercount this as 2 rows.
        let wide = Line::raw("aa中中");

        // 1. resize_bytes must move up 3 physical rows from row 1 to row 0 when narrowing to width 3.
        let mut tr = r(10, 10);
        tr.frame(&[], &[wide.clone(), Line::raw("cursor")], Some((1, 0)));
        let resized = s(tr.resize_bytes(3, 10));
        assert!(resized.contains("\x1b[3A"), "resize must move up 3 wrapped rows, got: {resized:?}");

        // 2. DECSTBM fast-path commit must reserve 3 rows (not 2) for "aa中中" at width 3.
        let mut tf = r(3, 10);
        tf.frame(&[], &lines(&["live"]), Some((0, 0)));
        tf.anchor(3); // live area at row 3, rows 4..=10 empty (plenty of room below)
        let fast = s(tf.frame(std::slice::from_ref(&wide), &lines(&["live"]), Some((0, 0))));
        assert!(fast.contains("\x1b[3L"), "DECSTBM commit must insert 3 rows for wrapped CJK line: {fast:?}");
        assert_eq!(tf.top(), Some(6), "live area top must advance by 3 physical rows");

        // 3. Repaint-below fallback commit must also advance `top` by 3 rows at width 3.
        let mut tb = r(3, 10);
        tb.caps.scroll_region = false;
        tb.frame(&[], &lines(&["live"]), Some((0, 0)));
        tb.anchor(3);
        let _ = tb.frame(&[wide], &lines(&["live"]), Some((0, 0)));
        assert_eq!(tb.top(), Some(6), "fallback commit must advance live area top by 3 physical rows");

        // Edge cases for wrapped row counting.
        assert_eq!(wrapped_line_rows(&Line::empty(), 3), 1);
        assert_eq!(wrapped_line_rows(&Line::raw("a中"), 3), 1);
        assert_eq!(wrapped_line_rows(&Line::raw("a中b"), 3), 2);
        assert_eq!(wrapped_line_rows(&Line::raw("中中"), 4), 1);
        assert_eq!(wrapped_line_rows(&Line::raw("中中"), 1), 2);
        assert_eq!(wrapped_line_rows(&Line::raw("aa\u{0301}中中"), 3), 3);
    }

    #[test]
    fn invalidate_after_handoff_resets_cursor_visible_mirror() {
        let mut tr = r(40, 10);
        // Drawing a frame with no cursor (e.g. Select modal) hides the cursor.
        let first = s(tr.frame(&[], &lines(&["modal row"]), None));
        assert!(first.contains("\x1b[?25l"), "first cursorless frame must hide cursor: {first:?}");
        // Terminal handoff emits `?25h`, then calls `invalidate()` on return.
        tr.invalidate();
        // Next cursorless frame must emit `?25l` again instead of assuming the cursor stayed hidden.
        let resumed = s(tr.frame(&[], &lines(&["modal row"]), None));
        assert!(resumed.contains("\x1b[?25l"), "post-handoff cursorless frame must re-hide cursor: {resumed:?}");
    }

    #[test]
    fn osc8_hyperlink_keeps_same_id_across_partial_cell_redraws() {
        let mut tr = r(40, 10);
        let st = Style::new().link("https://example.com/doc");
        let row1 = Line::new(vec![Span::styled("click here", st)]);
        let first = s(tr.frame(&[], &[row1], None));
        let id1 = first
            .split("\x1b]8;id=")
            .nth(1)
            .and_then(|rest| rest.split_once(';'))
            .map(|(id, _)| id.to_string())
            .expect("first frame OSC 8 id");

        // Partial redraw: prefix "click " stays unchanged, suffix "here" changes to "now!".
        let row2 = Line::new(vec![Span::styled("click now!", st)]);
        let second = s(tr.frame(&[], &[row2], None));
        let id2 = second
            .split("\x1b]8;id=")
            .nth(1)
            .and_then(|rest| rest.split_once(';'))
            .map(|(id, _)| id.to_string())
            .expect("partial redraw OSC 8 id");
        assert_eq!(id1, id2, "partial redraw must keep the same OSC 8 id: {first:?} vs {second:?}");
        assert!(!second.contains("click "), "only changed suffix should be redrawn: {second:?}");
    }

    #[test]
    fn staged_resize_replay_and_erase_share_next_sync_frame_in_order() {
        // 1. stage_resize + frame
        let mut tr = r(40, 10);
        tr.frame(&[], &lines(&["row0", "row1"]), Some((1, 0)));
        tr.stage_resize(20, 10);
        let resize_frame = s(tr.frame(&[], &lines(&["resized live"]), Some((0, 0))));
        assert_eq!(resize_frame.matches("\x1b[?2026h").count(), 1, "{resize_frame:?}");
        assert_eq!(resize_frame.matches("\x1b[?2026l").count(), 1, "{resize_frame:?}");
        let erase_pos = resize_frame.find("\r\x1b[0m\x1b[J").unwrap();
        let live_pos = resize_frame.find("resized live").unwrap();
        assert!(erase_pos < live_pos, "resize erase must precede live draw: {resize_frame:?}");

        // 2. stage_replay + frame
        tr.stage_replay(&lines(&["HIST_1", "HIST_2"]));
        let replay_frame = s(tr.frame(&[], &lines(&["LIVE_AFTER_REPLAY"]), Some((0, 0))));
        assert_eq!(replay_frame.matches("\x1b[?2026h").count(), 1, "{replay_frame:?}");
        assert_eq!(replay_frame.matches("\x1b[?2026l").count(), 1, "{replay_frame:?}");
        let clear_pos = replay_frame.find("\x1b[0m\x1b[H\x1b[J\x1b[3J").unwrap();
        let hist_pos = replay_frame.find("HIST_2").unwrap();
        let live_pos = replay_frame.find("LIVE_AFTER_REPLAY").unwrap();
        assert!(clear_pos < hist_pos && hist_pos < live_pos, "{replay_frame:?}");

        // 3. stage_replay_visible (no CSI 3J) + frame
        tr.stage_replay_visible(&lines(&["VIS_1"]));
        let vis_frame = s(tr.frame(&[], &lines(&["LIVE_VIS"]), Some((0, 0))));
        assert!(!vis_frame.contains("\x1b[3J"), "{vis_frame:?}");
        assert_eq!(vis_frame.matches("\x1b[?2026h").count(), 1, "{vis_frame:?}");
        assert!(vis_frame.find("VIS_1").unwrap() < vis_frame.find("LIVE_VIS").unwrap(), "{vis_frame:?}");

        // 4. stage_erase + frame (even when live lines equal previous lines)
        tr.stage_erase();
        let repaint_frame = s(tr.frame(&[], &lines(&["LIVE_VIS"]), Some((0, 0))));
        assert_eq!(repaint_frame.matches("\x1b[?2026h").count(), 1, "{repaint_frame:?}");
        assert_eq!(repaint_frame.matches("\x1b[?2026l").count(), 1, "{repaint_frame:?}");
        assert!(
            repaint_frame.find("\x1b[J").unwrap() < repaint_frame.find("LIVE_VIS").unwrap(),
            "staged erase must flush and redraw live area in same sync update: {repaint_frame:?}"
        );
    }

    #[test]
    fn rapid_multiple_stage_resize_computes_erase_against_final_width() {
        let mut tr = r(120, 24);
        let long = Line::raw("x".repeat(100));
        tr.frame(&[], &[long, Line::raw("cursor")], Some((1, 0)));

        // Rapid resize 120 -> 80 -> 40 before any frame flushes:
        // 100 chars wrap to 3 physical rows at final width 40 (vs 2 at intermediate width 80).
        tr.stage_resize(80, 24);
        tr.stage_resize(40, 24);
        let out = s(tr.frame(&[], &lines(&["FINAL_40"]), Some((0, 0))));
        assert_eq!(out.matches("\x1b[?2026h").count(), 1, "{out:?}");
        assert_eq!(out.matches("\x1b[?2026l").count(), 1, "{out:?}");
        assert_eq!(out.matches("\x1b[J").count(), 1, "must erase once for final width: {out:?}");
        assert!(out.contains("\x1b[3A\r\x1b[0m\x1b[J"), "must move up 3 rows for width 40, got: {out:?}");
        assert!(out.find("\x1b[3A").unwrap() < out.find("FINAL_40").unwrap(), "{out:?}");
    }

    #[test]
    fn stale_replay_discarded_on_subsequent_resize_before_flush() {
        let mut tr = r(80, 24);
        tr.frame(&[], &[Line::raw("L".repeat(50)), Line::raw("cursor")], Some((1, 0)));

        // Stage replay built at 80 cols, then resize to 40 cols before flushing.
        tr.stage_replay(&lines(&["STALE_HIST_80"]));
        tr.stage_resize(40, 24);
        let resize_out = s(tr.frame(&[], &lines(&["LIVE_AT_40"]), Some((0, 0))));
        assert_eq!(resize_out.matches("\x1b[?2026h").count(), 1, "{resize_out:?}");
        assert_eq!(resize_out.matches("\x1b[?2026l").count(), 1, "{resize_out:?}");
        assert!(
            !resize_out.contains("STALE_HIST_80") && !resize_out.contains("\x1b[3J"),
            "stale 80-col replay must be invalidated when width resizes to 40 before flush: {resize_out:?}"
        );
        assert!(
            resize_out.contains("\x1b[2A\r\x1b[0m\x1b[J"),
            "live area (50 chars wraps to 2 rows at width 40) must erase accurately via ResizeErase: {resize_out:?}"
        );
        assert!(resize_out.contains("LIVE_AT_40"), "{resize_out:?}");

        // Rebuilt replay at 40 cols flushes in one synchronized frame.
        tr.stage_replay(&lines(&["REBUILT_HIST_40"]));
        let replay_out = s(tr.frame(&[], &lines(&["LIVE_AT_40"]), Some((0, 0))));
        assert_eq!(replay_out.matches("\x1b[?2026h").count(), 1, "{replay_out:?}");
        assert_eq!(replay_out.matches("\x1b[?2026l").count(), 1, "{replay_out:?}");
        assert!(replay_out.contains("\x1b[3J"), "{replay_out:?}");
        assert!(replay_out.find("REBUILT_HIST_40").unwrap() < replay_out.find("LIVE_AT_40").unwrap(), "{replay_out:?}");
    }

    #[test]
    fn same_width_height_only_resize_preserves_pending_replay() {
        let mut tr = r(120, 24);
        tr.frame(&[], &lines(&["LIVE_120"]), Some((0, 0)));

        // Width changes 120 -> 80 and replay is staged at 80 cols while rendered_width is still 120.
        tr.stage_resize(80, 24);
        tr.stage_replay(&lines(&["HIST_80"]));

        // A subsequent height-only resize at 80 cols must keep the pending 80-col replay.
        tr.stage_resize(80, 20);
        let out = s(tr.frame(&[], &lines(&["LIVE_80"]), Some((0, 0))));
        assert_eq!(out.matches("\x1b[?2026h").count(), 1, "{out:?}");
        assert_eq!(out.matches("\x1b[?2026l").count(), 1, "{out:?}");
        assert!(out.contains("\x1b[3J"), "height-only resize at replay width must not drop CSI 3J replay: {out:?}");
        assert!(out.find("HIST_80").unwrap() < out.find("LIVE_80").unwrap(), "{out:?}");
    }

    #[test]
    fn visible_replay_invalidated_on_height_change_before_flush() {
        let mut tr = r(80, 24);
        tr.frame(&[], &lines(&["LIVE_24"]), Some((0, 0)));

        // Visible-tail replay depends on viewport height (24 rows).
        tr.stage_replay_visible(&lines(&["VIS_24_A", "VIS_24_B"]));
        // Same-width height shrink (80x24 -> 80x10) before flush must drop the stale visible replay
        // and report the interrupted trigger so the caller can rebuild for height 10.
        let dropped = tr.stage_resize(80, 10);
        assert!(dropped.is_some(), "height change must invalidate pending visible-tail replay");
        let out = s(tr.frame(&[], &lines(&["LIVE_10"]), Some((0, 0))));
        assert!(
            !out.contains("VIS_24_A") && !out.contains("VIS_24_B"),
            "stale 24-row visible replay must not flush onto a 10-row screen: {out:?}"
        );
        assert!(out.contains("LIVE_10"), "{out:?}");
    }

    #[test]
    fn immediate_erase_after_unflushed_resize_uses_final_width_and_returns_trigger() {
        let mut tr = r(120, 24);
        let long = Line::raw("x".repeat(100));
        tr.frame(&[], &[long, Line::raw("cursor")], Some((1, 0)));

        // Narrow to 40 cols (100 chars wrap to 3 physical rows) and erase immediately before frame().
        tr.stage_resize(40, 24);
        let (erase_out, dropped) = tr.erase_inner();
        assert_eq!(dropped, None);
        assert!(
            erase_out.contains("\x1b[3A\r\x1b[0m\x1b[J"),
            "immediate erase before frame must move up 3 wrapped rows at width 40, got: {erase_out:?}"
        );

        // Staged replay discarded by immediate erase returns its original RebuildTrigger.
        tr.frame(&[], &[Line::raw("row0"), Line::raw("row1")], Some((1, 0)));
        tr.stage_replay_with_trigger(&lines(&["HIST"]), false, crate::reflow::RebuildTrigger::Force);
        let (replay_erase, dropped_trigger) = tr.erase_inner();
        assert_eq!(dropped_trigger, Some(crate::reflow::RebuildTrigger::Force));
        assert!(replay_erase.contains("\x1b[1A\r\x1b[0m\x1b[J"), "{replay_erase:?}");
    }

    #[test]
    fn render_caps_scroll_region_follows_non_empty_zellij_marker() {
        assert!(!mare_shared::ansi::has_zellij_session(|k| (k == "ZELLIJ").then(String::new)));
        assert!(mare_shared::ansi::has_zellij_session(|k| (k == "ZELLIJ").then(|| "0".into())));
    }

    #[test]
    fn differential_redraw_and_newly_grown_rows_always_clear_to_eol() {
        // Simulates a width desync (e.g. `stty cols 150` in a 155-col terminal) or terminal
        // glyph width disagreement: even when `nw >= ow` (such as a row with ambiguous/emoji/
        // non-ASCII ellipsis growing over stale wider cells, or a newly grown row `i >= have`),
        // differential redraw must emit `\x1b[0m\x1b[K` so no stale right-side cells survive.
        let mut t = r(40, 10);
        t.frame(&[], &lines(&["hdr", "row one", "row two"]), None);
        // 1. Overwrite a shorter old row ("row two", 7 cells) with a slightly wider non-filled row
        //    ("bg3 … 24s", containing non-ASCII ellipsis and nw > ow) -> must still emit \x1b[0m\x1b[K!
        let grow_same_slot = s(t.frame(&[], &lines(&["hdr", "row one", "bg3 … 24s"]), None));
        assert!(
            grow_same_slot.contains("\x1b[0m\x1b[K"),
            "redrawing a slot with non-ASCII / nw >= ow must clear to EOL: {grow_same_slot:?}"
        );
        // 2. Grow live rows (`i >= have`) with a shorter dock line -> new row must clear to EOL
        //    so stale physical terminal cells on that row cannot survive.
        let new_row = s(t.frame(&[], &lines(&["hdr", "row one", "bg3 … 24s", "new dock row"]), None));
        assert!(
            new_row.contains("new dock row") && new_row.contains("\x1b[0m\x1b[K"),
            "newly grown live row must clear to EOL: {new_row:?}"
        );
        // 3. Redraw equal-width non-ASCII row (`nw == ow`) where terminal glyph width can differ.
        t.frame(&[], &lines(&["└───1 [general]"]), None);
        let non_ascii_eq = s(t.frame(&[], &lines(&["abc─1 [general]"]), None));
        assert!(
            non_ascii_eq.contains("\x1b[0m\x1b[K"),
            "equal-width non-ASCII redraw must clear to EOL rather than relying on suffix skip: {non_ascii_eq:?}"
        );
    }

    struct TestVtScreen {
        w: usize,
        h: usize,
        grid: Vec<Vec<char>>,
        scrollback: Vec<String>,
        scroll_top: usize,
        scroll_bottom: usize,
        row: usize,
        col: usize,
        pending_wrap: bool,
    }

    impl TestVtScreen {
        fn new(w: usize, h: usize) -> Self {
            Self {
                w,
                h,
                grid: vec![vec![' '; w]; h],
                scrollback: vec![],
                scroll_top: 0,
                scroll_bottom: h - 1,
                row: 0,
                col: 0,
                pending_wrap: false,
            }
        }

        fn scroll_up_region(&mut self, top: usize, bottom: usize, n: usize) {
            for _ in 0..n {
                if top == 0 && bottom + 1 == self.h {
                    self.scrollback.push(self.grid[0].iter().collect());
                } else if top == 0 {
                    self.scrollback.push(self.grid[0].iter().collect());
                }
                self.grid.remove(top);
                self.grid.insert(bottom, vec![' '; self.w]);
            }
        }

        fn line_feed(&mut self) {
            if self.row == self.scroll_bottom {
                self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
            } else if self.row + 1 < self.h {
                self.row += 1;
            } else {
                self.scroll_up_region(0, self.h - 1, 1);
            }
            self.pending_wrap = false;
        }

        fn feed(&mut self, bytes: &[u8]) {
            let text = std::str::from_utf8(bytes).expect("valid UTF-8 terminal frame");
            let mut chars = text.chars().peekable();
            while let Some(ch) = chars.next() {
                match ch {
                    '\x1b' if chars.peek() == Some(&'[') => {
                        chars.next();
                        let mut params = String::new();
                        let mut final_byte = '\0';
                        for c in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                final_byte = c;
                                break;
                            }
                            params.push(c);
                        }
                        let private = params.starts_with('?');
                        let nums: Vec<usize> = params
                            .trim_start_matches('?')
                            .split(';')
                            .map(|p| p.parse::<usize>().unwrap_or(0))
                            .collect();
                        let first_num = nums.first().copied().unwrap_or(0);
                        match final_byte {
                            'A' if !private => {
                                self.row = self.row.saturating_sub(first_num.max(1));
                                self.pending_wrap = false;
                            }
                            'B' if !private => {
                                self.row = (self.row + first_num.max(1)).min(self.h - 1);
                                self.pending_wrap = false;
                            }
                            'G' if !private => {
                                self.col = first_num.max(1).saturating_sub(1).min(self.w - 1);
                                self.pending_wrap = false;
                            }
                            'H' if !private => {
                                let r = first_num.max(1).saturating_sub(1).min(self.h - 1);
                                let c = nums.get(1).copied().unwrap_or(1).max(1).saturating_sub(1).min(self.w - 1);
                                self.row = r;
                                self.col = c;
                                self.pending_wrap = false;
                            }
                            'L' if !private => {
                                let n = first_num.max(1).min(self.h - self.row);
                                for _ in 0..n {
                                    self.grid.remove(self.h - 1);
                                    self.grid.insert(self.row, vec![' '; self.w]);
                                }
                                self.pending_wrap = false;
                            }
                            'M' if !private => {
                                let n = first_num.max(1).min(self.h - self.row);
                                for _ in 0..n {
                                    self.grid.remove(self.row);
                                    self.grid.insert(self.h - 1, vec![' '; self.w]);
                                }
                                self.pending_wrap = false;
                            }
                            'r' if !private => {
                                let t = first_num;
                                let b = nums.get(1).copied().unwrap_or(0);
                                if t == 0 && b == 0 {
                                    self.scroll_top = 0;
                                    self.scroll_bottom = self.h - 1;
                                } else {
                                    self.scroll_top = t.max(1).saturating_sub(1).min(self.h - 1);
                                    self.scroll_bottom = b.max(1).saturating_sub(1).min(self.h - 1);
                                }
                                self.row = 0;
                                self.col = 0;
                                self.pending_wrap = false;
                            }
                            'K' if !private => {
                                // Under pending autowrap, cursor stays at col `w - 1`, so CSI K
                                // erases the rightmost cell if emitted right after column `w`.
                                match first_num {
                                    0 => self.grid[self.row][self.col..].fill(' '),
                                    1 => self.grid[self.row][..=self.col].fill(' '),
                                    2 => self.grid[self.row].fill(' '),
                                    _ => {}
                                }
                                self.pending_wrap = false;
                            }
                            'J' if !private => {
                                if first_num == 0 {
                                    self.grid[self.row][self.col..].fill(' ');
                                    for r in &mut self.grid[self.row + 1..] {
                                        r.fill(' ');
                                    }
                                }
                                self.pending_wrap = false;
                            }
                            'm' | 'h' | 'l' => {}
                            other => panic!("unexpected CSI sequence: \\x1b[{params}{other}"),
                        }
                    }
                    '\r' => {
                        self.col = 0;
                        self.pending_wrap = false;
                    }
                    '\n' => self.line_feed(),
                    c => {
                        if self.pending_wrap {
                            self.line_feed();
                            self.col = 0;
                        }
                        self.grid[self.row][self.col] = c;
                        if self.col + 1 < self.w {
                            self.col += 1;
                        } else {
                            self.pending_wrap = true;
                        }
                    }
                }
            }
        }

        fn row_str(&self, row: usize) -> String {
            self.grid[row].iter().collect()
        }

        fn row_trim(&self, row: usize) -> String {
            self.grid[row].iter().collect::<String>().trim_end().to_string()
        }
    }

    #[test]
    fn full_width_row_skips_eol_erase_and_preserves_last_column_under_pending_autowrap() {
        let full_a = format!("{}Z", "A".repeat(79));
        let full_b = format!("{}Z", "B".repeat(79));
        let full_c = format!("{}Z", "C".repeat(79));
        let full_x = format!("{}X", "B".repeat(79));
        let short_79 = "B".repeat(79);

        let mut tr = r(80, 10);
        let mut vt = TestVtScreen::new(80, 10);

        // 1. Newly appended 80-column unfilled row must emit `\x1b[0m` without `\x1b[K`,
        //    preserving the final `Z` at column 80.
        let initial = tr.frame(&[], &[Line::raw(&full_a), Line::raw("short")], None);
        let initial_s = s(initial.clone());
        assert!(initial_s.contains("Z\x1b[0m\x1b[0m\x1b[0m"), "new full-width row must reset SGR: {initial_s:?}");
        assert!(
            !initial_s.contains("Z\x1b[0m\x1b[0m\x1b[0m\x1b[K")
                && !initial_s.contains("Z\x1b[0m\x1b[0m\x1b[K")
                && !initial_s.contains("Z\x1b[0m\x1b[K"),
            "new full-width row must not emit CSI K after column 80: {initial_s:?}"
        );
        assert!(
            initial_s.contains("short\x1b[0m\x1b[0m\x1b[0m\x1b[K"),
            "short new row still clears to EOL: {initial_s:?}"
        );
        vt.feed(&initial);
        assert_eq!(vt.row_str(0), full_a);

        // 2. Differential redraw growing from short ("short") to exact 80 cols ("B...Z") AND
        //    newly appending a second 80-col row ("C...Z") must both omit `\x1b[K` and keep `Z`.
        let grow_and_append = tr.frame(&[], &[Line::raw(&full_a), Line::raw(&full_b), Line::raw(&full_c)], None);
        let grow_s = s(grow_and_append.clone());
        assert!(!grow_s.contains("\x1b[K"), "80-col diff + 80-col new row must not emit CSI K: {grow_s:?}");
        vt.feed(&grow_and_append);
        assert_eq!(vt.row_str(0), full_a);
        assert_eq!(vt.row_str(1), full_b);
        assert_eq!(vt.row_str(2), full_c);

        // 3. Differential redraw replacing column 80 at unchanged 80-col width ("B...X" -> "B...Z").
        let replace_same_width = tr.frame(&[], &[Line::raw(&full_a), Line::raw(&full_x), Line::raw(&full_c)], None);
        vt.feed(&replace_same_width);
        assert_eq!(vt.row_str(1), full_x);
        let back_to_z = tr.frame(&[], &[Line::raw(&full_a), Line::raw(&full_b), Line::raw(&full_c)], None);
        let back_to_z_s = s(back_to_z.clone());
        assert!(back_to_z_s.contains("Z\x1b[0m") && !back_to_z_s.contains("\x1b[K"), "{back_to_z_s:?}");
        vt.feed(&back_to_z);
        assert_eq!(vt.row_str(1), full_b);

        // 4. Shrinking from 80 cols to 79 cols (`nw < w`) MUST emit `\x1b[0m\x1b[K` and clear col 80.
        let shrink = tr.frame(&[], &[Line::raw(&full_a), Line::raw(&short_79), Line::raw(&full_c)], None);
        let shrink_s = s(shrink.clone());
        assert!(shrink_s.contains("\x1b[0m\x1b[K"), "shrinking below width must clear stale col 80: {shrink_s:?}");
        vt.feed(&shrink);
        assert_eq!(vt.row_str(1), format!("{short_79} "));
    }

    #[test]
    fn bottom_anchored_shrink_keeps_status_line_on_last_row_and_preserves_history() {
        let mut tr = r(30, 10);
        let mut vt = TestVtScreen::new(30, 10);

        // Fill a 10-row screen: rows 1..=6 history, rows 7..=10 live area anchored at row 7.
        let hist = ["hist 1", "hist 2", "hist 3", "hist 4", "hist 5", "hist 6"];
        let init_live = ["  |", "", "> editor", "status"];
        let f0 = tr.frame(&lines(&hist), &lines(&init_live), Some((2, 2)));
        assert_eq!(crate::out::guard(&f0, crate::out::Origin::Frame), (f0.clone(), 0));
        vt.feed(&f0);
        tr.anchor(7 + tr.cursor_row());
        assert_eq!(vt.row_trim(9), "status");
        assert_eq!(vt.row_trim(5), "hist 6");

        // 1. Plain shrink from 4 to 3 live rows keeps "status" on row 10 and leaves history intact.
        let f1 = tr.frame(&[], &lines(&["", "> editor", "status"]), Some((1, 2)));
        assert_eq!(crate::out::guard(&f1, crate::out::Origin::Frame), (f1.clone(), 0));
        vt.feed(&f1);
        assert_eq!(vt.row_trim(9), "status", "status line must stay on bottom row after shrink");
        assert_eq!(vt.row_trim(8), "> editor");
        assert_eq!(vt.row_trim(6), "", "gap row at row 7 must be cleared");
        for (i, hrow) in hist.iter().enumerate() {
            assert_eq!(vt.row_trim(i), *hrow, "history row {i} must stay untouched");
        }
        assert_eq!(tr.visible_history_rows(), 6);

        // 2. Grow back from 3 to 4 rows reclaims the gap via CSI M with zero phantom blank rows.
        let f2 = tr.frame(&[], &lines(&["  | next", "", "> editor", "status"]), Some((2, 2)));
        assert_eq!(crate::out::guard(&f2, crate::out::Origin::Frame), (f2.clone(), 0));
        vt.feed(&f2);
        assert_eq!(vt.row_trim(9), "status");
        assert_eq!(vt.row_trim(6), "  | next");
        for (i, hrow) in hist.iter().enumerate() {
            assert_eq!(vt.row_trim(i), *hrow, "history row {i} must stay directly above row 7");
        }
        assert!(vt.scrollback.is_empty(), "grow back must not push history into scrollback");

        // 3. Same-frame commit + shrink replaces the partial row with a committed row seamlessly.
        let f3 = tr.frame(&lines(&["| row 1 |"]), &lines(&["", "> editor", "status"]), Some((1, 2)));
        assert_eq!(crate::out::guard(&f3, crate::out::Origin::Frame), (f3.clone(), 0));
        vt.feed(&f3);
        assert_eq!(vt.row_trim(9), "status");
        assert_eq!(vt.row_trim(6), "| row 1 |");
        assert_eq!(vt.row_trim(5), "hist 6");
        assert!(vt.scrollback.is_empty(), "gap released by shrink should absorb committed row");

        // 4. Multi-step shrink (2 rows) -> commit 1 -> commit 2 -> grow 1 keeps status anchored.
        let mut t4 = r(30, 10);
        let mut v4 = TestVtScreen::new(30, 10);
        let b0 = t4.frame(&lines(&hist), &lines(&init_live), Some((2, 2)));
        v4.feed(&b0);
        t4.anchor(7 + t4.cursor_row());
        for frame in [
            t4.frame(&[], &lines(&["> editor", "status"]), Some((0, 2))),
            t4.frame(&lines(&["commit A"]), &lines(&["> editor", "status"]), Some((0, 2))),
            t4.frame(&lines(&["commit B", "commit C"]), &lines(&["> editor", "status"]), Some((0, 2))),
            t4.frame(&[], &lines(&["new line", "> editor", "status"]), Some((1, 2))),
        ] {
            assert_eq!(crate::out::guard(&frame, crate::out::Origin::Frame), (frame.clone(), 0));
            v4.feed(&frame);
            assert_eq!(v4.row_trim(9), "status", "status must stay on row 10 at every frame");
        }
        let all_hist: Vec<String> = v4
            .scrollback
            .iter()
            .chain(v4.grid[..7].iter().map(|r| r.iter().collect::<String>()).collect::<Vec<_>>().iter())
            .map(|s| s.trim_end().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let expected: Vec<String> =
            hist.iter().chain(&["commit A", "commit B", "commit C"]).map(|s| s.to_string()).collect();
        assert_eq!(all_hist, expected, "history order and gap reuse must be exact");

        // 5. Non-full screen shrink keeps top-anchored CSI J behavior unchanged.
        let mut nf = r(20, 10);
        nf.frame(&[], &lines(&["a", "b", "c", "d"]), None);
        nf.anchor(3 + nf.cursor_row()); // rows 3..=6, rows 7..=10 empty
        let out = s(nf.frame(&[], &lines(&["a", "b"]), None));
        assert!(out.contains("\x1b[J") && !out.contains("\x1b[M"), "{out:?}");
    }
}
