//! Word wrapping of styled lines (hanging indent, URLs kept whole).

use super::*;

/// Word-wrap a styled line to `width` cells. Continuation lines get `indent` (spans) prepended.
/// Long words are hard-broken on grapheme boundaries.
pub fn wrap_line(line: &Line, width: usize) -> Vec<Line> {
    wrap_line_indent(line, width, &[])
}

/// Like [`wrap_line`], but also breaks URL tokens that exceed `width` so bounded overlays
/// (modals, approval details) never clip a long URL.
pub fn wrap_line_hard(line: &Line, width: usize) -> Vec<Line> {
    wrap_line_inner(line, width, &[], true)
}

pub fn wrap_line_indent(line: &Line, width: usize, indent: &[Span]) -> Vec<Line> {
    wrap_line_inner(line, width, indent, false)
}

/// Like [`wrap_line_indent`], but also breaks URL tokens that exceed `width`.
pub fn wrap_line_indent_hard(line: &Line, width: usize, indent: &[Span]) -> Vec<Line> {
    wrap_line_inner(line, width, indent, true)
}

fn wrap_line_inner(line: &Line, width: usize, indent: &[Span], break_urls: bool) -> Vec<Line> {
    let width = width.max(1);
    if line.width() <= width {
        return vec![line.clone()];
    }
    let indent_w: usize = indent.iter().map(Span::width).sum();
    // Tokenize into graphemes, map Unicode line-break opportunities onto grapheme boundaries,
    // and retain whole whitespace-delimited URL tokens when `!break_urls`.
    struct Tok<'a> {
        g: &'a str,
        st: Style,
        w: usize,
        space: bool,
        byte_end: usize,
        break_after: bool,
    }
    let full_text: std::borrow::Cow<'_, str> = match line.spans.as_slice() {
        [single] => std::borrow::Cow::Borrowed(single.text.as_str()),
        _ => {
            let mut s = String::with_capacity(line.spans.iter().map(|sp| sp.text.len()).sum());
            for sp in &line.spans {
                s.push_str(&sp.text);
            }
            std::borrow::Cow::Owned(s)
        }
    };
    let mut toks: Vec<Tok> = Vec::new();
    let mut byte_pos = 0usize;
    for span in &line.spans {
        for g in span.text.graphemes(true) {
            byte_pos += g.len();
            toks.push(Tok {
                g,
                st: span.style,
                w: grapheme_width(g),
                space: g == " ",
                byte_end: byte_pos,
                break_after: false,
            });
        }
    }
    let mut lb = unicode_linebreak::linebreaks(&full_text).peekable();
    for tok in &mut toks {
        while let Some(&(brk, _hard)) = lb.peek() {
            if brk < tok.byte_end {
                lb.next();
            } else {
                if brk == tok.byte_end {
                    tok.break_after = true;
                    lb.next();
                }
                break;
            }
        }
    }
    // Keep ASCII runs intact across punctuation (`a/b`, `foo-bar`, `/cmd`) and only expose UAX #14
    // intra-word break opportunities when at least one side of the boundary is non-ASCII.
    for idx in 0..toks.len().saturating_sub(1) {
        if toks[idx].break_after
            && !toks[idx].space
            && !toks[idx + 1].space
            && toks[idx].g.is_ascii()
            && toks[idx + 1].g.is_ascii()
        {
            toks[idx].break_after = false;
        }
    }
    let mut k = 0;
    while k < toks.len() {
        if toks[k].space {
            k += 1;
            continue;
        }
        let ws_start = k;
        let byte_start = if ws_start == 0 { 0 } else { toks[ws_start - 1].byte_end };
        while k < toks.len() && !toks[k].space {
            k += 1;
        }
        let ws_end = k;
        let byte_end = toks[ws_end - 1].byte_end;
        if is_url_like(&full_text[byte_start..byte_end]) {
            for t in &mut toks[ws_start..ws_end - 1] {
                t.break_after = false;
            }
        }
    }
    let mut lines: Vec<Line> = Vec::new();
    // rows after the first continue it (a soft wrap); `space` and `indent` are settled below
    let next_row = || Line { soft_wrap: Some(SoftWrap { space: false, indent: 0, pad: 0 }), ..Line::blank_like(line) };
    let mut cur = Line { soft_wrap: line.soft_wrap, ..Line::blank_like(line) };
    let mut cur_w = 0usize;
    let mut first = true;
    let mut i = 0;
    while i < toks.len() {
        let avail = if first { width } else { width.saturating_sub(indent_w).max(1) };
        // find break-unit extent [i, j)
        let mut j = i;
        let mut word_w = 0;
        let mut is_url = false;
        if toks[i].space {
            j = i + 1;
            word_w = toks[i].w;
        } else {
            let byte_start = if i == 0 { 0 } else { toks[i - 1].byte_end };
            while j < toks.len() && !toks[j].space {
                word_w += toks[j].w;
                let end_here = toks[j].break_after;
                j += 1;
                if end_here {
                    break;
                }
            }
            let byte_end = toks[j - 1].byte_end;
            is_url = !break_urls
                && (i == 0 || toks[i - 1].space)
                && (j == toks.len() || toks[j].space)
                && is_url_like(&full_text[byte_start..byte_end]);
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
            let mut next = next_row();
            next.soft_wrap = Some(SoftWrap { space: true, indent: 0, pad: 0 });
            lines.push(std::mem::replace(&mut cur, next));
            cur_w = 0;
            first = false;
            continue;
        }
        if cur_w > 0 && word_w <= avail_for_next(width, indent_w) {
            lines.push(std::mem::replace(&mut cur, next_row()));
            cur_w = 0;
            first = false;
            continue;
        }
        // a URL is never broken:
        // it gets a row of its own and may run past the width — scrollback commits write it
        // whole and the terminal soft-wraps it; the live area cuts it with `…`
        if is_url {
            if cur_w > 0 {
                lines.push(std::mem::replace(&mut cur, next_row()));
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
                lines.push(std::mem::replace(&mut cur, next_row()));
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
    // trim trailing spaces and apply indent to continuation lines; a row after trimmed spaces
    // joins its row above with a space when copied
    let mut trimmed_above = false;
    for (n, l) in lines.iter_mut().enumerate() {
        if n > 0
            && let Some(wrap) = &mut l.soft_wrap
        {
            wrap.space |= trimmed_above;
            wrap.indent = u16::try_from(indent_w).unwrap_or(u16::MAX);
        }
        trimmed_above = false;
        if let Some(last) = l.spans.last_mut() {
            let trimmed = last.text.trim_end_matches(' ').len();
            trimmed_above = trimmed < last.text.len();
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
/// (Copyright 2025 OpenAI, Apache-2.0), without the `url` crate.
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
