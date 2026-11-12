//! Code blocks: a code card with its language label and optional line numbers.

use super::*;

impl Renderer<'_> {
    /// A code block as a card (SPEC §6.5.3): `code_bg` rows between `▄` / `▀` edges, the language
    /// top right (`lang ⋯` while it streams), optional line numbers, never wrapped.
    pub(super) fn render_code(&mut self, lang: &str, text: &str, streaming: bool) {
        let text = text.strip_suffix('\n').unwrap_or(text);
        let avail = self.avail();
        let bg = self.theme.style("md.code_block").bg.or(self.theme.style("code_bg").bg);
        let card = self.st("md.code_block");
        let mut lines = if streaming {
            match self.highlight.as_deref_mut() {
                Some(h) => h.highlight(text, lang, self.theme),
                None => highlight(text, lang, self.theme),
            }
        } else {
            highlight(text, lang, self.theme)
        };
        if lines.is_empty() {
            lines.push(Line::empty());
        }
        let numbers = self.theme.md.code_line_numbers;
        let nw = lines.len().to_string().len();
        // padding: one cell each side
        let body: Vec<Line> = lines
            .into_iter()
            .enumerate()
            .map(|(i, l)| {
                let mut spans = vec![Span::raw(" ")];
                if numbers {
                    spans.push(Span::styled(format!("{:>nw$} ", i + 1), self.st("md.code_line_nr")));
                }
                spans.extend(l.spans);
                spans.push(Span::raw(" "));
                Line::new(spans).base_style(card)
            })
            .collect();
        let content_w = body.iter().map(Line::width).max().unwrap_or(0);
        let w = content_w.max(avail);
        let label = match (lang.is_empty(), streaming) {
            (true, false) => String::new(),
            (true, true) => self.glyph("streaming"),
            (false, false) => lang.to_string(),
            (false, true) => format!("{lang} {}", self.glyph("streaming")),
        };
        let edge = self.st("md.code_edge");
        let top = self.glyph("code_top");
        self.emit_code(Line::styled(top.repeat(w.min(avail) / str_width(&top).max(1)), edge));
        let label_w = str_width(&label);
        let mut body = body;
        if label_w > 0 {
            let first_w = body.first().map(Line::width).unwrap_or(0);
            let lab = Span::styled(format!("{label} "), card.patch(self.st("md.code_lang")));
            if first_w + label_w + 2 <= w.min(avail) {
                // on the first row, right-aligned
                let l = &mut body[0];
                let pad = w.min(avail) - first_w - label_w - 1;
                l.spans.push(Span::styled(" ".repeat(pad), card));
                l.spans.push(lab);
            } else {
                let pad = w.min(avail).saturating_sub(label_w + 1);
                body.insert(0, Line::new(vec![Span::styled(" ".repeat(pad), card), lab]));
            }
        }
        for mut l in body {
            if let Some(c) = bg {
                l.fill_bg = Some(c);
            }
            self.emit_code(l);
        }
        let bottom = self.glyph("code_bottom");
        self.emit_code(Line::styled(bottom.repeat(w.min(avail) / str_width(&bottom).max(1)), edge));
    }
}
