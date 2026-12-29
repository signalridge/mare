//! Code blocks: a code card with its language label and optional line numbers.

use unicode_segmentation::UnicodeSegmentation;

use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct CodeCardStyle {
    pub(super) card: Style,
    pub(super) line_nr: Style,
    pub(super) edge: Style,
    pub(super) lang: Style,
    pub(super) bg: Option<Color>,
    pub(super) numbers: bool,
    pub(super) wrap: bool,
    pub(super) nerd_icons: bool,
    pub(super) top_glyph: String,
    pub(super) bottom_glyph: String,
    pub(super) streaming_glyph: String,
}

pub(super) fn code_card_style(theme: &Theme) -> CodeCardStyle {
    CodeCardStyle {
        card: theme.style("md.code_block"),
        line_nr: theme.style("md.code_line_nr"),
        edge: theme.style("md.code_edge"),
        lang: theme.style("md.code_lang"),
        bg: theme.style("md.code_block").bg.or(theme.style("code_bg").bg),
        numbers: theme.md.code_line_numbers,
        wrap: theme.md.wrap_code,
        nerd_icons: theme.icons == "nerd",
        top_glyph: glyphs::theme_glyph(theme, "code_top"),
        bottom_glyph: glyphs::theme_glyph(theme, "code_bottom"),
        streaming_glyph: glyphs::theme_glyph(theme, "streaming"),
    }
}

pub(super) fn format_code_card_line(spans_in: Vec<Span>, idx: usize, nw: usize, st: &CodeCardStyle) -> Line {
    card_row(spans_in, Some(idx + 1), nw, st)
}

/// The card rows of code line `idx` in `avail` cells: one row, or with [`CodeCardStyle::wrap`]
/// a line wider than the card hard-split on grapheme boundaries (whitespace kept exactly, no
/// word wrap) into rows that fit, the continuation rows with a blank line-number gutter.
pub(super) fn code_card_rows(spans: Vec<Span>, idx: usize, nw: usize, avail: usize, st: &CodeCardStyle) -> Vec<Line> {
    // one cell of padding each side, then the number gutter
    let body_w = avail.saturating_sub(2 + if st.numbers { nw + 1 } else { 0 }).max(1);
    if !st.wrap || spans.iter().map(Span::width).sum::<usize>() <= body_w {
        return vec![format_code_card_line(spans, idx, nw, st)];
    }
    let mut chunks: Vec<Vec<Span>> = vec![Vec::new()];
    let mut cw = 0;
    for span in &spans {
        for g in span.text.graphemes(true) {
            let gw = grapheme_width(g);
            if cw > 0 && cw + gw > body_w {
                chunks.push(Vec::new());
                cw = 0;
            }
            let chunk = chunks.last_mut().expect("one chunk at least");
            match chunk.last_mut() {
                Some(last) if last.style == span.style => last.text.push_str(g),
                _ => chunk.push(Span::styled(g, span.style)),
            }
            cw += gw;
        }
    }
    let indent = u16::try_from(1 + if st.numbers { nw + 1 } else { 0 }).unwrap_or(u16::MAX);
    let mut rows: Vec<Line> =
        chunks.into_iter().enumerate().map(|(i, c)| card_row(c, (i == 0).then_some(idx + 1), nw, st)).collect();
    // a copy rejoins the rows exactly: no separator, the padding and gutter dropped
    for row in rows.iter_mut().skip(1) {
        row.soft_wrap = Some(SoftWrap { space: false, indent, pad: 1 });
    }
    rows
}

/// One card row; `number` is `None` on a wrapped line's continuation rows.
fn card_row(spans_in: Vec<Span>, number: Option<usize>, nw: usize, st: &CodeCardStyle) -> Line {
    let mut spans = Vec::with_capacity(spans_in.len() + 2 + usize::from(st.numbers));
    spans.push(Span::raw(" "));
    if st.numbers {
        let gutter = number.map_or_else(|| " ".repeat(nw + 1), |n| format!("{n:>nw$} "));
        spans.push(Span::styled(gutter, st.line_nr));
    }
    spans.extend(spans_in);
    spans.push(Span::raw(" "));
    let mut line = Line::new(spans).base_style(st.card);
    if let Some(c) = st.bg {
        line.fill_bg = Some(c);
    }
    line
}

pub(super) fn code_edge_line(glyph: &str, avail: usize, style: Style) -> Line {
    Line::styled(glyph.repeat(avail / str_width(glyph).max(1)), style)
}

pub(super) fn code_label(lang: &str, streaming: bool, st: &CodeCardStyle) -> String {
    if lang.is_empty() {
        return if streaming { st.streaming_glyph.clone() } else { String::new() };
    }
    let base = match st.nerd_icons.then(|| glyphs::code_lang_nerd_icon(lang)).flatten() {
        Some(icon) => format!("{icon} {lang}"),
        None => lang.to_string(),
    };
    if streaming { format!("{base} {}", st.streaming_glyph) } else { base }
}

pub(super) fn top_label_row(avail: usize, label: &str, st: &CodeCardStyle) -> Option<Line> {
    let label_w = str_width(label);
    if label_w == 0 {
        return None;
    }
    let shown = if label_w + 1 > avail { truncate_str(label, avail.saturating_sub(1), "") } else { label.to_string() };
    let shown_w = str_width(&shown);
    let pad = avail.saturating_sub(shown_w + 1);
    let lab = Span::styled(format!("{shown} "), st.card.patch(st.lang));
    let mut line = Line::new(vec![Span::styled(" ".repeat(pad), st.card), lab]);
    if let Some(c) = st.bg {
        line.fill_bg = Some(c);
    }
    Some(line)
}

impl Renderer<'_> {
    /// Inline code: no backticks, one plain space of padding on both sides.
    pub(super) fn inline_code(&mut self, text: &str) {
        if self.image.is_some() {
            return;
        }
        let st = self.style().patch(self.st("md.code"));
        if self.inline.is_empty() {
            self.inline.push(Line::empty());
        }
        self.inline.last_mut().unwrap().push(Span::styled(format!(" {text} "), st));
    }

    /// A code block as a card: `code_bg` rows between `▄` / `▀` edges, the language
    /// top right (`lang ⋯` while it streams) on its own row, optional line numbers; rows are
    /// wrapped only with [`CodeCardStyle::wrap`] (fullscreen), the terminal wraps them otherwise.
    pub(super) fn render_code(&mut self, lang: &str, text: &str, streaming: bool) {
        let text = text.strip_suffix('\n').unwrap_or(text);
        let avail = self.avail();
        let st = code_card_style(self.theme);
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
        let nw = lines.len().to_string().len();
        // padding: one cell each side
        let mut body: Vec<Line> =
            lines.into_iter().enumerate().flat_map(|(i, l)| code_card_rows(l.spans, i, nw, avail, &st)).collect();
        let label = code_label(lang, streaming, &st);
        self.emit_code(code_edge_line(&st.top_glyph, avail, st.edge));
        if let Some(extra) = top_label_row(avail, &label, &st) {
            body.insert(0, extra);
        }
        for l in body {
            self.emit_code(l);
        }
        self.emit_code(code_edge_line(&st.bottom_glyph, avail, st.edge));
    }
}
