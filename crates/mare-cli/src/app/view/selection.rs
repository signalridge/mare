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

/// Columns `[c0, c1)` of `row` within a selection from `start` to `end` (inclusive end column).
fn sel_cols(row: usize, start: (usize, usize), end: (usize, usize), width: usize) -> (usize, usize) {
    let c0 = if row == start.0 { start.1 } else { 0 };
    let c1 = if row == end.0 { end.1 + 1 } else { width };
    (c0, c1.max(c0))
}

/// The selected text of `live` (rows joined by newlines, trailing blanks trimmed).
fn selection_text(live: &[Line], start: (usize, usize), end: (usize, usize), width: usize) -> String {
    let mut out = vec![];
    for (row, line) in live.iter().enumerate().take(end.0 + 1).skip(start.0) {
        let (c0, c1) = sel_cols(row, start, end, width);
        out.push(slice_cells(line, c0, c1).plain().trim_end().to_string());
    }
    out.join("\n")
}

/// `live` with the selection drawn in reverse video.
pub(super) fn highlight_selection(live: &mut [Line], start: (usize, usize), end: (usize, usize), width: usize) {
    for (row, slot) in live.iter_mut().enumerate().take(end.0 + 1).skip(start.0) {
        let (c0, c1) = sel_cols(row, start, end, width);
        let line = &*slot;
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

impl App {
    pub(in crate::app) fn leave_select_mode(&mut self) {
        self.select = None;
        self.sel_live.clear();
        mare_tui::modes::set_mouse(false);
    }

    /// A mouse event in select mode: press anchors, drag extends, release copies the selection
    /// through the clipboard primitive (native / tmux / OSC 52, SPEC §6.5.2) and leaves the mode.
    pub(in crate::app) fn handle_mouse(&mut self, m: tty::MouseEvent) {
        use tty::{MouseButton, MouseEventKind};
        let Some(sel) = self.select.as_mut() else { return };
        // screen row (0-based) → live-area row
        let top = self.sel_top.max(1) - 1;
        let Some(row) = (m.row as usize).checked_sub(top) else { return };
        let row = row.min(self.sel_live.len().saturating_sub(1));
        let pos = (row, m.column as usize);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                sel.anchor = Some(pos);
                sel.head = Some(pos);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if sel.anchor.is_some() {
                    sel.head = Some(pos);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if sel.anchor.is_none() {
                    return;
                }
                sel.head = Some(pos);
                self.copy_selection();
            }
            _ => {}
        }
    }

    /// Copy the live-area selection, if there is one, and leave select mode (mouse release, or
    /// Ctrl+C while selecting — SPEC §6.8.1, jcode input.rs). `false` when nothing was selected.
    pub(in crate::app) fn copy_selection(&mut self) -> bool {
        let Some((a, b)) = self.select.and_then(|s| s.range()) else { return false };
        let text = selection_text(&self.sel_live, a, b, self.width);
        self.leave_select_mode();
        if text.trim().is_empty() {
            return true;
        }
        let bytes = text.len();
        let (msg, level) = match mare_binding::clipboard::copy(&text, &self.ui) {
            // OSC 52 can't confirm the terminal accepted it (SPEC §6.5.2: report honestly)
            Ok(mare_binding::clipboard::Method::Osc52) => {
                ("Selection sent to the terminal clipboard (if the terminal allows it)".to_string(), "info")
            }
            Ok(m) => (format!("Copied the selection ({} chars, {})", text.chars().count(), m.name()), "success"),
            Err(e) => (format!("Copy failed: {e}"), "error"),
        };
        self.notices.push((msg, level.into(), Instant::now()));
        self.emit("copy/done", serde_json::json!({ "bytes": bytes, "target": "selection" }));
        true
    }
}
