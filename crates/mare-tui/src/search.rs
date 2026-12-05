//! Search inside the Ctrl+T transcript overlay: the
//! scrollback only holds the compact form, so expanded content can't be found with the
//! terminal's own search. `/` searches, `n` / `N` jump, matches are highlighted.
//! Matching is a case-insensitive substring match (smart case: an uppercase letter in the query
//! makes it case-sensitive), like list searches.

use crate::style::{Line, Style, highlight_byte_ranges};

fn needle(query: &str) -> (String, bool) {
    let sensitive = query.chars().any(char::is_uppercase);
    (if sensitive { query.to_string() } else { query.to_lowercase() }, sensitive)
}

fn hay(text: &str, sensitive: bool) -> String {
    if sensitive { text.to_string() } else { text.to_lowercase() }
}

/// Indexes of the lines containing `query`.
pub fn find(lines: &[Line], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return vec![];
    }
    let (q, sensitive) = needle(query);
    lines.iter().enumerate().filter(|(_, l)| hay(&l.plain(), sensitive).contains(&q)).map(|(i, _)| i).collect()
}

fn push_merged_range(ranges: &mut Vec<std::ops::Range<usize>>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && start <= last.end
    {
        last.end = last.end.max(end);
    } else {
        ranges.push(start..end);
    }
}

/// Map `query` matches in `plain` (respecting smart-case and Unicode case expansions) to
/// sorted, non-overlapping UTF-8 byte ranges in `plain`.
fn match_byte_ranges(plain: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let (q, sensitive) = needle(query);
    if q.is_empty() || plain.is_empty() {
        return Vec::new();
    }
    if sensitive {
        return plain.match_indices(&q).map(|(s, m)| s..s + m.len()).collect();
    }
    let lower = plain.to_lowercase();
    let mut orig_start = Vec::with_capacity(lower.len());
    let mut orig_end = Vec::with_capacity(lower.len());
    let mut lc_chars = lower.chars();
    let mut ok = true;
    for (s, ch) in plain.char_indices() {
        let e = s + ch.len_utf8();
        let n_lc = ch.to_lowercase().count();
        for _ in 0..n_lc {
            let Some(lc_ch) = lc_chars.next() else {
                ok = false;
                break;
            };
            let len = lc_ch.len_utf8();
            orig_start.extend(std::iter::repeat_n(s, len));
            orig_end.extend(std::iter::repeat_n(e, len));
        }
        if !ok {
            break;
        }
    }
    if !ok || lc_chars.next().is_some() || orig_start.len() != lower.len() {
        return plain.match_indices(&q).map(|(s, m)| s..s + m.len()).collect();
    }
    let mut ranges = Vec::new();
    for (m_start, m) in lower.match_indices(&q) {
        let m_last = m_start + m.len() - 1;
        if let (Some(&s), Some(&e)) = (orig_start.get(m_start), orig_end.get(m_last)) {
            push_merged_range(&mut ranges, s, e);
        }
    }
    ranges
}

/// `line` with every occurrence of `query` restyled with `hl` (other styling kept).
pub fn highlight(line: &Line, query: &str, hl: Style) -> Line {
    if query.is_empty() {
        return line.clone();
    }
    let ranges = match_byte_ranges(&line.plain(), query);
    highlight_byte_ranges(line, &ranges, hl)
}

/// Next match at or after `from` (wrapping), or the previous one before `from` when `back`.
pub fn step(matches: &[usize], from: usize, back: bool) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let idx = matches.partition_point(|&m| m < from);
    if back {
        idx.checked_sub(1).and_then(|i| matches.get(i)).or_else(|| matches.last()).copied()
    } else {
        matches.get(idx).or_else(|| matches.first()).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Span;

    #[test]
    fn finds_lines_smart_case_and_highlights_keeping_styles() {
        let bold = Style::new().bold();
        let lines = vec![
            Line::new(vec![Span::raw("fn "), Span::styled("Main", bold), Span::raw("() {}")]),
            Line::raw("nothing here"),
            Line::raw("main again"),
        ];
        assert_eq!(find(&lines, "main"), [0, 2]);
        assert_eq!(find(&lines, "Main"), [0], "an uppercase letter makes it case-sensitive");
        let hl = Style::new().reverse();
        let h = highlight(&lines[0], "ain(", hl);
        assert_eq!(h.plain(), "fn Main() {}");
        let styled: Vec<(&str, Style)> = h.spans.iter().map(|s| (s.text.as_str(), s.style)).collect();
        assert_eq!(styled, [("fn ", Style::new()), ("M", bold), ("ain(", hl), (") {}", Style::new())]);
    }

    #[test]
    fn highlight_preserves_raw_escape_payload() {
        let mut img_line = Line::raw("placeholder");
        img_line.raw = Some("\x1b_Ga=T,i=7;AAAA\x1b\\".into());
        let hl = Style::new().reverse();
        let out = highlight(&img_line, "hold", hl);
        assert_eq!(out.raw.as_deref(), Some("\x1b_Ga=T,i=7;AAAA\x1b\\"));
    }

    #[test]
    fn n_and_shift_n_wrap_around() {
        let m = [3, 10, 20];
        assert_eq!(step(&m, 0, false), Some(3));
        assert_eq!(step(&m, 11, false), Some(20));
        assert_eq!(step(&m, 21, false), Some(3), "wraps to the first");
        assert_eq!(step(&m, 10, true), Some(3));
        assert_eq!(step(&m, 3, true), Some(20), "wraps to the last");
        assert_eq!(step(&[], 0, false), None);
    }

    #[test]
    fn repro_323_highlight_across_unicode_case_expansion() {
        let bold = Style::new().bold();
        let line = Line::new(vec![Span::raw("İstanbul "), Span::styled("needle", bold), Span::raw(" Needle")]);
        assert_eq!(find(std::slice::from_ref(&line), "needle"), vec![0]);
        assert_eq!(find(std::slice::from_ref(&line), "Needle"), vec![0]);
        let hl = Style::new().reverse();

        // Lowercase query highlights both matches even with 'İ' expanding on lowercasing.
        let out_lower = highlight(&line, "needle", hl);
        let hl_lower: Vec<&str> = out_lower.spans.iter().filter(|s| s.style == hl).map(|s| s.text.as_str()).collect();
        assert_eq!(hl_lower, vec!["needle", "Needle"], "got {:?}", out_lower.spans);

        // Exact-case query retains smart-case behavior and keeps unmatched styles intact.
        let out_exact = highlight(&line, "Needle", hl);
        let styled_exact: Vec<(&str, Style)> = out_exact.spans.iter().map(|s| (s.text.as_str(), s.style)).collect();
        assert_eq!(styled_exact, [("İstanbul ", Style::new()), ("needle", bold), (" ", Style::new()), ("Needle", hl)]);

        // Matching the expanded character itself maps back cleanly to the original 'İ' span.
        let out_i = highlight(&line, "i\u{0307}stanbul", hl);
        let hl_i: Vec<&str> = out_i.spans.iter().filter(|s| s.style == hl).map(|s| s.text.as_str()).collect();
        assert_eq!(hl_i, vec!["İstanbul"], "got {:?}", out_i.spans);
    }
}
