//! Styled text primitives shared by every renderer component.
//!
//! A component renders to `Vec<Line>`; a `Line` is a sequence of styled `Span`s.
//! All width math is done in terminal display cells (CJK / emoji aware).

use std::collections::HashMap;
use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Color {
    #[default]
    Reset,
    Rgb(u8, u8, u8),
    Ansi(u8),
}

impl Color {
    /// Parse `#rrggbb`, `#rgb`, `ansi:N`/plain number, or a basic color name.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if let Some(hex) = s.strip_prefix('#') {
            let v = match hex.len() {
                6 => u32::from_str_radix(hex, 16).ok()?,
                3 => {
                    let v = u32::from_str_radix(hex, 16).ok()?;
                    let (r, g, b) = ((v >> 8) & 0xf, (v >> 4) & 0xf, v & 0xf);
                    (r * 17) << 16 | (g * 17) << 8 | (b * 17)
                }
                _ => return None,
            };
            return Some(Self::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8));
        }
        if let Ok(n) = s.trim_start_matches("ansi:").parse::<u8>() {
            return Some(Self::Ansi(n));
        }
        let n = match s {
            "reset" | "default" => return Some(Self::Reset),
            "black" => 0,
            "red" => 1,
            "green" => 2,
            "yellow" => 3,
            "blue" => 4,
            "magenta" => 5,
            "cyan" => 6,
            "white" => 7,
            "gray" | "grey" | "bright_black" => 8,
            "bright_red" => 9,
            "bright_green" => 10,
            "bright_yellow" => 11,
            "bright_blue" => 12,
            "bright_magenta" => 13,
            "bright_cyan" => 14,
            "bright_white" => 15,
            _ => return None,
        };
        Some(Self::Ansi(n))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub reverse: bool,
    /// OSC 8 hyperlink target (interned id from [`link_id`]; 0 = none)
    pub link: u32,
}

static LINKS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Intern a hyperlink URL for [`Style::link`]. Ids are stable for the process lifetime.
pub fn link_id(url: &str) -> u32 {
    let mut v = LINKS.lock().unwrap();
    if let Some(i) = v.iter().rposition(|u| u == url) {
        return i as u32 + 1;
    }
    v.push(url.to_string());
    v.len() as u32
}

fn link_url(id: u32) -> Option<String> {
    if id == 0 {
        return None;
    }
    LINKS.lock().unwrap().get(id as usize - 1).cloned()
}

impl Style {
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strike: false,
            reverse: false,
            link: 0,
        }
    }
    /// Hyperlink target (OSC 8). Only validated http/https URLs become links; anything else
    /// stays plain text (SPEC §6.5).
    pub fn link(mut self, url: &str) -> Self {
        self.link = if crate::ansi::valid_link(url) { link_id(url) } else { 0 };
        self
    }
    pub fn fg(mut self, c: Color) -> Self {
        self.fg = Some(c);
        self
    }
    pub fn bg(mut self, c: Color) -> Self {
        self.bg = Some(c);
        self
    }
    pub fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub fn dim(mut self) -> Self {
        self.dim = true;
        self
    }
    pub fn italic(mut self) -> Self {
        self.italic = true;
        self
    }
    pub fn underline(mut self) -> Self {
        self.underline = true;
        self
    }
    pub fn strike(mut self) -> Self {
        self.strike = true;
        self
    }
    pub fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }
    /// Overlay `other` on top of `self` (other's set fields win).
    pub fn patch(mut self, other: Self) -> Self {
        if other.fg.is_some() {
            self.fg = other.fg;
        }
        if other.bg.is_some() {
            self.bg = other.bg;
        }
        self.bold |= other.bold;
        self.dim |= other.dim;
        self.italic |= other.italic;
        self.underline |= other.underline;
        self.strike |= other.strike;
        self.reverse |= other.reverse;
        if other.link != 0 {
            self.link = other.link;
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Hash)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn raw(text: impl Into<String>) -> Self {
        Self { text: text.into(), style: Style::default() }
    }
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self { text: text.into(), style }
    }
    pub fn width(&self) -> usize {
        str_width(&self.text)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Hash)]
pub struct Line {
    pub spans: Vec<Span>,
    /// When set, the remainder of the row (after the spans) is painted with this background.
    pub fill_bg: Option<Color>,
    /// Bytes written after the row's text — only core-built image sequences (SPEC §6.5.1),
    /// registered with the write exit so its final check lets exactly these through.
    pub raw: Option<std::sync::Arc<str>>,
}

impl Line {
    pub fn new(spans: Vec<Span>) -> Self {
        Self { spans, fill_bg: None, raw: None }
    }
    pub fn empty() -> Self {
        Self::default()
    }
    pub fn raw(text: impl Into<String>) -> Self {
        Self::new(vec![Span::raw(text)])
    }
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self::new(vec![Span::styled(text, style)])
    }
    pub fn push(&mut self, span: Span) {
        if span.text.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.style == span.style
        {
            last.text.push_str(&span.text);
            return;
        }
        self.spans.push(span);
    }
    pub fn push_str(&mut self, text: &str, style: Style) {
        self.push(Span::styled(text, style));
    }
    pub fn with_fill(mut self, c: Color) -> Self {
        self.fill_bg = Some(c);
        self
    }
    pub fn width(&self) -> usize {
        self.spans.iter().map(Span::width).sum()
    }
    pub fn plain(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
    /// Prepend spans (e.g. a gutter / indent).
    pub fn prefixed(mut self, prefix: Vec<Span>) -> Self {
        let mut spans = prefix;
        spans.append(&mut self.spans);
        self.spans = spans;
        self
    }
    /// Apply a base style under every span (span fields win).
    pub fn base_style(mut self, base: Style) -> Self {
        for s in &mut self.spans {
            s.style = base.patch(s.style);
        }
        self
    }
}

/// Display width of a string in terminal cells.
pub fn str_width(s: &str) -> usize {
    // Tabs are expanded by callers; count them as 4 here for safety.
    s.graphemes(true).map(grapheme_width).sum()
}

/// Width overrides `(first code point, last code point, width)` from the `char_widths` option
/// (SPEC §6.4.1: width rules can be appended in init.lua). Checked by the first char of a
/// grapheme; empty by default (no cost).
static WIDTH_OVERRIDES: std::sync::RwLock<Vec<(u32, u32, u8)>> = std::sync::RwLock::new(Vec::new());
static HAS_WIDTH_OVERRIDES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_width_overrides(mut ranges: Vec<(u32, u32, u8)>) {
    ranges.retain(|(a, b, w)| a <= b && *w <= 2);
    HAS_WIDTH_OVERRIDES.store(!ranges.is_empty(), std::sync::atomic::Ordering::Release);
    *WIDTH_OVERRIDES.write().unwrap_or_else(|e| e.into_inner()) = ranges;
    theme_changed();
}

/// Layout generation: bumped whenever something that changes rendered output without changing
/// the content does — a theme / style / Markdown option write, width rules, `ambiwidth`. Render
/// caches keyed by content (SPEC §6.7) include it, so a theme switch never shows stale colors.
static THEME_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn theme_gen() -> u64 {
    THEME_GEN.load(std::sync::atomic::Ordering::Acquire)
}

/// Call after writing the shared theme (or anything else that changes how content renders).
pub fn theme_changed() {
    THEME_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// `mare.o.ambiwidth` (Vim's `ambiwidth`, SPEC §6.5.3): East Asian *ambiguous*-width characters
/// (`•`, `◦`, `▪`, `✓`, `ⓘ`, `⚠`, box drawing in some fonts, …) take two cells when "double".
static AMBI_DOUBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_ambiwidth_double(double: bool) {
    if AMBI_DOUBLE.swap(double, std::sync::atomic::Ordering::AcqRel) != double {
        theme_changed();
    }
}

pub fn ambiwidth_double() -> bool {
    AMBI_DOUBLE.load(std::sync::atomic::Ordering::Acquire)
}

/// How the terminal measures a grapheme cluster (SPEC §6.4.1 宽度和换行; OpenTUI
/// `native/src/terminal.zig` `WidthMethod`): chosen per terminal at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidthMethod {
    /// one width per grapheme cluster (an emoji ZWJ sequence or a VS16 emoji is 2 cells):
    /// terminals with mode 2027 and the modern ones that draw clusters the same way
    Unicode,
    /// the sum of every code point's `wcwidth` (a ZWJ family is 6 cells, `☀️` is 1): tmux,
    /// screen, Terminal.app and other terminals that measure code point by code point
    Wcwidth,
}

impl WidthMethod {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unicode" | "grapheme" => Some(Self::Unicode),
            "wcwidth" => Some(Self::Wcwidth),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Unicode => "unicode",
            Self::Wcwidth => "wcwidth",
        }
    }
}

static WCWIDTH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set the width method (the startup probe, `terminal_caps`, `MARE_WIDTH_METHOD`).
pub fn set_width_method(m: WidthMethod) {
    if WCWIDTH.swap(m == WidthMethod::Wcwidth, std::sync::atomic::Ordering::AcqRel) != (m == WidthMethod::Wcwidth) {
        theme_changed();
    }
}

pub fn width_method() -> WidthMethod {
    if WCWIDTH.load(std::sync::atomic::Ordering::Acquire) { WidthMethod::Wcwidth } else { WidthMethod::Unicode }
}

/// `wcwidth` of every code point of a cluster, summed (zero-width ones count 0).
fn wcwidth_sum(g: &str) -> usize {
    let cjk = ambiwidth_double();
    g.chars()
        .map(|c| {
            if cjk {
                unicode_width::UnicodeWidthChar::width_cjk(c).unwrap_or(0)
            } else {
                unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
            }
        })
        .sum()
}

pub fn grapheme_width(g: &str) -> usize {
    if g == "\t" {
        return 4;
    }
    if HAS_WIDTH_OVERRIDES.load(std::sync::atomic::Ordering::Acquire)
        && let Some(c) = g.chars().next()
        && let Some((_, _, w)) = WIDTH_OVERRIDES
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|(a, b, _)| (*a..=*b).contains(&(c as u32)))
    {
        return *w as usize;
    }
    if WCWIDTH.load(std::sync::atomic::Ordering::Relaxed) {
        return wcwidth_sum(g);
    }
    cluster_width(g)
}

/// Width of one grapheme cluster, after pi `packages/tui/src/utils.ts` `graphemeWidth` (MIT —
/// see THIRD_PARTY_NOTICES.md; SPEC §8.1 part two 字符宽度): RGI emoji and regional indicators
/// take 2 cells; combining marks are zero width; Indic spacing marks, a consonant after a
/// virama, half/full-width forms and the Thai/Lao AM vowels add cells the way terminals draw them.
fn cluster_width(g: &str) -> usize {
    use unicode_properties::{GeneralCategoryGroup, UnicodeEmoji, UnicodeGeneralCategory};
    let b = g.as_bytes();
    if b.len() == 1 && (0x20..=0x7e).contains(&b[0]) {
        return 1;
    }
    let is_mark = |c: char| c.general_category_group() == GeneralCategoryGroup::Mark;
    let spacing_mark = |c: char| {
        (c.general_category() == unicode_properties::GeneralCategory::SpacingMark
            && !matches!(c, '\u{1734}' | '\u{302E}' | '\u{302F}'))
            || matches!(c, '\u{065F}' | '\u{0F7F}' | '\u{102B}' | '\u{102C}' | '\u{1031}' | '\u{1033}'..='\u{1035}' | '\u{1038}' | '\u{103A}'..='\u{103E}')
    };
    let non_printing = |c: char| {
        matches!(c.general_category_group(), GeneralCategoryGroup::Mark | GeneralCategoryGroup::Other)
            || matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' | '\u{200B}'..='\u{200F}')
    };
    // marks some terminals give a cell even without a base character
    if g.chars().all(spacing_mark) {
        return g.chars().count();
    }
    if g.chars().all(non_printing) {
        return 0;
    }
    // emoji: a pictograph with emoji presentation, or turned into one by VS16 / a ZWJ sequence
    let mut it = g.chars();
    let first = it.next().unwrap_or(' ');
    let emoji_seq =
        g.contains('\u{FE0F}') || g.contains('\u{200D}') || g.chars().any(|c| matches!(c, '\u{1F3FB}'..='\u{1F3FF}'));
    if (first.is_emoji_char() && (emoji_seq || UnicodeWidthStr::width(first.encode_utf8(&mut [0; 4]) as &str) == 2))
        || ('\u{1F1E6}'..='\u{1F1FF}').contains(&first)
    {
        return 2;
    }
    let base_idx = g.char_indices().find(|(_, c)| !non_printing(*c)).map(|(i, _)| i).unwrap_or(0);
    let base = &g[base_idx..];
    let mut chars = base.chars();
    let Some(bc) = chars.next() else { return 0 };
    let mut w = if ambiwidth_double() {
        unicode_width::UnicodeWidthChar::width_cjk(bc).unwrap_or(0)
    } else {
        unicode_width::UnicodeWidthChar::width(bc).unwrap_or(0)
    };
    let mut follows_mark = false;
    for c in chars {
        if spacing_mark(c) {
            w += 1;
            follows_mark = false;
        } else if is_mark(c) {
            follows_mark = true;
        } else if !non_printing(c) {
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if follows_mark || ('\u{FF00}'..='\u{FFEF}').contains(&c) {
                w += cw;
            } else if matches!(c, '\u{0E33}' | '\u{0EB3}') {
                w += 1;
            }
            follows_mark = false;
        }
    }
    w
}

/// Truncate `s` to at most `max` cells, appending `ellipsis` if it was cut.
pub fn truncate_str(s: &str, max: usize, ellipsis: &str) -> String {
    if str_width(s) <= max {
        return s.to_string();
    }
    let ew = str_width(ellipsis);
    if max <= ew {
        return ellipsis.graphemes(true).take(max).collect();
    }
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = grapheme_width(g);
        if w + gw > max - ew {
            break;
        }
        out.push_str(g);
        w += gw;
    }
    out.push_str(ellipsis);
    out
}

/// A directory for display, the one rule for every place mare shows the working directory
/// (welcome line, status bar, trust question): the home directory becomes `~`, and a path wider
/// than `max` cells keeps its last components behind `…/` (`…/uxlab/repo`, like kimi's status
/// line and fish's prompt_pwd). A last component that alone is too wide keeps its end.
pub fn display_path(path: &str, home: &str, max: usize) -> String {
    let home = home.trim_end_matches(['/', '\\']);
    let shown = match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with(['/', '\\'])) => format!("~{rest}"),
        _ => path.to_string(),
    };
    if max == 0 || str_width(&shown) <= max {
        return shown;
    }
    let sep = if shown.contains('/') { '/' } else { '\\' };
    let parts: Vec<&str> = shown.split(sep).filter(|p| !p.is_empty()).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut w = 1; // "…"
    for p in parts.iter().rev() {
        let pw = str_width(p) + 1; // the separator before it
        if w + pw > max && !kept.is_empty() {
            break;
        }
        kept.push(p);
        w += pw;
    }
    kept.reverse();
    let tail = kept.join(&sep.to_string());
    let out = format!("…{sep}{tail}");
    if str_width(&out) <= max {
        return out;
    }
    // only the last component is left and it's still too wide: keep its end
    let budget = max.saturating_sub(1);
    let mut end: Vec<&str> = Vec::new();
    let mut ew = 0;
    for g in tail.graphemes(true).rev() {
        let gw = grapheme_width(g);
        if ew + gw > budget {
            break;
        }
        end.push(g);
        ew += gw;
    }
    end.reverse();
    format!("…{}", end.concat())
}

/// Truncate a line to `max` cells with an ellipsis.
pub fn truncate_line(line: &Line, max: usize) -> Line {
    if line.width() <= max {
        return line.clone();
    }
    let mut out = Line { spans: vec![], fill_bg: line.fill_bg, raw: None };
    let mut w = 0;
    let limit = max.saturating_sub(1);
    'outer: for span in &line.spans {
        let mut buf = String::new();
        for g in span.text.graphemes(true) {
            let gw = grapheme_width(g);
            if w + gw > limit {
                out.push(Span::styled(buf, span.style));
                break 'outer;
            }
            buf.push_str(g);
            w += gw;
        }
        out.push(Span::styled(buf, span.style));
    }
    let st = line.spans.last().map(|s| s.style).unwrap_or_default();
    out.push(Span::styled("…", st));
    out
}

/// Cells `[start, end)` of a line. A wide grapheme cut by a boundary becomes a space.
pub fn slice_cells(line: &Line, start: usize, end: usize) -> Line {
    let mut out = Line { spans: vec![], fill_bg: None, raw: None };
    let mut col = 0;
    for span in &line.spans {
        let mut buf = String::new();
        for g in span.text.graphemes(true) {
            let gw = grapheme_width(g);
            if col >= start && col + gw <= end {
                buf.push_str(g);
            } else if col < end && col + gw > start {
                // straddles a boundary
                buf.push_str(&" ".repeat((col + gw).min(end) - col.max(start)));
            }
            col += gw;
            if col >= end {
                break;
            }
        }
        out.push(Span::styled(buf, span.style));
        if col >= end {
            break;
        }
    }
    out
}

/// Composite `top` over `base` starting at column `x` (popups drawn over the live area).
pub fn overlay_line(base: &Line, x: usize, top: &Line) -> Line {
    let tw = top.width();
    let mut out = slice_cells(base, 0, x);
    let lw = out.width();
    if lw < x {
        out.push(Span::raw(" ".repeat(x - lw)));
    }
    for sp in &top.spans {
        out.push(sp.clone());
    }
    let bw = base.width();
    if bw > x + tw {
        for sp in slice_cells(base, x + tw, bw).spans {
            out.push(sp);
        }
    }
    out
}

/// Word-wrap a styled line to `width` cells. Continuation lines get `indent` (spans) prepended.
/// Long words are hard-broken on grapheme boundaries.
pub fn wrap_line(line: &Line, width: usize) -> Vec<Line> {
    wrap_line_indent(line, width, &[])
}

pub fn wrap_line_indent(line: &Line, width: usize, indent: &[Span]) -> Vec<Line> {
    let width = width.max(1);
    if line.width() <= width {
        return vec![line.clone()];
    }
    let indent_w: usize = indent.iter().map(Span::width).sum();
    // Tokenize into (grapheme, style, is_space) and wrap greedily at word boundaries.
    struct Tok<'a> {
        g: &'a str,
        st: Style,
        w: usize,
        space: bool,
    }
    let mut toks: Vec<Tok> = Vec::new();
    for span in &line.spans {
        for g in span.text.graphemes(true) {
            let w = grapheme_width(g);
            toks.push(Tok { g, st: span.style, w, space: g == " " });
        }
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut cur = Line { spans: vec![], fill_bg: line.fill_bg, raw: None };
    let mut cur_w = 0usize;
    let mut first = true;
    let mut i = 0;
    while i < toks.len() {
        let avail = if first { width } else { width.saturating_sub(indent_w).max(1) };
        // find word extent [i, j)
        let mut j = i;
        let mut word_w = 0;
        if toks[i].space {
            j = i + 1;
            word_w = toks[i].w;
        } else {
            while j < toks.len() && !toks[j].space {
                word_w += toks[j].w;
                j += 1;
            }
        }
        if cur_w + word_w <= avail {
            for t in &toks[i..j] {
                cur.push(Span::styled(t.g, t.st));
            }
            cur_w += word_w;
            i = j;
            continue;
        }
        if toks[i].space {
            // drop the space at a wrap point
            i += 1;
            lines.push(std::mem::replace(&mut cur, Line { spans: vec![], fill_bg: line.fill_bg, raw: None }));
            cur_w = 0;
            first = false;
            continue;
        }
        if cur_w > 0 && word_w <= avail_for_next(width, indent_w) {
            lines.push(std::mem::replace(&mut cur, Line { spans: vec![], fill_bg: line.fill_bg, raw: None }));
            cur_w = 0;
            first = false;
            continue;
        }
        // a URL is never broken (SPEC §6.4.1: terminals must still see one clickable token):
        // it gets a row of its own and may run past the width — scrollback commits write it
        // whole and the terminal soft-wraps it; the live area cuts it with `…` (Codex
        // `wrapping.rs` url_preserving_wrap_options)
        if is_url_like(&toks[i..j].iter().map(|t| t.g).collect::<String>()) {
            if cur_w > 0 {
                lines.push(std::mem::replace(&mut cur, Line { spans: vec![], fill_bg: line.fill_bg, raw: None }));
                first = false;
            }
            for t in &toks[i..j] {
                cur.push(Span::styled(t.g, t.st));
            }
            cur_w = word_w;
            i = j;
            continue;
        }
        // hard break the word
        while i < j {
            let avail = if first { width } else { width.saturating_sub(indent_w).max(1) };
            if cur_w + toks[i].w > avail && cur_w > 0 {
                lines.push(std::mem::replace(&mut cur, Line { spans: vec![], fill_bg: line.fill_bg, raw: None }));
                cur_w = 0;
                first = false;
                continue;
            }
            cur.push(Span::styled(toks[i].g, toks[i].st));
            cur_w += toks[i].w;
            i += 1;
        }
    }
    if !cur.spans.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    // trim trailing spaces and apply indent to continuation lines
    for (n, l) in lines.iter_mut().enumerate() {
        if let Some(last) = l.spans.last_mut() {
            let trimmed = last.text.trim_end_matches(' ').len();
            last.text.truncate(trimmed);
        }
        if n > 0 && !indent.is_empty() {
            let mut sp = indent.to_vec();
            sp.append(&mut l.spans);
            l.spans = sp;
        }
    }
    lines
}

/// Whether a whitespace-free token looks like a URL: `scheme://host…` or a bare
/// `host[:port]/path` with a real domain, `localhost` or an IPv4 host (`www.` hosts need no
/// path). File paths like `src/main.rs` are not URLs. Surrounding punctuation is ignored.
/// Ported from Codex `codex-rs/tui/src/wrapping.rs` `is_url_like_token` (Copyright 2025 OpenAI,
/// Apache-2.0 — see THIRD_PARTY_NOTICES.md), without the `url` crate.
pub fn is_url_like(raw: &str) -> bool {
    let t = raw.trim_matches(|c: char| "()[]{}<>,.;:!'\"".contains(c));
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some((scheme, rest)) = t.split_once("://") {
        let mut sc = scheme.chars();
        let scheme_ok = sc.next().is_some_and(|c| c.is_ascii_alphabetic())
            && sc.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
        if !scheme_ok || rest.is_empty() {
            return false;
        }
        // well-known schemes need a host
        if matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "ftp" | "ftps" | "ws" | "wss") {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
            return !host.is_empty();
        }
        return true;
    }
    let (host_port, trailer) = match t.find(['/', '?', '#']) {
        Some(i) => (&t[..i], true),
        None => (t, false),
    };
    if host_port.is_empty() || host_port.starts_with('[') {
        return false;
    }
    if !trailer && !host_port.to_ascii_lowercase().starts_with("www.") {
        return false;
    }
    let host = match host_port.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            if p.len() > 5 || p.parse::<u16>().is_err() {
                return false;
            }
            h
        }
        _ => host_port,
    };
    let ipv4 = {
        let parts: Vec<&str> = host.split('.').collect();
        parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok())
    };
    let domain = || {
        let h = host.to_ascii_lowercase();
        let mut labels: Vec<&str> = h.split('.').collect();
        if labels.len() < 2 {
            return false;
        }
        let tld = labels.pop().unwrap_or("");
        (2..=63).contains(&tld.len())
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && labels.iter().all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && l.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && l.ends_with(|c: char| c.is_ascii_alphanumeric())
                    && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
    };
    host.eq_ignore_ascii_case("localhost") || ipv4 || domain()
}

fn avail_for_next(width: usize, indent_w: usize) -> usize {
    width.saturating_sub(indent_w).max(1)
}

/// Expand tabs to spaces (tab stop 4) – terminals disagree on tab rendering.
pub fn expand_tabs(s: &str) -> String {
    if !s.contains('\t') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    let mut col = 0;
    for g in s.graphemes(true) {
        if g == "\t" {
            let n = 4 - (col % 4);
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push_str(g);
            col += grapheme_width(g);
        }
    }
    out
}

/// Strip ANSI escape sequences and control chars from untrusted text (tool output).
pub fn sanitize(s: &str) -> String {
    // the trust-boundary filter (SPEC §6.5): every escape sequence, C1 and C0 control removed,
    // `\r\n` / lone `\r` → `\n`
    crate::ansi::sanitize(s, false)
}

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

/// Semantic color slots. Plugins refer to colors by these names.
#[derive(Clone, Debug)]
pub struct Theme {
    /// Named styles (Neovim highlight-group style): `MareAccent`, `MareToolName`, ...
    pub styles: HashMap<String, Style>,
    /// border charset for panels and popups: rounded | single | double | thick | hidden
    pub border: String,
    /// icon set: nerd | unicode | ascii
    pub icons: String,
    /// Markdown rendering options (SPEC §6.5.3): glyph overrides, line numbers, OSC 8 links
    pub md: MdConfig,
}

/// Markdown options from `mare.o.markdown` plus what the terminal supports (OSC 8).
#[derive(Clone, Debug, Default)]
pub struct MdConfig {
    /// `mare.o.markdown.glyphs` overrides by name (`bullets`, `rule`, `code_top`, …)
    pub glyphs: HashMap<String, String>,
    /// `mare.o.markdown.code_line_numbers` (default off)
    pub code_line_numbers: bool,
    /// links show only their text (the URL goes into OSC 8) when the terminal supports it
    pub osc8: bool,
}

/// Short slot names used by the core renderers → named styles.
const ALIASES: &[(&str, &str)] = &[
    ("text", "MareText"),
    ("accent", "MareAccent"),
    ("muted", "MareMuted"),
    ("dim", "MareDim"),
    ("subtle", "MareSubtle"),
    ("border", "MareBorder"),
    ("error", "MareError"),
    ("warning", "MareWarning"),
    ("success", "MareSuccess"),
    ("info", "MareInfo"),
    ("user_bg", "MareUserMessage"),
    ("code_bg", "MareCodeBlock"),
    ("inline_code", "MareInlineCode"),
    ("link", "MareLink"),
    ("heading", "MareHeading"),
    ("quote", "MareQuote"),
    ("diff_add_bg", "MareDiffAdd"),
    ("diff_del_bg", "MareDiffDelete"),
    ("diff_add_fg", "MareDiffAddText"),
    ("diff_del_fg", "MareDiffDeleteText"),
    ("diff_add_word", "MareDiffAddWord"),
    ("diff_del_word", "MareDiffDeleteWord"),
    ("selection_bg", "MareSelection"),
];

impl Default for Theme {
    fn default() -> Self {
        let rgb = |r, g, b| Color::Rgb(r, g, b);
        let fg = |c| Style::new().fg(c);
        let mut styles = HashMap::new();
        let mut set = |k: &str, st: Style| {
            styles.insert(k.to_string(), st);
        };
        // Restrained palette: default fg + grays + one accent.
        set("MareText", Style::new());
        set("MareAccent", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareMuted", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareDim", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MareSubtle", fg(rgb(0x4e, 0x4e, 0x4e)));
        set("MareBorder", fg(rgb(0x5f, 0x5f, 0x5f)));
        set("MareError", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareWarning", fg(rgb(0xe5, 0xc0, 0x7b)));
        set("MareSuccess", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareInfo", fg(rgb(0x61, 0xaf, 0xef)));
        set("MareUserMessage", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareUserPrompt", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareAssistantMarker", Style::new());
        set("MareThinking", fg(rgb(0x6c, 0x6c, 0x6c)).italic());
        set("MareToolName", Style::new().bold());
        set("MareToolArgs", Style::new());
        set("MareToolOk", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareToolError", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareToolPending", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareToolResult", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareToolGutter", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MareCodeBlock", Style::new().bg(rgb(0x26, 0x26, 0x26)));
        set("MareInlineCode", fg(rgb(0xc6, 0xa0, 0xf6)));
        set("MareLink", fg(rgb(0x61, 0xaf, 0xef)));
        set("MareHeading", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareQuote", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareDiffAdd", Style::new().bg(rgb(0x1f, 0x3a, 0x26)));
        set("MareDiffDelete", Style::new().bg(rgb(0x45, 0x21, 0x25)));
        set("MareDiffAddText", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareDiffDeleteText", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareDiffAddWord", Style::new().bg(rgb(0x2e, 0x5c, 0x3a)));
        set("MareDiffDeleteWord", Style::new().bg(rgb(0x6e, 0x30, 0x36)));
        set("MareSelection", Style::new().bg(rgb(0x3a, 0x3a, 0x3a)));
        set("MareSpinner", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareStatus", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareStatusDim", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MarePopupTitle", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MarePopupSelected", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareHint", fg(rgb(0x6c, 0x6c, 0x6c)));
        // interface shell (SPEC §6.3.1, after lazygit / Yazi)
        set("MareBorderActive", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareBorderSearch", fg(rgb(0x56, 0xb6, 0xc2)).bold());
        set("MareTitle", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareSelectionInactive", Style::new().bold());
        set("MareKeyHint", fg(rgb(0xd7, 0x87, 0x5f)));
        // permission preset capsules (SPEC §5.9): READ / AUTO / FULL / CUSTOM
        set("MareModeReadOnly", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0x98, 0xc3, 0x79)).bold());
        set("MareModeAuto", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0x61, 0xaf, 0xef)).bold());
        set("MareModeFull", fg(rgb(0xff, 0xff, 0xff)).bg(rgb(0xd7, 0x3a, 0x49)).bold());
        set("MareModeCustom", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0xe5, 0xc0, 0x7b)).bold());
        set("MareNotifyInfo", fg(rgb(0x98, 0xc3, 0x79)).bold());
        set("MareNotifyWarn", fg(rgb(0xe5, 0xc0, 0x7b)).bold());
        set("MareNotifyError", fg(rgb(0xe0, 0x6c, 0x75)).bold());
        set("MareScrollbar", fg(rgb(0x8a, 0x8a, 0x8a)));
        // Markdown elements (SPEC §6.5.3); theme-default maps them onto the palette
        let accent = rgb(0xd7, 0x87, 0x5f);
        let accent2 = rgb(0xc6, 0xa0, 0xf6);
        let (muted, dim, border) = (rgb(0x8a, 0x8a, 0x8a), rgb(0x6c, 0x6c, 0x6c), rgb(0x5f, 0x5f, 0x5f));
        let code_bg = rgb(0x26, 0x26, 0x26);
        let (green, yellow, red, blue) =
            (rgb(0x98, 0xc3, 0x79), rgb(0xe5, 0xc0, 0x7b), rgb(0xe0, 0x6c, 0x75), rgb(0x61, 0xaf, 0xef));
        set("md.h1", fg(accent).bold()); // no underline: it read as a link (SPEC §6.5.3)
        set("md.h2", fg(accent).bold());
        set("md.h3", Style::new().bold());
        for h in ["md.h4", "md.h5", "md.h6"] {
            set(h, fg(muted).bold());
        }
        set("md.code", fg(accent2).bg(code_bg));
        set("md.code_block", Style::new().bg(code_bg));
        set("md.code_edge", fg(code_bg));
        set("md.code_lang", fg(dim));
        set("md.code_line_nr", fg(dim));
        set("md.bullet", fg(accent));
        set("md.number", fg(accent));
        set("md.task_done", fg(green));
        set("md.task_todo", fg(dim));
        set("md.quote", fg(muted));
        set("md.quote_bar", fg(border));
        set("md.alert_note", fg(blue));
        set("md.alert_tip", fg(green));
        set("md.alert_important", fg(accent));
        set("md.alert_warning", fg(yellow));
        set("md.alert_caution", fg(red));
        set("md.table_header", Style::new().bold());
        set("md.table_rule", fg(border));
        set("md.rule", fg(border));
        set("md.link", fg(blue).underline());
        set("md.link_url", fg(dim));
        set("md.path", fg(accent2).bg(code_bg));
        set("md.footnote", fg(dim));
        set("md.html", fg(dim));
        set("md.strike", fg(dim));
        set("md.image", fg(dim));
        Self { styles, border: "rounded".into(), icons: "unicode".into(), md: MdConfig::default() }
    }
}

impl Theme {
    fn canonical<'a>(&self, name: &'a str) -> &'a str {
        ALIASES.iter().find(|(a, _)| *a == name).map(|(_, m)| *m).unwrap_or(name)
    }
    /// Full named style (`MareXxx` or a short alias); unknown names parse as a color.
    pub fn style(&self, name: &str) -> Style {
        if let Some(st) = self.styles.get(self.canonical(name)) {
            return *st;
        }
        Color::parse(name).map(|c| Style::new().fg(c)).unwrap_or_default()
    }
    /// The color of a named style (its fg, or its bg for background-only styles).
    pub fn get(&self, name: &str) -> Color {
        let st = self.style(name);
        st.fg.or(st.bg).unwrap_or(Color::Reset)
    }
    /// Style for text in this named style.
    pub fn fg(&self, name: &str) -> Style {
        self.style(name)
    }
    /// Set the foreground color of a named style (theme helper).
    pub fn set(&mut self, name: &str, c: Color) {
        let key = self.canonical(name).to_string();
        let e = self.styles.entry(key).or_default();
        if e.fg.is_none() && e.bg.is_some() {
            e.bg = Some(c);
        } else {
            e.fg = Some(c);
        }
    }
    pub fn set_style(&mut self, name: &str, st: Style) {
        let key = self.canonical(name).to_string();
        self.styles.insert(key, st);
    }
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.styles.keys().cloned().collect();
        v.sort();
        v
    }
}

// ---------------------------------------------------------------------------
// ANSI encoding
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    TrueColor,
    Ansi256,
    /// `NO_COLOR` (no-color.org, SPEC §6.5): no color at all; bold, underline and reverse video
    /// stay (reverse marks the selected row / button, which otherwise is only a background)
    NoColor,
}

/// `NO_COLOR` is set to a non-empty value (no-color.org).
pub fn no_color_env(var: &dyn Fn(&str) -> Option<String>) -> bool {
    var("NO_COLOR").is_some_and(|v| !v.is_empty())
}

impl ColorMode {
    pub fn detect() -> Self {
        if no_color_env(&|k| std::env::var(k).ok()) {
            return Self::NoColor;
        }
        match std::env::var("COLORTERM").as_deref() {
            Ok("truecolor") | Ok("24bit") => Self::TrueColor,
            _ => match std::env::var("TERM_PROGRAM").as_deref() {
                Ok("Apple_Terminal") => Self::Ansi256,
                Ok(_) => Self::TrueColor,
                Err(_) => {
                    if std::env::var("TERM").map(|t| t.contains("256")).unwrap_or(false) {
                        Self::Ansi256
                    } else {
                        Self::TrueColor
                    }
                }
            },
        }
    }
}

fn rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    // grayscale ramp
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + ((r as u16 - 8) * 24 / 247) as u8;
    }
    let q = |v: u8| -> u8 {
        if v < 48 {
            0
        } else if v < 115 {
            1
        } else {
            ((v as u16 - 35) / 40) as u8
        }
    };
    16 + 36 * q(r) + 6 * q(g) + q(b)
}

fn push_color(out: &mut String, c: Color, bg: bool, mode: ColorMode) {
    if mode == ColorMode::NoColor {
        return;
    }
    let base = if bg { 48 } else { 38 };
    match c {
        Color::Reset => {
            let _ = write!(out, "\x1b[{}m", if bg { 49 } else { 39 });
        }
        Color::Ansi(n) if n < 8 => {
            let _ = write!(out, "\x1b[{}m", (if bg { 40 } else { 30 }) + n as u16);
        }
        Color::Ansi(n) if n < 16 => {
            let _ = write!(out, "\x1b[{}m", (if bg { 100 } else { 90 }) + (n - 8) as u16);
        }
        Color::Ansi(n) => {
            let _ = write!(out, "\x1b[{base};5;{n}m");
        }
        Color::Rgb(r, g, b) => match mode {
            ColorMode::TrueColor => {
                let _ = write!(out, "\x1b[{base};2;{r};{g};{b}m");
            }
            ColorMode::Ansi256 => {
                let _ = write!(out, "\x1b[{base};5;{}m", rgb_to_256(r, g, b));
            }
            ColorMode::NoColor => {}
        },
    }
}

pub fn style_sgr(st: Style, mode: ColorMode) -> String {
    let mut out = String::from("\x1b[0m");
    let color = mode != ColorMode::NoColor;
    if st.bold {
        out.push_str("\x1b[1m");
    }
    if st.dim && color {
        out.push_str("\x1b[2m");
    }
    if st.italic && color {
        out.push_str("\x1b[3m");
    }
    if st.underline {
        out.push_str("\x1b[4m");
    }
    if st.reverse {
        out.push_str("\x1b[7m");
    }
    if st.strike && color {
        out.push_str("\x1b[9m");
    }
    if let Some(c) = st.fg {
        push_color(&mut out, c, false, mode);
    }
    if let Some(c) = st.bg {
        push_color(&mut out, c, true, mode);
    }
    out
}

/// Encode a line as an ANSI string, clipped to `width` cells. Ends with a reset.
pub fn line_to_ansi(line: &Line, width: usize, mode: ColorMode) -> String {
    let line = if line.width() > width { truncate_line(line, width) } else { line.clone() };
    let mut out = String::new();
    let mut last: Option<Style> = None;
    for span in &line.spans {
        if span.text.is_empty() {
            continue;
        }
        if last != Some(span.style) {
            let prev_link = last.map_or(0, |l| l.link);
            if prev_link != span.style.link {
                // OSC 8 hyperlinks: close the previous target, open the new one
                if prev_link != 0 {
                    out.push_str("\x1b]8;;\x1b\\");
                }
                if let Some(url) = link_url(span.style.link) {
                    out.push_str("\x1b]8;;");
                    out.extend(url.chars().filter(|c| !c.is_control()));
                    out.push_str("\x1b\\");
                }
            }
            out.push_str(&style_sgr(span.style, mode));
            last = Some(span.style);
        }
        // span text is plain text: control characters are never encoded (spans are cleaned
        // when they're built; the counted final check runs at the write exit, mare_tui::out)
        if span.text.chars().any(|c| c.is_control()) {
            out.extend(span.text.chars().filter(|c| !c.is_control()));
        } else {
            out.push_str(&span.text);
        }
    }
    if last.is_some_and(|l| l.link != 0) {
        out.push_str("\x1b]8;;\x1b\\");
    }
    if let Some(bg) = line.fill_bg {
        let w = line.width();
        if w < width {
            let mut st = Style::new();
            st.bg = Some(bg);
            out.push_str(&style_sgr(st, mode));
            out.extend(std::iter::repeat_n(' ', width - w));
        }
    }
    out.push_str("\x1b[0m");
    if let Some(raw) = &line.raw {
        out.push_str(raw);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_keeps_only_bold_underline_and_reverse() {
        let st = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Ansi(4)).bold().underline().italic().dim().reverse();
        let sgr = style_sgr(st, ColorMode::NoColor);
        assert_eq!(sgr, "\x1b[0m\x1b[1m\x1b[4m\x1b[7m");
        let l = Line::styled("hi", st).with_fill(Color::Rgb(9, 9, 9));
        let a = line_to_ansi(&l, 6, ColorMode::NoColor);
        assert!(!a.contains("38;") && !a.contains("48;") && a.ends_with("    \x1b[0m"), "{a:?}");
        assert!(no_color_env(&|k| (k == "NO_COLOR").then(|| "1".into())));
        assert!(!no_color_env(&|k| (k == "NO_COLOR").then(String::new)), "empty means unset");
    }

    #[test]
    fn url_tokens() {
        for u in [
            "https://example.com/a/b?c=d#e",
            "(https://github.com/signalridge/mare).",
            "example.com/path",
            "www.example.com",
            "localhost:3000/api",
            "192.168.1.1:8080/health",
            "myapp://open",
        ] {
            assert!(is_url_like(u), "{u}");
        }
        for t in ["src/main.rs", "foo/bar", "example.com", "http://", "a.b:99999/x", "hello"] {
            assert!(!is_url_like(t), "{t}");
        }
    }

    #[test]
    fn a_url_is_never_broken_mid_url() {
        let url = "https://example.com/a/very/long/path/that/does/not/fit/in/twenty/cells";
        // a line that is only a URL stays one row (wider than the width)
        let rows = wrap_line(&Line::raw(url), 20);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].plain(), url);
        // prose around it still wraps; the URL keeps a row of its own
        let rows = wrap_line(&Line::raw(format!("see {url} for details")), 20);
        let plain: Vec<String> = rows.iter().map(Line::plain).collect();
        assert_eq!(plain, vec!["see".to_string(), url.to_string(), "for details".to_string()]);
        // a long word that isn't a URL is still hard-broken
        assert_eq!(wrap_line(&Line::raw("x".repeat(30)), 20).len(), 2);
    }

    #[test]
    fn display_path_tilde_and_middle_elision() {
        assert_eq!(display_path("/home/u/src/repo", "/home/u", 40), "~/src/repo");
        assert_eq!(display_path("/home/u", "/home/u/", 40), "~");
        assert_eq!(display_path("/home/user2/x", "/home/u", 40), "/home/user2/x", "not a prefix by component");
        let p = "/home/u/scratchpad/claude-501/uxlab/repo";
        assert_eq!(display_path(p, "/home/u", 14), "…/uxlab/repo");
        assert_eq!(display_path(p, "/home/u", 12), "…/uxlab/repo");
        assert_eq!(display_path(p, "/home/u", 11), "…/repo");
        assert_eq!(display_path(p, "/home/u", 0), "~/scratchpad/claude-501/uxlab/repo", "0 = no limit");
        // one component too wide: keep its end
        assert_eq!(display_path("/a/very-long-directory-name", "", 8), "…ry-name");
        // CJK counts two cells per character
        assert_eq!(display_path("/home/u/项目/代码库", "/home/u", 9), "…/代码库");
        assert!(str_width(&display_path("/home/u/项目/代码库", "/home/u", 5)) <= 5);
        // Windows paths
        assert_eq!(display_path(r"C:\Users\u\src\proj", r"C:\Users\u", 40), r"~\src\proj");
        assert_eq!(display_path(r"D:\work\deep\proj", "", 10), r"…\proj");
    }

    #[test]
    fn grapheme_widths_follow_terminal_rules() {
        use unicode_segmentation::UnicodeSegmentation;
        let w = |s: &str| s.graphemes(true).map(grapheme_width).sum::<usize>();
        assert_eq!(w("abc"), 3);
        assert_eq!(w("中文"), 4);
        assert_eq!(w("👍"), 2, "emoji");
        assert_eq!(w("👍🏽"), 2, "emoji + skin tone is one 2-cell cluster");
        assert_eq!(w("👨‍👩‍👧"), 2, "ZWJ family");
        assert_eq!(w("❤️"), 2, "VS16 makes it emoji presentation");
        assert_eq!(w("🇯🇵"), 2, "a flag");
        assert_eq!(w("🇯"), 2, "a lone regional indicator during streaming stays 2");
        assert_eq!(w("e\u{301}"), 1, "combining acute: zero width");
        assert_eq!(w("\u{200B}"), 0, "zero-width space");
        assert_eq!(w("คำ"), 2, "Thai AM vowel takes a cell");
        assert_eq!(w("क्षि"), 3, "Devanagari: the consonant after virama and the spacing vowel sign add cells");
    }

    #[test]
    fn widths() {
        assert_eq!(str_width("abc"), 3);
        assert_eq!(str_width("中文"), 4);
        assert_eq!(str_width("👍"), 2);
    }

    #[test]
    fn wrap_cjk() {
        let l = Line::raw("中文中文中文");
        let w = wrap_line(&l, 5);
        assert!(w.iter().all(|l| l.width() <= 5));
        assert_eq!(w.iter().map(|l| l.plain()).collect::<String>(), "中文中文中文");
    }

    #[test]
    fn wrap_words() {
        let l = Line::raw("hello world foo");
        let w = wrap_line(&l, 11);
        assert_eq!(w[0].plain(), "hello world");
        assert_eq!(w[1].plain(), "foo");
    }

    #[test]
    fn truncate() {
        assert_eq!(truncate_str("hello world", 6, "…"), "hello…");
        assert_eq!(truncate_str("中文中文", 5, "…"), "中文…");
    }

    #[test]
    fn osc8_links() {
        let l = Line::new(vec![Span::raw("see "), Span::styled("docs", Style::new().link("https://x.dev"))]);
        let a = line_to_ansi(&l, 80, ColorMode::TrueColor);
        assert!(a.contains("\x1b]8;;https://x.dev\x1b\\"), "{a:?}");
        assert!(a.contains("docs\x1b]8;;\x1b\\"), "{a:?}");
    }

    #[test]
    fn width_overrides_apply_and_reset() {
        assert_eq!(str_width("⚡"), 2);
        set_width_overrides(vec![(0x26A1, 0x26A1, 1)]);
        assert_eq!(str_width("⚡x"), 2);
        set_width_overrides(vec![]);
        assert_eq!(str_width("⚡"), 2);
    }

    #[test]
    fn wcwidth_counts_every_code_point() {
        // (the global switch is left alone: other tests in this process measure clusters)
        assert_eq!(wcwidth_sum("👨‍👩‍👧"), 6, "a ZWJ family is three 2-cell emoji");
        assert_eq!(wcwidth_sum("❤️"), 1, "VS16 adds nothing to a 1-cell symbol");
        assert_eq!(wcwidth_sum("👍🏽"), 4, "the skin tone modifier is its own 2 cells");
        assert_eq!(wcwidth_sum("e\u{301}"), 1);
        assert_eq!(wcwidth_sum("中"), 2);
        assert_eq!(WidthMethod::parse(" WCWidth "), Some(WidthMethod::Wcwidth));
        assert_eq!(WidthMethod::parse("grapheme"), Some(WidthMethod::Unicode));
        assert_eq!(WidthMethod::parse("auto"), None);
    }

    #[test]
    fn sanitize_ansi() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m\r\n"), "red\n");
    }
}
