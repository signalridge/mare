//! Position and splice helpers of the editor state kept when no TUI editor is attached.

use super::{EditorStateSnapshot, clamp_line_grapheme};

pub(super) fn headless_clamp_pos(text: &str, row: usize, col: usize) -> (usize, usize) {
    let lines: Vec<&str> = text.split('\n').collect();
    let r = row.min(lines.len().saturating_sub(1));
    let line = lines.get(r).copied().unwrap_or("");
    (r, clamp_line_grapheme(line, col))
}

pub(super) fn headless_pos_to_byte(text: &str, (row, col): (usize, usize)) -> usize {
    let mut offset = 0;
    for (idx, line) in text.split('\n').enumerate() {
        if idx == row {
            return offset + col.min(line.len());
        }
        offset += line.len() + 1;
    }
    text.len()
}

pub(super) fn headless_byte_to_pos(text: &str, byte_idx: usize) -> (usize, usize) {
    let clamped = byte_idx.min(text.len());
    let prefix = &text[..clamped];
    let row = prefix.matches('\n').count();
    let col = prefix.rsplit('\n').next().map_or(0, str::len);
    (row, col)
}

pub(super) fn headless_clear_selection(snap: &mut EditorStateSnapshot) {
    snap.selection = None;
    snap.anchor = None;
    snap.head = None;
    snap.selected_text = None;
}

pub(super) fn headless_selection_bytes(snap: &EditorStateSnapshot) -> (usize, usize) {
    if let Some((start, end)) = snap.selection {
        (headless_pos_to_byte(&snap.text, start), headless_pos_to_byte(&snap.text, end))
    } else {
        let p = headless_pos_to_byte(&snap.text, snap.cursor);
        (p, p)
    }
}

pub(super) fn headless_splice(snap: &mut EditorStateSnapshot, start_byte: usize, end_byte: usize, text: &str) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    snap.text.replace_range(start_byte..end_byte, &normalized);
    snap.cursor = headless_byte_to_pos(&snap.text, start_byte + normalized.len());
    headless_clear_selection(snap);
}
