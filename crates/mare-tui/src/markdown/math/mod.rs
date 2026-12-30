//! Math drawn as Unicode text.
//!
//! `delimiters` finds the expressions before Markdown is rendered, `parse` turns the supported TeX
//! subset into one row of text and `symbols` holds its tables. This file draws an expression:
//! supported math in `md.math`, anything else as its source in the code style.

use super::*;

pub(super) mod delimiters;
mod parse;
mod symbols;

/// Longer math always shows its source.
const MAX_MATH_BYTES: usize = 4096;
/// Indentation of display math.
const DISPLAY_INDENT: &str = "  ";

/// Inline math as one row of text; `None` when the TeX is not supported.
fn render_inline(src: &str) -> Option<String> {
    if src.len() > MAX_MATH_BYTES { None } else { parse::render(src) }
}

/// Display math as rows of text; `None` when the TeX is not supported.
fn render_display(src: &str) -> Option<Vec<String>> {
    render_inline(src).map(|row| vec![row])
}

impl Renderer<'_> {
    pub(super) fn display_math(&mut self, body: &str) {
        if self.table.is_some() {
            // a cell holds one line
            return self.inline_math(body);
        }
        self.flush_inline();
        let Some(rows) = self.theme.md.math.then(|| render_display(body)).flatten() else {
            return self.render_code("", body, false);
        };
        let indent = vec![Span::raw(DISPLAY_INDENT)];
        self.frames.push(Frame { first: indent.clone(), rest: indent, used: false, is_item: false });
        let st = self.style().patch(self.st("md.math"));
        self.inline = rows.into_iter().map(|row| Line::styled(row, st)).collect();
        self.flush_inline();
        self.frames.pop();
    }

    pub(super) fn inline_math(&mut self, body: &str) {
        match self.theme.md.math.then(|| render_inline(body)).flatten() {
            Some(text) => {
                let st = self.st("md.math");
                self.push_style(|s| s.patch(st));
                self.text(&text);
                self.pop_style();
            }
            None => self.inline_code(body),
        }
    }
}

#[cfg(test)]
mod tests;
