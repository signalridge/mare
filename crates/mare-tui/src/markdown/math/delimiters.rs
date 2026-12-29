//! Finds `$…$`, `$$…$$`, `\(…\)` and `\[…\]` before Markdown is rendered, because the parser would
//! read `\(` as an escaped bracket and the TeX between the delimiters as Markdown.
//!
//! A first parse tells where delimiters are plain text (code, HTML, link targets) and where the
//! blocks end. Each expression is then masked, byte for byte, in the copy that is rendered, and
//! comes back as a math event at its place, so every offset still points into the source. What is
//! not math is not masked and stays ordinary Markdown.
//!
//! An expression never crosses a blank line or the end of its list item, quote or table cell:
//! a streamed answer is rendered in pieces cut there.

use std::ops::Range;

use mare_shared::markdown::options;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

use super::super::{Ev, is_cjk};

/// Opening delimiter, closing delimiter, display math. `$$` comes before `$`.
const PAIRS: [(&str, &str, bool); 4] =
    [("$$", "$$", true), ("$", "$", false), (r"\[", r"\]", true), (r"\(", r"\)", false)];

/// The Markdown events of `src`, with its math as `InlineMath` and `DisplayMath`.
pub(in super::super) fn events(src: &str) -> Vec<Ev<'_>> {
    let parser = Parser::new_ext(src, options()).into_offset_iter();
    if !PAIRS.iter().any(|(open, ..)| src.contains(open)) {
        return parser.collect();
    }
    let definitions = parser.reference_definitions().iter().map(|(_, def)| def.span.clone()).collect();
    let events: Vec<_> = parser.collect();
    let math = Scan::new(src, &events, definitions).run();
    if math.is_empty() {
        return events;
    }
    let mut masked = src.to_string();
    for (_, span) in &math {
        // a dollar means nothing to the parser
        masked.replace_range(span.clone(), &"$".repeat(span.len()));
    }
    splice(&masked, math)
}

/// The events of the masked source with the math put back in place of its masks.
fn splice<'a>(masked: &str, math: Vec<Ev<'static>>) -> Vec<Ev<'a>> {
    let text = |range: Range<usize>| (Event::Text(masked[range.clone()].to_string().into()), range);
    let mut math = math.into_iter().peekable();
    let mut out: Vec<Ev<'a>> = Vec::new();
    for (event, range) in Parser::new_ext(masked, options()).into_offset_iter() {
        // the parser drops some text, such as surplus table cells
        while math.next_if(|(_, span)| span.end <= range.start).is_some() {}
        if !matches!(event, Event::Text(_)) || math.peek().is_none_or(|(_, span)| span.end > range.end) {
            out.push((event.into_static(), range));
            continue;
        }
        let mut at = range.start;
        while let Some((event, span)) = math.next_if(|(_, span)| span.end <= range.end) {
            if at < span.start {
                out.push(text(at..span.start));
            }
            at = span.end;
            out.push((event, span));
        }
        if at < range.end {
            out.push(text(at..range.end));
        }
    }
    out
}

struct Scan<'a> {
    src: &'a str,
    /// Code, HTML and link targets: a delimiter in them is text.
    literal: Vec<Range<usize>>,
    /// Where blocks start and end; inline math stays between two of them.
    edges: Vec<usize>,
    /// List items, quotes, footnotes and table cells; display math stays inside.
    containers: Vec<Range<usize>>,
    cells: Vec<Range<usize>>,
    math: Vec<Ev<'static>>,
}

impl<'a> Scan<'a> {
    fn new(src: &'a str, events: &[Ev], definitions: Vec<Range<usize>>) -> Self {
        let mut scan =
            Scan { src, literal: definitions, edges: vec![], containers: vec![], cells: vec![], math: vec![] };
        // where the last text ended: the target of a link follows its text
        let mut text_end = 0;
        for (event, range) in events {
            match event {
                Event::Code(_) | Event::Html(_) | Event::InlineHtml(_) | Event::Start(Tag::CodeBlock(_)) => {
                    scan.literal.push(range.clone());
                }
                Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. })
                    if !matches!(link_type, LinkType::Inline | LinkType::Reference) =>
                {
                    scan.literal.push(range.clone());
                }
                Event::End(TagEnd::Link | TagEnd::Image) => scan.literal.push(text_end..range.end),
                Event::Start(Tag::Item | Tag::BlockQuote(_) | Tag::FootnoteDefinition(_)) => {
                    scan.containers.push(range.clone());
                }
                Event::Start(Tag::TableCell) => {
                    scan.containers.push(range.clone());
                    scan.cells.push(range.clone());
                }
                _ => {}
            }
            match event {
                Event::Start(
                    Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. },
                ) => {
                    text_end = range.start;
                }
                Event::Start(_) => {
                    scan.edges.extend([range.start, range.end]);
                    text_end = range.start;
                }
                _ => text_end = range.end,
            }
        }
        scan
    }

    fn run(mut self) -> Vec<Ev<'static>> {
        let mut at = 0;
        while let Some(start) = self.next_mark(at, self.src.len()) {
            let rest = &self.src[start..];
            at = match PAIRS.iter().find(|(open, ..)| rest.starts_with(open)) {
                Some(&(open, close, true)) => self.display(start, open, close),
                Some(&(open, close, false)) => self.inline(start, open, close),
                None => start + escape_len(rest),
            };
        }
        self.math
    }

    /// The next `$` or `\` in `from..limit` that is not in literal text.
    fn next_mark(&self, mut from: usize, limit: usize) -> Option<usize> {
        loop {
            let at = from + self.src.get(from..limit)?.find(['$', '\\'])?;
            match self.literal.iter().find(|range| range.contains(&at)) {
                Some(range) => from = range.end,
                None => return Some(at),
            }
        }
    }

    fn find_close(&self, mut from: usize, limit: usize, close: &str) -> Option<usize> {
        while let Some(at) = self.next_mark(from, limit) {
            let rest = &self.src[at..limit];
            if rest.starts_with(close) {
                // half of a `$$` closes nothing
                return (close != "$" || !rest.starts_with("$$")).then_some(at);
            }
            from = at + escape_len(rest);
        }
        None
    }

    /// Takes the expression that opens at `start` if it is one; returns where to go on.
    fn inline(&mut self, start: usize, open: &str, close: &str) -> usize {
        let from = start + open.len();
        let limit = self.edges.iter().copied().filter(|edge| *edge > start).min().unwrap_or(self.src.len());
        let Some(end) = self.find_close(from, limit, close) else { return from };
        let next = end + close.len();
        let body = &self.src[from..end];
        if !is_tex(body) {
            return from;
        }
        if open == "$" {
            if !dollars_fit(body, self.src[next..].chars().next()) {
                return from;
            }
            if is_amount_or_name(body) {
                // the second dollar of `$5 for ($` opens an expression of its own
                return if body.contains(char::is_whitespace) { from } else { next };
            }
        }
        self.math.push((Event::InlineMath(self.body(start, from..end).into()), start..next));
        next
    }

    /// Like [`Self::inline`]. Display math stands alone on its lines (or in its table cell), as
    /// `$$` is also the shell's process id and an escaped dollar in Makefiles, and `\[` an
    /// escaped bracket.
    fn display(&mut self, start: usize, open: &str, close: &str) -> usize {
        let from = start + open.len();
        let line = self.line(start);
        let before = &self.src[line.start..start];
        let opens_line = container_prefix(before) == before.len();
        let limit = if opens_line || self.src[from..line.end].trim().is_empty() {
            self.display_limit(start, line.end)
        } else {
            line.end
        };
        let Some(end) = self.find_close(from, limit, close) else { return from };
        let next = end + close.len();
        if !is_tex(&self.src[from..end]) {
            return from;
        }
        if opens_line && self.src[next..self.line(end).end].trim().is_empty() {
            self.math.push((Event::DisplayMath(self.body(start, from..end).into()), start..next));
            return next;
        }
        // the second `$$` of a pair that is not math must not open the next one
        if open == "$$" { next } else { from }
    }

    /// The line around `at`, or its table cell.
    fn line(&self, at: usize) -> Range<usize> {
        if let Some(cell) = self.cells.iter().find(|cell| cell.contains(&at)) {
            return cell.clone();
        }
        let start = self.src[..at].rfind('\n').map_or(0, |i| i + 1);
        start..self.src[at..].find('\n').map_or(self.src.len(), |i| at + i)
    }

    /// The end of the innermost container around `start` or the first blank line after it.
    fn display_limit(&self, start: usize, line_end: usize) -> usize {
        let container = self.containers.iter().filter(|range| range.contains(&start)).map(|range| range.end).min();
        let mut at = line_end;
        for line in self.src[line_end..].split_inclusive('\n') {
            // the first piece is the line end itself
            if at > line_end && line.trim_matches([' ', '\t', '\r', '\n', '>']).is_empty() {
                break;
            }
            at += line.len();
        }
        container.map_or(at, |end| at.min(end))
    }

    /// The TeX without what the parser takes out of a paragraph: the quote bars and indentation
    /// in front of its lines, and the backslash of `\|` in a table cell.
    fn body(&self, start: usize, range: Range<usize>) -> String {
        let line = self.line(start);
        let tex = &self.src[range];
        if self.cells.contains(&line) {
            return tex.replace(r"\|", "|");
        }
        let prefix = container_prefix(&self.src[line.start..start]);
        let mut lines = tex.split('\n');
        let mut out = lines.next().unwrap_or_default().to_string();
        for line in lines {
            let cut = line.bytes().take(prefix).take_while(|b| matches!(b, b' ' | b'\t' | b'>')).count();
            out.push('\n');
            out.push_str(&line[cut..]);
        }
        out
    }
}

/// Length of the `$`, or of the backslash with the character it escapes, that `rest` starts with.
fn escape_len(rest: &str) -> usize {
    let escaped = rest.strip_prefix('\\').and_then(|rest| rest.chars().next());
    1 + escaped.map_or(0, char::len_utf8)
}

/// Length of the quote bars, list markers and indentation that `line` starts with.
fn container_prefix(line: &str) -> usize {
    let mut rest = line;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '>']);
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let marker: &[char] = if digits == 0 { &['-', '*', '+'] } else { &['.', ')'] };
        match rest[digits..].strip_prefix(marker) {
            Some(after) if after.starts_with([' ', '\t']) => rest = after,
            _ => return line.len() - rest.len(),
        }
    }
}

/// Neither blank nor around inline code.
fn is_tex(body: &str) -> bool {
    !body.trim().is_empty() && !body.contains('`')
}

/// Whether two dollars can belong together, judged by the text between them and the character
/// after the second. A brace after either dollar, or `(` after the second one, makes it the start
/// of a `${…}` or `$(…)`. Chinese, Japanese and Korean put no space around math, so only a letter
/// or digit of another script after the second counts.
fn dollars_fit(body: &str, next: Option<char>) -> bool {
    !body.starts_with(|c: char| c == '{' || c.is_whitespace())
        && !body.ends_with(char::is_whitespace)
        && !next.is_some_and(|c| matches!(c, '{' | '(') || c.is_alphanumeric() && !is_cjk(c))
}

/// `$5$` and `$PATH$` are not math.
fn is_amount_or_name(body: &str) -> bool {
    (body != "0"
        && body.starts_with(|c: char| c.is_ascii_digit())
        && !body.contains(['\\', '^', '_', '=', '+', '-', '*', '/', '<', '>']))
        || (body.len() > 1 && body.chars().all(|c| c.is_ascii_uppercase()))
}
