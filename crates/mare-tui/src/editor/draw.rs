//! Drawing: the rounded input box with prompt, placeholder, scrolling and token highlighting.

use super::*;

impl Editor {
    pub fn render(&self, width: usize, theme: &Theme, opts: &EditorRenderOpts) -> EditorRender {
        let width = width.max(8);
        let border = theme.fg(opts.border_color.as_deref().unwrap_or("border"));
        let accent = theme.fg(opts.prompt_style.as_deref().unwrap_or("accent"));
        // the box follows `mare.o.border` like every other panel (rounded by default)
        let set = crate::frame::BorderSet::named(&theme.border);
        let (left, right) = (format!("{} ", set.v), format!(" {}", set.v));
        let prompt_w = str_width(&opts.prompt);
        let cw = self.content_width(width, prompt_w);
        self.last_width.set(cw);

        let rows = self.visual_rows(cw);
        let (cv, cx) = self.cursor_visual(&rows);
        let total = rows.len();
        let max = if opts.max_height == 0 { total } else { opts.max_height.min(total) };
        let mut scroll = self.scroll.get();
        if cv < scroll {
            scroll = cv;
        }
        if cv >= scroll + max {
            scroll = cv + 1 - max;
        }
        scroll = scroll.min(total - max);
        self.scroll.set(scroll);

        let mut lines = Vec::with_capacity(max + 2);
        let mut top = Line::default();
        top.push_str(set.tl, border);
        top.push_str(&set.h.repeat(width - 2), border);
        top.push_str(set.tr, border);
        lines.push(top);

        let placeholder_style = theme.fg(opts.placeholder_style.as_deref().unwrap_or("dim"));
        let token_style = theme.fg("muted");
        let sel_style = theme.style("MareSelection");
        let selection = self.selection();
        let indent = " ".repeat(prompt_w);
        for (vi, (r, seg)) in rows.iter().enumerate().skip(scroll).take(max) {
            let mut l = Line::default();
            l.push_str(&left, border);
            if vi == 0 {
                l.push_str(&opts.prompt, accent);
            } else {
                l.push_str(&indent, Style::default());
            }
            let content: Line = if self.buffer_empty() {
                Line::styled(truncate_str(&opts.placeholder, cw, "…"), placeholder_style)
            } else {
                self.styled_segment(*r, seg.clone(), token_style, sel_style, selection)
            };
            let used = content.width();
            l.spans.extend(content.spans);
            if used < cw {
                l.push_str(&" ".repeat(cw - used), Style::default());
            }
            l.push_str(&right, border);
            lines.push(l);
        }

        let mut bottom = Line::default();
        bottom.push_str(set.bl, border);
        bottom.push_str(&set.h.repeat(width - 2), border);
        bottom.push_str(set.br, border);
        lines.push(bottom);

        let crow = 1 + (cv - scroll);
        let ccol = 2 + prompt_w + cx.min(cw);
        EditorRender { lines, cursor: (crow as u16, ccol as u16) }
    }

    fn styled_segment(
        &self,
        row: usize,
        seg: Range<usize>,
        token_style: Style,
        sel_style: Style,
        selection: Option<((usize, usize), (usize, usize))>,
    ) -> Line {
        let line = &self.lines[row];
        let sel_range = selection.and_then(|((sr, sc), (er, ec))| {
            if row < sr || row > er {
                return None;
            }
            let start = if row == sr { sc } else { 0 };
            let end = if row == er { ec } else { line.len() };
            let s = start.max(seg.start);
            let e = end.min(seg.end);
            (s < e).then_some(s..e)
        });
        let tokens: Vec<Range<usize>> = self
            .token_ranges(row)
            .into_iter()
            .filter(|t| t.end > seg.start && t.start < seg.end)
            .map(|t| t.start.max(seg.start)..t.end.min(seg.end))
            .collect();
        let mut points = Vec::with_capacity(2 + tokens.len() * 2 + 2);
        points.push(seg.start);
        points.push(seg.end);
        for t in &tokens {
            points.push(t.start);
            points.push(t.end);
        }
        if let Some(s) = &sel_range {
            points.push(s.start);
            points.push(s.end);
        }
        points.sort_unstable();
        points.dedup();
        let mut out = Line::default();
        for w in points.windows(2) {
            let (a, b) = (w[0], w[1]);
            let mut st = Style::default();
            if tokens.iter().any(|t| t.start <= a && b <= t.end) {
                st = st.patch(token_style);
            }
            if sel_range.as_ref().is_some_and(|s| s.start <= a && b <= s.end) {
                st = st.patch(sel_style);
            }
            out.push_str(&line[a..b], st);
        }
        out
    }
}
