//! Mouse selection mode and copying the selection.

use crate::app::*;

/// A live-area text selection in progress: (live row, column) of the press and of the pointer.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::app) struct Selection {
    anchor: Option<(usize, usize)>,
    head: Option<(usize, usize)>,
}

impl Selection {
    /// The selected range, start before end (row-major), when something is selected.
    pub(super) fn range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = (self.anchor?, self.head?);
        Some(if a <= b { (a, b) } else { (b, a) })
    }
}

/// Columns `[c0, c1)` of `line` (at `row`) within a selection from `start` to `end` (inclusive end
/// column), widened so a wide glyph partly covered at either end is wholly selected.
fn sel_cols(line: &Line, row: usize, start: (usize, usize), end: (usize, usize), width: usize) -> (usize, usize) {
    let c0 = if row == start.0 { start.1 } else { 0 };
    let c1 = if row == end.0 { end.1 + 1 } else { width };
    let (mut c0, mut c1) = (c0, c1.max(c0));
    // a column cuts a wide glyph exactly when the cells before it are not a prefix of the line's
    // text (`slice_cells` blanks a glyph it cuts)
    let plain = line.plain();
    let on_boundary = |c: usize| plain.starts_with(&slice_cells(line, 0, c).plain());
    while c0 > 0 && !on_boundary(c0) {
        c0 -= 1;
    }
    let lw = line.width();
    while c1 < lw && !on_boundary(c1) {
        c1 += 1;
    }
    (c0, c1)
}

/// The selected text of `live`: rows joined by newlines, trailing blanks trimmed, except that a
/// soft-wrapped row ([`Line::soft_wrap`]) rejoins the row above it without its indent.
fn selection_text(live: &[Line], start: (usize, usize), end: (usize, usize), width: usize) -> String {
    let mut out = String::new();
    let rows = live.iter().enumerate().take(end.0 + 1).skip(start.0);
    for (row, line) in rows {
        let (mut c0, c1) = sel_cols(line, row, start, end, width);
        let join = line.soft_wrap.filter(|_| row > start.0);
        if let Some(wrap) = join {
            c0 = c0.max(usize::from(wrap.indent));
        }
        // a row the next selected row continues keeps its text whole up to its own padding
        let next = live.get(row + 1).and_then(|l| l.soft_wrap).filter(|_| row < end.0);
        let text = match next {
            Some(wrap) if wrap.pad > 0 => {
                slice_cells(line, c0, c1.min(line.width().saturating_sub(usize::from(wrap.pad)))).plain()
            }
            _ => slice_cells(line, c0, c1).plain().trim_end().to_string(),
        };
        match join {
            Some(wrap) => {
                if wrap.space && !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            None if row > start.0 => out.push('\n'),
            None => {}
        }
        out.push_str(&text);
    }
    out
}

/// `live` with the selection drawn in reverse video.
pub(super) fn highlight_selection(live: &mut [Line], start: (usize, usize), end: (usize, usize), width: usize) {
    for (row, slot) in live.iter_mut().enumerate().take(end.0 + 1).skip(start.0) {
        let line = &*slot;
        let (c0, c1) = sel_cols(line, row, start, end, width);
        let mut out = slice_cells(line, 0, c0);
        let mut mid = slice_cells(line, c0, c1.min(width));
        for sp in &mut mid.spans {
            sp.style = sp.style.reverse();
        }
        out.spans.extend(mid.spans);
        out.spans.extend(slice_cells(line, c1, line.width().max(c1)).spans);
        out.fill_bg = line.fill_bg;
        *slot = out;
    }
}

/// The fullscreen transcript's rows: the cached finished blocks, then the live ones.
pub(in crate::app) type TranscriptRows = (Arc<Vec<Line>>, Arc<Vec<Line>>);

/// A fullscreen selection that began in the transcript viewport: anchor and head are
/// `(transcript row, column)` over the rows drawn at the press, so a drag can scroll the
/// viewport and select more than one screen.
pub(in crate::app) struct TranscriptSelection {
    /// the transcript rows at the press
    rows: TranscriptRows,
    /// the first transcript row on screen, and the viewport's height and width
    top: usize,
    viewport_h: usize,
    width: usize,
    /// the screen row pressed, and whether the drag has left it (only then do edge rows scroll:
    /// selecting along an edge row must not run the viewport away)
    press_row: u16,
    vertical: bool,
    /// the block and its row under the press, until a drag or a scroll makes it no click
    pressed: Option<(u64, usize)>,
}

impl TranscriptSelection {
    fn len(&self) -> usize {
        self.rows.0.len() + self.rows.1.len()
    }

    fn rows(&self, start: usize, n: usize) -> Vec<Line> {
        self.rows.0.iter().chain(self.rows.1.iter()).skip(start).take(n).cloned().collect()
    }

    /// Scroll the selection's viewport by up to `delta` rows; the rows it actually moved.
    fn scroll(&mut self, delta: isize) -> isize {
        let max = self.len().saturating_sub(self.viewport_h);
        let top = self.top.saturating_add_signed(delta).min(max);
        let moved = top as isize - self.top as isize;
        self.top = top;
        if moved != 0 {
            self.pressed = None;
        }
        moved
    }

    /// The transcript cell under a screen position; below the viewport, the end of its last row.
    fn pos(&self, row: u16, col: u16) -> (usize, usize) {
        let last = (self.top + self.viewport_h).min(self.len()).saturating_sub(1);
        match row as usize {
            r if r < self.viewport_h && self.top + r <= last => (self.top + r, col as usize),
            _ => (last, self.width.saturating_sub(1)),
        }
    }
}

/// Select mode: mouse reporting on, a drag in the live area selects text and
/// releasing copies it through the clipboard primitive (OSC 52 included). Written only here
/// (render records what it drew through [`Self::record`]).
pub(in crate::app) struct SelectMode {
    /// the selection while select mode is on
    pub(in crate::app) sel: Option<Selection>,
    /// the last drawn live area and its screen top (1-based) and width, kept only in select mode
    live: Vec<Line>,
    top: usize,
    width: usize,
    /// frozen `(live, top, width)` captured on left-button press so streaming, notices, or resize
    /// during an active drag cannot drift the highlighted or copied lines
    pub(in crate::app) drag_snapshot: Option<(Vec<Line>, usize, usize)>,
    /// set when the selection began in the fullscreen transcript (its coordinates are then
    /// transcript rows, not screen rows)
    transcript: Option<TranscriptSelection>,
}

impl SelectMode {
    pub(in crate::app) fn new() -> Self {
        Self { sel: None, live: vec![], top: 1, width: 0, drag_snapshot: None, transcript: None }
    }

    pub(in crate::app) fn active(&self) -> bool {
        self.sel.is_some()
    }

    pub(in crate::app) fn enter(&mut self) {
        self.sel = Some(Selection::default());
        self.drag_snapshot = None;
        self.transcript = None;
    }

    /// Off: the selection and the kept live area go (the screen top stays).
    fn leave(&mut self) {
        self.sel = None;
        self.live.clear();
        self.drag_snapshot = None;
        self.transcript = None;
    }

    /// A press in the fullscreen transcript viewport: the screen freezes as for any press, and
    /// the selection is kept in transcript rows (`rows` drawn with `top` on screen); `pressed` is
    /// the block row under the pointer.
    fn press_transcript(
        &mut self,
        m: tty::MouseEvent,
        rows: TranscriptRows,
        top: usize,
        vh: usize,
        pressed: Option<(u64, usize)>,
    ) {
        let _ = self.on_mouse(m);
        let Some(sel) = self.sel.as_mut().filter(|s| s.anchor.is_some()) else { return };
        let doc = TranscriptSelection {
            rows,
            top,
            viewport_h: vh,
            width: self.width,
            press_row: m.row,
            vertical: false,
            pressed,
        };
        let pos = doc.pos(m.row, m.column);
        (sel.anchor, sel.head) = (Some(pos), Some(pos));
        self.transcript = Some(doc);
    }

    /// Scroll a held transcript selection's viewport (the wheel, or a drag at its edge rows);
    /// the rows it moved, for the live viewport to follow. 0 without one.
    fn scroll_transcript(&mut self, delta: isize) -> isize {
        let held = self.sel.is_some_and(|s| s.anchor.is_some());
        self.transcript.as_mut().filter(|_| held).map_or(0, |doc| doc.scroll(delta))
    }

    /// A drag on (or past) the viewport's first or last row scrolls a held transcript selection
    /// one row, once the drag has moved off its press row; the rows it moved.
    fn drag_edge_scroll(&mut self, row: u16) -> isize {
        let Some(doc) = self.transcript.as_mut() else { return 0 };
        doc.vertical |= row != doc.press_row;
        let r = row as usize;
        let delta = match doc.vertical {
            true if r == 0 => -1,
            true if r + 1 >= doc.viewport_h => 1,
            _ => 0,
        };
        self.scroll_transcript(delta)
    }

    /// The width a transcript selection was made at.
    pub(in crate::app) fn transcript_width(&self) -> Option<usize> {
        self.transcript.as_ref().map(|doc| doc.width)
    }

    /// Draw a transcript selection: the viewport rows it holds, highlighted where selected.
    /// `false` when the selection is in screen coordinates (began outside the transcript).
    pub(in crate::app) fn draw_transcript_selection(
        &self,
        screen: &mut [Line],
        (a, b): ((usize, usize), (usize, usize)),
        w: usize,
    ) -> bool {
        let Some(doc) = &self.transcript else { return false };
        let vh = doc.viewport_h.min(screen.len());
        let mut rows = doc.rows(doc.top, vh);
        mare_tui::image::strip_clipped_raw_images(&mut rows);
        for (slot, row) in screen.iter_mut().zip(rows) {
            *slot = row;
        }
        let (first, end) = (doc.top, doc.top + vh);
        if b.0 < first || a.0 >= end || vh == 0 {
            return true;
        }
        let highlight_w = if w >= 2 { w - 1 } else { w };
        let start = if a.0 < first { (0, 0) } else { (a.0 - first, a.1.min(highlight_w.saturating_sub(1))) };
        let stop = if b.0 >= end {
            (vh - 1, highlight_w.saturating_sub(1))
        } else {
            (b.0 - first, b.1.min(highlight_w.saturating_sub(1)))
        };
        highlight_selection(&mut screen[..vh], start, stop, highlight_w);
        true
    }

    /// What the frame drew (before the selection's highlight) and the live area's screen top.
    pub(in crate::app) fn record(&mut self, live: Vec<Line>, top: usize, width: usize) {
        self.live = live;
        self.top = top;
        self.width = width;
    }

    /// Map a 0-based screen coordinate into a live-area cell, clamping when the pointer moves
    /// above the live area's top row or below its bottom row.
    fn clamp_pos(row: u16, col: u16, live_len: usize, top: usize, width: usize) -> (usize, usize) {
        let top0 = top.max(1) - 1;
        let r = row as usize;
        if r < top0 {
            (0, 0)
        } else {
            let rel = r - top0;
            if rel >= live_len { (live_len.saturating_sub(1), width.saturating_sub(1)) } else { (rel, col as usize) }
        }
    }

    /// A mouse event: press anchors, drag extends; true on a release that ends a selection
    /// (it is to be copied).
    fn on_mouse(&mut self, m: tty::MouseEvent) -> bool {
        use tty::{MouseButton, MouseEventKind};
        let Some(sel) = self.sel.as_mut() else { return false };
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.live.is_empty() {
                    return false;
                }
                let top0 = self.top.max(1) - 1;
                let Some(row) = (m.row as usize).checked_sub(top0) else { return false };
                let row = row.min(self.live.len().saturating_sub(1));
                let pos = (row, m.column as usize);
                sel.anchor = Some(pos);
                sel.head = Some(pos);
                self.drag_snapshot = Some((self.live.clone(), self.top, self.width));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if sel.anchor.is_none() {
                    return false;
                }
                if let Some(doc) = &mut self.transcript {
                    sel.head = Some(doc.pos(m.row, m.column));
                    if sel.head != sel.anchor {
                        doc.pressed = None;
                    }
                    return false;
                }
                let (live_len, top, width) = self
                    .drag_snapshot
                    .as_ref()
                    .map_or((self.live.len(), self.top, self.width), |(l, t, w)| (l.len(), *t, *w));
                if live_len == 0 {
                    return false;
                }
                sel.head = Some(Self::clamp_pos(m.row, m.column, live_len, top, width));
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if sel.anchor.is_none() {
                    return false;
                }
                if let Some(doc) = &self.transcript {
                    sel.head = Some(doc.pos(m.row, m.column));
                    return true;
                }
                let (live_len, top, width) = self
                    .drag_snapshot
                    .as_ref()
                    .map_or((self.live.len(), self.top, self.width), |(l, t, w)| (l.len(), *t, *w));
                if live_len > 0 {
                    sel.head = Some(Self::clamp_pos(m.row, m.column, live_len, top, width));
                }
                return true;
            }
            _ => {}
        }
        false
    }

    /// Whether the active selection spans more than a single cell (actual drag, not a click).
    pub(in crate::app) fn is_multi_cell(&self) -> bool {
        self.sel.and_then(|s| s.range()).is_some_and(|(a, b)| a != b)
    }

    /// The selected text, when something is selected.
    pub(in crate::app) fn text(&self, width: usize) -> Option<String> {
        let (a, b) = self.sel.and_then(|s| s.range())?;
        if let Some(doc) = &self.transcript {
            let rows = doc.rows(a.0, b.0 - a.0 + 1);
            return Some(selection_text(&rows, (0, a.1), (b.0 - a.0, b.1), doc.width));
        }
        let (live, w) = match self.drag_snapshot.as_ref() {
            Some((l, _, sw)) => (l.as_slice(), if *sw > 0 { *sw } else { width }),
            None => (self.live.as_slice(), if self.width > 0 { self.width } else { width }),
        };
        Some(selection_text(live, a, b, w))
    }
}

impl App {
    pub(in crate::app) fn leave_select_mode(&mut self) {
        self.select.leave();
        if !self.is_fullscreen() {
            mare_tui::modes::set_mouse(false);
        }
    }

    /// A mouse event: route wheel scrolling to open modals, the transcript overlay, or the
    /// fullscreen transcript viewport; handle jump-to-bottom pill clicks, block clicks and
    /// drag-to-copy.
    pub(in crate::app) fn handle_mouse(&mut self, m: tty::MouseEvent) {
        use tty::{MouseButton, MouseEventKind};
        if self.modal.is_some() {
            if let Some(fs) = self.fullscreen.as_mut() {
                fs.end_thumb_drag();
            }
            if self.select.active() {
                self.leave_select_mode();
            }
            let action = match (self.modal.as_ref().expect("modal checked"), m.kind) {
                (Modal::Select { kind, .. }, MouseEventKind::ScrollUp) if kind == "confirm" => {
                    Some("confirm.scroll_up")
                }
                (Modal::Select { kind, .. }, MouseEventKind::ScrollDown) if kind == "confirm" => {
                    Some("confirm.scroll_down")
                }
                // an approval's wheel scrolls its diff / command (preview pane, else the clipped
                // body), never the decision Enter would pick; the keyboard still moves that
                (Modal::Select { approval: true, .. }, MouseEventKind::ScrollUp) => Some("select.preview_up"),
                (Modal::Select { approval: true, .. }, MouseEventKind::ScrollDown) => Some("select.preview_down"),
                (Modal::Select { .. }, MouseEventKind::ScrollUp) => Some("select.up"),
                (Modal::Select { .. }, MouseEventKind::ScrollDown) => Some("select.down"),
                (Modal::Help { .. }, MouseEventKind::ScrollUp) => Some("help.up"),
                (Modal::Help { .. }, MouseEventKind::ScrollDown) => Some("help.down"),
                (Modal::Info { .. }, MouseEventKind::ScrollUp) => Some("info.up"),
                (Modal::Info { .. }, MouseEventKind::ScrollDown) => Some("info.down"),
                _ => None,
            };
            // three rows a notch, as the fullscreen transcript scrolls
            let times = if action.is_some_and(|a| a.starts_with("select.preview_")) { 3 } else { 1 };
            if let Some(action) = action {
                for _ in 0..times {
                    let _ = self.modal_action(action);
                }
            }
            return;
        }
        if self.transcript.is_open() {
            if let Some(fs) = self.fullscreen.as_mut() {
                fs.end_thumb_drag();
            }
            if self.select.active() {
                self.leave_select_mode();
            }
            let action = match m.kind {
                MouseEventKind::ScrollUp => Some("view.up"),
                MouseEventKind::ScrollDown => Some("view.down"),
                _ => None,
            };
            if let Some(action) = action {
                let _ = self.view_action(action);
            }
            return;
        }
        if self.is_fullscreen() {
            match m.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    if let Some(fs) = self.fullscreen.as_mut() {
                        fs.end_thumb_drag();
                    }
                    let delta = if matches!(m.kind, MouseEventKind::ScrollUp) { -3 } else { 3 };
                    // a drag held in the transcript scrolls with the wheel and stays; the next
                    // drag event moves its head to the row then under the pointer
                    if self.select.transcript.is_some() && self.select.sel.is_some_and(|s| s.anchor.is_some()) {
                        let moved = self.select.scroll_transcript(delta);
                        if moved != 0 {
                            self.fullscreen_scroll_by(moved);
                        }
                        return;
                    }
                    if self.select.active() {
                        self.leave_select_mode();
                    }
                    self.fullscreen_scroll_by(delta);
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if self.fullscreen.as_ref().is_some_and(|fs| fs.hit_jump_pill(m.row, m.column)) {
                        if self.select.active() {
                            self.leave_select_mode();
                        }
                        if let Some(fs) = self.fullscreen.as_mut() {
                            fs.end_thumb_drag();
                        }
                        self.fullscreen_scroll_bottom();
                        return;
                    }
                    let width = self.width;
                    if self.fullscreen.as_mut().is_some_and(|fs| fs.grab_thumb(m.column, m.row, width)) {
                        if self.select.active() {
                            self.leave_select_mode();
                        }
                        return;
                    }
                    if let Some(fs) = self.fullscreen.as_mut() {
                        fs.clear_hold();
                    }
                    if !self.select.active() {
                        self.select.enter();
                    }
                    let transcript = self.fullscreen.as_ref().and_then(|fs| {
                        let rows = fs.last_rows.clone().filter(|_| (m.row as usize) < fs.last_viewport_h)?;
                        Some((rows, fs.last_top, fs.last_viewport_h))
                    });
                    match transcript {
                        Some((rows, top, vh)) => {
                            let pressed = self.block_at(m.row);
                            self.select.press_transcript(m, rows, top, vh, pressed);
                        }
                        None => {
                            let _ = self.select.on_mouse(m);
                        }
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    if self.fullscreen.as_mut().is_some_and(|fs| fs.drag_thumb(m.row)) {
                        return;
                    }
                    let moved = self.select.drag_edge_scroll(m.row);
                    if moved != 0 {
                        self.fullscreen_scroll_by(moved);
                    }
                    let _ = self.select.on_mouse(m);
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if self.fullscreen.as_mut().is_some_and(|fs| fs.end_thumb_drag()) {
                        return;
                    }
                    if self.select.on_mouse(m) {
                        if self.select.is_multi_cell() {
                            self.copy_selection();
                        } else {
                            // a click, unless what it pressed has moved from under the pointer
                            let pressed = self.select.transcript.as_ref().and_then(|doc| doc.pressed);
                            self.leave_select_mode();
                            if let Some((id, row)) = pressed.filter(|_| self.block_at(m.row) == pressed) {
                                self.activate_block(id, row, "mouse");
                            }
                        }
                    }
                }
                MouseEventKind::Moved => {
                    if let Some(fs) = self.fullscreen.as_mut() {
                        fs.end_thumb_drag();
                    }
                }
                _ => {}
            }
            return;
        }
        if self.select.on_mouse(m) {
            self.copy_selection();
        }
    }

    /// Copy the live-area selection, if there is one, and leave select mode (mouse release, or
    /// Ctrl+C while selecting —). `false` when nothing was selected.
    pub(in crate::app) fn copy_selection(&mut self) -> bool {
        let Some(text) = self.select.text(self.width) else { return false };
        self.leave_select_mode();
        if text.trim().is_empty() {
            return true;
        }
        let chars = text.chars().count();
        let bytes = text.len();
        let ui = self.ui.clone();
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = mare_binding::clipboard::copy(&text, &ui);
            let _ = app_tx.send(AppMsg::CopyResult { chars, bytes, result });
        });
        true
    }

    pub(in crate::app) fn handle_copy_result(
        &mut self,
        chars: usize,
        bytes: usize,
        result: std::result::Result<mare_binding::clipboard::Method, String>,
    ) {
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let (msg, level) = match result {
            // OSC 52 can't confirm the terminal accepted it
            Ok(mare_binding::clipboard::Method::Osc52) => {
                (tx.tr("Selection sent to the terminal clipboard (if the terminal allows it)").into_owned(), "info")
            }
            Ok(m) => (
                tx.trf(
                    "Copied the selection ({chars} chars, {method})",
                    &[("chars", &chars.to_string()), ("method", m.name())],
                ),
                "success",
            ),
            Err(e) => (tx.trf("Copy failed: {error}", &[("error", &e)]), "error"),
        };
        self.push_notice((msg, level.into(), mare_tui::render::clock_now()));
        self.emit("copy/completed", serde_json::json!({ "bytes": bytes, "target": "selection" }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(text: &str, anchor: (usize, usize), head: (usize, usize)) -> String {
        let (a, b) = Selection { anchor: Some(anchor), head: Some(head) }.range().unwrap();
        selection_text(&[Line::raw(text)], a, b, 20)
    }

    #[test]
    fn selection_includes_wide_glyphs_cut_at_either_end() {
        assert_eq!(copy("你好世界", (0, 0), (0, 6)), "你好世界", "drag ending on the left cell of 界");
        assert_eq!(copy("a😀b😀", (0, 2), (0, 3)), "😀b", "drag starting on the right cell of 😀");
        assert_eq!(copy("x😀b😀", (0, 1), (0, 4)), "😀b😀");
        let mut live = [Line::raw("你好世界")];
        highlight_selection(&mut live, (0, 0), (0, 6), 20);
        assert_eq!(live[0].plain(), "你好世界", "the highlight keeps the cut glyph instead of blanking it");
        assert!(live[0].spans.iter().all(|sp| sp.style.reverse), "all four glyphs are highlighted");
    }

    /// Soft-wrapped rows copy as the line they came from: a word wrap rejoins with one space, a
    /// hard-broken token with none, a hanging indent or gutter is dropped, and a wrapped code row
    /// keeps its own whitespace (only the card's padding goes). Ported from Codex
    /// codex-rs/tui/src/transcript_view/text_tests.rs:18-31; dim joins with `\n` (fullscreen.rs:1863).
    #[test]
    fn soft_wrapped_rows_copy_as_one_line() {
        let all = |rows: &[Line]| selection_text(rows, (0, 0), (rows.len() - 1, 40), 40);
        let prose: Vec<Line> = wrap_line_indent(&Line::raw("alpha beta gamma delta"), 12, &[Span::raw("  ")])
            .into_iter()
            .enumerate()
            .map(|(i, l)| l.prefixed(vec![Span::raw(if i == 0 { "● " } else { "  " })]))
            .collect();
        assert!(prose.len() > 1);
        assert_eq!(all(&prose), "● alpha beta gamma delta");
        let path = wrap_line(&Line::raw("/srv/a-very-long/path/name.txt"), 10);
        assert_eq!(all(&path), "/srv/a-very-long/path/name.txt");
        let mut cont = Line::raw("   world  ");
        cont.soft_wrap = Some(SoftWrap { space: false, indent: 3, pad: 1 });
        let code = [Line::raw(" 1 hello  "), cont, Line::raw("after")];
        assert_eq!(all(&code), " 1 hello world\nafter");
        // without a marker a row is still its own line
        assert_eq!(all(&[Line::raw("one"), Line::raw("two")]), "one\ntwo");
    }

    #[test]
    fn single_cell_and_reverse_drags_select_whole_wide_glyphs() {
        assert_eq!(copy("你好", (0, 1), (0, 1)), "你", "one cell of a CJK glyph copies the glyph");
        assert_eq!(copy("你好", (0, 2), (0, 2)), "好");
        assert_eq!(copy("你好世界", (0, 7), (0, 1)), "你好世界", "right-to-left drag snaps both ends");
    }
}
