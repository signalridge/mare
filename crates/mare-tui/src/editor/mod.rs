//! Multi-line input editor: grapheme-aware cursor, word ops, kill/yank, undo,
//! bracketed-paste folding and a rounded-box renderer that reports the real
//! terminal cursor position (so IME candidate windows land in the right spot).
//!
//! `Editor`, its types and the text accessors live here; the rest of `impl Editor` is spread
//! over `tokens` (paste placeholders), `motion`, `edit` (undo, kill ring), `keymap`,
//! `wrap` (layout cache) and `draw`; `words` holds the word-boundary functions.

use std::cell::{Cell, RefCell};
use std::ops::Range;

use crate::tty::{KeyCode, KeyEvent, KeyEventKind, Modifiers};
use unicode_segmentation::UnicodeSegmentation;

use super::style::*;

mod draw;
mod edit;
mod keymap;
mod motion;
mod text_line;
mod tokens;
mod words;
mod wrap;

use text_line::TextLine;
use wrap::WrapRow;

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

pub struct Editor {
    /// shared lines: undo snapshots copy pointers, and only an edited line is duplicated
    lines: Vec<TextLine>,
    row: usize,
    col: usize,
    pastes: Vec<Paste>,
    paste_counter: usize,
    /// Kill ring after pi `packages/tui/src/kill-ring.ts` (MIT): newest entry last.
    kill_ring: Vec<String>,
    /// Buffer state before the last yank, so Alt+Y can replace the yanked text.
    yank_base: Option<(Vec<TextLine>, usize, usize)>,
    undo: Vec<(Vec<TextLine>, usize, usize, u8)>,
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
            lines: vec![TextLine::default()],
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

    /// Back to a literal `!` (the plugin that owns shell mode went away); leaves shell mode.
    pub fn disable_shell_mode(&mut self) {
        self.shell_enabled = false;
        self.shell = 0;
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
        self.lines = normalize_newlines(text).split('\n').map(|l| expand_tabs_from(l, 0).into()).collect();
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
        self.lines = vec![TextLine::default()];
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
            self.lines.insert(self.row + 1, part.into());
            self.row += 1;
        }
        self.lines[self.row].push_str(&tail);
        self.preferred_x = None;
    }
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests;
