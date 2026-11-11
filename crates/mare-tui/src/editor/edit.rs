//! Edits: undo snapshots, deletion, the kill ring and yank, and completion-token replacement.

use super::*;

impl Editor {
    pub(super) fn snapshot(&mut self) {
        self.undo.push((self.lines.clone(), self.row, self.col, self.shell));
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
    }

    pub(super) fn begin(&mut self, op: LastOp) {
        if op == LastOp::Other || op != self.last_op {
            self.snapshot();
        }
        self.last_op = op;
    }

    pub(super) fn delete_range(&mut self, row: usize, range: Range<usize>) -> String {
        let removed: String = self.lines[row].drain(range.clone()).collect();
        self.col = range.start;
        removed
    }

    pub(super) fn backspace(&mut self) -> bool {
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

    pub(super) fn delete_forward(&mut self) -> bool {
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

    pub(super) fn insert_newline(&mut self) {
        self.begin(LastOp::Other);
        self.insert_str("\n");
    }

    pub(super) fn undo(&mut self) -> bool {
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
    pub(super) fn kill_range(&mut self, range: Range<usize>, backward: bool) {
        let accumulate = self.last_op == LastOp::Kill;
        self.begin(LastOp::Other);
        let text = self.delete_range(self.row, range);
        self.push_kill(text, backward, accumulate);
        self.last_op = LastOp::Kill;
    }

    pub(super) fn push_kill(&mut self, text: String, backward: bool, accumulate: bool) {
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
    pub(super) fn yank(&mut self) -> EditorAction {
        let Some(text) = self.kill_ring.last().cloned() else { return EditorAction::None };
        self.begin(LastOp::Other);
        self.yank_base = Some((self.lines.clone(), self.row, self.col));
        self.insert_str(&text);
        self.last_op = LastOp::Yank;
        EditorAction::Changed
    }

    /// Alt+Y right after a yank: replace the yanked text with the next older kill (pi `yankPop`).
    pub(super) fn yank_pop(&mut self) -> EditorAction {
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

    pub(super) fn delete_word_back(&mut self) -> EditorAction {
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

    pub(super) fn delete_word_forward(&mut self) -> EditorAction {
        let end = self.word_right(self.row, self.col);
        if end > self.col {
            self.kill_range(self.col..end, false);
            EditorAction::Changed
        } else {
            EditorAction::None
        }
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
}
