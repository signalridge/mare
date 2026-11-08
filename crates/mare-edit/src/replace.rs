//! String-replacement editing (`old` → `new`) with a whitespace/quote-normalized fallback.

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum ReplaceError {
    #[error("old text must not be empty")]
    EmptyOld,
    #[error("old text not found in the file. Re-read the file and copy the exact text (including indentation).")]
    NotFound,
    #[error("old text matches {0} locations; add more surrounding context to make it unique, or set replace_all")]
    Ambiguous(usize),
    #[error("old and new text are identical; nothing to change")]
    NoChange,
}

fn norm_char(c: char) -> char {
    match c {
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}' | '\u{2007}' | '\u{2008}'
        | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        c => c,
    }
}

/// Normalized text plus, for each normalized byte, the original (start, end) byte range.
struct Norm {
    text: String,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

/// Normalize: unify quotes/dashes/odd spaces, drop CR, strip trailing whitespace on each line.
fn normalize(s: &str) -> Norm {
    let mut n = Norm { text: String::with_capacity(s.len()), starts: vec![], ends: vec![] };
    let mut pos = 0;
    for line in s.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, true),
            None => (line, false),
        };
        let body_no_cr = body.strip_suffix('\r').unwrap_or(body);
        let kept = body_no_cr.trim_end_matches(|c: char| c.is_whitespace() || norm_char(c) == ' ');
        for (off, c) in kept.char_indices() {
            let nc = norm_char(c);
            let start = pos + off;
            let end = start + c.len_utf8();
            let before = n.text.len();
            n.text.push(nc);
            for _ in before..n.text.len() {
                n.starts.push(start);
                n.ends.push(end);
            }
        }
        if nl {
            let start = pos + body.len();
            n.text.push('\n');
            n.starts.push(start);
            n.ends.push(start + 1);
        }
        pos += line.len();
    }
    n
}

fn find_all(hay: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        out.push(from + i);
        from += i + needle.len().max(1);
        if from > hay.len() {
            break;
        }
    }
    out
}

fn splice(content: &str, ranges: &[(usize, usize)], new: &str) -> String {
    let mut out = String::with_capacity(content.len() + new.len());
    let mut last = 0;
    for &(s, e) in ranges {
        out.push_str(&content[last..s]);
        out.push_str(new);
        last = e;
    }
    out.push_str(&content[last..]);
    out
}

pub fn replace(content: &str, old: &str, new: &str, replace_all: bool) -> Result<String, ReplaceError> {
    // a UTF-8 BOM never takes part in matching and is kept as it was (dsh, pi)
    if let Some(rest) = content.strip_prefix('\u{feff}') {
        return replace_inner(rest, old, new, replace_all).map(|s| format!("\u{feff}{s}"));
    }
    replace_inner(content, old, new, replace_all)
}

fn replace_inner(content: &str, old: &str, new: &str, replace_all: bool) -> Result<String, ReplaceError> {
    if old.is_empty() {
        return Err(ReplaceError::EmptyOld);
    }
    if old == new {
        return Err(ReplaceError::NoChange);
    }
    // Keep line endings consistent with the file.
    let crlf = content.contains("\r\n");
    let fix_nl =
        |s: &str| -> String { if crlf && !s.contains("\r\n") { s.replace('\n', "\r\n") } else { s.to_string() } };

    // 1) exact
    let old_exact = fix_nl(old);
    let hits = find_all(content, &old_exact);
    if !hits.is_empty() {
        if hits.len() > 1 && !replace_all {
            return Err(ReplaceError::Ambiguous(hits.len()));
        }
        let ranges: Vec<_> = hits.iter().map(|&s| (s, s + old_exact.len())).collect();
        return Ok(splice(content, &ranges, &fix_nl(new)));
    }

    // 2) fuzzy (normalized)
    let nc = normalize(content);
    let no = normalize(old).text;
    if no.is_empty() {
        return Err(ReplaceError::NotFound);
    }
    let hits = find_all(&nc.text, &no);
    if hits.is_empty() {
        return Err(ReplaceError::NotFound);
    }
    if hits.len() > 1 && !replace_all {
        return Err(ReplaceError::Ambiguous(hits.len()));
    }
    let ranges: Vec<_> = hits.iter().map(|&s| (nc.starts[s], nc.ends[s + no.len() - 1])).collect();
    Ok(splice(content, &ranges, &fix_nl(new)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact() {
        assert_eq!(replace("a b c", "b", "X", false).unwrap(), "a X c");
    }

    #[test]
    fn ambiguous_and_all() {
        assert_eq!(replace("x x x", "x", "y", false), Err(ReplaceError::Ambiguous(3)));
        assert_eq!(replace("x x x", "x", "y", true).unwrap(), "y y y");
    }

    #[test]
    fn not_found() {
        assert_eq!(replace("abc", "zzz", "y", false), Err(ReplaceError::NotFound));
    }

    #[test]
    fn fuzzy_trailing_ws_and_quotes() {
        let c = "let s = \u{201C}hi\u{201D};   \nnext\n";
        let r = replace(c, "let s = \"hi\";\nnext", "let s = \"yo\";\nnext", false).unwrap();
        assert_eq!(r, "let s = \"yo\";\nnext\n");
    }

    #[test]
    fn bom_preserved_and_ignored() {
        assert_eq!(replace("\u{feff}a\nb\n", "a", "A", false).unwrap(), "\u{feff}A\nb\n");
    }

    #[test]
    fn crlf_preserved() {
        let r = replace("a\r\nb\r\nc\r\n", "a\nb", "A\nB", false).unwrap();
        assert_eq!(r, "A\r\nB\r\nc\r\n");
    }

    #[test]
    fn fuzzy_nbsp() {
        let r = replace("foo\u{00A0}bar\n", "foo bar", "baz", false).unwrap();
        assert_eq!(r, "baz\n");
    }
}
