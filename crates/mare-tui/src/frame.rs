//! Interface shell primitives (SPEC §6.3.1, after lazygit / Yazi): border charsets, boxes with a
//! title embedded in the top border and a footer in the bottom one, a thin scrollbar on the right
//! border, and list virtual scrolling. The *look* (styles, which border is focused, what the
//! title says) is decided by Lua components; this module only knows how to draw.

use super::style::*;

/// Border characters: tl, tr, bl, br, horizontal, vertical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorderSet {
    pub tl: &'static str,
    pub tr: &'static str,
    pub bl: &'static str,
    pub br: &'static str,
    pub h: &'static str,
    pub v: &'static str,
}

impl BorderSet {
    pub fn named(name: &str) -> Self {
        match name {
            "single" | "plain" => Self { tl: "┌", tr: "┐", bl: "└", br: "┘", h: "─", v: "│" },
            "double" => Self { tl: "╔", tr: "╗", bl: "╚", br: "╝", h: "═", v: "║" },
            "thick" => Self { tl: "┏", tr: "┓", bl: "┗", br: "┛", h: "━", v: "┃" },
            "hidden" | "none" => Self { tl: " ", tr: " ", bl: " ", br: " ", h: " ", v: " " },
            _ => Self { tl: "╭", tr: "╮", bl: "╰", br: "╯", h: "─", v: "│" },
        }
    }
}

/// Scrollbar position for a box: `top` = first visible row, `visible` rows of `total`.
#[derive(Clone, Copy, Debug)]
pub struct Scroll {
    pub top: usize,
    pub visible: usize,
    pub total: usize,
}

/// Options for [`boxed`].
pub struct BoxOpts {
    pub border: BorderSet,
    pub border_style: Style,
    /// spans embedded in the top border after `─ ` (already styled)
    pub title: Vec<Span>,
    /// text embedded at the right of the bottom border (`3 of 42`)
    pub footer: Option<String>,
    pub footer_style: Style,
    pub scroll: Option<Scroll>,
    pub scrollbar_style: Style,
}

impl BoxOpts {
    pub fn new(border: BorderSet, border_style: Style) -> Self {
        Self {
            border,
            border_style,
            title: vec![],
            footer: None,
            footer_style: border_style,
            scroll: None,
            scrollbar_style: border_style,
        }
    }
}

/// Which rows of a `visible`-row track hold the scrollbar thumb.
pub fn thumb(s: Scroll) -> std::ops::Range<usize> {
    if s.total <= s.visible || s.visible == 0 {
        return 0..0;
    }
    let len = ((s.visible * s.visible) / s.total).clamp(1, s.visible);
    let max_top = s.total - s.visible;
    let pos = ((s.visible - len) * s.top.min(max_top)).div_ceil(max_top.max(1));
    pos..pos + len
}

/// Draw `content` (already ≤ inner width) inside a box `width` columns wide.
pub fn boxed(content: &[Line], width: usize, o: &BoxOpts) -> Vec<Line> {
    let width = width.max(6);
    let inner = width - 4;
    let b = o.border;
    let bs = o.border_style;
    let mut out = Vec::with_capacity(content.len() + 2);
    // top: ╭─ Title ─────╮
    let mut top = Line::new(vec![Span::styled(format!("{}{}", b.tl, b.h), bs)]);
    let mut used = 2;
    if !o.title.is_empty() {
        let t = truncate_line(&Line::new(o.title.clone()), width.saturating_sub(6));
        top.push(Span::raw(" "));
        used += 1 + t.width();
        top.spans.extend(t.spans);
        top.push(Span::raw(" "));
        used += 1;
    }
    top.push(Span::styled(format!("{}{}", b.h.repeat(width.saturating_sub(used + 1)), b.tr), bs));
    out.push(top);
    let bar = o.scroll.map(thumb).unwrap_or(0..0);
    for (i, l) in content.iter().enumerate() {
        let l = truncate_line(l, inner);
        let pad = inner.saturating_sub(l.width());
        let mut row = Line::new(vec![Span::styled(format!("{} ", b.v), bs)]);
        let fill = l.fill_bg;
        row.spans.extend(l.spans);
        match fill {
            Some(bg) => row.push(Span::styled(" ".repeat(pad + 1), Style::new().bg(bg))),
            None => row.push(Span::raw(" ".repeat(pad + 1))),
        }
        if bar.contains(&i) {
            row.push(Span::styled("┃", o.scrollbar_style));
        } else {
            row.push(Span::styled(b.v, bs));
        }
        out.push(row);
    }
    // bottom: ╰──────── 3 of 42 ─╯
    let mut bottom = Line::new(vec![Span::styled(b.bl, bs)]);
    match &o.footer {
        Some(f) if str_width(f) + 6 < width => {
            let fw = str_width(f);
            bottom.push(Span::styled(b.h.repeat(width - fw - 5), bs));
            bottom.push(Span::styled(format!(" {f} "), o.footer_style));
            bottom.push(Span::styled(format!("{}{}", b.h, b.br), bs));
        }
        _ => bottom.push(Span::styled(format!("{}{}", b.h.repeat(width - 2), b.br), bs)),
    }
    out.push(bottom);
    out
}

/// First visible row of a list window of `height` rows keeping `selected` in view.
pub fn window_start(selected: usize, total: usize, height: usize, prev: usize) -> usize {
    if total <= height {
        return 0;
    }
    let mut start = prev.min(total - height);
    if selected < start {
        start = selected;
    } else if selected >= start + height {
        start = selected + 1 - height;
    }
    start
}

/// Render list rows (virtual scrolling: only the visible window is materialized). The selected
/// row gets a full-width background when focused, bold otherwise (lazygit). Returns the rows and
/// the scroll position for the box scrollbar.
pub fn list_rows(
    items: &[Line],
    selected: Option<usize>,
    focused: bool,
    height: usize,
    width: usize,
    theme: &Theme,
) -> (Vec<Line>, Scroll) {
    let height = height.max(1);
    let sel = selected.unwrap_or(0);
    let start = window_start(sel, items.len(), height, 0);
    let mut rows = Vec::with_capacity(height.min(items.len()));
    for (i, it) in items.iter().enumerate().skip(start).take(height) {
        let mut l = truncate_line(it, width);
        if selected == Some(i) {
            if focused {
                let st = theme.style("MareSelection");
                for s in &mut l.spans {
                    if s.style.bg.is_none() {
                        s.style.bg = st.bg;
                    }
                    if st.bold {
                        s.style.bold = true;
                    }
                    // NO_COLOR: the selection is reverse video instead of a background
                    if st.reverse {
                        s.style.reverse = true;
                    }
                }
                l.fill_bg = st.bg;
            } else {
                for s in &mut l.spans {
                    s.style.bold = true;
                }
            }
        }
        rows.push(l);
    }
    (rows, Scroll { top: start, visible: height, total: items.len() })
}

/// Side-by-side (or stacked, below `stack_below` columns) composition of two boxes.
pub fn split(left: Vec<Line>, right: Vec<Line>, gap: usize) -> Vec<Line> {
    let lw = left.iter().map(Line::width).max().unwrap_or(0);
    let n = left.len().max(right.len());
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let mut l = left.get(i).cloned().unwrap_or_else(Line::empty);
        let pad = lw.saturating_sub(l.width()) + gap;
        l.push(Span::raw(" ".repeat(pad)));
        if let Some(r) = right.get(i) {
            l.spans.extend(r.spans.iter().cloned());
        }
        out.push(l);
    }
    out
}

/// Highlight the characters of `text` matched by `pattern` (fuzzy, smart case) with `hl`.
pub fn highlight_matches(text: &str, pattern: &str, base: Style, hl: Style) -> Vec<Span> {
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
    use nucleo_matcher::{Config, Matcher, Utf32Str};
    if pattern.trim().is_empty() {
        return vec![Span::styled(text, base)];
    }
    // one matcher per thread, reused: `Matcher::new` allocates its scoring matrices, and a
    // popup highlights every visible row on every frame
    thread_local! {
        static MATCHER: std::cell::RefCell<Matcher> = std::cell::RefCell::new(Matcher::new(Config::DEFAULT));
    }
    let pat = Pattern::parse(pattern, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut idx: Vec<u32> = Vec::new();
    let found = MATCHER.with(|m| pat.indices(Utf32Str::new(text, &mut buf), &mut m.borrow_mut(), &mut idx).is_some());
    if !found {
        return vec![Span::styled(text, base)];
    }
    idx.sort_unstable();
    idx.dedup();
    let mut out: Vec<Span> = vec![];
    let mut cur = String::new();
    let mut cur_hl = false;
    for (i, ch) in text.chars().enumerate() {
        let h = idx.binary_search(&(i as u32)).is_ok();
        if h != cur_hl && !cur.is_empty() {
            out.push(Span::styled(std::mem::take(&mut cur), if cur_hl { hl } else { base }));
        }
        cur_hl = h;
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(Span::styled(cur, if cur_hl { hl } else { base }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn box_title_footer_scrollbar() {
        let theme = Theme::default();
        let items: Vec<Line> = (0..42).map(|i| Line::raw(format!("item {i}"))).collect();
        let (rows, scroll) = list_rows(&items, Some(2), true, 5, 20, &theme);
        let mut o = BoxOpts::new(BorderSet::named("rounded"), theme.style("MareBorderActive"));
        o.title = vec![Span::raw("Agents")];
        o.footer = Some("3 of 42".into());
        o.scroll = Some(scroll);
        let b = boxed(&rows, 24, &o);
        assert_eq!(b.len(), 7);
        assert!(text(&b[0]).starts_with("╭─ Agents ─"), "{}", text(&b[0]));
        assert!(text(&b[6]).ends_with(" 3 of 42 ─╯"), "{}", text(&b[6]));
        assert!(b.iter().all(|l| l.width() == 24), "{:?}", b.iter().map(Line::width).collect::<Vec<_>>());
        // selected row has the selection background; the scrollbar thumb sits on the right border
        assert!(rows[2].fill_bg.is_some());
        assert!(b[1..6].iter().any(|l| text(l).ends_with('┃')));
    }

    #[test]
    fn window_follows_selection() {
        assert_eq!(window_start(0, 3, 5, 0), 0);
        assert_eq!(window_start(9, 42, 5, 0), 5);
        assert_eq!(window_start(6, 42, 5, 5), 5);
        assert_eq!(window_start(4, 42, 5, 5), 4);
    }

    #[test]
    fn block_list_node_and_split_stacking() {
        use mare_shared::ui::Node;
        let theme = Theme::default();
        let list = Node::List {
            items: (0..30).map(|i| Line::raw(format!("row {i}"))).collect(),
            selected: Some(20),
            focused: false,
            height: 4,
        };
        let block = Node::Block {
            title: vec![Span::raw("Agents")],
            footer: Some("21 of 30".into()),
            border_style: "MareBorder".into(),
            border: Some("single".into()),
            child: Box::new(list),
        };
        let out = crate::render::render_node(&block, 30, &theme, 0);
        assert_eq!(out.len(), 6, "4 visible rows + borders");
        assert!(text(&out[0]).starts_with("┌─ Agents"));
        assert!(out[1..5].iter().any(|l| text(l).contains("row 20")), "selection kept in view");
        // unfocused selection: bold, no background
        let sel = out.iter().find(|l| text(l).contains("row 20")).unwrap();
        assert!(sel.spans.iter().any(|s| s.style.bold) && sel.fill_bg.is_none());
        let split = Node::Split {
            left: Box::new(Node::Line(Line::raw("L"))),
            right: Box::new(Node::Line(Line::raw("R"))),
            ratio: 0.4,
            stack_below: 84,
        };
        assert_eq!(crate::render::render_node(&split, 60, &theme, 0).len(), 2, "narrow: stacked");
        let wide = crate::render::render_node(&split, 100, &theme, 0);
        assert_eq!(wide.len(), 1);
        assert!(text(&wide[0]).starts_with('L') && text(&wide[0]).ends_with('R'));
    }

    #[test]
    fn border_sets_and_matches() {
        assert_eq!(BorderSet::named("double").tl, "╔");
        assert_eq!(BorderSet::named("whatever").tl, "╭");
        let s = highlight_matches("session.lua", "sl", Style::new(), Style::new().bold());
        assert!(s.iter().any(|x| x.style.bold));
        assert_eq!(s.iter().map(|x| x.text.as_str()).collect::<String>(), "session.lua");
    }
}
