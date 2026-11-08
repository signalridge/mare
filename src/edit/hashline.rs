//! Hashline editing: every line returned by `read` carries a short content-hash anchor
//! (`12:a3|    let x = 1;`). Edits reference anchors instead of echoing old text; the
//! hash is re-verified before applying, so stale reads are rejected.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer};
use thiserror::Error;

/// Number of context lines shown around a failing anchor.
const CONTEXT: usize = 3;

/// Two hex chars of a whitespace-normalized FNV-1a hash.
pub fn line_hash(line: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    // Leading indentation is significant (a re-indent must invalidate anchors, e.g. Python);
    // only trailing whitespace / CR is ignored.
    for b in line.trim_end().bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    // fold to 8 bits
    let f = (h ^ (h >> 8) ^ (h >> 16) ^ (h >> 24)) & 0xff;
    format!("{f:02x}")
}

/// Split content into lines (no terminators). A trailing newline does not create an extra line.
fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let body = content.strip_suffix('\n').unwrap_or(content);
    body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

/// Render anchored lines `N:hh|text` starting at `start_line` (1-based).
pub fn render(content: &str, start_line: usize, limit: Option<usize>) -> String {
    let lines = split_lines(content);
    let start = start_line.max(1);
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate().skip(start - 1) {
        if let Some(n) = limit
            && out.len() >= n
        {
            break;
        }
        out.push(format!("{}:{}|{}", i + 1, line_hash(l), l));
    }
    out.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub line: usize,
    pub hash: String,
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.hash)
    }
}

impl FromStr for Anchor {
    type Err = HashlineError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Accept "12:a3", "12:a3|text..." (model echoed a full line), surrounding spaces.
        let s = s.trim();
        let s = s.split('|').next().unwrap_or(s).trim();
        let (n, h) = s.split_once(':').ok_or_else(|| HashlineError::BadAnchor(s.to_string()))?;
        let line: usize = n.trim().parse().map_err(|_| HashlineError::BadAnchor(s.to_string()))?;
        let hash = h.trim().to_ascii_lowercase();
        if line == 0 || hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(HashlineError::BadAnchor(s.to_string()));
        }
        Ok(Anchor { line, hash })
    }
}

impl<'de> Deserialize<'de> for Anchor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// `lines` accepts either an array of strings or a single string containing newlines.
fn de_lines<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum L {
        One(String),
        Many(Vec<String>),
    }
    Ok(match L::deserialize(d)? {
        L::One(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                let s = s.strip_suffix('\n').unwrap_or(&s);
                s.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect()
            }
        }
        L::Many(v) => v,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HashlineEdit {
    Replace {
        start: Anchor,
        #[serde(default)]
        end: Option<Anchor>,
        #[serde(deserialize_with = "de_lines", default)]
        lines: Vec<String>,
    },
    InsertAfter {
        anchor: Anchor,
        #[serde(deserialize_with = "de_lines", default)]
        lines: Vec<String>,
    },
    InsertBefore {
        anchor: Anchor,
        #[serde(deserialize_with = "de_lines", default)]
        lines: Vec<String>,
    },
    Delete {
        start: Anchor,
        #[serde(default)]
        end: Option<Anchor>,
    },
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum HashlineError {
    #[error("invalid anchor '{0}': expected LINE:HASH like '12:a3'")]
    BadAnchor(String),
    #[error("anchor {anchor} is out of range (file has {total} lines). Re-read the file and retry.")]
    OutOfRange { anchor: String, total: usize },
    #[error(
        "anchor {anchor} does not match the current file (line {line} now hashes to {actual}); the file changed since it was read. Current lines:\n{context}\nRetry using these anchors."
    )]
    Mismatch { anchor: String, line: usize, actual: String, context: String },
    #[error("invalid range: end {end} is before start {start}")]
    BadRange { start: String, end: String },
    #[error("edits overlap: {0} and {1}. Combine them into one edit.")]
    Overlap(String, String),
    #[error("no edits given")]
    Empty,
}

/// A normalized operation: replace original lines [start, end) (0-based) with `lines`.
struct Op {
    start: usize,
    end: usize,
    lines: Vec<String>,
    label: String,
}

fn context_around(lines: &[&str], line: usize) -> String {
    let lo = line.saturating_sub(CONTEXT + 1);
    let hi = (line + CONTEXT).min(lines.len());
    (lo..hi).map(|i| format!("{}:{}|{}", i + 1, line_hash(lines[i]), lines[i])).collect::<Vec<_>>().join("\n")
}

fn check(lines: &[&str], a: &Anchor) -> Result<usize, HashlineError> {
    if a.line == 0 || a.line > lines.len() {
        return Err(HashlineError::OutOfRange { anchor: a.to_string(), total: lines.len() });
    }
    let actual = line_hash(lines[a.line - 1]);
    if actual != a.hash {
        return Err(HashlineError::Mismatch {
            anchor: a.to_string(),
            line: a.line,
            actual,
            context: context_around(lines, a.line),
        });
    }
    Ok(a.line - 1)
}

/// Strip an echoed `N:hh|` prefix from a replacement line (models sometimes copy it).
fn strip_prefix(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i >= bytes.len() || bytes[i] != b':' {
        return line;
    }
    let mut j = i + 1;
    while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
        j += 1;
    }
    if j == i + 1 || j - i - 1 > 4 || j >= bytes.len() || bytes[j] != b'|' {
        return line;
    }
    &line[j + 1..]
}

fn clean_lines(lines: &[String]) -> Vec<String> {
    // Only strip when every non-empty line carries a prefix — avoids mangling real content
    // like "12:ab|" that happens to look like an anchor in a single line.
    let nonempty: Vec<&String> = lines.iter().filter(|l| !l.is_empty()).collect();
    let all_prefixed = !nonempty.is_empty() && nonempty.iter().all(|l| strip_prefix(l).len() != l.len());
    if all_prefixed { lines.iter().map(|l| strip_prefix(l).to_string()).collect() } else { lines.to_vec() }
}

pub fn apply(content: &str, edits: &[HashlineEdit]) -> Result<String, HashlineError> {
    if edits.is_empty() {
        return Err(HashlineError::Empty);
    }
    let crlf = content.contains("\r\n");
    let trailing_nl = content.ends_with('\n');
    let lines = split_lines(content);

    let range = |start: &Anchor, end: &Option<Anchor>| -> Result<(usize, usize, String), HashlineError> {
        let s = check(&lines, start)?;
        let e = match end {
            Some(e) => check(&lines, e)?,
            None => s,
        };
        if e < s {
            return Err(HashlineError::BadRange {
                start: start.to_string(),
                end: end.as_ref().map(|a| a.to_string()).unwrap_or_default(),
            });
        }
        let label = match end {
            Some(e) => format!("{start}..{e}"),
            None => start.to_string(),
        };
        Ok((s, e + 1, label))
    };

    let mut ops = Vec::with_capacity(edits.len());
    for ed in edits {
        let op = match ed {
            HashlineEdit::Replace { start, end, lines: l } => {
                let (s, e, label) = range(start, end)?;
                Op { start: s, end: e, lines: clean_lines(l), label }
            }
            HashlineEdit::Delete { start, end } => {
                let (s, e, label) = range(start, end)?;
                Op { start: s, end: e, lines: vec![], label }
            }
            HashlineEdit::InsertAfter { anchor, lines: l } => {
                let i = check(&lines, anchor)?;
                Op { start: i + 1, end: i + 1, lines: clean_lines(l), label: format!("after {anchor}") }
            }
            HashlineEdit::InsertBefore { anchor, lines: l } => {
                let i = check(&lines, anchor)?;
                Op { start: i, end: i, lines: clean_lines(l), label: format!("before {anchor}") }
            }
        };
        ops.push(op);
    }

    // Sort by position; detect overlap. Pure inserts at the same point keep input order.
    let mut idx: Vec<usize> = (0..ops.len()).collect();
    idx.sort_by_key(|&i| (ops[i].start, ops[i].end, i));
    for w in idx.windows(2) {
        let (a, b) = (&ops[w[0]], &ops[w[1]]);
        let a_is_insert = a.start == a.end;
        let b_is_insert = b.start == b.end;
        let overlap = if a_is_insert || b_is_insert {
            // an insert strictly inside a replaced range conflicts
            (b_is_insert && b.start > a.start && b.start < a.end)
                || (a_is_insert && a.start > b.start && a.start < b.end)
        } else {
            b.start < a.end
        };
        if overlap {
            return Err(HashlineError::Overlap(a.label.clone(), b.label.clone()));
        }
    }

    let mut out: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    for &i in idx.iter().rev() {
        let op = &ops[i];
        out.splice(op.start..op.end, op.lines.iter().cloned());
    }

    let nl = if crlf { "\r\n" } else { "\n" };
    let mut s = out.join(nl);
    if (trailing_nl || content.is_empty()) && !out.is_empty() {
        s.push_str(nl);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(content: &str, n: usize) -> String {
        let l = split_lines(content);
        format!("{}:{}", n, line_hash(l[n - 1]))
    }

    fn edits(json: &str) -> Vec<HashlineEdit> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn hash_ignores_trailing_ws_but_not_indent() {
        assert_eq!(line_hash("let x = 1;"), line_hash("let x = 1;  \r"));
        assert_ne!(line_hash("    return x"), line_hash("        return x"));
        assert_eq!(line_hash("x").len(), 2);
    }

    #[test]
    fn render_format() {
        let r = render("a\nb\nc\n", 2, Some(1));
        assert_eq!(r, format!("2:{}|b", line_hash("b")));
        assert_eq!(render("a\nb\n", 1, None).lines().count(), 2);
    }

    #[test]
    fn replace_range() {
        let c = "one\ntwo\nthree\nfour\n";
        let e = edits(&format!(
            r#"[{{"op":"replace","start":"{}","end":"{}","lines":["TWO","THREE","3.5"]}}]"#,
            a(c, 2),
            a(c, 3)
        ));
        assert_eq!(apply(c, &e).unwrap(), "one\nTWO\nTHREE\n3.5\nfour\n");
    }

    #[test]
    fn insert_and_delete() {
        let c = "one\ntwo\nthree\n";
        let e = edits(&format!(
            r#"[{{"op":"insert_after","anchor":"{}","lines":"x\ny"}},{{"op":"insert_before","anchor":"{}","lines":["zero"]}},{{"op":"delete","start":"{}"}}]"#,
            a(c, 3),
            a(c, 1),
            a(c, 2)
        ));
        assert_eq!(apply(c, &e).unwrap(), "zero\none\nthree\nx\ny\n");
    }

    #[test]
    fn mismatch_rejected_with_context() {
        let c = "one\ntwo\nthree\n";
        let e = edits(r#"[{"op":"delete","start":"2:00"}]"#);
        let e = if line_hash("two") == "00" { edits(r#"[{"op":"delete","start":"2:01"}]"#) } else { e };
        let err = apply(c, &e).unwrap_err();
        match &err {
            HashlineError::Mismatch { context, .. } => assert!(context.contains("|two")),
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().contains("Retry"));
    }

    #[test]
    fn out_of_range() {
        let e = edits(r#"[{"op":"delete","start":"9:aa"}]"#);
        assert!(matches!(apply("a\n", &e), Err(HashlineError::OutOfRange { .. })));
    }

    #[test]
    fn crlf_and_no_trailing_newline() {
        let c = "a\r\nb\r\nc";
        let e = edits(&format!(r#"[{{"op":"replace","start":"{}","lines":["B"]}}]"#, a(c, 2)));
        assert_eq!(apply(c, &e).unwrap(), "a\r\nB\r\nc");
    }

    #[test]
    fn strips_echoed_prefix() {
        let c = "fn a() {\n    1\n}\n";
        let e = edits(&format!(r#"[{{"op":"replace","start":"{}","lines":["2:ff|    2"]}}]"#, a(c, 2)));
        assert_eq!(apply(c, &e).unwrap(), "fn a() {\n    2\n}\n");
    }

    #[test]
    fn overlap_rejected() {
        let c = "a\nb\nc\nd\n";
        let e = edits(&format!(
            r#"[{{"op":"replace","start":"{}","end":"{}","lines":[]}},{{"op":"delete","start":"{}"}}]"#,
            a(c, 1),
            a(c, 3),
            a(c, 2)
        ));
        assert!(matches!(apply(c, &e), Err(HashlineError::Overlap(..))));
    }

    #[test]
    fn anchor_parsing() {
        let an: Anchor = "12:A3|  text".parse().unwrap();
        assert_eq!(an, Anchor { line: 12, hash: "a3".into() });
        assert!("nope".parse::<Anchor>().is_err());
        assert!("0:aa".parse::<Anchor>().is_err());
    }
}
