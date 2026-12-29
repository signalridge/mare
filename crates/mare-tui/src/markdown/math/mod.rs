//! `$…$` and `$$…$$` math drawn as Unicode text.
//!
//! `parse` turns the supported TeX subset into one row of text and `symbols` holds its tables.
//! This file decides per event: a dollar pair that is not math stays literal, supported math is
//! drawn in `md.math`, anything else shows its source in the code style.

use super::*;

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

/// Whether a `$body$` pair is ordinary text (prices, shell variables), judged by its body and
/// the character after the closing dollar. A brace after either dollar, or `(` after the closing
/// one, makes it the start of a `${…}` or `$(…)`. Chinese, Japanese and Korean put no space
/// around math, so only a letter or digit of another script after the closer counts.
fn literal_dollars(body: &str, next: Option<char>) -> bool {
    body.ends_with(char::is_whitespace)
        || body.starts_with('{')
        || next.is_some_and(|c| matches!(c, '{' | '(') || c.is_alphanumeric() && !is_cjk(c))
        || (body != "0"
            && body.starts_with(|c: char| c.is_ascii_digit())
            && !body.contains(['\\', '^', '_', '=', '+', '-', '*', '/', '<', '>']))
        || (body.len() > 1 && body.chars().all(|c| c.is_ascii_uppercase()))
}

impl Renderer<'_> {
    pub(super) fn inline_math(&mut self, body: &str) {
        let next = self.src.get(self.range.end..).and_then(|rest| rest.chars().next());
        if literal_dollars(body, next) {
            // the parser already took line prefixes (`> `) out of the body
            self.text(&format!("${}$", body.replace('\n', " ")));
        } else {
            self.math_span(body);
        }
    }

    pub(super) fn display_math(&mut self, body: &str) {
        if self.table.is_some() {
            // a cell holds one line
            return self.math_span(body);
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

    fn math_span(&mut self, body: &str) {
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
