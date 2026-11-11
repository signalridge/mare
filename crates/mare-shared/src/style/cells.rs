//! Cell-level text operations: truncation, path elision, slicing and overlay of lines, tab
//! expansion and sanitizing untrusted text.

use super::*;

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
