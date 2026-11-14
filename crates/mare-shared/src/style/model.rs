//! The styled-text model: `Color`, `Style` (with interned hyperlinks), `Span` and `Line`.

use super::*;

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

pub(super) fn link_url(id: u32) -> Option<String> {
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
        let width: usize = prefix.iter().map(Span::width).sum();
        if width > 0
            && let Some(raw) = &self.raw
            && let Some(rest) = raw.strip_prefix('\r')
        {
            // Core image commands restore column one before drawing. Preserve the layout's
            // accumulated gutter/list/quote indentation without changing the image payload.
            self.raw = Some(format!("\r\x1b[{width}C{rest}").into());
        }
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
