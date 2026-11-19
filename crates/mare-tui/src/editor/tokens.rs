//! Paste placeholders: atomic tokens in the buffer that `text()` expands to their content.

use super::*;

impl Editor {
    pub(super) fn alloc_element_id(&mut self) -> u64 {
        let id = self.next_element_id;
        self.next_element_id += 1;
        id
    }

    /// Tracked atomic elements on `row`, in byte order: `(byte range, content, element id)`.
    pub(super) fn tokens(&self, row: usize) -> Vec<(Range<usize>, Arc<str>, u64)> {
        if self.elements.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<_> = self
            .elements
            .iter()
            .filter(|e| e.row == row)
            .map(|e| (e.range.clone(), Arc::clone(&e.content), e.id))
            .collect();
        out.sort_by_key(|(r, _, _)| r.start);
        out
    }

    pub(super) fn token_ranges(&self, row: usize) -> Vec<Range<usize>> {
        self.tokens(row).into_iter().map(|(r, _, _)| r).collect()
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

    fn push_element(&mut self, token: &str, content: &str) -> u64 {
        let row = self.row;
        let start = self.col;
        self.insert_str(token);
        let id = self.alloc_element_id();
        self.elements.push(Element { id, content: Arc::from(content), row, range: start..self.col });
        id
    }

    /// Inline paste without folding (shared by `handle_paste` and `Modal::Input`):
    /// replaces any active selection as one undo step.
    pub fn paste_inline(&mut self, text: &str) {
        let norm = normalize_newlines(text);
        self.begin(LastOp::Other);
        self.delete_selection_internal();
        self.insert_str(&norm);
        self.last_op = LastOp::Other;
    }

    /// Bracketed paste. Large pastes collapse into an atomic placeholder token. A pasted Tab
    /// becomes two spaces wherever it sits (SPEC §6.8), not a jump to the next tab stop.
    pub fn handle_paste(&mut self, text: &str) {
        let norm = normalize_newlines(text).replace('\t', "  ");
        let nlines = norm.split('\n').count();
        if nlines <= 10 && norm.chars().count() <= 800 {
            self.paste_inline(&norm);
            return;
        }
        self.begin(LastOp::Other);
        self.delete_selection_internal();
        self.paste_counter += 1;
        let token = format!("[Pasted text #{} +{} lines]", self.paste_counter, nlines);
        self.push_element(&token, &norm);
        self.last_op = LastOp::Other;
    }

    /// Restore an existing atomic marker at its exact byte range in `text` without matching
    /// lookalike prose elsewhere in the buffer.
    pub fn register_element_in_text(&mut self, text: &str, byte_range: Range<usize>, token: &str) -> Option<u64> {
        let shell_prefix =
            if self.shell > 0 && text.starts_with(&"!".repeat(self.shell as usize)) { self.shell as usize } else { 0 };
        let adj_start = byte_range.start.checked_sub(shell_prefix)?;
        let adj_end = byte_range.end.checked_sub(shell_prefix)?;
        let prefix = normalize_newlines(&text[shell_prefix..shell_prefix + adj_start]);
        let row = prefix.bytes().filter(|&b| b == b'\n').count();
        let line_prefix = prefix.rsplit('\n').next().unwrap_or("");
        let col_start = expand_tabs_from(line_prefix, 0).len();
        let col_end = col_start + (adj_end - adj_start);
        if self.lines.get(row).and_then(|l| l.get(col_start..col_end)) != Some(token) {
            return None;
        }
        let id = self.alloc_element_id();
        self.elements.push(Element { id, content: Arc::from(token), row, range: col_start..col_end });
        Some(id)
    }

    /// Insert an atomic placeholder (deleted as a whole, expanded to `content` by `text()`).
    /// Used for `[Image #N]` attachment markers.
    pub fn insert_token(&mut self, token: &str, content: &str) -> u64 {
        self.begin(LastOp::Other);
        self.delete_selection_internal();
        let id = self.push_element(token, content);
        self.last_op = LastOp::Other;
        id
    }
}
