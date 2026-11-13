//! Paste placeholders: atomic tokens in the buffer that `text()` expands to their content.

use super::*;

impl Editor {
    /// Placeholder occurrences on a row, in order, without overlaps: (byte range, paste index).
    /// A placeholder that appears twice (yanked back after a kill) expands to the same content.
    pub(super) fn tokens(&self, row: usize) -> Vec<(Range<usize>, usize)> {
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

    pub(super) fn token_ranges(&self, row: usize) -> Vec<Range<usize>> {
        self.tokens(row).into_iter().map(|(r, _)| r).collect()
    }

    /// Token that the cursor is strictly inside or immediately after (start < col <= end).
    pub(super) fn token_ending_at(&self, row: usize, col: usize) -> Option<Range<usize>> {
        self.token_ranges(row).into_iter().find(|r| r.start < col && col <= r.end)
    }

    /// Token that the cursor is at or inside (start <= col < end).
    pub(super) fn token_starting_at(&self, row: usize, col: usize) -> Option<Range<usize>> {
        self.token_ranges(row).into_iter().find(|r| r.start <= col && col < r.end)
    }

    pub(super) fn snap_out_of_token(&self, row: usize, col: usize) -> usize {
        match self.token_ranges(row).into_iter().find(|r| r.start < col && col < r.end) {
            Some(r) => r.start,
            None => col,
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

    /// Restore an existing atomic marker without inserting duplicate text.
    pub fn register_token(&mut self, token: &str, content: &str) {
        if !self.pastes.iter().any(|paste| paste.token == token) {
            self.pastes.push(Paste { token: token.to_owned(), content: content.to_owned() });
        }
    }

    /// Insert an atomic placeholder (deleted as a whole, expanded to `content` by `text()`).
    /// Used for `[Image #N]` attachment markers.
    pub fn insert_token(&mut self, token: &str, content: &str) {
        self.begin(LastOp::Other);
        self.pastes.push(Paste { token: token.to_string(), content: content.to_string() });
        self.insert_str(token);
        self.last_op = LastOp::Other;
    }
}
