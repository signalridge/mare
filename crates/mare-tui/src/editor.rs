//! Multi-line input editor: grapheme-aware cursor, word ops, kill/yank, undo,
//! bracketed-paste folding and a rounded-box renderer that reports the real
//! terminal cursor position (so IME candidate windows land in the right spot).

use std::cell::Cell;
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
        Self { prompt: "> ".into(), placeholder: String::new(), max_height: 10, border_color: None }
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class_of(g: &str) -> Class {
    let c = g.chars().next().unwrap_or(' ');
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

pub struct Editor {
    lines: Vec<String>,
    row: usize,
    col: usize,
    pastes: Vec<Paste>,
    paste_counter: usize,
    kill: String,
    undo: Vec<(Vec<String>, usize, usize)>,
    last_op: LastOp,
    preferred_x: Option<usize>,
    last_width: Cell<usize>,
    scroll: Cell<usize>,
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
            kill: String::new(),
            undo: Vec::new(),
            last_op: LastOp::Other,
            preferred_x: None,
            last_width: Cell::new(0),
            scroll: Cell::new(0),
        }
    }

    // ------------------------------------------------------------------ text

    /// Raw buffer text (paste placeholders left as tokens).
    pub fn raw_text(&self) -> String {
        self.lines.join("\n")
    }

    /// Buffer text with paste placeholders expanded to the pasted content.
    pub fn text(&self) -> String {
        let mut s = self.raw_text();
        for p in &self.pastes {
            s = s.replace(&p.token, &p.content);
        }
        s
    }

    pub fn set_text(&mut self, text: &str) {
        self.snapshot();
        self.lines = normalize_newlines(text).split('\n').map(str::to_string).collect();
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
        self.preferred_x = None;
        self.last_op = LastOp::Other;
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.row = 0;
        self.col = 0;
        self.pastes.clear();
        self.preferred_x = None;
        self.last_op = LastOp::Other;
        self.scroll.set(0);
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// (logical row, byte column within that row).
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn insert_str(&mut self, s: &str) {
        let s = normalize_newlines(s);
        let mut parts = s.split('\n');
        let first = parts.next().unwrap_or("");
        let line = &mut self.lines[self.row];
        let tail = line.split_off(self.col);
        line.push_str(first);
        self.col = line.len();
        for part in parts {
            self.lines.insert(self.row + 1, part.to_string());
            self.row += 1;
            self.col = part.len();
        }
        self.lines[self.row].push_str(&tail);
        self.preferred_x = None;
    }

    // --------------------------------------------------------------- tokens

    fn token_ranges(&self, row: usize) -> Vec<Range<usize>> {
        let line = &self.lines[row];
        let mut out = Vec::new();
        for p in &self.pastes {
            let mut from = 0;
            while let Some(i) = line[from..].find(&p.token) {
                let s = from + i;
                out.push(s..s + p.token.len());
                from = s + p.token.len();
            }
        }
        out.sort_by_key(|r| r.start);
        out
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
        let line = &self.lines[row];
        let gs: Vec<(usize, &str)> = line[..col].grapheme_indices(true).collect();
        let mut i = gs.len();
        while i > 0 && class_of(gs[i - 1].1) == Class::Space {
            i -= 1;
        }
        if i == 0 {
            return 0;
        }
        let cls = class_of(gs[i - 1].1);
        while i > 0 && class_of(gs[i - 1].1) == cls {
            i -= 1;
        }
        let pos = gs.get(i).map(|g| g.0).unwrap_or(0);
        self.snap_out_of_token(row, pos)
    }

    fn word_right(&self, row: usize, col: usize) -> usize {
        let line = &self.lines[row];
        let gs: Vec<(usize, &str)> = line[col..].grapheme_indices(true).collect();
        let mut i = 0;
        while i < gs.len() && class_of(gs[i].1) == Class::Space {
            i += 1;
        }
        if i < gs.len() {
            let cls = class_of(gs[i].1);
            while i < gs.len() && class_of(gs[i].1) == cls {
                i += 1;
            }
        }
        let pos = gs.get(i).map(|g| col + g.0).unwrap_or(line.len());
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
        self.undo.push((self.lines.clone(), self.row, self.col));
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
        if let Some((lines, row, col)) = self.undo.pop() {
            self.lines = lines;
            self.row = row.min(self.lines.len() - 1);
            self.col = col.min(self.lines[self.row].len());
            self.last_op = LastOp::Other;
            true
        } else {
            false
        }
    }

    // ----------------------------------------------------------- key input

    pub fn handle_key(&mut self, ev: KeyEvent) -> EditorAction {
        if ev.kind == KeyEventKind::Release {
            return EditorAction::None;
        }
        let m = ev.modifiers;
        let ctrl = m.contains(KeyModifiers::CONTROL);
        let alt = m.contains(KeyModifiers::ALT);
        let shift = m.contains(KeyModifiers::SHIFT);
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
            KeyCode::Backspace => {
                self.begin(LastOp::Delete);
                if self.backspace() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Delete if alt || ctrl => {
                let end = self.word_right(self.row, self.col);
                if end > self.col {
                    self.begin(LastOp::Other);
                    self.kill = self.delete_range(self.row, self.col..end);
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('d') if alt && !ctrl => {
                let end = self.word_right(self.row, self.col);
                if end > self.col {
                    self.begin(LastOp::Other);
                    self.kill = self.delete_range(self.row, self.col..end);
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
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
                    self.begin(LastOp::Other);
                    self.kill = self.delete_range(self.row, 0..self.col);
                    EditorAction::Changed
                }
            }
            KeyCode::Char('k') if ctrl && !alt => {
                let len = self.lines[self.row].len();
                if self.col < len {
                    self.begin(LastOp::Other);
                    self.kill = self.delete_range(self.row, self.col..len);
                    EditorAction::Changed
                } else if self.row + 1 < self.lines.len() {
                    self.begin(LastOp::Other);
                    self.delete_forward();
                    self.kill = "\n".into();
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('y') if ctrl && !alt => {
                if self.kill.is_empty() {
                    EditorAction::None
                } else {
                    self.begin(LastOp::Other);
                    let k = self.kill.clone();
                    self.insert_str(&k);
                    EditorAction::Changed
                }
            }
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
            KeyCode::Char(c) if plain => {
                self.begin(LastOp::Insert);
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
        self.begin(LastOp::Other);
        self.kill = self.delete_range(self.row, start..self.col);
        EditorAction::Changed
    }

    /// Bracketed paste. Large pastes collapse into an atomic placeholder token.
    pub fn handle_paste(&mut self, text: &str) {
        let norm = normalize_newlines(text);
        let norm: String = norm.split('\n').map(expand_tabs).collect::<Vec<_>>().join("\n");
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
    pub fn current_token(&self) -> Option<(usize, String)> {
        let line = &self.lines[self.row];
        let before = &line[..self.col];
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

    /// Visual segments (byte ranges) for a logical row at content width `w`.
    fn segments(&self, row: usize, w: usize) -> Vec<Range<usize>> {
        let line = &self.lines[row];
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
        // Cursor at the end of a full last segment wraps onto a fresh visual row.
        if row == self.row && self.col == line.len() && cur_w >= w && !line.is_empty() {
            segs.push(line.len()..line.len());
        }
        segs
    }

    /// All visual rows: (logical row, byte range).
    fn visual_rows(&self, w: usize) -> Vec<(usize, Range<usize>)> {
        let mut out = Vec::new();
        for r in 0..self.lines.len() {
            for s in self.segments(r, w) {
                out.push((r, s));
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
        let w = match self.last_width.get() {
            0 => 76,
            w => w,
        };
        let rows = self.visual_rows(w);
        let (v, x) = self.cursor_visual(&rows);
        let target = if dir < 0 {
            if v == 0 {
                return EditorAction::HistoryPrev;
            }
            v - 1
        } else {
            if v + 1 >= rows.len() {
                return EditorAction::HistoryNext;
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
            let content: Line = if self.is_empty() {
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
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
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
        e.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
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
        e.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        typ(&mut e, "c");
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorAction::Submit("a\nb\nc".into()));
        assert!(e.is_empty());
    }

    #[test]
    fn history_signals() {
        let mut e = Editor::new();
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::HistoryPrev);
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::HistoryNext);
        e.set_text("one\ntwo");
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::None);
        assert_eq!(e.cursor(), (0, 3));
        assert_eq!(e.handle_key(key(KeyCode::Up)), EditorAction::HistoryPrev);
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::None);
        assert_eq!(e.handle_key(key(KeyCode::Down)), EditorAction::HistoryNext);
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
        // small paste inserted inline, tabs expanded
        e.clear();
        e.handle_paste("a\tb");
        assert_eq!(e.raw_text(), "a   b");
    }

    #[test]
    fn tokens_for_completion() {
        let mut e = Editor::new();
        typ(&mut e, "look at @src/ma");
        assert_eq!(e.current_token(), Some((8, "@src/ma".into())));
        e.replace_current_token("@src/main.rs ");
        assert_eq!(e.raw_text(), "look at @src/main.rs ");
        assert_eq!(e.current_token(), None);
        assert_eq!(e.handle_key(key(KeyCode::Esc)), EditorAction::Unhandled);
        assert_eq!(e.handle_key(key(KeyCode::Tab)), EditorAction::Unhandled);
        assert_eq!(e.handle_key(ctrl('t')), EditorAction::Unhandled);
    }
}
