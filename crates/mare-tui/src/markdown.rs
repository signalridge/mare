//! Markdown → styled lines. Streaming friendly (see [`StreamingMarkdown`]).
//!
//! Visual language: no boxes, hierarchy by indent / whitespace / color. Headings in the accent
//! color, quotes behind a `│` gutter, code blocks indented and syntax highlighted.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::highlight::highlight;
use super::style::*;

const CODE_INDENT: &str = "  ";
const BULLETS: [&str; 3] = ["•", "◦", "▪"];

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Render a complete markdown document to lines no wider than `width`.
pub fn render_markdown(src: &str, width: usize, theme: &Theme) -> Vec<Line> {
    let width = width.max(4);
    let mut r = Renderer::new(width, theme);
    for ev in Parser::new_ext(src, options()) {
        r.event(ev);
    }
    r.finish()
}

struct Frame {
    first: Vec<Span>,
    rest: Vec<Span>,
    used: bool,
    is_item: bool,
}

struct ListState {
    next: Option<u64>,
}

struct TableState {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Line>>,
    header_rows: usize,
    cur: Vec<Line>,
}

struct Link {
    url: String,
    text_start: (usize, usize), // (logical line idx, span count) — used to read the link text
}

struct Renderer<'t> {
    width: usize,
    theme: &'t Theme,
    out: Vec<Line>,
    frames: Vec<Frame>,
    lists: Vec<ListState>,
    styles: Vec<Style>,
    inline: Vec<Line>,
    pending_blank: bool,
    code: Option<(String, String)>, // (lang, text)
    table: Option<TableState>,
    links: Vec<Link>,
    heading: bool,
}

impl<'t> Renderer<'t> {
    fn new(width: usize, theme: &'t Theme) -> Self {
        Renderer {
            width,
            theme,
            out: Vec::new(),
            frames: Vec::new(),
            lists: Vec::new(),
            styles: vec![Style::new()],
            inline: Vec::new(),
            pending_blank: false,
            code: None,
            table: None,
            links: Vec::new(),
            heading: false,
        }
    }

    fn style(&self) -> Style {
        *self.styles.last().unwrap_or(&Style::new())
    }

    fn push_style(&mut self, f: impl FnOnce(Style) -> Style) {
        let s = f(self.style());
        self.styles.push(s);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn prefix(&mut self, consume: bool) -> Vec<Span> {
        let mut p = Vec::new();
        for f in &mut self.frames {
            if consume && !f.used {
                p.extend(f.first.iter().cloned());
                f.used = true;
            } else {
                p.extend(f.rest.iter().cloned());
            }
        }
        p
    }

    fn prefix_width(&self) -> usize {
        self.frames.iter().map(|f| f.rest.iter().map(Span::width).sum::<usize>()).sum()
    }

    fn avail(&self) -> usize {
        self.width.saturating_sub(self.prefix_width()).max(1)
    }

    fn emit(&mut self, line: Line, consume: bool) {
        let p = self.prefix(consume);
        self.out.push(line.prefixed(p));
    }

    fn emit_blank(&mut self) {
        let mut p = self.prefix(false);
        // keep quote gutters, drop pure indentation
        while let Some(last) = p.last_mut() {
            let t = last.text.trim_end().to_string();
            if t.is_empty() {
                p.pop();
            } else {
                last.text = t;
                break;
            }
        }
        self.out.push(Line::new(p));
    }

    fn text(&mut self, t: &str) {
        let st = self.style();
        if self.inline.is_empty() {
            self.inline.push(Line::empty());
        }
        self.inline.last_mut().unwrap().push(Span::styled(t, st));
    }

    fn hard_break(&mut self) {
        if self.inline.is_empty() {
            self.inline.push(Line::empty());
        }
        self.inline.push(Line::empty());
    }

    fn flush_inline(&mut self) {
        if self.inline.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.inline);
        let avail = self.avail();
        for logical in lines {
            for wrapped in wrap_line(&logical, avail) {
                self.emit(wrapped, true);
            }
        }
    }

    fn block_start(&mut self) {
        self.flush_inline();
        if self.pending_blank && !self.out.is_empty() {
            self.emit_blank();
        }
        self.pending_blank = false;
    }

    fn event(&mut self, ev: Event) {
        if let Some((_, buf)) = &mut self.code {
            match ev {
                Event::Text(t) => {
                    buf.push_str(&t);
                    return;
                }
                Event::End(TagEnd::CodeBlock) => {}
                _ => return,
            }
        }
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let st = self.style().patch(self.theme.fg("inline_code"));
                if self.inline.is_empty() {
                    self.inline.push(Line::empty());
                }
                self.inline.last_mut().unwrap().push(Span::styled(t.to_string(), st));
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.hard_break(),
            Event::Rule => {
                self.block_start();
                let w = self.avail();
                let line = Line::styled("─".repeat(w), self.theme.fg("subtle"));
                self.emit(line, true);
                self.pending_blank = true;
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let st = self.theme.fg("dim");
                for (i, part) in h.trim_end_matches('\n').split('\n').enumerate() {
                    if i > 0 {
                        self.hard_break();
                    }
                    self.styles.push(st);
                    self.text(part);
                    self.styles.pop();
                }
            }
            Event::TaskListMarker(checked) => {
                let (glyph, st) =
                    if checked { ("☑ ", self.theme.fg("success")) } else { ("☐ ", self.theme.fg("muted")) };
                if let Some(f) = self.frames.iter_mut().rev().find(|f| f.is_item)
                    && !f.used
                {
                    let w: usize = f.first.iter().map(Span::width).sum();
                    let gw = str_width(glyph);
                    f.first = vec![Span::styled(glyph, st)];
                    if w > gw {
                        f.first.push(Span::raw(" ".repeat(w - gw)));
                    }
                    f.rest = vec![Span::raw(" ".repeat(w.max(gw)))];
                }
            }
            Event::FootnoteReference(r) => self.text(&format!("[{r}]")),
            Event::InlineMath(m) | Event::DisplayMath(m) => self.text(&m),
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.block_start(),
            Tag::Heading { level, .. } => {
                self.block_start();
                self.heading = true;
                let st = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => self.theme.fg("heading").bold(),
                    _ => Style::new().bold(),
                };
                self.styles.push(st);
            }
            Tag::BlockQuote(_) => {
                self.block_start();
                let g = vec![Span::styled("│ ", self.theme.fg("quote"))];
                self.frames.push(Frame { first: g.clone(), rest: g, used: false, is_item: false });
                let q = self.theme.fg("quote").italic();
                self.styles.push(q);
            }
            Tag::CodeBlock(kind) => {
                self.block_start();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => l.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.block_start();
                } else {
                    self.flush_inline();
                }
                self.lists.push(ListState { next: start });
            }
            Tag::Item => {
                self.flush_inline();
                if self.pending_blank && !self.out.is_empty() {
                    self.emit_blank();
                }
                self.pending_blank = false;
                let depth = self.lists.len().saturating_sub(1);
                let muted = self.theme.fg("muted");
                let marker = match self.lists.last_mut() {
                    Some(ListState { next: Some(n) }) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => format!("{} ", BULLETS[depth % BULLETS.len()]),
                };
                let w = str_width(&marker);
                self.frames.push(Frame {
                    first: vec![Span::styled(marker, muted)],
                    rest: vec![Span::raw(" ".repeat(w))],
                    used: false,
                    is_item: true,
                });
            }
            Tag::Table(aligns) => {
                self.block_start();
                self.table = Some(TableState { aligns, rows: vec![], header_rows: 0, cur: vec![] });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.cur.clear();
                }
            }
            Tag::TableCell => self.inline.clear(),
            Tag::Emphasis => self.push_style(|s| s.italic()),
            Tag::Strong => self.push_style(|s| s.bold()),
            Tag::Strikethrough => self.push_style(|s| s.strike()),
            Tag::Link { dest_url, .. } => {
                let pos = (self.inline.len(), self.inline.last().map_or(0, |l| l.spans.len()));
                self.links.push(Link { url: dest_url.to_string(), text_start: pos });
                // OSC 8: the link text itself is clickable in terminals that support it
                let mut st = self.theme.fg("link");
                if !dest_url.starts_with('#') && !dest_url.is_empty() {
                    st = st.link(&dest_url);
                }
                self.push_style(|s| s.patch(st));
            }
            Tag::Image { dest_url, .. } => {
                let st = self.theme.fg("dim");
                self.styles.push(st);
                self.text("[image: ");
                self.links.push(Link { url: dest_url.to_string(), text_start: (usize::MAX, 0) });
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                if self.table.is_none() {
                    self.flush_inline();
                    self.pending_blank = true;
                }
            }
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.pop_style();
                self.heading = false;
                self.pending_blank = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.frames.pop();
                self.pop_style();
                self.pending_blank = true;
            }
            TagEnd::CodeBlock => {
                if let Some((lang, text)) = self.code.take() {
                    self.render_code(&lang, &text);
                }
                self.pending_blank = true;
            }
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.pending_blank = true;
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                if let Some(f) = self.frames.last()
                    && f.is_item
                    && !f.used
                {
                    self.emit(Line::empty(), true);
                }
                self.frames.pop();
            }
            TagEnd::TableCell => {
                let mut cell = Line::empty();
                for (i, l) in std::mem::take(&mut self.inline).into_iter().enumerate() {
                    if i > 0 {
                        cell.push(Span::raw(" "));
                    }
                    for s in l.spans {
                        cell.push(s);
                    }
                }
                if let Some(t) = &mut self.table {
                    t.cur.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.cur);
                    t.rows.push(row);
                    t.header_rows += 1;
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.cur);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
                self.pending_blank = true;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                if let Some(link) = self.links.pop() {
                    let text: String = self
                        .inline
                        .iter()
                        .enumerate()
                        .skip(link.text_start.0.saturating_sub(1))
                        .flat_map(|(i, l)| {
                            let skip = if i + 1 == link.text_start.0 { link.text_start.1 } else { 0 };
                            l.spans.iter().skip(skip).map(|s| s.text.clone()).collect::<Vec<_>>()
                        })
                        .collect();
                    let url = link.url.trim_start_matches("mailto:");
                    if !url.is_empty() && url != text && !url.starts_with('#') {
                        let st = self.theme.fg("dim");
                        self.styles.push(st);
                        self.text(&format!(" ({url})"));
                        self.styles.pop();
                    }
                }
            }
            TagEnd::Image => {
                self.links.pop();
                self.text("]");
                self.pop_style();
            }
            _ => {}
        }
    }

    fn render_code(&mut self, lang: &str, text: &str) {
        let text = text.strip_suffix('\n').unwrap_or(text);
        let avail = self.avail().saturating_sub(str_width(CODE_INDENT)).max(1);
        let indent = vec![Span::raw(CODE_INDENT)];
        let mut lines = highlight(text, lang, self.theme);
        if lines.is_empty() {
            lines.push(Line::empty());
        }
        for l in lines {
            for (i, w) in wrap_line(&l, avail).into_iter().enumerate() {
                let w = if i > 0 { w.prefixed(vec![Span::styled("↪ ", self.theme.fg("subtle"))]) } else { w };
                let w = if w.width() > avail { truncate_line(&w, avail) } else { w };
                self.emit(w.prefixed(indent.clone()), true);
            }
        }
    }

    fn render_table(&mut self, t: TableState) {
        let ncols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let sep_w = 3; // " │ "
        let avail = self.avail();
        let mut widths = vec![1usize; ncols];
        for row in &t.rows {
            for (i, c) in row.iter().enumerate() {
                widths[i] = widths[i].max(c.width());
            }
        }
        let budget = avail.saturating_sub(sep_w * (ncols - 1)).max(ncols);
        while widths.iter().sum::<usize>() > budget {
            let (idx, &max) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
            if max <= 1 {
                break;
            }
            widths[idx] -= 1;
        }
        let border = self.theme.fg("border");
        for (ri, row) in t.rows.iter().enumerate() {
            let header = ri < t.header_rows;
            let cells: Vec<Vec<Line>> = (0..ncols)
                .map(|ci| {
                    let cell = row.get(ci).cloned().unwrap_or_default();
                    let cell = if header { cell.base_style(Style::new().bold()) } else { cell };
                    wrap_line(&cell, widths[ci])
                        .into_iter()
                        .map(|l| if l.width() > widths[ci] { truncate_line(&l, widths[ci]) } else { l })
                        .collect()
                })
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for h in 0..height {
                let mut line = Line::empty();
                for ci in 0..ncols {
                    if ci > 0 {
                        line.push(Span::styled(" │ ", border));
                    }
                    let content = cells[ci].get(h).cloned().unwrap_or_default();
                    let pad = widths[ci].saturating_sub(content.width());
                    let align = t.aligns.get(ci).copied().unwrap_or(Alignment::None);
                    let (l, r) = match align {
                        Alignment::Right => (pad, 0),
                        Alignment::Center => (pad / 2, pad - pad / 2),
                        _ => (0, pad),
                    };
                    if l > 0 {
                        line.push(Span::raw(" ".repeat(l)));
                    }
                    for s in content.spans {
                        line.push(s);
                    }
                    if r > 0 && ci + 1 < ncols {
                        line.push(Span::raw(" ".repeat(r)));
                    }
                }
                self.emit(line, true);
            }
            if header && ri + 1 == t.header_rows {
                let mut line = Line::empty();
                for (ci, w) in widths.iter().enumerate() {
                    if ci > 0 {
                        line.push(Span::styled("─┼─", border));
                    }
                    line.push(Span::styled("─".repeat(*w), border));
                }
                self.emit(line, true);
            }
        }
    }

    fn finish(mut self) -> Vec<Line> {
        if let Some((lang, text)) = self.code.take() {
            self.render_code(&lang, &text);
        }
        if let Some(t) = self.table.take() {
            self.render_table(t);
        }
        self.flush_inline();
        let w = self.width;
        self.out.into_iter().map(|l| if l.width() > w { truncate_line(&l, w) } else { l }).collect()
    }
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

/// Returns the byte index at which `src` can be split so that the prefix consists only of
/// completed blocks (split happens right after a blank line outside any code fence, and the next
/// block does not look like a continuation of a list / quote / indented content).
pub fn stable_split(src: &str) -> usize {
    let mut fence: Option<(char, usize)> = None;
    let mut split = 0;
    let mut offset = 0;
    let mut prev_blank = false;
    let mut blank_end = 0;
    for line in src.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        let content = line.trim_end_matches(['\n', '\r']);
        let trimmed = content.trim_start();
        let indent = content.len() - trimmed.len();
        if prev_blank && fence.is_none() && complete && !trimmed.is_empty() && indent == 0 && !is_continuation(trimmed)
        {
            split = blank_end;
        }
        if indent < 4 {
            let fc = trimmed.chars().next();
            if let Some(c @ ('`' | '~')) = fc {
                let n = trimmed.chars().take_while(|&x| x == c).count();
                if n >= 3 {
                    match fence {
                        None => fence = Some((c, n)),
                        Some((fc, fnn)) if fc == c && n >= fnn && trimmed[n..].trim().is_empty() => fence = None,
                        _ => {}
                    }
                }
            }
        }
        offset += line.len();
        prev_blank = complete && trimmed.is_empty() && fence.is_none();
        if prev_blank {
            blank_end = offset;
        }
    }
    split
}

fn is_continuation(t: &str) -> bool {
    if t.starts_with('>') || t.starts_with('|') {
        return true;
    }
    let b = t.as_bytes();
    if matches!(b[0], b'-' | b'*' | b'+') && (b.len() == 1 || b[1] == b' ') {
        return true;
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && matches!(b.get(digits), Some(b'.') | Some(b')'))
}

/// Incremental renderer for a growing markdown message. The rendered lines of the stable prefix
/// (completed blocks) are cached per width; only the tail block is re-rendered on every update.
#[derive(Default)]
pub struct StreamingMarkdown {
    text: String,
    cache_src_len: usize,
    cache_width: usize,
    cache: Vec<Line>,
}

impl StreamingMarkdown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_text(&mut self, src: &str) {
        if !src.starts_with(&self.text[..self.cache_src_len.min(self.text.len())]) {
            self.cache_src_len = 0;
            self.cache.clear();
        }
        self.text = src.to_string();
    }

    pub fn push(&mut self, delta: &str) {
        self.text.push_str(delta);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Release rendered lines (committed blocks keep only their source; Ctrl+T re-renders).
    pub fn drop_cache(&mut self) {
        self.cache = Vec::new();
        self.cache_src_len = 0;
        self.cache_width = 0;
    }

    /// Lines (from the last `render`) that belong to the stable prefix and won't change.
    pub fn stable_lines(&self) -> usize {
        self.cache.len()
    }

    /// Rows the first `src` bytes render to at `width` (resize: committed rows from the
    /// committed source position).
    pub fn rows_for(&self, src: usize, width: usize, theme: &Theme) -> usize {
        let src = src.min(self.text.len());
        if src == 0 { 0 } else { render_markdown(&self.text[..src], width, theme).len() }
    }

    /// Source bytes covered by [`StreamingMarkdown::stable_lines`] (completed top-level blocks).
    pub fn stable_src(&self) -> usize {
        self.cache_src_len
    }

    pub fn render(&mut self, width: usize, theme: &Theme) -> Vec<Line> {
        let split = stable_split(&self.text);
        if width != self.cache_width || split < self.cache_src_len {
            self.cache = if split == 0 { Vec::new() } else { render_markdown(&self.text[..split], width, theme) };
            self.cache_src_len = split;
            self.cache_width = width;
        } else if split > self.cache_src_len {
            // only the newly completed blocks are parsed; earlier blocks stay cached (SPEC §6.7)
            let more = render_markdown(&self.text[self.cache_src_len..split], width, theme);
            if !self.cache.is_empty() && !more.is_empty() {
                self.cache.push(Line::empty());
            }
            self.cache.extend(more);
            self.cache_src_len = split;
        }
        let tail = render_markdown(&self.text[split..], width, theme);
        let mut out = self.cache.clone();
        if !out.is_empty() && !tail.is_empty() {
            out.push(Line::empty());
        }
        out.extend(tail);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.plain()).collect()
    }

    const DOC: &str = "# Title\n\nSome **bold** and *italic* text with `code` and a [link](https://x.y).\n\n- one\n- two\n  - nested 中文 item that is long enough to wrap around the width\n  - [x] done\n  - [ ] todo\n- three\n\n1. first\n2. second\n\n> quoted text that is fairly long and should wrap nicely in the gutter\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n| 名前 | Value | Note |\n|:--|--:|:-:|\n| 中文 | 12 | ok |\n| b | 3456 | a much longer note cell |\n\n---\n\nEnd ~~struck~~.\n";

    #[test]
    fn widths_bounded() {
        let t = Theme::default();
        for w in [8, 20, 33, 40, 80] {
            for l in render_markdown(DOC, w, &t) {
                assert!(l.width() <= w, "width {w}: {:?} ({})", l.plain(), l.width());
            }
        }
    }

    #[test]
    fn structure() {
        let t = Theme::default();
        let p = plain(&render_markdown(DOC, 80, &t));
        assert_eq!(p[0], "Title");
        assert!(p.iter().any(|l| l.starts_with("• one")));
        assert!(p.iter().any(|l| l.starts_with("  ◦ nested")));
        assert!(p.iter().any(|l| l.starts_with("  ☑ done")));
        assert!(p.iter().any(|l| l.starts_with("  ☐ todo")));
        assert!(p.iter().any(|l| l.starts_with("2. second")));
        assert!(p.iter().any(|l| l.starts_with("│ quoted")));
        assert!(p.iter().any(|l| l == "  fn main() {"));
        assert!(p.iter().any(|l| l.contains("link (https://x.y)")));
        // tight list: no blank between items
        let i = p.iter().position(|l| l.starts_with("• one")).unwrap();
        assert!(p[i + 1].starts_with("• two"));
    }

    #[test]
    fn nested_hanging_indent() {
        let t = Theme::default();
        let p = plain(&render_markdown("- outer item\n  - inner item with quite a few words to wrap\n", 20, &t));
        let i = p.iter().position(|l| l.starts_with("  ◦ inner")).unwrap();
        assert!(p[i + 1].starts_with("    "), "{p:?}");
    }

    #[test]
    fn cjk_table() {
        let t = Theme::default();
        let p = render_markdown("| 名前 | v |\n|--|--|\n| 中文中文 | 1 |\n", 40, &t);
        let rows: Vec<String> = plain(&p);
        // columns aligned: separator position same on every content row
        let col = |s: &str| str_width(&s[..s.find('│').unwrap()]);
        assert_eq!(col(&rows[0]), col(&rows[2]));
        // narrow width: table shrinks and wraps
        for l in render_markdown("| aaaaaaaaaa | bbbbbbbbbbbb |\n|--|--|\n| 中文中文中文 | x |\n", 12, &t) {
            assert!(l.width() <= 12);
        }
    }

    #[test]
    fn unclosed_fence_is_code() {
        let t = Theme::default();
        let p = plain(&render_markdown("intro\n\n```python\ndef f():\n\n    return 1\n", 40, &t));
        assert!(p.iter().any(|l| l == "  def f():"));
        assert!(p.iter().any(|l| l == "      return 1"));
        assert_eq!(stable_split("intro\n\n```python\ndef f():\n\n    return 1\n"), "intro\n\n".len());
    }

    #[test]
    fn streaming_matches_full_and_prefix_stable() {
        let t = Theme::default();
        let mut s = StreamingMarkdown::new();
        let mut last_stable = 0;
        let mut prev_split_lines: Vec<String> = vec![];
        for (i, ch) in DOC.char_indices() {
            s.push(&DOC[i..i + ch.len_utf8()]);
            let r = plain(&s.render(40, &t));
            let split = stable_split(s.text());
            assert!(split >= last_stable);
            if split > 0 {
                let pre = plain(&render_markdown(&DOC[..split], 40, &t));
                assert_eq!(&r[..pre.len()], &pre[..]);
                // previously stable lines never change
                assert_eq!(&r[..prev_split_lines.len()], &prev_split_lines[..]);
                prev_split_lines = pre;
            }
            last_stable = split;
        }
        assert_eq!(plain(&s.render(40, &t)), plain(&render_markdown(DOC, 40, &t)));
    }

    #[test]
    fn sample_render() {
        let t = Theme::default();
        println!();
        for l in render_markdown(DOC, 60, &t) {
            println!("{}", line_to_ansi(&l, 60, ColorMode::TrueColor));
        }
    }
}
