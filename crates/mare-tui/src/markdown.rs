//! Markdown → styled lines (SPEC §6.5.3). Streaming friendly (see [`StreamingMarkdown`]).
//!
//! Every element has a named theme style (`md.h1` … `md.link`) and its symbols come from
//! [`Theme::md`]`.glyphs` (`mare.o.markdown.glyphs`), so both can be changed. Sources per element
//! are in the SPEC table: headings without `#` (pi, jcode, render-markdown) graded after Codex;
//! inline code on `code_bg` with padding (Crush); code blocks as a `code_bg` card with half-block
//! edges (render-markdown), never wrapped (Codex); rotating bullets (render-markdown) with hanging
//! indents (pi); quotes with only the bar colored (Codex, jcode); GitHub alerts (render-markdown);
//! tables without an outer frame, degrading to key/value and then source (Codex, pi).

use pulldown_cmark::{Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::highlight::highlight;
use super::markdown_ascii::ASCII_GLYPHS;
use super::style::*;

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
}

/// Default symbols (plain Unicode any font has); `mare.o.markdown.glyphs` overrides by key.
const GLYPHS: &[(&str, &str)] = &[
    ("bullet1", "•"),
    ("bullet2", "◦"),
    ("bullet3", "▪"),
    ("rule", "─"),
    ("quote", "▎"),
    ("code_top", "▄"),
    ("code_bottom", "▀"),
    ("streaming", "⋯"),
    ("task_done", "[✓]"),
    ("task_todo", "[ ]"),
    ("table_rule", "━"),
    ("note", "ⓘ"),
    ("tip", "✓"),
    ("important", "!"),
    ("warning", "⚠"),
    ("caution", "✕"),
];

/// Nerd Font replacements when `mare.o.icons = "nerd"` (render-markdown's callout icons).
const NERD: &[(&str, &str)] = &[
    ("note", "\u{f05a}"),
    ("tip", "\u{f0335}"),
    ("important", "\u{f017e}"),
    ("warning", "\u{f002a}"),
    ("caution", "\u{f0ce6}"),
];

/// Longest horizontal rule (pi, Kimi).
const RULE_MAX: usize = 80;
/// Column gap in tables (Codex).
const TABLE_GAP: usize = 2;
/// Rows a Markdown image may take.
const IMAGE_ROWS: usize = 16;

/// Render a complete markdown document to lines no wider than `width` (code lines excepted:
/// they're never wrapped — the live area cuts them, scrollback lets the terminal wrap them).
/// Footnote definitions are collected at the end of the document (SPEC §6.5.3, jcode).
pub fn render_markdown(src: &str, width: usize, theme: &Theme) -> Vec<Line> {
    let (mut body, notes) = render_parts(src, width, theme);
    join_blocks(&mut body, notes);
    body
}

type Ev<'a> = (Event<'a>, std::ops::Range<usize>);

/// The body and the footnote definitions of `src`, rendered separately so a streaming message
/// can keep its footnotes after the still-growing tail.
fn render_parts(src: &str, width: usize, theme: &Theme) -> (Vec<Line>, Vec<Line>) {
    let width = width.max(4);
    let events = loose_footnote_refs(Parser::new_ext(src, options()).into_offset_iter().collect());
    let (mut body, mut notes) = (Vec::new(), Vec::new());
    let mut depth = 0usize;
    // the pictures are queued as they're drawn: all of an answer's in one pass, prepared side by
    // side (SPEC §6.7)
    for (ev, range) in events {
        let into_notes = depth > 0 || matches!(ev, Event::Start(Tag::FootnoteDefinition(_)));
        match &ev {
            Event::Start(Tag::FootnoteDefinition(_)) => depth += 1,
            Event::End(TagEnd::FootnoteDefinition) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if into_notes { notes.push((ev, range)) } else { body.push((ev, range)) }
    }
    (run(&body, width, theme, src), run(&notes, width, theme, src))
}

fn run(events: &[Ev], width: usize, theme: &Theme, src: &str) -> Vec<Line> {
    let mut r = Renderer::new(width, theme, src);
    for i in 0..events.len() {
        let (ev, range) = events[i].clone();
        if let Event::Start(Tag::List(Some(_))) = &ev {
            r.next_list_width = ordered_list_width(&events[i..]);
        }
        r.range = range;
        r.event(ev);
    }
    r.finish()
}

/// Append `more` after `out` with one blank line between non-empty parts.
fn join_blocks(out: &mut Vec<Line>, more: Vec<Line>) {
    if !out.is_empty() && !more.is_empty() {
        out.push(Line::empty());
    }
    out.extend(more);
}

/// A `[^label]` whose definition is not in this source (a streamed block rendered on its own, or
/// a definition still to come) is shown like a resolved reference instead of as raw text.
fn loose_footnote_refs(events: Vec<Ev>) -> Vec<Ev> {
    type Pending = Option<(String, std::ops::Range<usize>)>;
    fn flush(pending: &mut Pending, out: &mut Vec<Ev>) {
        let Some((text, range)) = pending.take() else { return };
        let mut rest = text.as_str();
        while let Some(i) = rest.find("[^") {
            let after = &rest[i + 2..];
            let len = after.find(|c: char| c == ']' || c == '[' || c.is_whitespace()).unwrap_or(after.len());
            if len == 0 || !after[len..].starts_with(']') {
                out.push((Event::Text(rest[..i + 2].to_string().into()), range.clone()));
                rest = after;
                continue;
            }
            if i > 0 {
                out.push((Event::Text(rest[..i].to_string().into()), range.clone()));
            }
            out.push((Event::FootnoteReference(after[..len].to_string().into()), range.clone()));
            rest = &after[len + 1..];
        }
        if !rest.is_empty() {
            out.push((Event::Text(rest.to_string().into()), range));
        }
    }
    let mut out: Vec<Ev> = Vec::with_capacity(events.len());
    let mut code = 0usize;
    let mut pending: Pending = None;
    for (ev, range) in events {
        match ev {
            Event::Text(t) if code == 0 => match &mut pending {
                Some((s, r)) => {
                    s.push_str(&t);
                    r.end = range.end;
                }
                None => pending = Some((t.to_string(), range)),
            },
            ev => {
                flush(&mut pending, &mut out);
                match &ev {
                    Event::Start(Tag::CodeBlock(_)) => code += 1,
                    Event::End(TagEnd::CodeBlock) => code = code.saturating_sub(1),
                    _ => {}
                }
                out.push((ev, range));
            }
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Width of the largest number of the ordered list that starts at `events[0]` (right-aligned
/// numbers, Codex `:827`).
fn ordered_list_width(events: &[Ev]) -> usize {
    let Some((Event::Start(Tag::List(Some(start))), _)) = events.first() else { return 1 };
    let (mut depth, mut items) = (0usize, 0u64);
    for (ev, _) in events {
        match ev {
            Event::Start(Tag::List(_)) => depth += 1,
            Event::End(TagEnd::List(_)) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Event::Start(Tag::Item) if depth == 1 => items += 1,
            _ => {}
        }
    }
    (start + items.saturating_sub(1)).to_string().len()
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF | 0x2E80..=0x2FFF | 0x3000..=0x303F | 0x3040..=0x30FF | 0x3100..=0x31FF
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA960..=0xA97F | 0xAC00..=0xD7FF | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// A link target that is a local file path (shown in the inline-code style, Codex `:1850`).
fn is_local_path(url: &str) -> bool {
    !url.is_empty() && !url.contains("://") && !url.starts_with('#') && !url.starts_with("mailto:")
}

struct Frame {
    first: Vec<Span>,
    rest: Vec<Span>,
    used: bool,
    is_item: bool,
}

struct ListState {
    next: Option<u64>,
    width: usize,
}

struct TableState {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Line>>,
    header_rows: usize,
    cur: Vec<Line>,
    source: String,
}

struct Link {
    url: String,
    /// where the link text starts: (inline line index, span count)
    text_start: (usize, usize),
    local: bool,
}

struct Renderer<'t> {
    width: usize,
    theme: &'t Theme,
    src: &'t str,
    range: std::ops::Range<usize>,
    out: Vec<Line>,
    /// rows of `out` that are code lines (never wrapped or cut here)
    code_rows: Vec<bool>,
    frames: Vec<Frame>,
    lists: Vec<ListState>,
    next_list_width: usize,
    styles: Vec<Style>,
    inline: Vec<Line>,
    pending_blank: bool,
    code: Option<(String, String)>, // (lang, text)
    /// the open code block has no closing fence yet (it's streaming)
    code_open: bool,
    table: Option<TableState>,
    links: Vec<Link>,
    /// a local Markdown image being shown: its path (alt text is not printed)
    image: Option<String>,
}

impl<'t> Renderer<'t> {
    fn new(width: usize, theme: &'t Theme, src: &'t str) -> Self {
        Renderer {
            width,
            theme,
            src,
            range: 0..0,
            out: Vec::new(),
            code_rows: Vec::new(),
            frames: Vec::new(),
            lists: Vec::new(),
            next_list_width: 1,
            styles: vec![Style::new()],
            inline: Vec::new(),
            pending_blank: false,
            code: None,
            code_open: false,
            table: None,
            links: Vec::new(),
            image: None,
        }
    }

    fn glyph(&self, key: &str) -> String {
        if let Some(g) = self.theme.md.glyphs.get(key) {
            return g.clone();
        }
        if self.theme.icons == "nerd"
            && let Some((_, g)) = NERD.iter().find(|(k, _)| *k == key)
        {
            return g.to_string();
        }
        // emoji-ambiguous terminals (`emoji_wide = false`) select icons = "ascii" (SPEC §8.1)
        if self.theme.icons == "ascii"
            && let Some((_, g)) = ASCII_GLYPHS.iter().find(|(k, _)| *k == key)
        {
            return g.to_string();
        }
        GLYPHS.iter().find(|(k, _)| *k == key).map(|(_, g)| g.to_string()).unwrap_or_default()
    }

    fn st(&self, name: &str) -> Style {
        self.theme.style(name)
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

    fn push_out(&mut self, line: Line, code: bool) {
        self.out.push(line);
        self.code_rows.push(code);
    }

    fn emit(&mut self, line: Line, consume: bool) {
        let p = self.prefix(consume);
        let raw = line.raw.clone();
        let mut l = line.prefixed(p);
        l.raw = raw;
        self.push_out(l, false);
    }

    fn emit_code(&mut self, line: Line) {
        let p = self.prefix(true);
        let fill = line.fill_bg;
        let mut l = line.prefixed(p);
        l.fill_bg = fill;
        self.push_out(l, true);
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
        self.push_out(Line::new(p), false);
    }

    /// Text with the current style; italics are dropped on CJK runs (SPEC §6.5.3).
    fn text(&mut self, t: &str) {
        if self.image.is_some() {
            return;
        }
        let st = self.style();
        if self.inline.is_empty() {
            self.inline.push(Line::empty());
        }
        let line = self.inline.last_mut().unwrap();
        if !st.italic || !t.chars().any(is_cjk) {
            line.push(Span::styled(t, st));
            return;
        }
        let mut plain = st;
        plain.italic = false;
        let mut run = String::new();
        let mut run_cjk = None;
        for c in t.chars() {
            let cjk = is_cjk(c);
            if run_cjk.is_some_and(|r| r != cjk) {
                line.push(Span::styled(std::mem::take(&mut run), if run_cjk == Some(true) { plain } else { st }));
            }
            run_cjk = Some(cjk);
            run.push(c);
        }
        if !run.is_empty() {
            line.push(Span::styled(run, if run_cjk == Some(true) { plain } else { st }));
        }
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
            Event::Code(t) | Event::InlineMath(t) => {
                // no backticks; padding on both sides (Crush `styles.go:38-47`), plain spaces;
                // `$…$` math is not rendered either: its source shows in the code style
                let st = self.style().patch(self.st("md.code"));
                if self.image.is_none() {
                    if self.inline.is_empty() {
                        self.inline.push(Line::empty());
                    }
                    self.inline.last_mut().unwrap().push(Span::styled(format!(" {t} "), st));
                }
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.hard_break(),
            Event::Rule => {
                self.block_start();
                let w = self.avail().min(RULE_MAX);
                let g = self.glyph("rule");
                let line = Line::styled(g.repeat(w / str_width(&g).max(1)), self.st("md.rule"));
                self.emit(line, true);
                self.pending_blank = true;
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let text = strip_html_comments(&h);
                let st = self.st("md.html");
                for (i, part) in text.trim_end_matches('\n').split('\n').enumerate() {
                    if i > 0 {
                        self.hard_break();
                    }
                    self.styles.push(st);
                    self.text(part);
                    self.styles.pop();
                }
            }
            Event::TaskListMarker(checked) => {
                let (glyph, st) = if checked {
                    (format!("{} ", self.glyph("task_done")), self.st("md.task_done"))
                } else {
                    (format!("{} ", self.glyph("task_todo")), self.st("md.task_todo"))
                };
                if let Some(f) = self.frames.iter_mut().rev().find(|f| f.is_item)
                    && !f.used
                {
                    // the checkbox takes the bullet's place (Crush)
                    let w = str_width(&glyph);
                    f.first = vec![Span::styled(glyph.clone(), st)];
                    f.rest = vec![Span::raw(" ".repeat(w))];
                }
            }
            Event::FootnoteReference(r) => {
                let st = self.st("md.footnote");
                self.styles.push(st);
                self.text(&format!("[{r}]"));
                self.styles.pop();
            }
            Event::DisplayMath(m) => {
                // `$$…$$` is not rendered: its source shows as a code card (SPEC §6.5.3)
                self.flush_inline();
                self.render_code("", &m, false);
            }
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.block_start(),
            Tag::Heading { level, .. } => {
                // a blank line before every heading except at the start
                if !self.out.is_empty() {
                    self.pending_blank = true;
                }
                self.block_start();
                let name = match level {
                    HeadingLevel::H1 => "md.h1",
                    HeadingLevel::H2 => "md.h2",
                    HeadingLevel::H3 => "md.h3",
                    HeadingLevel::H4 => "md.h4",
                    HeadingLevel::H5 => "md.h5",
                    HeadingLevel::H6 => "md.h6",
                };
                let st = self.st(name);
                self.styles.push(st);
            }
            Tag::BlockQuote(kind) => {
                self.block_start();
                let (bar_style, alert) = match kind {
                    Some(k) => {
                        let (key, title, style) = match k {
                            BlockQuoteKind::Note => ("note", "Note", "md.alert_note"),
                            BlockQuoteKind::Tip => ("tip", "Tip", "md.alert_tip"),
                            BlockQuoteKind::Important => ("important", "Important", "md.alert_important"),
                            BlockQuoteKind::Warning => ("warning", "Warning", "md.alert_warning"),
                            BlockQuoteKind::Caution => ("caution", "Caution", "md.alert_caution"),
                        };
                        (self.st(style), Some(format!("{} {title}", self.glyph(key))))
                    }
                    None => (self.st("md.quote_bar"), None),
                };
                let g = vec![Span::styled(format!("{} ", self.glyph("quote")), Style { bold: false, ..bar_style })];
                self.frames.push(Frame { first: g.clone(), rest: g, used: false, is_item: false });
                if let Some(title) = alert {
                    self.emit(Line::styled(title, bar_style.bold()), true);
                }
                let q = self.st("md.quote");
                self.styles.push(q);
            }
            Tag::CodeBlock(kind) => {
                self.block_start();
                let (lang, fenced) = match kind {
                    CodeBlockKind::Fenced(l) => (l.split_whitespace().next().unwrap_or("").to_string(), true),
                    CodeBlockKind::Indented => (String::new(), false),
                };
                // pulldown-cmark closes an unterminated fence at the end of the document: look
                // at the source for the closing fence (`lang ⋯` while the block streams)
                self.code_open = fenced && {
                    let block = self.src.get(self.range.clone()).unwrap_or("");
                    let fence: String = block.trim_start().chars().take_while(|c| *c == '`' || *c == '~').collect();
                    let last = block.trim_end().lines().last().unwrap_or("").trim();
                    block.trim_end().lines().count() < 2
                        || !(last.starts_with(&fence)
                            && last.trim_start_matches(fence.chars().next().unwrap_or('`')).is_empty())
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.block_start();
                } else {
                    self.flush_inline();
                }
                let width = if start.is_some() { self.next_list_width } else { 1 };
                self.lists.push(ListState { next: start, width });
            }
            Tag::Item => {
                self.flush_inline();
                if self.pending_blank && !self.out.is_empty() {
                    self.emit_blank();
                }
                self.pending_blank = false;
                let depth = self.lists.len().saturating_sub(1);
                let (marker, st) = match self.lists.last_mut() {
                    Some(ListState { next: Some(n), width }) => {
                        let m = format!("{:>w$}. ", n, w = *width);
                        *n += 1;
                        (m, self.st("md.number"))
                    }
                    _ => {
                        let g = self.glyph(["bullet1", "bullet2", "bullet3"][depth % 3]);
                        (format!("{g} "), self.st("md.bullet"))
                    }
                };
                let w = str_width(&marker);
                self.frames.push(Frame {
                    first: vec![Span::styled(marker, st)],
                    rest: vec![Span::raw(" ".repeat(w))],
                    used: false,
                    is_item: true,
                });
            }
            Tag::Table(aligns) => {
                self.block_start();
                let source = self.src.get(self.range.clone()).unwrap_or("").to_string();
                self.table = Some(TableState { aligns, rows: vec![], header_rows: 0, cur: vec![], source });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.cur.clear();
                }
            }
            Tag::TableCell => self.inline.clear(),
            Tag::Emphasis => self.push_style(|s| s.italic()),
            Tag::Strong => self.push_style(|s| s.bold()),
            Tag::Strikethrough => {
                let st = self.st("md.strike");
                self.push_style(|s| s.patch(st).strike())
            }
            Tag::Link { dest_url, .. } => {
                let pos = (self.inline.len(), self.inline.last().map_or(0, |l| l.spans.len()));
                let local = is_local_path(&dest_url);
                self.links.push(Link { url: dest_url.to_string(), text_start: pos, local });
                let st = if local {
                    self.st("md.path")
                } else {
                    let mut st = self.st("md.link");
                    // OSC 8: the text is clickable where the terminal supports it
                    if self.theme.md.osc8 && !dest_url.starts_with('#') {
                        st = st.link(&dest_url);
                    }
                    st
                };
                self.push_style(|s| s.patch(st));
            }
            Tag::Image { dest_url, .. } => {
                let url = dest_url.to_string();
                if is_local_path(&url) && std::path::Path::new(&url).is_file() {
                    self.image = Some(url);
                } else {
                    let st = self.st("md.image");
                    self.styles.push(st);
                    self.text("[image: ");
                }
            }
            Tag::FootnoteDefinition(label) => {
                self.block_start();
                let st = self.st("md.footnote");
                let first = format!("[{label}] ");
                let w = str_width(&first);
                self.frames.push(Frame {
                    first: vec![Span::styled(first, st)],
                    rest: vec![Span::raw(" ".repeat(w))],
                    used: false,
                    is_item: false,
                });
                self.styles.push(st);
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
                    let open = self.code_open;
                    self.render_code(&lang, &text, open);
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
                    // without OSC 8 the URL follows the text, dim; the same text and URL once
                    let osc8 = self.theme.md.osc8 && mare_shared::ansi::valid_link(url) && !link.local;
                    if !link.local && !osc8 && !url.is_empty() && url != text && !url.starts_with('#') {
                        let st = self.st("md.link_url");
                        self.styles.push(st);
                        self.text(&format!(" ({url})"));
                        self.styles.pop();
                    }
                }
            }
            TagEnd::Image => {
                if let Some(path) = self.image.take() {
                    // a local image: its own rows (SPEC §6.5.1)
                    self.flush_inline();
                    let avail = self.avail();
                    let lines =
                        super::image::render(&super::image::Source::Path(path), IMAGE_ROWS, avail, avail, self.theme);
                    for l in lines {
                        self.emit(l, true);
                    }
                } else {
                    self.text("]");
                    self.pop_style();
                }
            }
            TagEnd::FootnoteDefinition => {
                self.flush_inline();
                self.frames.pop();
                self.pop_style();
                self.pending_blank = true;
            }
            _ => {}
        }
    }

    /// A code block as a card (SPEC §6.5.3): `code_bg` rows between `▄` / `▀` edges, the language
    /// top right (`lang ⋯` while it streams), optional line numbers, never wrapped.
    fn render_code(&mut self, lang: &str, text: &str, streaming: bool) {
        let text = text.strip_suffix('\n').unwrap_or(text);
        let avail = self.avail();
        let bg = self.theme.style("md.code_block").bg.or(self.theme.style("code_bg").bg);
        let card = self.st("md.code_block");
        let mut lines = highlight(text, lang, self.theme);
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

    fn render_table(&mut self, t: TableState) {
        let ncols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let avail = self.avail();
        let gaps = TABLE_GAP * (ncols - 1);
        let mut widths = vec![1usize; ncols];
        let mut mins = vec![1usize; ncols];
        for row in &t.rows {
            for (i, c) in row.iter().enumerate() {
                widths[i] = widths[i].max(c.width());
                // narrowest a column may get: its longest word (Codex), at least 3
                let word = c.plain().split_whitespace().map(str_width).max().unwrap_or(0);
                mins[i] = mins[i].max(word.clamp(3, 16).min(widths[i]));
            }
        }
        if mins.iter().sum::<usize>() + gaps > avail {
            // too narrow for columns: each row as "key: value" lines, then the source (pi :1001)
            if avail >= 16 && t.header_rows > 0 {
                return self.render_table_kv(&t);
            }
            let st = self.st("md.html");
            for l in t.source.trim_end().lines() {
                for w in wrap_line(&Line::styled(l, st), avail) {
                    self.emit(w, true);
                }
            }
            return;
        }
        // narrow the widest columns until the table fits (cells then wrap)
        while widths.iter().sum::<usize>() + gaps > avail {
            let Some((idx, _)) = widths.iter().enumerate().filter(|(i, w)| **w > mins[*i]).max_by_key(|(_, w)| **w)
            else {
                break;
            };
            widths[idx] -= 1;
        }
        let header_st = self.st("md.table_header");
        for (ri, row) in t.rows.iter().enumerate() {
            let header = ri < t.header_rows;
            let cells: Vec<Vec<Line>> = (0..ncols)
                .map(|ci| {
                    let cell = row.get(ci).cloned().unwrap_or_default();
                    let cell = if header { cell.base_style(header_st) } else { cell };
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
                        line.push(Span::raw(" ".repeat(TABLE_GAP)));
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
                let total = widths.iter().sum::<usize>() + gaps;
                let g = self.glyph("table_rule");
                let line = Line::styled(g.repeat(total / str_width(&g).max(1)), self.st("md.table_rule"));
                self.emit(line, true);
            }
        }
    }

    /// Codex `table_key_value.rs`: every body row as `header: value` lines, rows apart.
    fn render_table_kv(&mut self, t: &TableState) {
        let header = t.rows.first().cloned().unwrap_or_default();
        let key_st = self.st("md.table_header");
        let avail = self.avail();
        for (ri, row) in t.rows.iter().enumerate().skip(t.header_rows) {
            if ri > t.header_rows {
                self.emit_blank();
            }
            for (ci, cell) in row.iter().enumerate() {
                let key = header.get(ci).map(Line::plain).unwrap_or_default();
                let mut l = Line::new(vec![Span::styled(format!("{key}: "), key_st)]);
                let indent = vec![Span::raw("  ")];
                for s in &cell.spans {
                    l.push(s.clone());
                }
                for w in wrap_line_indent(&l, avail, &indent) {
                    self.emit(w, true);
                }
            }
        }
    }

    fn finish(mut self) -> Vec<Line> {
        if let Some((lang, text)) = self.code.take() {
            // the fence is still open: the block is streaming
            self.render_code(&lang, &text, true);
        }
        if let Some(t) = self.table.take() {
            self.render_table(t);
        }
        self.flush_inline();
        let w = self.width;
        self.out
            .into_iter()
            .zip(self.code_rows)
            .map(|(l, code)| if !code && l.width() > w { truncate_line(&l, w) } else { l })
            .collect()
    }
}

/// HTML shown as dim text without its comments (pi `:748`, jcode).
fn strip_html_comments(h: &str) -> String {
    let mut out = String::new();
    let mut rest = h;
    while let Some(i) = rest.find("<!--") {
        out.push_str(&rest[..i]);
        match rest[i..].find("-->") {
            Some(j) => rest = &rest[i + j + 3..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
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
    /// footnote definitions of the stable prefix: shown after the tail, not part of `cache`
    cache_notes: Vec<Line>,
    /// [`super::image::generation`] the cache was built under (pictures at that size)
    cache_images: u64,
}

impl StreamingMarkdown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_text(&mut self, src: &str) {
        if !src.starts_with(&self.text[..self.cache_src_len.min(self.text.len())]) {
            self.cache_src_len = 0;
            self.cache.clear();
            self.cache_notes.clear();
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
        self.cache_notes = Vec::new();
        self.cache_src_len = 0;
        self.cache_width = 0;
    }

    /// Lines (from the last `render`) that belong to the stable prefix and won't change.
    pub fn stable_lines(&self) -> usize {
        self.cache.len()
    }

    /// Rows the first `src` bytes render to at `width` (resize: committed rows from the
    /// committed source position). Footnotes are not counted: they stay below the tail.
    pub fn rows_for(&self, src: usize, width: usize, theme: &Theme) -> usize {
        let src = src.min(self.text.len());
        if src == 0 { 0 } else { render_parts(&self.text[..src], width, theme).0.len() }
    }

    /// Source bytes covered by [`StreamingMarkdown::stable_lines`] (completed top-level blocks).
    pub fn stable_src(&self) -> usize {
        self.cache_src_len
    }

    pub fn render(&mut self, width: usize, theme: &Theme) -> Vec<Line> {
        self.render_from(width, theme, 0)
    }

    /// The rendered rows from row `skip` on — what a streaming block still shows live once its
    /// first `skip` rows are in the scrollback. Only the source after the stable prefix is
    /// scanned and parsed, and only the rows asked for are copied (SPEC §6.7).
    pub fn render_from(&mut self, width: usize, theme: &Theme, skip: usize) -> Vec<Line> {
        // a stable split is right after a blank line outside any fence, where the scanner's
        // state is fresh: scanning on from the cached split finds the same later splits
        let images = super::image::generation();
        let fresh = width == self.cache_width && images == self.cache_images;
        let from = if fresh { self.cache_src_len.min(self.text.len()) } else { 0 };
        let split = from + stable_split(&self.text[from..]);
        let waited = super::image::unsettled();
        if !fresh || split < self.cache_src_len {
            (self.cache, self.cache_notes) =
                if split == 0 { Default::default() } else { render_parts(&self.text[..split], width, theme) };
            self.cache_src_len = split;
            self.cache_width = width;
            self.cache_images = images;
        } else if split > self.cache_src_len {
            // only the newly completed blocks are parsed; earlier blocks stay cached (SPEC §6.7)
            let (more, notes) = render_parts(&self.text[self.cache_src_len..split], width, theme);
            join_blocks(&mut self.cache, more);
            join_blocks(&mut self.cache_notes, notes);
            self.cache_src_len = split;
        }
        // a picture of the stable prefix is still being prepared: its placeholder is in the
        // cache — build it all again next time (it's only kept for this frame)
        if super::image::unsettled() != waited {
            self.cache_width = 0;
        }
        // footnotes stay after the growing tail: at the end of the answer (SPEC §6.5.3)
        let (tail, tail_notes) = render_parts(&self.text[split..], width, theme);
        let mut rest = tail;
        let mut notes = self.cache_notes.clone();
        join_blocks(&mut notes, tail_notes);
        join_blocks(&mut rest, notes);
        if !self.cache.is_empty() && !rest.is_empty() {
            rest.insert(0, Line::empty());
        }
        if skip <= self.cache.len() {
            let mut out = Vec::with_capacity(self.cache.len() - skip + rest.len());
            out.extend_from_slice(&self.cache[skip..]);
            out.extend(rest);
            out
        } else {
            rest.split_off((skip - self.cache.len()).min(rest.len()))
        }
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
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        // everything but code lines (never wrapped) stays within the width
        let prose = DOC.replace("```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n", "");
        for w in [8, 20, 33, 40, 80] {
            for l in render_markdown(&prose, w, &t) {
                assert!(l.width() <= w, "width {w}: {:?} ({})", l.plain(), l.width());
            }
        }
    }

    #[test]
    fn structure() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let p = plain(&render_markdown(DOC, 80, &t));
        assert_eq!(p[0], "Title");
        assert!(p.iter().any(|l| l.starts_with("• one")));
        assert!(p.iter().any(|l| l.starts_with("  ◦ nested")));
        assert!(p.iter().any(|l| l.starts_with("  [✓] done")));
        assert!(p.iter().any(|l| l.starts_with("  [ ] todo")));
        assert!(p.iter().any(|l| l.starts_with("2. second")));
        assert!(p.iter().any(|l| l.starts_with("▎ quoted")));
        assert!(p.iter().any(|l| l.starts_with(" fn main() {") && l.ends_with("rust ")));
        assert!(p.iter().any(|l| l.contains("link (https://x.y)")));
        // tight list: no blank between items
        let i = p.iter().position(|l| l.starts_with("• one")).unwrap();
        assert!(p[i + 1].starts_with("• two"));
    }

    #[test]
    fn nested_hanging_indent() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let p = plain(&render_markdown("- outer item\n  - inner item with quite a few words to wrap\n", 20, &t));
        let i = p.iter().position(|l| l.starts_with("  ◦ inner")).unwrap();
        assert!(p[i + 1].starts_with("    "), "{p:?}");
    }

    #[test]
    fn cjk_table() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let p = render_markdown("| 名前 | v |\n|--|--|\n| 中文中文 | 1 |\n", 40, &t);
        let rows: Vec<String> = plain(&p);
        // columns aligned: the second column starts at the same cell on every content row
        let col = |s: &str| str_width(s.trim_end().rsplit_once("  ").map(|(a, _)| a).unwrap_or(""));
        assert_eq!(col(&rows[0]), col(&rows[2]));
        assert!(rows[1].starts_with('━'));
        // narrow width: table shrinks and wraps
        for l in render_markdown("| aaaaaaaaaa | bbbbbbbbbbbb |\n|--|--|\n| 中文中文中文 | x |\n", 12, &t) {
            assert!(l.width() <= 12);
        }
    }

    #[test]
    fn unclosed_fence_is_code() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let p = plain(&render_markdown("intro\n\n```python\ndef f():\n\n    return 1\n", 40, &t));
        // still streaming: the card's label says so
        assert!(p.iter().any(|l| l.starts_with(" def f():") && l.ends_with("python ⋯ ")), "{p:?}");
        assert!(p.iter().any(|l| l == "     return 1 "));
        assert_eq!(stable_split("intro\n\n```python\ndef f():\n\n    return 1\n"), "intro\n\n".len());
    }

    #[test]
    fn streaming_render_from_is_the_tail_of_render() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let mut sm = StreamingMarkdown::new();
        let mut reference = StreamingMarkdown::new();
        for (i, ch) in DOC.char_indices() {
            let mut b = [0u8; 4];
            sm.push(ch.encode_utf8(&mut b));
            reference.push(ch.encode_utf8(&mut b));
            if i % 7 != 0 {
                continue;
            }
            let full = plain(&reference.render(40, &t));
            assert_eq!(full, plain(&render_markdown_stream_ref(&DOC[..i + ch.len_utf8()], 40, &t)));
            for skip in [0, 1, 3, full.len().saturating_sub(1), full.len(), full.len() + 2] {
                let want: Vec<String> = full.iter().skip(skip).cloned().collect();
                assert_eq!(plain(&sm.render_from(40, &t, skip)), want, "at {i}, skip {skip}");
            }
        }
    }

    /// What a from-scratch streaming render shows for `src` (no incremental state).
    fn render_markdown_stream_ref(src: &str, w: usize, t: &Theme) -> Vec<Line> {
        let mut sm = StreamingMarkdown::new();
        sm.push(src);
        sm.render(w, t)
    }

    #[test]
    fn streaming_matches_full_and_prefix_stable() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    fn footnotes_are_collected_at_the_end_while_streaming_too() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let doc = "Claim[^1] and more[^n].\n\n[^1]: first note.\n\nMiddle paragraph.\n\n[^n]: second note.\n\n```\nraw [^1] stays\n```\n\nLast words.\n";
        let full = plain(&render_markdown(doc, 40, &t));
        assert_eq!(full[0], "Claim[1] and more[n].");
        let tail: Vec<&str> = full.iter().rev().take(3).rev().map(String::as_str).collect();
        assert_eq!(tail, ["[1] first note.", "", "[n] second note."], "{full:#?}");
        assert!(full.iter().any(|l| l.contains("raw [^1] stays")), "code is left alone: {full:#?}");
        let last_words = full.iter().position(|l| l == "Last words.").unwrap();
        assert!(last_words < full.len() - 3);
        // the reference is dim like a resolved one even when its block is rendered on its own
        let alone = render_markdown("Claim[^1] here.\n", 40, &t);
        assert_eq!(alone[0].plain(), "Claim[1] here.");
        assert!(alone[0].spans.iter().any(|s| s.text == "[1]" && s.style == t.style("md.footnote")));
        // streaming: the notes stay below the growing tail and the result matches the full render
        let mut s = StreamingMarkdown::new();
        for (i, ch) in doc.char_indices() {
            s.push(&doc[i..i + ch.len_utf8()]);
            let r = plain(&s.render(40, &t));
            if r.iter().any(|l| l.starts_with("[n] ")) {
                assert!(r.last().unwrap().starts_with("[n] "), "{r:#?}");
            }
            assert_eq!(s.rows_for(s.stable_src(), 40, &t), s.stable_lines());
        }
        assert_eq!(plain(&s.render(40, &t)), full);
    }

    #[test]
    fn plain_dump() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let doc = format!(
            "{DOC}\n> [!WARNING]\n> careful here\n\nSee [file](src/main.rs) and [site](https://x.y).\n\n10. ten\n11. eleven\n"
        );
        for l in render_markdown(&doc, 40, &t) {
            println!("|{}|", l.plain());
        }
    }

    #[test]
    fn sample_render() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        println!();
        for l in render_markdown(DOC, 60, &t) {
            println!("{}", line_to_ansi(&l, 60, ColorMode::TrueColor));
        }
    }
}

/// Every element of SPEC §6.5.3, in the dark and light 薄暮 palettes and with `ambiwidth =
/// "double"` — screen-text snapshots (text plus styled runs).
#[cfg(test)]
mod style_snapshots {
    use super::*;
    use crate::snapshot::describe;

    pub(crate) const ELEMENTS: &str = "\
# Heading one

Paragraph with **bold**, *italic*, *斜体中文*, ~~struck~~ and `inline code`.

## Heading two

### Heading three

#### Heading four

- level one
  - level two
    - level three
- loose? no

1. first
2. second
3. third
4. fourth
5. fifth
6. sixth
7. seventh
8. eighth
9. ninth
10. tenth

- [x] done
- [ ] todo

> a quote
> > nested

> [!NOTE]
> note text

> [!TIP]
> tip text

> [!IMPORTANT]
> important text

> [!WARNING]
> warning text

> [!CAUTION]
> caution text

| Name | Count | Note |
|:-----|------:|:----:|
| a    | 1     | ok   |
| bb   | 22    | fine |

---

A [link](https://example.com), a [same](https://same.test) link written as <https://same.test>, and a [file](src/main.rs).

![remote](https://example.com/x.png)

Footnote[^1] here. <span>inline html</span><!-- hidden -->

[^1]: the footnote.

```rust
fn main() {
    println!(\"hi\");
}
```
";

    /// The 薄暮 palette (SPEC §6.3.2) mapped onto the md.* styles, as theme-default does.
    fn flavor(dark: bool) -> Theme {
        let hex = |s: &str| Color::parse(s).unwrap();
        let p = |d: &str, l: &str| hex(if dark { d } else { l });
        let (accent, accent2, text, muted, dim, border, code_bg) = (
            p("#a0a4ff", "#5558d6"),
            p("#ffa38f", "#d8604c"),
            p("#cdd6f4", "#4c4f69"),
            p("#b2b4d4", "#585b6f"),
            p("#8f91b1", "#656879"),
            p("#707199", "#82839c"),
            p("#181825", "#e5e7eb"),
        );
        let (green, yellow, red, blue) =
            (p("#9cd8b0", "#2f8a5c"), p("#f0d38f", "#a0780f"), p("#f57fa0", "#c8406a"), p("#85c1f5", "#2675c4"));
        let mut t = Theme::default();
        let fg = |c| Style::new().fg(c);
        for (k, st) in [
            ("md.h1", fg(accent).bold()),
            ("md.h2", fg(accent).bold()),
            ("md.h3", fg(text).bold()),
            ("md.h4", fg(muted).bold()),
            ("md.code", fg(accent2).bg(code_bg)),
            ("md.code_block", Style::new().bg(code_bg)),
            ("md.code_edge", fg(code_bg)),
            ("md.code_lang", fg(dim)),
            ("md.bullet", fg(accent)),
            ("md.number", fg(accent)),
            ("md.task_done", fg(green)),
            ("md.task_todo", fg(dim)),
            ("md.quote", fg(muted)),
            ("md.quote_bar", fg(border)),
            ("md.alert_note", fg(blue)),
            ("md.alert_tip", fg(green)),
            ("md.alert_important", fg(accent)),
            ("md.alert_warning", fg(yellow)),
            ("md.alert_caution", fg(red)),
            ("md.table_rule", fg(border)),
            ("md.rule", fg(border)),
            ("md.link", fg(blue).underline()),
            ("md.link_url", fg(dim)),
            ("md.path", fg(accent2).bg(code_bg)),
            ("md.footnote", fg(dim)),
            ("md.html", fg(dim)),
            ("md.strike", fg(dim)),
            ("md.image", fg(dim)),
        ] {
            t.set_style(k, st);
        }
        t
    }

    #[test]
    fn elements_dark() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        insta::assert_snapshot!(describe(&render_markdown(ELEMENTS, 60, &flavor(true))));
    }

    #[test]
    fn elements_light() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        insta::assert_snapshot!(describe(&render_markdown(ELEMENTS, 60, &flavor(false))));
    }

    #[test]
    fn links_with_osc8_show_only_their_text() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut t = flavor(true);
        t.md.osc8 = true;
        let p: Vec<String> = render_markdown("A [link](https://example.com) and [file](src/main.rs).", 60, &t)
            .iter()
            .map(Line::plain)
            .collect();
        assert_eq!(p, vec!["A link and file."]);
    }

    #[test]
    fn ambiwidth_double_keeps_columns_aligned() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_ambiwidth_double(true);
        let lines = render_markdown("- one\n  - two\n- [x] done\n\n> [!WARNING]\n> wide icons\n", 40, &flavor(true));
        set_ambiwidth_double(false);
        insta::assert_snapshot!(describe(&lines));
    }

    #[test]
    fn math_shows_its_source_in_code_style() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = flavor(true);
        let src = "Euler $e^{i\\pi}+1=0$ and $5 or $6.\n\n$$\\sum_i x_i$$\n\n```math\na^2+b^2\n```\n";
        let lines = render_markdown(src, 60, &t);
        let p: Vec<String> = lines.iter().map(Line::plain).collect();
        assert!(p[0].contains(" e^{i\\pi}+1=0 ") && p[0].contains("$5 or $6"), "{p:?}");
        // the inline formula carries the code style
        let code_bg = t.style("md.code").bg;
        assert!(code_bg.is_some());
        assert!(lines[0].spans.iter().any(|s| s.text.contains("e^{i") && s.style.bg == code_bg), "{p:?}");
        // display math and the math fence are code cards (edge, source row, edge)
        assert!(p.iter().any(|l| l.contains("\\sum_i x_i")) && p.iter().any(|l| l.contains("a^2+b^2")), "{p:?}");
        assert_eq!(lines.iter().filter(|l| l.plain().starts_with('▄')).count(), 2, "{p:?}");
    }

    #[test]
    fn ascii_icons_switch_the_symbols() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut t = flavor(true);
        t.icons = "ascii".into();
        let doc = "- one\n  - two\n- [x] done\n- [ ] todo\n\n> quoted\n\n> [!WARNING]\n> careful\n\n---\n\n| a | b |\n|--|--|\n| 1 | 2 |\n";
        let all = render_markdown(doc, 40, &t).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
        assert!(all.is_ascii(), "{all}");
        assert!(
            all.contains("* one") && all.contains("- two") && all.contains("[x] done") && all.contains("| quoted"),
            "{all}"
        );
        // a user glyph override still wins
        t.md.glyphs.insert("bullet1".into(), "+".into());
        assert!(render_markdown("- one\n", 40, &t)[0].plain().starts_with("+ one"));
    }

    #[test]
    fn narrow_tables_degrade_to_key_value_then_source() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = flavor(true);
        let table = "| Name | Description | Value |\n|--|--|--|\n| alpha | the first entry of many | 1 |\n";
        insta::assert_snapshot!("table_kv", describe(&render_markdown(table, 24, &t)));
        insta::assert_snapshot!("table_raw", describe(&render_markdown(table, 12, &t)));
    }
}
