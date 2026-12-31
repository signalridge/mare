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
        Self { sync: true, scroll_region: !mare_shared::ansi::has_zellij_session(mare_shared::term_env::var) }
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
#[path = "term_tests.rs"]
mod tests;
