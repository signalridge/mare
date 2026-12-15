//! String-replacement editing (`old` → `new`) with a whitespace/quote-normalized fallback.

use std::borrow::Cow;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum ReplaceError {
    #[error("old text must not be empty")]
    EmptyOld,
    #[error("old text not found in the file. Re-read the file and copy the exact text (including indentation).")]
    NotFound,
    /// found only when indentation / leading-trailing whitespace is ignored
    #[error(
        "old text not found exactly, but it matches at line {0} when indentation and leading/trailing whitespace are ignored. Copy the exact indentation from the file."
    )]
    WhitespaceOnly(usize),
    /// `ambiguous_edit`: every matching line number
    #[error(
        "ambiguous_edit: old text matches {count} locations (lines {lines}); read the intended region and add more surrounding context to make it unique, or set replace_all"
    )]
    Ambiguous { count: usize, lines: String },
    #[error("old and new text are identical; nothing to change")]
    NoChange,
}

impl ReplaceError {
    /// Machine-readable error code identifying the failure variant.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyOld => "empty_old",
            Self::NotFound => "not_found",
            Self::WhitespaceOnly(_) => "whitespace_only",
            Self::Ambiguous { .. } => "ambiguous",
            Self::NoChange => "no_change",
        }
    }
}

use crate::norm_char;

/// Strip trailing CR/whitespace on one line, normalize characters into `out`, and return
/// `(kept_slice, body_len_before_lf, had_lf)`.
fn normalize_line_into<'a>(line: &'a str, out: &mut String) -> (&'a str, usize, bool) {
    let (body, nl) = match line.strip_suffix('\n') {
        Some(b) => (b, true),
        None => (line, false),
    };
    let body_no_cr = body.strip_suffix('\r').unwrap_or(body);
    let kept = body_no_cr.trim_end_matches(|c: char| c.is_whitespace() || norm_char(c) == ' ');
    for c in kept.chars() {
        out.push(norm_char(c));
    }
    (kept, body.len(), nl)
}

/// Normalize an entire string without building per-byte offset tables (used for `old`).
fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        let (_, _, nl) = normalize_line_into(line, &mut out);
        if nl {
            out.push('\n');
        }
    }
    out
}

/// Map a normalized byte offset `norm_off` within `kept`'s normalized form back to its
/// starting byte offset in `kept`.
fn orig_start_in_kept(kept: &str, norm_off: usize) -> usize {
    if norm_off == 0 {
        return 0;
    }
    let mut acc = 0usize;
    for (off, c) in kept.char_indices() {
        if acc == norm_off {
            return off;
        }
        acc += norm_char(c).len_utf8();
    }
    kept.len()
}

/// Map a normalized non-empty end byte offset `norm_end` within `kept`'s normalized form back
/// to the original byte end offset in `kept`.
fn orig_end_in_kept(kept: &str, norm_end: usize) -> usize {
    if norm_end == 0 {
        return 0;
    }
    let mut acc = 0usize;
    for (off, c) in kept.char_indices() {
        acc += norm_char(c).len_utf8();
        if acc >= norm_end {
            return off + c.len_utf8();
        }
    }
    kept.len()
}

/// Monotone forward cursor mapping normalized byte offsets inside one line (`kept`) to
/// original byte offsets in O(kept.len()) total work across arbitrary match counts.
struct LinePosCursor<'a> {
    chars: std::str::CharIndices<'a>,
    next: Option<(usize, char)>,
    norm_acc: usize,
    kept_len: usize,
    last_norm_end: Option<(usize, usize)>,
}

impl<'a> LinePosCursor<'a> {
    fn new(kept: &'a str) -> Self {
        let mut chars = kept.char_indices();
        let next = chars.next();
        Self { chars, next, norm_acc: 0, kept_len: kept.len(), last_norm_end: None }
    }

    fn start_at(&mut self, norm_off: usize) -> usize {
        while let Some((off, c)) = self.next {
            if self.norm_acc >= norm_off {
                return off;
            }
            self.norm_acc += norm_char(c).len_utf8();
            self.next = self.chars.next();
        }
        self.kept_len
    }

    fn end_at(&mut self, norm_end: usize) -> usize {
        if norm_end == 0 {
            return 0;
        }
        if let Some((prev_norm, prev_orig)) = self.last_norm_end
            && prev_norm == norm_end
        {
            return prev_orig;
        }
        while let Some((off, c)) = self.next {
            self.norm_acc += norm_char(c).len_utf8();
            let end = off + c.len_utf8();
            self.next = self.chars.next();
            if self.norm_acc >= norm_end {
                self.last_norm_end = Some((norm_end, end));
                return end;
            }
        }
        self.last_norm_end = Some((norm_end, self.kept_len));
        self.kept_len
    }
}

/// Stream fuzzy matches of normalized `no` across `content` using only O(line) scratch memory.
fn find_fuzzy_ranges(content: &str, no: &str, replace_all: bool) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if no.is_empty() {
        return ranges;
    }
    let mut norm_line = String::new();

    if !no.contains('\n') {
        let mut pos = 0usize;
        for line in content.split_inclusive('\n') {
            norm_line.clear();
            let (kept, _, _) = normalize_line_into(line, &mut norm_line);
            // `norm_char` never expands UTF-8 byte length, so `kept.len() == norm_line.len()` iff
            // every normalized offset equals the original byte offset in `kept`.
            let identity = kept.len() == norm_line.len();
            let mut cursors = (!identity).then(|| (LinePosCursor::new(kept), LinePosCursor::new(kept)));
            let mut push_match = |ns: usize| {
                let ne = ns + no.len();
                let (s, e) = match &mut cursors {
                    None => (pos + ns, pos + ne),
                    Some((start_cur, end_cur)) => (pos + start_cur.start_at(ns), pos + end_cur.end_at(ne)),
                };
                ranges.push((s, e));
            };
            if replace_all {
                for (ns, _) in norm_line.match_indices(no) {
                    push_match(ns);
                }
            } else {
                let mut from = 0usize;
                while let Some(rel) = norm_line[from..].find(no) {
                    let ns = from + rel;
                    push_match(ns);
                    let step = norm_line[ns..].chars().next().map_or(1, char::len_utf8);
                    from = ns + step;
                    if from > norm_line.len() {
                        break;
                    }
                }
            }
            pos += line.len();
        }
        return ranges;
    }

    let ends_with_nl = no.ends_with('\n');
    let core = if ends_with_nl { &no[..no.len() - 1] } else { no };
    let pat: Vec<&str> = core.split('\n').collect();
    let first = pat[0];
    let last = pat[pat.len() - 1];

    if pat.len() == 1 {
        // `ends_with_nl` is necessarily true here because `no` contained `\n`.
        let mut pos = 0usize;
        for line in content.split_inclusive('\n') {
            norm_line.clear();
            let (kept, body_len, nl) = normalize_line_into(line, &mut norm_line);
            if nl && norm_line.ends_with(first) {
                let ns = norm_line.len() - first.len();
                let s = if first.is_empty() { pos + body_len } else { pos + orig_start_in_kept(kept, ns) };
                ranges.push((s, pos + body_len + 1));
            }
            pos += line.len();
        }
        return ranges;
    }

    // Multi-line needle (`pat.len() >= 2`): each active candidate tracks `(start_orig, matched_lines)`.
    let mut active: Vec<(usize, usize)> = Vec::new();
    let mut next_active: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    for line in content.split_inclusive('\n') {
        norm_line.clear();
        let (kept, body_len, nl) = normalize_line_into(line, &mut norm_line);
        next_active.clear();
        let mut consumed_end: Option<usize> = None;

        for &(start_orig, k) in &active {
            if k == pat.len() - 1 {
                if ends_with_nl {
                    if nl && norm_line == last {
                        ranges.push((start_orig, pos + body_len + 1));
                        if replace_all {
                            consumed_end = Some(usize::MAX);
                            next_active.clear();
                            break;
                        }
                    }
                } else if norm_line.starts_with(last) {
                    let end_orig = pos + orig_end_in_kept(kept, last.len());
                    ranges.push((start_orig, end_orig));
                    if replace_all {
                        consumed_end = Some(last.len());
                        next_active.clear();
                        break;
                    }
                }
            } else if nl && norm_line == pat[k] {
                next_active.push((start_orig, k + 1));
            }
        }

        let min_start = if replace_all { consumed_end.unwrap_or(0) } else { 0 };
        if nl && min_start != usize::MAX && norm_line.len() >= min_start + first.len() && norm_line.ends_with(first) {
            let ns = norm_line.len() - first.len();
            let start_orig = if first.is_empty() { pos + body_len } else { pos + orig_start_in_kept(kept, ns) };
            next_active.push((start_orig, 1));
        }

        std::mem::swap(&mut active, &mut next_active);
        pos += line.len();
    }
    ranges
}

fn find_all(hay: &str, needle: &str) -> Vec<usize> {
    hay.match_indices(needle).map(|(i, _)| i).collect()
}

fn find_overlapping(hay: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let hit = from + i;
        out.push(hit);
        let step = hay[hit..].chars().next().map_or(1, char::len_utf8);
        from = hit + step;
        if from > hay.len() {
            break;
        }
    }
    out
}

/// Splice `new` into `content` at each range; the new text's line breaks take the line ending of
/// the line where its range starts, so a mixed
/// LF/CRLF file keeps every untouched line's ending.
fn splice(content: &str, ranges: &[(usize, usize)], new: &str) -> String {
    let lf_new: Cow<'_, str> =
        if new.contains("\r\n") { Cow::Owned(new.replace("\r\n", "\n")) } else { Cow::Borrowed(new) };
    let mut crlf_new: Option<String> = None;
    let mut cr_new: Option<String> = None;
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
    let bytes = content.as_bytes();
    let first_lf = content.find('\n');
    let no_lf_ending = if first_lf.is_none() && content.contains('\r') { "\r" } else { "\n" };
    let mut prev_lf: Option<usize> = None;
    let mut next_lf = first_lf;
    let mut last = 0;
    for &(s, e) in ranges {
        push(&mut out, &content[last..s]);
        let ending = if first_lf.is_none() {
            no_lf_ending
        } else {
            let off = s.min(content.len());
            if prev_lf.is_some_and(|p| off <= p) {
                // Fallback if ranges were ever non-monotonic
                crate::line_ending_at(content, s)
            } else {
                while let Some(nl) = next_lf {
                    if nl >= off {
                        break;
                    }
                    prev_lf = Some(nl);
                    next_lf = content[nl + 1..].find('\n').map(|d| nl + 1 + d);
                }
                match next_lf.or(prev_lf) {
                    Some(i) if i > 0 && bytes[i - 1] == b'\r' => "\r\n",
                    _ => "\n",
                }
            }
        };
        let piece: &str = match ending {
            "\n" => lf_new.as_ref(),
            "\r\n" => crlf_new.get_or_insert_with(|| lf_new.replace('\n', "\r\n")),
            _ => cr_new.get_or_insert_with(|| lf_new.replace('\n', ending)),
        };
        push(&mut out, piece);
        last = e;
    }
    push(&mut out, &content[last..]);
    out
}

/// LF-normalized `content` plus a map back to original byte offsets (only CRLF changes length):
/// the n-th CRLF's LF sits at normalized offset p - n.
struct Lf<'a> {
    text: Cow<'a, str>,
    crlf_lf: Vec<usize>,
}

impl<'a> Lf<'a> {
    fn new(content: &'a str) -> Self {
        let mut crlf_lf = vec![];
        let mut n = 0;
        let b = content.as_bytes();
        for (i, w) in b.windows(2).enumerate() {
            if w == b"\r\n" {
                crlf_lf.push(i - n);
                n += 1;
            }
        }
        let text = if crlf_lf.is_empty() { Cow::Borrowed(content) } else { Cow::Owned(content.replace("\r\n", "\n")) };
        Self { text, crlf_lf }
    }
    fn to_original(&self, offset: usize) -> usize {
        if self.crlf_lf.is_empty() { offset } else { offset + self.crlf_lf.partition_point(|&p| p < offset) }
    }
}

/// The ambiguous-match error: every matching line number.
fn ambiguous(content: &str, offsets: &[usize]) -> ReplaceError {
    use std::fmt::Write as _;
    let bytes = content.as_bytes();
    let mut cursor = 0usize;
    let mut line = 1usize;
    let mut lines = String::new();
    for (idx, &o) in offsets.iter().enumerate() {
        let target = o.min(bytes.len());
        if target < cursor {
            line = bytes[..target].iter().filter(|&&b| b == b'\n').count() + 1;
        } else {
            line += bytes[cursor..target].iter().filter(|&&b| b == b'\n').count();
        }
        cursor = target;
        if idx > 0 {
            lines.push_str(", ");
        }
        let _ = write!(lines, "{line}");
    }
    ReplaceError::Ambiguous { count: offsets.len(), lines }
}

/// The first line where `old` matches once every line is trimmed (indentation and trailing
/// whitespace ignored): the "only whitespace differs" hint.
fn whitespace_only_match(content: &str, old: &str) -> Option<usize> {
    use std::collections::VecDeque;
    let want: Vec<&str> = old.lines().map(str::trim).collect();
    if want.is_empty() || want.iter().all(|l| l.is_empty()) {
        return None;
    }
    let mut window: VecDeque<&str> = VecDeque::with_capacity(want.len());
    for (idx, line) in content.lines().map(str::trim).enumerate() {
        if window.len() == want.len() {
            window.pop_front();
        }
        window.push_back(line);
        if window.len() == want.len() && window.iter().copied().eq(want.iter().copied()) {
            return Some(idx + 2 - want.len());
        }
    }
    None
}

pub fn replace(content: &str, old: &str, new: &str, replace_all: bool) -> Result<String, ReplaceError> {
    // a UTF-8 BOM never takes part in matching and is kept as it was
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
    let old_lf: Cow<'_, str> =
        if old.contains("\r\n") { Cow::Owned(old.replace("\r\n", "\n")) } else { Cow::Borrowed(old) };
    let hits = if replace_all { find_all(&lf.text, &old_lf) } else { find_overlapping(&lf.text, &old_lf) };
    if !hits.is_empty() {
        if hits.len() > 1 && !replace_all {
            return Err(ambiguous(&lf.text, &hits));
        }
        let ranges: Vec<_> = hits.iter().map(|&s| (lf.to_original(s), lf.to_original(s + old_lf.len()))).collect();
        return Ok(splice(content, &ranges, new));
    }

    // 2) fuzzy (normalized, streamed line-by-line without full-file offset tables)
    let no = normalize_text(old);
    if no.is_empty() {
        return Err(ReplaceError::NotFound);
    }
    let ranges = find_fuzzy_ranges(content, &no, replace_all);
    if ranges.is_empty() {
        return Err(match whitespace_only_match(content, old) {
            Some(line) => ReplaceError::WhitespaceOnly(line),
            None => ReplaceError::NotFound,
        });
    }
    if ranges.len() > 1 && !replace_all {
        let offsets: Vec<usize> = ranges.iter().map(|&(s, _)| s).collect();
        return Err(ambiguous(content, &offsets));
    }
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
    /// never edit the first one it finds.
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
    /// the line where it starts
    #[test]
    fn mixed_line_endings_keep_untouched_lines() {
        let content = "a\r\nb\nc\r\n";
        assert_eq!(replace(content, "b\nc", "B\nC", false).unwrap(), "a\r\nB\nC\r\n");
        assert_eq!(replace(content, "a", "A1\nA2", false).unwrap(), "A1\r\nA2\r\nb\nc\r\n");
        // a file without a trailing newline stays without one
        assert_eq!(replace("x\ny", "y", "Y", false).unwrap(), "x\nY");
    }

    #[test]
    fn dense_multimatch_replace_all_and_ambiguous_preserve_crlf_lf_cr_and_bom() {
        // 500-line mixed LF/CRLF file with BOM and UTF-8 multi-byte chars.
        let mut doc = String::from("\u{feff}");
        for i in 0..500 {
            let eol = if i % 2 == 0 { "\r\n" } else { "\n" };
            let _ = std::fmt::Write::write_fmt(&mut doc, format_args!("héllo target_{i} val=TOK{eol}"));
        }
        // Ambiguous reports exact 1-based line numbers across CRLF/LF and BOM.
        match replace(&doc, "val=TOK", "val=NEW", false) {
            Err(ReplaceError::Ambiguous { count, lines }) => {
                assert_eq!(count, 500);
                assert!(lines.starts_with("1, 2, 3, "));
                assert!(lines.ends_with(", 499, 500"));
            }
            other => panic!("{other:?}"),
        }
        // replace_all preserves BOM, UTF-8, and each line's own LF vs CRLF on multi-line replacement.
        let out = replace(&doc, "val=TOK", "lineA\nlineB", true).unwrap();
        assert!(out.starts_with('\u{feff}'));
        for (i, seg) in out.strip_prefix('\u{feff}').unwrap().split_inclusive('\n').enumerate() {
            let want_crlf = (i / 2).is_multiple_of(2);
            assert_eq!(seg.ends_with("\r\n"), want_crlf, "row {i}: {seg:?}");
        }
        // Isolated CR file without LF keeps \r line endings.
        let cr = "a TOK\rb TOK\rc TOK";
        assert_eq!(replace(cr, "TOK", "X\nY", true).unwrap(), "a X\rY\rb X\rY\rc X\rY");
    }

    #[test]
    fn repro_309_single_replace_rejects_overlapping_matches_as_ambiguous() {
        let content = "#endif\n#endif\n#endif\n";
        let needle = "#endif\n#endif";
        // Overlapping starts exist at line 1 and line 2; single replacement must reject as ambiguous.
        let res = replace(content, needle, "X", false);
        match res {
            Err(ReplaceError::Ambiguous { count, lines }) => {
                assert_eq!((count, lines.as_str()), (2, "1, 2"));
            }
            other => {
                panic!("repro #309: expected Ambiguous(2, \"1, 2\") for overlapping single replace, got {other:?}")
            }
        }
    }

    #[test]
    fn overlapping_utf8_fuzzy_and_replace_all_behavior() {
        // Multi-byte UTF-8 overlapping matches advance by char boundary and report ambiguity.
        match replace("ééé", "éé", "X", false) {
            Err(ReplaceError::Ambiguous { count, lines }) => assert_eq!((count, lines.as_str()), (2, "1, 1")),
            other => panic!("expected Ambiguous for UTF-8 overlap, got {other:?}"),
        }
        // replace_all keeps non-overlapping semantics.
        assert_eq!(replace("#endif\n#endif\n#endif\n", "#endif\n#endif", "X", true).unwrap(), "X\n#endif\n");
        // Fuzzy normalized overlapping matches are also rejected for single replace.
        let fuzzy = "a = \u{201C}v\u{201D};\na = \u{201D}v\u{201C};\na = \u{201C}v\u{201D};\n";
        match replace(fuzzy, "a = \"v\";\na = \"v\";", "X", false) {
            Err(ReplaceError::Ambiguous { count, lines }) => assert_eq!((count, lines.as_str()), (2, "1, 2")),
            other => panic!("expected Ambiguous for fuzzy overlap, got {other:?}"),
        }
    }

    #[test]
    fn streaming_fuzzy_matches_newline_edges_crlf_and_mixed_endings() {
        // Needle with blank line across CRLF + trailing spaces + curly quotes.
        let doc = "header\r\n\r\n  \u{201C}alpha\u{201D}  \r\n\u{2014}dash\u{00A0}x\r\nfooter\r\n";
        let old = "header\n\n  \"alpha\"\n-dash x\n";
        let got = replace(doc, old, "header\n\n  \"ALPHA\"\n-DASH y\n", false).unwrap();
        assert_eq!(got, "header\r\n\r\n  \"ALPHA\"\r\n-DASH y\r\nfooter\r\n");

        // Needle starting with `\n` on LF text.
        assert_eq!(replace("a\n\u{201C}b\u{201D}\n", "\n\"b\"", "\n\"B\"", false).unwrap(), "a\n\"B\"\n");

        // Single-line needle ending with newline (`"a\n"`).
        assert_eq!(replace("xxxa\nbbb\n", "a\n", "A\n", false).unwrap(), "xxxA\nbbb\n");

        // Needle consisting of two newlines (`"\n\n"`).
        assert_eq!(replace("x\n\ny", "\n\n", "\n---\n", false).unwrap(), "x\n---\ny");

        // Multi-line replace_all non-overlapping fuzzy match.
        let rep_doc = "a = \u{201C}1\u{201D} \nb = 2\na = \u{201D}1\u{201C}\nb = 2\n";
        assert_eq!(replace(rep_doc, "a = \"1\"\nb = 2", "OK", true).unwrap(), "OK\nOK\n");

        // Multi-line trailing-newline needle on unterminated vs terminated EOF.
        assert_eq!(replace("a \nb\n", "a\nb\n", "X\n", false).unwrap(), "X\n");
        assert_eq!(replace("a \nb", "a\nb\n", "X\n", false), Err(ReplaceError::WhitespaceOnly(1)));
    }

    #[test]
    fn single_line_cursors_match_overlapping_unicode_and_ascii_identity_correctly() {
        // Overlapping multi-byte Unicode punctuation inside one line exercises both `start_cur` and
        // `end_cur` stepping across curly quotes when `!replace_all`.
        let doc = "prefix \u{201C}\u{201D}\u{201C} suffix";
        assert_eq!(replace(doc, "\"\"", "X", false), Err(ReplaceError::Ambiguous { count: 2, lines: "1, 1".into() }));

        // Multi-match `replace_all` with interleaved multi-byte curly quotes and em-dashes.
        let line = "\u{201C}k\u{201D}\u{2014}v; \u{201C}k\u{201D}\u{2014}v; tail\u{00A0}end";
        assert_eq!(replace(line, "\"k\"-v;", "OK;", true).unwrap(), "OK; OK; tail\u{00A0}end");

        // Identity fast path (`kept.len() == norm_line.len()`) triggered by trailing tab mismatch
        // so exact `find_all` misses and `find_fuzzy_ranges` handles pure-ASCII O(1) mapping.
        let padded = "aa;aa;aa;aa;   \n";
        assert_eq!(replace(padded, "aa;\t", "B;", true).unwrap(), "B;B;B;B;   \n");
    }

    #[test]
    fn replace_error_code_distinguishes_all_variants() {
        assert_eq!(replace("abc", "", "x", false).unwrap_err().code(), "empty_old");
        assert_eq!(replace("abc", "zzz", "x", false).unwrap_err().code(), "not_found");
        assert_eq!(replace("a \nb", "a\nb\n", "X\n", false).unwrap_err().code(), "whitespace_only");
        assert_eq!(replace("x\nx\n", "x", "y", false).unwrap_err().code(), "ambiguous");
        assert_eq!(replace("abc", "abc", "abc", false).unwrap_err().code(), "no_change");
    }
}
