//! ANSI encoding: color mode detection, SGR sequences and a line as an ANSI string.

use super::model::link_url;
use super::*;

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
