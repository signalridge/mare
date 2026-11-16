//! String-replacement editing (`old` → `new`) with a whitespace/quote-normalized fallback.

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum ReplaceError {
    #[error("old text must not be empty")]
    EmptyOld,
    #[error("old text not found in the file. Re-read the file and copy the exact text (including indentation).")]
    NotFound,
    /// found only when indentation / leading-trailing whitespace is ignored (jcode edit.rs hint)
    #[error(
        "old text not found exactly, but it matches at line {0} when indentation and leading/trailing whitespace are ignored. Copy the exact indentation from the file."
    )]
    WhitespaceOnly(usize),
    /// `ambiguous_edit` (dsh FS_AMBIGUOUS_EDIT): every matching line number
    #[error(
        "ambiguous_edit: old text matches {count} locations (lines {lines}); read the intended region and add more surrounding context to make it unique, or set replace_all"
    )]
    Ambiguous { count: usize, lines: String },
    #[error("old and new text are identical; nothing to change")]
    NoChange,
}

use crate::norm_char;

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

/// Splice `new` into `content` at each range; the new text's line breaks take the line ending of
/// the line where its range starts (pi edit-diff.ts applyReplacementsToOriginal), so a mixed
/// LF/CRLF file keeps every untouched line's ending.
fn splice(content: &str, ranges: &[(usize, usize)], new: &str) -> String {
    let lf_new = new.replace("\r\n", "\n");
    let mut out = String::with_capacity(content.len() + new.len());
    let mut ends_with_cr = false;
    let mut push = |out: &mut String, part: &str| {
        if part.is_empty() {
            return;
        }
        // a kept lone CR followed by an inserted LF would merge into one CRLF: keep them apart
        if ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        ends_with_cr = part.ends_with('\r');
    };
    let mut last = 0;
    for &(s, e) in ranges {
        push(&mut out, &content[last..s]);
        let ending = crate::line_ending_at(content, s);
        let piece = if ending == "\n" { lf_new.clone() } else { lf_new.replace('\n', ending) };
        push(&mut out, &piece);
        last = e;
    }
    push(&mut out, &content[last..]);
    out
}

/// LF-normalized `content` plus a map back to original byte offsets (only CRLF changes length):
/// the n-th CRLF's LF sits at normalized offset p - n (pi edit-diff.ts toOriginal).
struct Lf {
    text: String,
    crlf_lf: Vec<usize>,
}

impl Lf {
    fn new(content: &str) -> Self {
        let mut crlf_lf = vec![];
        let mut n = 0;
        let b = content.as_bytes();
        for (i, w) in b.windows(2).enumerate() {
            if w == b"\r\n" {
                crlf_lf.push(i - n);
                n += 1;
            }
        }
        Self { text: content.replace("\r\n", "\n"), crlf_lf }
    }
    fn to_original(&self, offset: usize) -> usize {
        offset + self.crlf_lf.partition_point(|&p| p < offset)
    }
}

fn line_of(content: &str, offset: usize) -> usize {
    content[..offset.min(content.len())].bytes().filter(|&b| b == b'\n').count() + 1
}

/// The ambiguous-match error: every matching line number (dsh FS_AMBIGUOUS_EDIT).
fn ambiguous(content: &str, offsets: &[usize]) -> ReplaceError {
    let lines: Vec<String> = offsets.iter().map(|&o| line_of(content, o).to_string()).collect();
    ReplaceError::Ambiguous { count: lines.len(), lines: lines.join(", ") }
}

/// The first line where `old` matches once every line is trimmed (indentation and trailing
/// whitespace ignored): the "only whitespace differs" hint.
fn whitespace_only_match(content: &str, old: &str) -> Option<usize> {
    let want: Vec<&str> = old.lines().map(str::trim).collect();
    if want.iter().all(|l| l.is_empty()) {
        return None;
    }
    let have: Vec<&str> = content.lines().map(str::trim).collect();
    (0..have.len().saturating_sub(want.len()) + 1)
        .find(|&i| have.get(i..i + want.len()) == Some(&want[..]))
        .map(|i| i + 1)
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
    // 1) exact — on the LF-normalized text, mapped back to the original bytes
    let lf = Lf::new(content);
    let old_lf = old.replace("\r\n", "\n");
    let hits = find_all(&lf.text, &old_lf);
    if !hits.is_empty() {
        if hits.len() > 1 && !replace_all {
            return Err(ambiguous(&lf.text, &hits));
        }
        let ranges: Vec<_> = hits.iter().map(|&s| (lf.to_original(s), lf.to_original(s + old_lf.len()))).collect();
        return Ok(splice(content, &ranges, new));
    }

    // 2) fuzzy (normalized)
    let nc = normalize(content);
    let no = normalize(old).text;
    if no.is_empty() {
        return Err(ReplaceError::NotFound);
    }
    let hits = find_all(&nc.text, &no);
    if hits.is_empty() {
        return Err(match whitespace_only_match(content, old) {
            Some(line) => ReplaceError::WhitespaceOnly(line),
            None => ReplaceError::NotFound,
        });
    }
    if hits.len() > 1 && !replace_all {
        let offsets: Vec<usize> = hits.iter().map(|&h| nc.starts[h]).collect();
        return Err(ambiguous(content, &offsets));
    }
    let ranges: Vec<_> = hits.iter().map(|&s| (nc.starts[s], nc.ends[s + no.len() - 1])).collect();
    Ok(splice(content, &ranges, new))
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
        match replace("x\ny\nx\nz\nx", "x", "q", false) {
            Err(ReplaceError::Ambiguous { count, lines }) => {
                assert_eq!((count, lines.as_str()), (3, "1, 3, 5"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(replace("x x x", "x", "y", true).unwrap(), "y y y");
    }

    #[test]
    fn not_found() {
        assert_eq!(replace("abc", "zzz", "y", false), Err(ReplaceError::NotFound));
        // only indentation differs: say so, with the line
        assert_eq!(
            replace("fn a() {\n        let x = 1;\n}\n", "  let x = 1;\n  let y = 2;", "q", false),
            Err(ReplaceError::NotFound)
        );
        assert_eq!(
            replace("fn a() {\n        let x = 1;\n    let y = 2;\n}\n", "let x = 1;\n\tlet y = 2;", "q", false),
            Err(ReplaceError::WhitespaceOnly(2))
        );
    }

    #[test]
    fn fuzzy_trailing_ws_and_quotes() {
        let c = "let s = \u{201C}hi\u{201D};   \nnext\n";
        let r = replace(c, "let s = \"hi\";\nnext", "let s = \"yo\";\nnext", false).unwrap();
        assert_eq!(r, "let s = \"yo\";\nnext\n");
    }

    /// No exact match, and two locations become the same text only after normalization
    /// (curly quotes either way round): the fuzzy fallback must refuse with both line numbers,
    /// never edit the first one it finds (agent-loop corpus P0 #7; pi-mono
    /// packages/coding-agent/test/tools.test.ts:1676).
    #[test]
    fn fuzzy_match_in_two_places_is_ambiguous() {
        let c = "a = \u{201C}v\u{201D};\nb = 1;\na = \u{201D}v\u{201C};\n";
        match replace(c, "a = \"v\";", "a = \"w\";", false) {
            Err(ReplaceError::Ambiguous { count, lines }) => assert_eq!((count, lines.as_str()), (2, "1, 3")),
            other => panic!("{other:?}"),
        }
        // replace_all takes both, the rest of the file unchanged
        assert_eq!(replace(c, "a = \"v\";", "a = \"w\";", true).unwrap(), "a = \"w\";\nb = 1;\na = \"w\";\n");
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

    /// mixed LF/CRLF: only the replaced range changes, and its line breaks take the ending of
    /// the line where it starts (pi edit-diff.ts)
    #[test]
    fn mixed_line_endings_keep_untouched_lines() {
        let content = "a\r\nb\nc\r\n";
        assert_eq!(replace(content, "b\nc", "B\nC", false).unwrap(), "a\r\nB\nC\r\n");
        assert_eq!(replace(content, "a", "A1\nA2", false).unwrap(), "A1\r\nA2\r\nb\nc\r\n");
        // a file without a trailing newline stays without one
        assert_eq!(replace("x\ny", "y", "Y", false).unwrap(), "x\nY");
    }
}
