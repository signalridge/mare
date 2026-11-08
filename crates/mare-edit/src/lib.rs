pub mod apply_patch;
pub mod replace;

/// The one character table both fuzzy matchers use (apply_patch's seek and edit's replace):
/// typographic dashes, quotes and odd spaces count as their ASCII forms (Codex seek_sequence,
/// pi edit-diff normalizeForFuzzyMatch).
pub(crate) fn norm_char(c: char) -> char {
    match c {
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}' | '\u{2007}' | '\u{2008}'
        | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        c => c,
    }
}

/// Line ending of the line containing `offset` (pi edit-diff.ts getLineEndingAt): its own LF or
/// CRLF, or that of the line before for an unterminated last line; a lone CR only in files
/// without any LF (classic Mac endings).
pub(crate) fn line_ending_at(content: &str, offset: usize) -> &'static str {
    let off = offset.min(content.len());
    let lf = content[off..].find('\n').map(|i| off + i).or_else(|| content[..off].rfind('\n'));
    match lf {
        None => {
            if content.contains('\r') {
                "\r"
            } else {
                "\n"
            }
        }
        Some(i) if i > 0 && content.as_bytes()[i - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
    }
}

/// (added, removed) line counts between two texts.
pub fn diff_stats(old: &str, new: &str) -> (usize, usize) {
    use similar::{ChangeTag, TextDiff};
    let d = TextDiff::from_lines(old, new);
    let (mut a, mut r) = (0, 0);
    for c in d.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => a += 1,
            ChangeTag::Delete => r += 1,
            ChangeTag::Equal => {}
        }
    }
    (a, r)
}
