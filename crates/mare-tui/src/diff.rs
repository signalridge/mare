//! Diff rendering: line-number gutter, +/- markers, add/remove rows painted with a background.

use similar::{ChangeTag, TextDiff};

use super::highlight::highlight_line_for_path;
use super::style::*;

const CONTEXT: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ctx,
    Add,
    Del,
}

struct Row<'a> {
    kind: Kind,
    num: usize,
    text: &'a str,
}

fn render_row(row: &Row, gutter: usize, path: Option<&str>, width: usize, theme: &Theme) -> Line {
    let text = expand_tabs(&sanitize(row.text.trim_end_matches(['\n', '\r'])));
    let content = match path {
        Some(p) => highlight_line_for_path(&text, p, theme),
        None => Line::styled(text, theme.fg("text")),
    };
    let (sign, sign_st, bg) = match row.kind {
        Kind::Ctx => (" ", theme.fg("dim"), None),
        Kind::Add => ("+", theme.fg("diff_add_fg"), Some(theme.get("diff_add_bg"))),
        Kind::Del => ("-", theme.fg("diff_del_fg"), Some(theme.get("diff_del_bg"))),
    };
    let mut line = Line::new(vec![
        Span::styled(format!("{:>gutter$} ", row.num), theme.fg("dim")),
        Span::styled(format!("{sign} "), sign_st),
    ]);
    for s in content.spans {
        line.push(s);
    }
    if let Some(bg) = bg {
        let mut b = Style::new();
        b.bg = Some(bg);
        line = line.base_style(b).with_fill(bg);
    } else if row.kind == Kind::Ctx {
        line = line.base_style(Style::new().dim());
    }
    if line.width() > width { truncate_line(&line, width) } else { line }
}

fn separator(gutter: usize, theme: &Theme) -> Line {
    Line::styled(format!("{:>gutter$}", "⋮"), theme.fg("dim"))
}

fn digits(n: usize) -> usize {
    n.max(1).to_string().len()
}

/// Render a diff between two texts with 3 lines of context.
pub fn render_diff(old: &str, new: &str, path: Option<&str>, width: usize, theme: &Theme) -> Vec<Line> {
    let diff = TextDiff::from_lines(old, new);
    let gutter = digits(old.lines().count().max(new.lines().count()));
    let mut out = Vec::new();
    for (gi, group) in diff.grouped_ops(CONTEXT).iter().enumerate() {
        if gi > 0 {
            out.push(separator(gutter, theme));
        }
        for op in group {
            for change in diff.iter_changes(op) {
                let (kind, num) = match change.tag() {
                    ChangeTag::Equal => (Kind::Ctx, change.new_index().unwrap_or(0) + 1),
                    ChangeTag::Insert => (Kind::Add, change.new_index().unwrap_or(0) + 1),
                    ChangeTag::Delete => (Kind::Del, change.old_index().unwrap_or(0) + 1),
                };
                let row = Row { kind, num, text: change.value() };
                out.push(render_row(&row, gutter, path, width, theme));
            }
        }
    }
    out
}

fn parse_hunk(h: &str) -> Option<(usize, usize, usize, usize)> {
    // @@ -a,b +c,d @@
    let inner = h.strip_prefix("@@ ")?;
    let end = inner.find(" @@")?;
    let mut parts = inner[..end].split(' ');
    let range = |s: &str| -> Option<(usize, usize)> {
        let s = &s[1..];
        let mut it = s.split(',');
        let a = it.next()?.parse().ok()?;
        let b = it.next().map(|x| x.parse().unwrap_or(1)).unwrap_or(1);
        Some((a, b))
    };
    let (a, b) = range(parts.next()?)?;
    let (c, d) = range(parts.next()?)?;
    Some((a, b, c, d))
}

/// Render an existing unified diff (e.g. from `git diff` or a patch).
pub fn render_unified(diff: &str, width: usize, theme: &Theme) -> Vec<Line> {
    let mut max_line = 1;
    let mut path: Option<String> = None;
    for l in diff.lines() {
        if let Some((a, b, c, d)) = parse_hunk(l) {
            max_line = max_line.max(a + b).max(c + d);
        }
    }
    let gutter = digits(max_line);
    let mut out = Vec::new();
    let (mut old_n, mut new_n) = (0usize, 0usize);
    let mut hunks = 0;
    let mut in_hunk = false;
    for l in diff.lines() {
        if let Some((a, _, c, _)) = parse_hunk(l) {
            if hunks > 0 {
                out.push(separator(gutter, theme));
            }
            hunks += 1;
            old_n = a;
            new_n = c;
            in_hunk = true;
            continue;
        }
        if l.starts_with("diff ") || l.starts_with("index ") {
            in_hunk = false;
            continue;
        }
        if !in_hunk && (l.starts_with("--- ") || l.starts_with("+++ ")) {
            if let Some(p) = l.strip_prefix("+++ ") {
                let p = p.trim_start_matches("b/").trim();
                if p != "/dev/null" {
                    path = Some(p.to_string());
                }
            }
            continue;
        }
        if !in_hunk || l.starts_with('\\') {
            continue;
        }
        let (kind, num, text) = match l.chars().next() {
            Some('+') => {
                new_n += 1;
                (Kind::Add, new_n - 1, &l[1..])
            }
            Some('-') => {
                old_n += 1;
                (Kind::Del, old_n - 1, &l[1..])
            }
            _ => {
                old_n += 1;
                new_n += 1;
                (Kind::Ctx, new_n - 1, l.get(1..).unwrap_or(""))
            }
        };
        out.push(render_row(&Row { kind, num, text }, gutter, path.as_deref(), width, theme));
    }
    out
}

/// (added, removed) line counts.
pub fn diff_stats(old: &str, new: &str) -> (usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let mut add = 0;
    let mut del = 0;
    for c in diff.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => add += 1,
            ChangeTag::Delete => del += 1,
            ChangeTag::Equal => {}
        }
    }
    (add, del)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (String, String) {
        let old: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 5\n", "line five 中文\n").replace("line 25\n", "").replace(
            "line 26\n",
            "line 26\nadded a very long line that goes beyond the width of the terminal for sure yes\n",
        );
        (old, new)
    }

    #[test]
    fn diff_basic() {
        let t = Theme::default();
        let (old, new) = sample();
        let lines = render_diff(&old, &new, Some("a.rs"), 40, &t);
        let p: Vec<String> = lines.iter().map(|l| l.plain()).collect();
        assert!(p.iter().any(|l| l.starts_with(" 5 - line 5")));
        assert!(p.iter().any(|l| l.starts_with(" 5 + line five")));
        assert!(p.iter().any(|l| l.trim() == "⋮"));
        assert!(lines.iter().all(|l| l.width() <= 40));
        assert!(lines.iter().any(|l| l.fill_bg == Some(t.get("diff_add_bg"))));
        assert_eq!(diff_stats(&old, &new), (2, 2));
    }

    #[test]
    fn unified() {
        let t = Theme::default();
        let (old, new) = sample();
        let u =
            TextDiff::from_lines(&old, &new).unified_diff().context_radius(3).header("a/x.rs", "b/x.rs").to_string();
        let a: Vec<String> = render_unified(&u, 60, &t).iter().map(|l| l.plain()).collect();
        let b: Vec<String> = render_diff(&old, &new, Some("x.rs"), 60, &t).iter().map(|l| l.plain()).collect();
        assert_eq!(a, b);
    }

    #[test]
    fn sample_render() {
        let t = Theme::default();
        let (old, new) = sample();
        println!();
        for l in render_diff(&old, &new, Some("a.rs"), 60, &t) {
            println!("{}", line_to_ansi(&l, 60, ColorMode::TrueColor));
        }
    }
}
