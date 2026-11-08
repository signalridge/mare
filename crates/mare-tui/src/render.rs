//! Node → lines layout. Called every frame for cached nodes; cheap.

use super::style::*;
use super::{diff, frame, highlight, markdown};
use mare_shared::ui::Node;

pub const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render_node(node: &Node, width: usize, theme: &Theme, frame: usize) -> Vec<Line> {
    let width = width.max(4);
    match node {
        Node::Empty => vec![],
        Node::Line(l) => vec![truncate_line(l, width)],
        Node::Paragraph { line, indent } => {
            let mut out = vec![];
            // honor embedded newlines
            for part in split_line(line) {
                out.extend(wrap_line_indent(&part, width, indent));
            }
            out
        }
        Node::Lines(items) => items.iter().flat_map(|n| render_node(n, width, theme, frame)).collect(),
        Node::Markdown(text) => markdown::render_markdown(text, width, theme),
        Node::Code { code, lang } => {
            highlight::highlight(code, lang, theme).into_iter().flat_map(|l| wrap_line(&l, width)).collect()
        }
        Node::Diff { old, new, path } => diff::render_diff(old, new, path.as_deref(), width, theme),
        Node::Unified(u) => diff::render_unified(u, width, theme),
        Node::Indent { first, rest, child } => {
            let fw: usize = first.iter().map(Span::width).sum();
            let rw: usize = rest.iter().map(Span::width).sum();
            let inner = render_node(child, width.saturating_sub(fw.max(rw)).max(4), theme, frame);
            inner
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let fill = l.fill_bg;
                    let mut nl = l.prefixed(if i == 0 { first.clone() } else { rest.clone() });
                    nl.fill_bg = fill;
                    nl
                })
                .collect()
        }
        Node::Gap(n) => vec![Line::empty(); *n],
        Node::Image { path, bytes, max_rows, max_cols } => {
            let src = match (path, bytes) {
                (_, Some(b)) => super::image::Source::Bytes(b.clone()),
                (Some(p), None) => super::image::Source::Path(p.clone()),
                (None, None) => return vec![],
            };
            super::image::render(&src, *max_rows, (*max_cols).min(width), width, theme)
        }
        Node::Spinner(label) => {
            let g = SPINNER[frame % SPINNER.len()];
            let mut l = Line::new(vec![Span::styled(format!("{g} "), theme.fg("accent"))]);
            l.spans.extend(label.spans.iter().cloned());
            vec![truncate_line(&l, width)]
        }
        Node::Block { title, footer, border_style, border, child } => {
            let set = frame::BorderSet::named(border.as_deref().unwrap_or(&theme.border));
            let mut o = frame::BoxOpts::new(set, theme.style(border_style));
            o.title = title.clone();
            o.footer = footer.clone();
            o.scrollbar_style = theme.style("MareScrollbar");
            let inner = width.saturating_sub(4).max(1);
            let rows = match child.as_ref() {
                Node::List { items, selected, focused, height } => {
                    let (rows, scroll) = frame::list_rows(items, *selected, *focused, *height, inner, theme);
                    o.scroll = Some(scroll);
                    rows
                }
                c => render_node(c, inner, theme, frame),
            };
            frame::boxed(&rows, width, &o)
        }
        Node::List { items, selected, focused, height } => {
            frame::list_rows(items, *selected, *focused, *height, width, theme).0
        }
        Node::Split { left, right, ratio, stack_below } => {
            if width < *stack_below {
                let mut out = render_node(left, width, theme, frame);
                out.extend(render_node(right, width, theme, frame));
                return out;
            }
            let lw = ((width as f32) * ratio.clamp(0.1, 0.9)) as usize;
            let rw = width.saturating_sub(lw + 1).max(4);
            frame::split(render_node(left, lw, theme, frame), render_node(right, rw, theme, frame), 1)
        }
        Node::Clip { max, tail, child } => {
            let lines = render_node(child, width, theme, frame);
            if lines.len() <= *max {
                return lines;
            }
            let hidden = lines.len() - max;
            let hint = Line::styled(format!("… {hidden} more lines (ctrl+o to expand)"), theme.fg("dim"));
            if *tail {
                let mut out = vec![hint];
                out.extend(lines[hidden..].iter().cloned());
                out
            } else {
                let mut out: Vec<Line> = lines[..*max].to_vec();
                out.push(hint);
                out
            }
        }
    }
}

/// Split a styled line at '\n' characters into several lines.
pub fn split_line(line: &Line) -> Vec<Line> {
    if !line.spans.iter().any(|s| s.text.contains('\n')) {
        return vec![line.clone()];
    }
    let mut out = vec![Line { spans: vec![], fill_bg: line.fill_bg, raw: None }];
    for s in &line.spans {
        for (i, part) in s.text.split('\n').enumerate() {
            if i > 0 {
                out.push(Line { spans: vec![], fill_bg: line.fill_bg, raw: None });
            }
            out.last_mut().unwrap().push(Span::styled(part, s.style));
        }
    }
    out
}
