//! Multi-line input editor: grapheme-aware cursor, word ops, kill/yank, undo,
//! bracketed-paste folding and a rounded-box renderer that reports the real
//! terminal cursor position (so IME candidate windows land in the right spot).

use std::cell::{Cell, RefCell};
use std::ops::Range;

use crate::tty::{KeyCode, KeyEvent, KeyEventKind, Modifiers};
use unicode_segmentation::UnicodeSegmentation;

use super::style::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Changed,
    /// Enter pressed: carries the full text (paste placeholders expanded). The editor is cleared.
    Submit(String),
    HistoryPrev,
    HistoryNext,
    Unhandled,
}

#[derive(Clone, Debug)]
pub struct EditorRenderOpts {
    pub prompt: String,
    pub placeholder: String,
    /// Max visible content rows (0 = unlimited).
    pub max_height: usize,
    /// Theme slot (or color literal) for the border; defaults to "border".
    pub border_color: Option<String>,
}

impl Default for EditorRenderOpts {
    fn default() -> Self {
        Self { prompt: "❯ ".into(), placeholder: String::new(), max_height: 10, border_color: None }
    }
}

#[derive(Clone, Debug)]
pub struct EditorRender {
    pub lines: Vec<Line>,
    /// (row, col) of the terminal cursor relative to the first returned line.
    pub cursor: (u16, u16),
}

#[derive(Clone, Debug)]
struct Paste {
    token: String,
    content: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastOp {
    Other,
    Insert,
    Delete,
    /// A kill (Ctrl+K/U/W, Alt+D…): the next consecutive kill joins the same kill-ring entry.
    Kill,
    /// A yank (Ctrl+Y / Alt+Y): Alt+Y right after it swaps in the previous kill-ring entry.
    Yank,
}

// Word pieces after Codex `tui/src/bottom_pane/textarea.rs` (Apache-2.0): Unicode word bounds
// (UAX #29, so every CJK ideograph is its own word), each further split where it switches
// between ASCII punctuation separators and other text ("bar.baz" -> "bar", ".", "baz").
const WORD_SEPARATORS: &str = "`~!@#$%^&*()-=+[{]}\\|;:'\",.<>/?";

fn is_word_separator(ch: char) -> bool {
    WORD_SEPARATORS.contains(ch)
}

fn split_word_pieces(run: &str) -> Vec<(usize, &str)> {
    let mut pieces = Vec::new();
    for (segment_start, segment) in run.split_word_bound_indices() {
        let mut piece_start = 0;
        let mut chars = segment.char_indices();
        let Some((_, first)) = chars.next() else { continue };
        let mut in_sep = is_word_separator(first);
        for (idx, ch) in chars {
            let sep = is_word_separator(ch);
            if sep == in_sep {
                continue;
            }
            pieces.push((segment_start + piece_start, &segment[piece_start..idx]));
            piece_start = idx;
            in_sep = sep;
        }
        pieces.push((segment_start + piece_start, &segment[piece_start..]));
    }
    pieces
}

/// Start of the word before byte `col` of `line` (Codex `beginning_of_previous_word`).
fn prev_word_start(line: &str, col: usize) -> usize {
    let prefix = &line[..col];
    let Some((first_non_ws, ch)) = prefix.char_indices().rev().find(|&(_, c)| !c.is_whitespace()) else {
        return 0;
    };
    let run_start = prefix[..first_non_ws]
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let run_end = first_non_ws + ch.len_utf8();
    let mut pieces = split_word_pieces(&prefix[run_start..run_end]).into_iter().rev().peekable();
    let Some((piece_start, piece)) = pieces.next() else { return run_start };
    let mut start = run_start + piece_start;
    if piece.chars().all(is_word_separator) {
        while let Some((i, p)) = pieces.peek() {
            if !p.chars().all(is_word_separator) {
                break;
            }
            start = run_start + *i;
            pieces.next();
        }
    }
    start
}

/// End of the word at/after byte `col` of `line` (Codex `end_of_next_word`).
fn next_word_end(line: &str, col: usize) -> usize {
    let suffix = &line[col..];
    let Some(first_non_ws) = suffix.find(|c: char| !c.is_whitespace()) else { return line.len() };
    let run = &suffix[first_non_ws..];
    let run = &run[..run.find(char::is_whitespace).unwrap_or(run.len())];
    let mut pieces = split_word_pieces(run).into_iter().peekable();
    let Some((start, piece)) = pieces.next() else { return col + first_non_ws };
    let base = col + first_non_ws;
    let mut end = base + start + piece.len();
    if piece.chars().all(is_word_separator) {
        while let Some((i, p)) = pieces.peek() {
            if !p.chars().all(is_word_separator) {
                break;
            }
            end = base + *i + p.len();
            pieces.next();
        }
    }
    end
}

/// Tabs to spaces (tab stop 4), counting columns from `start_col` so a tab typed or pasted
/// mid-line still lands on the next stop.
fn expand_tabs_from(s: &str, start_col: usize) -> String {
    if !s.contains('\t') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    let mut col = start_col;
    for g in s.graphemes(true) {
        if g == "\t" {
            let n = 4 - (col % 4);
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push_str(g);
            col += grapheme_width(g);
        }
    }
    out
}

/// Cached wrap of one logical row: its text and width when computed, and the segments.
#[derive(Default)]
struct WrapRow {
    text: String,
    width: usize,
    segs: Vec<Range<usize>>,
    /// Width of the last segment, to decide the cursor-at-end extra row without re-measuring.
    last_w: usize,
}

pub struct Editor {
    lines: Vec<String>,
    row: usize,
    col: usize,
    pastes: Vec<Paste>,
    paste_counter: usize,
    /// Kill ring after pi `packages/tui/src/kill-ring.ts` (MIT): newest entry last.
    kill_ring: Vec<String>,
    /// Buffer state before the last yank, so Alt+Y can replace the yanked text.
    yank_base: Option<(Vec<String>, usize, usize)>,
    undo: Vec<(Vec<String>, usize, usize, u8)>,
    last_op: LastOp,
    /// `!` shell mode (SPEC §6.8): a `!` typed on an empty input enters it (a second one makes
    /// it `!!`, output kept out of the context); the marks are not in the buffer, the prompt
    /// shows them. `text()` / `raw_text()` put them back in front, so a submit is `!cmd`.
    shell: u8,
    /// Whether `!` on an empty input enters shell mode (the main input only, not dialogs).
    shell_enabled: bool,
    preferred_x: Option<usize>,
    /// The history entry last put in by `recall`: Up/Down keep browsing history only while the
    /// text still equals it and the cursor is at its start or end (or the input is empty).
    recalled: Option<String>,
    last_width: Cell<usize>,
    scroll: Cell<usize>,
    wrap: RefCell<Vec<WrapRow>>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            pastes: Vec::new(),
            paste_counter: 0,
            kill_ring: Vec::new(),
            yank_base: None,
            undo: Vec::new(),
            last_op: LastOp::Other,
            shell: 0,
            shell_enabled: false,
            preferred_x: None,
            recalled: None,
            last_width: Cell::new(0),
            scroll: Cell::new(0),
            wrap: RefCell::new(Vec::new()),
        }
    }

    // ------------------------------------------------------------------ text

    /// Raw buffer text (paste placeholders left as tokens), shell-mode marks in front.
    pub fn raw_text(&self) -> String {
        let mut out = "!".repeat(self.shell as usize);
        out.push_str(&self.lines.join("\n"));
        out
    }

    /// Let `!` on an empty input enter shell mode (the main input; dialogs keep a literal `!`).
    pub fn enable_shell_mode(&mut self) {
        self.shell_enabled = true;
    }

    /// 0: normal input; 1: `!` shell mode; 2: `!!` (output kept out of the context).
    pub fn shell_level(&self) -> u8 {
        self.shell
    }

    fn buffer_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// Buffer text with paste placeholders expanded to the pasted content. One pass over the
    /// placeholders' actual positions (Codex `expand_pending_pastes`), so pasted content that
    /// happens to contain another placeholder's text is never expanded a second time.
    pub fn text(&self) -> String {
        if self.pastes.is_empty() {
            return self.raw_text();
        }
        let mut out = "!".repeat(self.shell as usize);
        for (r, line) in self.lines.iter().enumerate() {
            if r > 0 {
                out.push('\n');
            }
            let mut pos = 0;
            for (range, idx) in self.tokens(r) {
                out.push_str(&line[pos..range.start]);
                out.push_str(&self.pastes[idx].content);
                pos = range.end;
            }
            out.push_str(&line[pos..]);
        }
        out
    }

    pub fn set_text(&mut self, text: &str) {
        self.snapshot();
        // a `!cmd` (history, a queued message given back) comes back in shell mode
        let mut text = text;
        self.shell = 0;
        while self.shell_enabled && self.shell < 2 && text.starts_with('!') {
            self.shell += 1;
            text = &text[1..];
        }
        self.lines = normalize_newlines(text).split('\n').map(|l| expand_tabs_from(l, 0)).collect();
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
        self.preferred_x = None;
        self.last_op = LastOp::Other;
        self.recalled = None;
    }

    /// Put a history entry in the input. Up-recall leaves the cursor at the start (so the next
    /// Up keeps going back, pi), Down-recall at the end; either way the next Up/Down keeps
    /// browsing while the text is unchanged and the cursor stays at that start/end (Codex).
    pub fn recall(&mut self, text: &str, at_start: bool) {
        self.set_text(text);
        if at_start {
            self.row = 0;
            self.col = 0;
        }
        self.recalled = Some(self.raw_text());
    }

    /// Whether Up/Down should browse history instead of moving the cursor (Codex
    /// `should_handle_navigation`): empty input, or the untouched recalled entry with the cursor
    /// at its very start or end.
    fn history_gate(&self) -> bool {
        if self.is_empty() {
            return true;
        }
        let last = self.lines.len() - 1;
        let at_edge = (self.row == 0 && self.col == 0) || (self.row == last && self.col == self.lines[last].len());
        at_edge && self.recalled.as_deref().is_some_and(|r| r == self.raw_text())
    }

    pub fn clear(&mut self) {
        self.shell = 0;
        self.lines = vec![String::new()];
        self.row = 0;
        self.col = 0;
        self.pastes.clear();
        self.preferred_x = None;
        self.last_op = LastOp::Other;
        self.recalled = None;
        self.yank_base = None;
        self.scroll.set(0);
    }

    /// Clear, but as one undoable edit: undo brings the text back (Ctrl+C on a draft, SPEC
    /// §6.8.1). Paste contents stay, so restored placeholders still expand.
    pub fn clear_undoable(&mut self) {
        if self.is_empty() {
            return;
        }
        self.snapshot();
        let pastes = std::mem::take(&mut self.pastes);
        self.clear();
        self.pastes = pastes;
    }

    pub fn is_empty(&self) -> bool {
        self.shell == 0 && self.buffer_empty()
    }

    /// (logical row, byte column within that row).
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn insert_str(&mut self, s: &str) {
        let s = normalize_newlines(s);
        let mut parts = s.split('\n');
        let first = parts.next().unwrap_or("");
        let start_col = str_width(&self.lines[self.row][..self.col]);
        let first = expand_tabs_from(first, start_col);
        let line = &mut self.lines[self.row];
        let tail = line.split_off(self.col);
        line.push_str(&first);
        self.col = line.len();
        for part in parts {
            let part = expand_tabs_from(part, 0);
            self.col = part.len();
            self.lines.insert(self.row + 1, part);
            self.row += 1;
        }
        self.lines[self.row].push_str(&tail);
        self.preferred_x = None;
    }

    // --------------------------------------------------------------- tokens

    /// Placeholder occurrences on a row, in order, without overlaps: (byte range, paste index).
    /// A placeholder that appears twice (yanked back after a kill) expands to the same content.
    fn tokens(&self, row: usize) -> Vec<(Range<usize>, usize)> {
        let line = &self.lines[row];
        let mut out = Vec::new();
        if self.pastes.is_empty() {
            return out;
        }
        for (idx, p) in self.pastes.iter().enumerate() {
            let mut from = 0;
            while let Some(i) = line[from..].find(&p.token) {
                let s = from + i;
                out.push((s..s + p.token.len(), idx));
                from = s + p.token.len();
            }
        }
        out.sort_by_key(|(r, _)| (r.start, std::cmp::Reverse(r.end)));
        let mut end = 0;
        out.retain(|(r, _)| {
            let keep = r.start >= end;
            if keep {
                end = r.end;
            }
            keep
        });
        out
    }

    fn token_ranges(&self, row: usize) -> Vec<Range<usize>> {
        self.tokens(row).into_iter().map(|(r, _)| r).collect()
    }

    /// Token that the cursor is strictly inside or immediately after (start < col <= end).
    fn token_ending_at(&self, row: usize, col: usize) -> Option<Range<usize>> {
        self.token_ranges(row).into_iter().find(|r| r.start < col && col <= r.end)
    }

    /// Token that the cursor is at or inside (start <= col < end).
    fn token_starting_at(&self, row: usize, col: usize) -> Option<Range<usize>> {
        self.token_ranges(row).into_iter().find(|r| r.start <= col && col < r.end)
    }

    fn snap_out_of_token(&self, row: usize, col: usize) -> usize {
        match self.token_ranges(row).into_iter().find(|r| r.start < col && col < r.end) {
            Some(r) => r.start,
            None => col,
        }
    }

    // ------------------------------------------------------------- movement

    fn prev_boundary(&self, row: usize, col: usize) -> usize {
        if let Some(r) = self.token_ending_at(row, col) {
            return r.start;
        }
        self.lines[row][..col].grapheme_indices(true).next_back().map(|(i, _)| i).unwrap_or(0)
    }

    fn next_boundary(&self, row: usize, col: usize) -> usize {
        if let Some(r) = self.token_starting_at(row, col) {
            return r.end;
        }
        let line = &self.lines[row];
        line[col..].graphemes(true).next().map(|g| col + g.len()).unwrap_or(col)
    }

    fn word_left(&self, row: usize, col: usize) -> usize {
        let pos = prev_word_start(&self.lines[row], col);
        self.snap_out_of_token(row, pos)
    }

    fn word_right(&self, row: usize, col: usize) -> usize {
        let pos = next_word_end(&self.lines[row], col);
        match self.token_ranges(row).into_iter().find(|r| r.start < pos && pos < r.end) {
            Some(r) => r.end,
            None => pos,
        }
    }

    fn move_left(&mut self) {
        if self.col > 0 {
            self.col = self.prev_boundary(self.row, self.col);
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].len();
        }
    }

    fn move_right(&mut self) {
        if self.col < self.lines[self.row].len() {
            self.col = self.next_boundary(self.row, self.col);
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    fn move_word_left(&mut self) {
        if self.col == 0 {
            self.move_left();
        } else {
            self.col = self.word_left(self.row, self.col);
        }
    }

    fn move_word_right(&mut self) {
        if self.col >= self.lines[self.row].len() {
            self.move_right();
        } else {
            self.col = self.word_right(self.row, self.col);
        }
    }

    // ---------------------------------------------------------------- edits

    fn snapshot(&mut self) {
        self.undo.push((self.lines.clone(), self.row, self.col, self.shell));
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
    }

    fn begin(&mut self, op: LastOp) {
        if op == LastOp::Other || op != self.last_op {
            self.snapshot();
        }
        self.last_op = op;
    }

    fn delete_range(&mut self, row: usize, range: Range<usize>) -> String {
        let removed: String = self.lines[row].drain(range.clone()).collect();
        self.col = range.start;
        removed
    }

    fn backspace(&mut self) -> bool {
        if self.col > 0 {
            let start = self.prev_boundary(self.row, self.col);
            self.delete_range(self.row, start..self.col);
            true
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].push_str(&line);
            true
        } else {
            false
        }
    }

    fn delete_forward(&mut self) -> bool {
        if self.col < self.lines[self.row].len() {
            let end = self.next_boundary(self.row, self.col);
            self.delete_range(self.row, self.col..end);
            true
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            true
        } else {
            false
        }
    }

    fn insert_newline(&mut self) {
        self.begin(LastOp::Other);
        self.insert_str("\n");
    }

    fn undo(&mut self) -> bool {
        if let Some((lines, row, col, shell)) = self.undo.pop() {
            self.lines = lines;
            self.shell = shell;
            self.row = row.min(self.lines.len() - 1);
            self.col = col.min(self.lines[self.row].len());
            self.last_op = LastOp::Other;
            true
        } else {
            false
        }
    }

    /// Delete `range` of the current row into the kill ring. Consecutive kills accumulate
    /// into one entry (backward kills prepend, forward kills append), after pi `editor.ts`.
    fn kill_range(&mut self, range: Range<usize>, backward: bool) {
        let accumulate = self.last_op == LastOp::Kill;
        self.begin(LastOp::Other);
        let text = self.delete_range(self.row, range);
        self.push_kill(text, backward, accumulate);
        self.last_op = LastOp::Kill;
    }

    fn push_kill(&mut self, text: String, backward: bool, accumulate: bool) {
        if text.is_empty() {
            return;
        }
        match self.kill_ring.last_mut() {
            Some(last) if accumulate => {
                if backward {
                    last.insert_str(0, &text);
                } else {
                    last.push_str(&text);
                }
            }
            _ => {
                self.kill_ring.push(text);
                if self.kill_ring.len() > 30 {
                    self.kill_ring.remove(0);
                }
            }
        }
    }

    /// Ctrl+Y: insert the newest kill.
    fn yank(&mut self) -> EditorAction {
        let Some(text) = self.kill_ring.last().cloned() else { return EditorAction::None };
        self.begin(LastOp::Other);
        self.yank_base = Some((self.lines.clone(), self.row, self.col));
        self.insert_str(&text);
        self.last_op = LastOp::Yank;
        EditorAction::Changed
    }

    /// Alt+Y right after a yank: replace the yanked text with the next older kill (pi `yankPop`).
    fn yank_pop(&mut self) -> EditorAction {
        if self.last_op != LastOp::Yank || self.kill_ring.len() < 2 {
            return EditorAction::None;
        }
        let Some((lines, row, col)) = self.yank_base.clone() else { return EditorAction::None };
        let newest = self.kill_ring.pop().expect("len >= 2");
        self.kill_ring.insert(0, newest);
        self.lines = lines;
        self.row = row;
        self.col = col;
        let text = self.kill_ring.last().cloned().unwrap_or_default();
        self.insert_str(&text);
        self.last_op = LastOp::Yank;
        EditorAction::Changed
    }

    // ----------------------------------------------------------- key input

    pub fn handle_key(&mut self, ev: KeyEvent) -> EditorAction {
        if ev.kind == KeyEventKind::Release {
            return EditorAction::None;
        }
        let m = ev.modifiers;
        let ctrl = m.contains(Modifiers::CONTROL);
        let alt = m.contains(Modifiers::ALT);
        let shift = m.contains(Modifiers::SHIFT);
        let plain = !ctrl && !alt;

        let vertical = matches!(ev.code, KeyCode::Up | KeyCode::Down);
        if !vertical {
            self.preferred_x = None;
        }

        let action = match ev.code {
            KeyCode::Enter if shift || alt => {
                self.insert_newline();
                EditorAction::Changed
            }
            KeyCode::Char('j') if ctrl && !alt => {
                self.insert_newline();
                EditorAction::Changed
            }
            KeyCode::Enter if !ctrl => {
                if self.col > 0 && self.lines[self.row][..self.col].ends_with('\\') {
                    self.begin(LastOp::Other);
                    self.delete_range(self.row, self.col - 1..self.col);
                    self.insert_str("\n");
                    EditorAction::Changed
                } else {
                    let text = self.text();
                    self.snapshot();
                    self.clear();
                    EditorAction::Submit(text)
                }
            }
            KeyCode::Left if ctrl || alt => {
                self.move_word_left();
                EditorAction::None
            }
            KeyCode::Right if ctrl || alt => {
                self.move_word_right();
                EditorAction::None
            }
            KeyCode::Char('b') if alt && !ctrl => {
                self.move_word_left();
                EditorAction::None
            }
            KeyCode::Char('f') if alt && !ctrl => {
                self.move_word_right();
                EditorAction::None
            }
            KeyCode::Left if plain => {
                self.move_left();
                EditorAction::None
            }
            KeyCode::Right if plain => {
                self.move_right();
                EditorAction::None
            }
            KeyCode::Char('b') if ctrl && !alt => {
                self.move_left();
                EditorAction::None
            }
            KeyCode::Char('f') if ctrl && !alt => {
                self.move_right();
                EditorAction::None
            }
            KeyCode::Home => {
                self.col = 0;
                EditorAction::None
            }
            KeyCode::Char('a') if ctrl && !alt => {
                self.col = 0;
                EditorAction::None
            }
            KeyCode::End => {
                self.col = self.lines[self.row].len();
                EditorAction::None
            }
            KeyCode::Char('e') if ctrl && !alt => {
                self.col = self.lines[self.row].len();
                EditorAction::None
            }
            KeyCode::Up if !ctrl && !alt => self.move_vertical(-1),
            KeyCode::Down if !ctrl && !alt => self.move_vertical(1),
            KeyCode::Char('p') if ctrl && !alt => self.move_vertical(-1),
            KeyCode::Char('n') if ctrl && !alt => self.move_vertical(1),
            KeyCode::Backspace if alt || ctrl => self.delete_word_back(),
            KeyCode::Char('w') if ctrl && !alt => self.delete_word_back(),
            KeyCode::Char('h') if ctrl && !alt => {
                self.begin(LastOp::Delete);
                if self.backspace() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Backspace if self.shell > 0 && self.buffer_empty() => {
                self.snapshot();
                self.shell -= 1;
                EditorAction::Changed
            }
            KeyCode::Backspace => {
                self.begin(LastOp::Delete);
                if self.backspace() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Delete if alt || ctrl => self.delete_word_forward(),
            KeyCode::Char('d') if alt && !ctrl => self.delete_word_forward(),
            KeyCode::Delete => {
                self.begin(LastOp::Delete);
                if self.delete_forward() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Char('d') if ctrl && !alt => {
                if self.is_empty() {
                    EditorAction::Unhandled
                } else {
                    self.begin(LastOp::Delete);
                    if self.delete_forward() { EditorAction::Changed } else { EditorAction::None }
                }
            }
            KeyCode::Char('u') if ctrl && !alt => {
                if self.col == 0 {
                    EditorAction::None
                } else {
                    self.kill_range(0..self.col, true);
                    EditorAction::Changed
                }
            }
            KeyCode::Char('k') if ctrl && !alt => {
                let len = self.lines[self.row].len();
                if self.col < len {
                    self.kill_range(self.col..len, false);
                    EditorAction::Changed
                } else if self.row + 1 < self.lines.len() {
                    let accumulate = self.last_op == LastOp::Kill;
                    self.begin(LastOp::Other);
                    self.delete_forward();
                    self.push_kill("\n".into(), false, accumulate);
                    self.last_op = LastOp::Kill;
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('y') if ctrl && !alt => self.yank(),
            KeyCode::Char('y') if alt && !ctrl => self.yank_pop(),
            KeyCode::Char('z') if ctrl && !alt => {
                if self.undo() {
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('_') if ctrl => {
                if self.undo() {
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('!') if plain && self.shell_enabled && self.shell < 2 && self.buffer_empty() => {
                self.snapshot();
                self.last_op = LastOp::Other;
                self.shell += 1;
                EditorAction::Changed
            }
            KeyCode::Char(c) if plain => {
                // fish/pi-style undo units: whitespace starts a new unit, so one undo removes the
                // last word together with the space before it (pi `insertCharacter`)
                if c.is_whitespace() || self.last_op != LastOp::Insert {
                    self.snapshot();
                }
                self.last_op = LastOp::Insert;
                let mut buf = [0u8; 4];
                self.insert_str(c.encode_utf8(&mut buf));
                EditorAction::Changed
            }
            _ => EditorAction::Unhandled,
        };
        if !matches!(action, EditorAction::Changed) && action != EditorAction::Unhandled {
            // movement breaks undo coalescing
            if !matches!(ev.code, KeyCode::Char(_)) || ctrl || alt {
                self.last_op = LastOp::Other;
            }
        }
        action
    }

    fn delete_word_back(&mut self) -> EditorAction {
        if self.col == 0 {
            self.begin(LastOp::Delete);
            return if self.backspace() { EditorAction::Changed } else { EditorAction::None };
        }
        let start = match self.token_ending_at(self.row, self.col) {
            Some(r) => r.start,
            None => self.word_left(self.row, self.col),
        };
        self.kill_range(start..self.col, true);
        EditorAction::Changed
    }

    fn delete_word_forward(&mut self) -> EditorAction {
        let end = self.word_right(self.row, self.col);
        if end > self.col {
            self.kill_range(self.col..end, false);
            EditorAction::Changed
        } else {
            EditorAction::None
        }
    }

    /// Bracketed paste. Large pastes collapse into an atomic placeholder token. A pasted Tab
    /// becomes two spaces wherever it sits (SPEC §6.8), not a jump to the next tab stop.
    pub fn handle_paste(&mut self, text: &str) {
        let norm = normalize_newlines(text).replace('\t', "  ");
        let nlines = norm.split('\n').count();
        self.begin(LastOp::Other);
        if nlines > 10 || norm.chars().count() > 800 {
            self.paste_counter += 1;
            let token = format!("[Pasted text #{} +{} lines]", self.paste_counter, nlines);
            self.pastes.push(Paste { token: token.clone(), content: norm });
            self.insert_str(&token);
        } else {
            self.insert_str(&norm);
        }
        self.last_op = LastOp::Other;
    }

    /// Insert an atomic placeholder (deleted as a whole, expanded to `content` by `text()`).
    /// Used for `[Image #N]` attachment markers.
    pub fn insert_token(&mut self, token: &str, content: &str) {
        self.begin(LastOp::Other);
        self.pastes.push(Paste { token: token.to_string(), content: content.to_string() });
        self.insert_str(token);
        self.last_op = LastOp::Other;
    }

    /// Whitespace-delimited token before the cursor on the current line: (byte start, token).
    /// An unclosed `@"path with spaces` (the quoted file reference) is one token.
    pub fn current_token(&self) -> Option<(usize, String)> {
        let line = &self.lines[self.row];
        let before = &line[..self.col];
        if let Some(q) = before.rfind("@\"")
            && (q == 0 || before[..q].ends_with(char::is_whitespace))
            && !before[q + 2..].contains('"')
        {
            return Some((q, before[q..].to_string()));
        }
        let start =
            before.rfind(char::is_whitespace).map(|i| i + before[i..].chars().next().unwrap().len_utf8()).unwrap_or(0);
        if start == self.col {
            return None;
        }
        Some((start, before[start..].to_string()))
    }

    /// Replace the token before the cursor with `s` (cursor ends after it).
    pub fn replace_current_token(&mut self, s: &str) {
        let start = self.current_token().map(|(st, _)| st).unwrap_or(self.col);
        self.begin(LastOp::Other);
        self.delete_range(self.row, start..self.col);
        self.insert_str(s);
    }

    // ------------------------------------------------------------- layout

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
    fn visual_rows(&self, w: usize) -> Vec<(usize, Range<usize>)> {
        let mut cache = self.wrap.borrow_mut();
        cache.resize_with(self.lines.len(), WrapRow::default);
        let mut out = Vec::new();
        for (r, line) in self.lines.iter().enumerate() {
            let c = &mut cache[r];
            if c.width != w || c.text != *line || c.segs.is_empty() {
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

    fn cursor_visual(&self, rows: &[(usize, Range<usize>)]) -> (usize, usize) {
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

    fn content_width(&self, total: usize, prompt_w: usize) -> usize {
        total.saturating_sub(4 + prompt_w).max(1)
    }

    fn move_vertical(&mut self, dir: i32) -> EditorAction {
        if self.history_gate() {
            return if dir < 0 { EditorAction::HistoryPrev } else { EditorAction::HistoryNext };
        }
        let w = match self.last_width.get() {
            0 => 76,
            w => w,
        };
        let rows = self.visual_rows(w);
        let (v, x) = self.cursor_visual(&rows);
        let target = if dir < 0 {
            if v == 0 {
                // already on the top row of a draft: jump to its start (pi `moveToLineStart`)
                self.col = 0;
                return EditorAction::None;
            }
            v - 1
        } else {
            if v + 1 >= rows.len() {
                self.col = self.lines[self.row].len();
                return EditorAction::None;
            }
            v + 1
        };
        let want = *self.preferred_x.get_or_insert(x);
        let (r, seg) = rows[target].clone();
        let line = &self.lines[r];
        let mut col = seg.start;
        let mut acc = 0;
        for (i, g) in line[seg.clone()].grapheme_indices(true) {
            let gw = grapheme_width(g);
            if acc + gw > want {
                break;
            }
            acc += gw;
            col = seg.start + i + g.len();
        }
        // Don't land at a segment end that belongs to the next segment, unless it's the line end.
        let is_last_seg = rows.get(target + 1).is_none_or(|(nr, _)| *nr != r);
        if !is_last_seg && col == seg.end && col > seg.start {
            col = line[seg.start..col]
                .grapheme_indices(true)
                .next_back()
                .map(|(i, _)| seg.start + i)
                .unwrap_or(seg.start);
        }
        self.row = r;
        self.col = self.snap_out_of_token(r, col);
        EditorAction::None
    }

    // ------------------------------------------------------------- render

    pub fn render(&self, width: usize, theme: &Theme, opts: &EditorRenderOpts) -> EditorRender {
        let width = width.max(8);
        let border = theme.fg(opts.border_color.as_deref().unwrap_or("border"));
        let accent = theme.fg("accent");
        let prompt_w = str_width(&opts.prompt);
        let cw = self.content_width(width, prompt_w);
        self.last_width.set(cw);

        let rows = self.visual_rows(cw);
        let (cv, cx) = self.cursor_visual(&rows);
        let total = rows.len();
        let max = if opts.max_height == 0 { total } else { opts.max_height.min(total) };
        let mut scroll = self.scroll.get();
        if cv < scroll {
            scroll = cv;
        }
        if cv >= scroll + max {
            scroll = cv + 1 - max;
        }
        scroll = scroll.min(total - max);
        self.scroll.set(scroll);

        let mut lines = Vec::with_capacity(max + 2);
        let mut top = Line::default();
        top.push_str("╭", border);
        top.push_str(&"─".repeat(width - 2), border);
        top.push_str("╮", border);
        lines.push(top);

        let placeholder_style = theme.fg("dim");
        let token_style = theme.fg("muted");
        let indent = " ".repeat(prompt_w);
        for (vi, (r, seg)) in rows.iter().enumerate().skip(scroll).take(max) {
            let mut l = Line::default();
            l.push_str("│ ", border);
            if vi == 0 {
                l.push_str(&opts.prompt, accent);
            } else {
                l.push_str(&indent, Style::default());
            }
            let content: Line = if self.buffer_empty() {
                Line::styled(truncate_str(&opts.placeholder, cw, "…"), placeholder_style)
            } else {
                self.styled_segment(*r, seg.clone(), token_style)
            };
            let used = content.width();
            l.spans.extend(content.spans);
            if used < cw {
                l.push_str(&" ".repeat(cw - used), Style::default());
            }
            l.push_str(" │", border);
            lines.push(l);
        }

        let mut bottom = Line::default();
        bottom.push_str("╰", border);
        bottom.push_str(&"─".repeat(width - 2), border);
        bottom.push_str("╯", border);
        lines.push(bottom);

        let crow = 1 + (cv - scroll);
        let ccol = 2 + prompt_w + cx.min(cw);
        EditorRender { lines, cursor: (crow as u16, ccol as u16) }
    }

    fn styled_segment(&self, row: usize, seg: Range<usize>, token_style: Style) -> Line {
        let line = &self.lines[row];
        let mut out = Line::default();
        let mut pos = seg.start;
        for t in self.token_ranges(row) {
            if t.end <= seg.start || t.start >= seg.end {
                continue;
            }
            let ts = t.start.max(seg.start);
            let te = t.end.min(seg.end);
            if ts > pos {
                out.push_str(&line[pos..ts], Style::default());
            }
            out.push_str(&line[ts..te], token_style);
            pos = te;
        }
        if pos < seg.end {
            out.push_str(&line[pos..seg.end], Style::default());
        }
        out
    }
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), Modifiers::CONTROL)
    }
    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::ALT)
    }
    fn typ(e: &mut Editor, s: &str) {
        for c in s.chars() {
            e.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn cjk_and_emoji_cursor() {
        let mut e = Editor::new();
        typ(&mut e, "中文👍🏽x");
        assert_eq!(e.cursor(), (0, "中文👍🏽x".len()));
        e.handle_key(key(KeyCode::Left));
        e.handle_key(key(KeyCode::Left)); // skin-toned emoji is one grapheme
        assert_eq!(e.cursor(), (0, "中文".len()));
        e.handle_key(key(KeyCode::Backspace));
        assert_eq!(e.raw_text(), "中👍🏽x");
        e.handle_key(key(KeyCode::Delete));
        assert_eq!(e.raw_text(), "中x");
    }

    #[test]
    fn word_ops() {
        let mut e = Editor::new();
        typ(&mut e, "foo bar.baz qux");
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "foo bar.baz ".len());
        e.handle_key(alt(KeyCode::Char('b')));
        assert_eq!(e.cursor().1, "foo bar.".len());
        e.handle_key(KeyEvent::new(KeyCode::Right, Modifiers::CONTROL));
        assert_eq!(e.cursor().1, "foo bar.baz".len());
        e.handle_key(ctrl('w'));
        assert_eq!(e.raw_text(), "foo bar. qux");
        e.handle_key(ctrl('e'));
        e.handle_key(ctrl('y'));
        assert_eq!(e.raw_text(), "foo bar. quxbaz");
        e.handle_key(ctrl('a'));
        e.handle_key(ctrl('k'));
        assert_eq!(e.raw_text(), "");
        e.handle_key(ctrl('z'));
        assert_eq!(e.raw_text(), "foo bar. quxbaz");
        typ(&mut e, "x");
        e.handle_key(ctrl('u'));
        assert_eq!(e.raw_text(), "foo bar. quxbaz");
    }

    #[test]
    fn backslash_enter_and_submit() {
        let mut e = Editor::new();
        typ(&mut e, "a\\");
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorAction::Changed);
        typ(&mut e, "b");
        assert_eq!(e.raw_text(), "a\nb");
        e.handle_key(KeyEvent::new(KeyCode::Enter, Modifiers::SHIFT));
        typ(&mut e, "c");
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorAction::Submit("a\nb\nc".into()));
        assert!(e.is_empty());
    }

    #[test]
    fn history_signals() {
        let mut e = Editor::new();
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::HistoryPrev);
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::HistoryNext);
        // a typed (not recalled) draft: Up/Down move the cursor and never leave the draft
        e.set_text("one\ntwo");
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.cursor(), (0, 3));
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.cursor(), (0, 0), "top row: Up jumps to the start");
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None, "draft gate: no history");
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::None);
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::None);
        assert_eq!(e.cursor(), (1, 3), "bottom row: Down jumps to the end");
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::None);
    }

    #[test]
    fn bang_on_an_empty_input_enters_shell_mode() {
        let mut e = Editor::new();
        typ(&mut e, "!");
        assert_eq!((e.shell_level(), e.raw_text()), (0, "!".into()), "off unless enabled (dialogs)");
        let mut e = Editor::new();
        e.enable_shell_mode();
        typ(&mut e, "!");
        assert_eq!(e.shell_level(), 1);
        assert!(!e.is_empty() && e.raw_text() == "!", "the mark counts as input");
        typ(&mut e, "!ls !x");
        assert_eq!(e.shell_level(), 2, "a second `!` first: `!!`");
        assert_eq!(e.raw_text(), "!!ls !x", "later `!`s are text");
        // Backspace on the empty line leaves one level at a time; undo brings it back
        e.clear();
        typ(&mut e, "!!");
        e.handle_key(key(KeyCode::Backspace));
        assert_eq!(e.shell_level(), 1);
        e.handle_key(key(KeyCode::Backspace));
        assert!(e.is_empty());
        e.handle_key(ctrl('_'));
        assert_eq!(e.shell_level(), 1);
        // a submit is the `!cmd`; set_text / recall of one comes back in shell mode
        typ(&mut e, "echo hi");
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorAction::Submit("!echo hi".into()));
        assert_eq!(e.shell_level(), 0);
        e.recall("!!git status", true);
        assert_eq!((e.shell_level(), e.raw_text()), (2, "!!git status".into()));
        e.clear_undoable();
        assert!(e.is_empty());
        e.handle_key(ctrl('_'));
        assert_eq!(e.text(), "!!git status");
    }

    #[test]
    fn multiline_history_recall_gate() {
        let mut e = Editor::new();
        // Up-recall of a multi-line entry: cursor at the start, the next Up keeps browsing
        e.recall("first\nsecond\nthird", true);
        assert_eq!(e.cursor(), (0, 0));
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::HistoryPrev);
        // Down-recall: cursor at the end, Down keeps browsing
        e.recall("a\nb", false);
        assert_eq!(e.cursor(), (1, 1));
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::HistoryNext);
        // moving into the middle of the entry: Up/Down move within it
        e.recall("first\nsecond\nthird", true);
        e.handle_key(key(KeyCode::Right));
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::None);
        assert_eq!(e.cursor().0, 1);
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.cursor(), (0, 0));
        // back at the start of the untouched entry: history again
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::HistoryPrev);
        // an edited entry is a draft: no history even at the edges
        e.recall("abc", false);
        typ(&mut e, "d");
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.raw_text(), "abcd");
    }

    #[test]
    fn tabs_expand_on_insert_and_set_text() {
        let mut e = Editor::new();
        e.set_text("a\tb\n\tc");
        assert_eq!(e.raw_text(), "a   b\n    c");
        e.clear();
        typ(&mut e, "ab");
        e.insert_str("\tx\n\ty");
        // the first tab counts from the cursor's column: "ab" + 2 spaces to the stop at 4
        assert_eq!(e.raw_text(), "ab  x\n    y");
        // a typed Tab key is the app's (completion), not text
        assert_eq!(e.handle_key(key(KeyCode::Tab)), EditorAction::Unhandled);
        // CJK counts two columns toward the tab stop
        e.clear();
        e.insert_str("中\tz");
        assert_eq!(e.raw_text(), "中  z");
        // rendering aligns: every rendered row keeps the box width
        let th = Theme::default();
        let r = e.render(20, &th, &EditorRenderOpts::default());
        assert!(r.lines.iter().all(|l| l.width() == 20));
        assert!(!r.lines.iter().any(|l| l.plain().contains('\t')));
    }

    #[test]
    fn cjk_word_motion() {
        // every ideograph is its own word (Unicode word bounds), punctuation splits words
        let mut e = Editor::new();
        typ(&mut e, "你好世界 foo.bar");
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "你好世界 foo.".len());
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "你好世界 foo".len());
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "你好世界 ".len());
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "你好世".len());
        e.handle_key(alt(KeyCode::Left));
        assert_eq!(e.cursor().1, "你好".len());
        e.handle_key(KeyEvent::new(KeyCode::Right, Modifiers::CONTROL));
        assert_eq!(e.cursor().1, "你好世".len());
        e.handle_key(ctrl('w'));
        assert_eq!(e.raw_text(), "你好界 foo.bar");
        // Japanese kana/kanji and Hangul: word motion never splits a grapheme
        e.set_text("日本語テキスト 한국어");
        for _ in 0..10 {
            e.handle_key(alt(KeyCode::Left));
            let (_, c) = e.cursor();
            assert!(e.raw_text().is_char_boundary(c));
        }
        assert_eq!(e.cursor().1, 0);
    }

    #[test]
    fn kill_ring_accumulates_and_yank_pops() {
        let mut e = Editor::new();
        typ(&mut e, "one two three");
        // consecutive backward kills join into one entry
        e.handle_key(ctrl('w'));
        e.handle_key(ctrl('w'));
        assert_eq!(e.raw_text(), "one ");
        e.handle_key(ctrl('y'));
        assert_eq!(e.raw_text(), "one two three");
        // a movement breaks accumulation: a new entry
        e.handle_key(ctrl('a'));
        e.handle_key(alt(KeyCode::Char('d')));
        assert_eq!(e.raw_text(), " two three");
        e.handle_key(ctrl('e'));
        e.handle_key(ctrl('y'));
        assert_eq!(e.raw_text(), " two threeone");
        // Alt+Y right after a yank swaps in the older entry, and cycles
        e.handle_key(alt(KeyCode::Char('y')));
        assert_eq!(e.raw_text(), " two threetwo three");
        e.handle_key(alt(KeyCode::Char('y')));
        assert_eq!(e.raw_text(), " two threeone");
        // not after a yank: Alt+Y does nothing
        e.handle_key(key(KeyCode::Left));
        assert_eq!(e.handle_key(alt(KeyCode::Char('y'))), EditorAction::None);
        // forward kills append: Ctrl+K at line end joins the next line into the same entry
        let mut e = Editor::new();
        e.set_text("ab\ncd");
        e.handle_key(key(KeyCode::Up));
        e.handle_key(ctrl('a'));
        e.handle_key(ctrl('k'));
        e.handle_key(ctrl('k'));
        e.handle_key(ctrl('k'));
        assert_eq!(e.raw_text(), "");
        e.handle_key(ctrl('y'));
        assert_eq!(e.raw_text(), "ab\ncd");
    }

    #[test]
    fn undo_by_words() {
        let mut e = Editor::new();
        typ(&mut e, "hello big world");
        e.handle_key(ctrl('z'));
        assert_eq!(e.raw_text(), "hello big");
        e.handle_key(ctrl('z'));
        assert_eq!(e.raw_text(), "hello");
        e.handle_key(ctrl('z'));
        assert_eq!(e.raw_text(), "");
        // a movement in between starts a new unit even mid-word
        typ(&mut e, "abc");
        e.handle_key(key(KeyCode::Left));
        typ(&mut e, "X");
        e.handle_key(ctrl('z'));
        assert_eq!(e.raw_text(), "abc");
    }

    #[test]
    fn paste_placeholders_expand_by_position() {
        let big = |tag: &str| (0..12).map(|i| format!("{tag}{i}\n")).collect::<String>();
        let mut e = Editor::new();
        // pasted content that contains the next placeholder's text is not expanded twice
        let tricky = format!("{}[Pasted text #2 +13 lines]", big("x"));
        e.handle_paste(&tricky);
        typ(&mut e, " ");
        e.handle_paste(&big("y"));
        let raw = e.raw_text();
        assert!(raw.starts_with("[Pasted text #1 +13 lines] [Pasted text #2 +13 lines]"), "{raw}");
        assert_eq!(e.text(), format!("{} {}", tricky, big("y")));
        // a duplicated placeholder (killed and yanked twice) expands both times
        e.handle_key(ctrl('w'));
        e.handle_key(ctrl('y'));
        e.handle_key(ctrl('y'));
        assert_eq!(e.text(), format!("{} {}{}", tricky, big("y"), big("y")));
        // deleting one placeholder (atomically) leaves the others intact
        e.handle_key(key(KeyCode::Backspace));
        assert_eq!(e.text(), format!("{} {}", tricky, big("y")));
        e.handle_key(ctrl('a'));
        e.handle_key(key(KeyCode::Delete));
        assert_eq!(e.raw_text(), " [Pasted text #2 +13 lines]");
        assert_eq!(e.text(), format!(" {}", big("y")));
        // numbers never repeat, so a new paste can't collide with a surviving placeholder
        e.handle_key(ctrl('e'));
        e.handle_paste(&big("z"));
        assert!(e.raw_text().ends_with("[Pasted text #3 +13 lines]"));
        assert_eq!(e.text(), format!(" {}{}", big("y"), big("z")));
        // a placeholder broken by hand is plain text
        let mut e = Editor::new();
        e.handle_paste(&big("q"));
        let raw = e.raw_text();
        e.set_text(&raw[..raw.len() - 1]);
        assert_eq!(e.text(), raw[..raw.len() - 1]);
    }

    #[test]
    fn wrap_cursor_cjk() {
        let mut e = Editor::new();
        // width 14 -> content width 14 - 4 - 2 = 8 cells = 4 CJK chars per row
        typ(&mut e, "一二三四五六");
        let th = Theme::default();
        let r = e.render(14, &th, &EditorRenderOpts { max_height: 0, ..Default::default() });
        assert_eq!(r.lines.len(), 4); // top, 2 content rows, bottom
        assert_eq!(r.cursor, (2, 2 + 2 + 4));
        assert!(r.lines.iter().all(|l| l.width() == 14));
        e.handle_key(key(KeyCode::Up));
        assert_eq!(e.cursor(), (0, "一二".len()));
        // full row: cursor wraps onto a fresh row
        e.set_text("一二三四");
        let r = e.render(14, &th, &EditorRenderOpts { max_height: 0, ..Default::default() });
        assert_eq!(r.cursor, (2, 4));
    }

    #[test]
    fn render_scroll_and_placeholder() {
        let th = Theme::default();
        let mut e = Editor::new();
        let r = e.render(20, &th, &EditorRenderOpts { placeholder: "Ask anything".into(), ..Default::default() });
        assert!(r.lines[1].plain().contains("Ask anything"));
        assert_eq!(r.cursor, (1, 4));
        e.set_text("1\n2\n3\n4\n5");
        let r = e.render(20, &th, &EditorRenderOpts { max_height: 2, ..Default::default() });
        assert_eq!(r.lines.len(), 4);
        assert!(r.lines[2].plain().contains('5'));
        assert_eq!(r.cursor.0, 2);
    }

    #[test]
    fn paste_folding_roundtrip() {
        let mut e = Editor::new();
        typ(&mut e, "see ");
        let big: String = (0..20).map(|i| format!("line {i}\r\n")).collect();
        e.handle_paste(&big);
        typ(&mut e, " ok");
        let expected_content = big.replace("\r\n", "\n");
        assert!(e.raw_text().starts_with("see [Pasted text #1 +21 lines] ok"));
        assert_eq!(e.text(), format!("see {expected_content} ok"));
        // cursor can't land inside the token
        for _ in 0..4 {
            e.handle_key(key(KeyCode::Left));
        }
        assert_eq!(e.cursor().1, 4);
        e.handle_key(key(KeyCode::Right));
        assert_eq!(e.cursor().1, "see [Pasted text #1 +21 lines]".len());
        e.handle_key(key(KeyCode::Backspace));
        assert_eq!(e.raw_text(), "see  ok");
        assert_eq!(e.text(), "see  ok");
        // small paste inserted inline
        e.clear();
        e.handle_paste("a\tb\n\tc");
        assert_eq!(e.raw_text(), "a  b\n  c", "a pasted Tab is two spaces");
    }

    #[test]
    fn tokens_for_completion() {
        let mut e = Editor::new();
        typ(&mut e, "look at @src/ma");
        assert_eq!(e.current_token(), Some((8, "@src/ma".into())));
        e.replace_current_token("@src/main.rs ");
        assert_eq!(e.raw_text(), "look at @src/main.rs ");
        assert_eq!(e.current_token(), None);
        assert_eq!(e.handle_key(key(KeyCode::Escape)), EditorAction::Unhandled);
        assert_eq!(e.handle_key(key(KeyCode::Tab)), EditorAction::Unhandled);
        assert_eq!(e.handle_key(ctrl('t')), EditorAction::Unhandled);
        // a quoted reference keeps its spaces until the closing quote
        e.clear();
        typ(&mut e, "see @\"my dir/no");
        assert_eq!(e.current_token(), Some((4, "@\"my dir/no".into())));
        e.replace_current_token("@\"my dir/notes.md\" ");
        assert_eq!(e.raw_text(), "see @\"my dir/notes.md\" ");
        assert_eq!(e.current_token(), None);
        typ(&mut e, "x\"y z");
        assert_eq!(e.current_token(), Some((27, "z".into())), "a quote inside a word is no reference");
    }
}
