//! Drawing: the rounded input box with prompt, placeholder, scrolling and token highlighting.

use super::*;

impl Editor {
    pub fn render(&self, width: usize, theme: &Theme, opts: &EditorRenderOpts) -> EditorRender {
        let width = width.max(8);
        let border = theme.fg(opts.border_color.as_deref().unwrap_or("border"));
        let accent = theme.fg("accent");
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

        let placeholder_style = theme.fg("dim");
        let token_style = theme.fg("muted");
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
                self.styled_segment(*r, seg.clone(), token_style)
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

    fn styled_segment(&self, row: usize, seg: Range<usize>, token_style: Style) -> Line {
        let line = &self.lines[row];
        let mut out = Line::default();
        let mut pos = seg.start;
        for t in self.token_ranges(row) {
            if t.end <= seg.start || t.start >= seg.end {
                continue;
            }
            let ts = t.start.max(seg.start);
            let te = t.end.min(seg.end);
            if ts > pos {
                out.push_str(&line[pos..ts], Style::default());
            }
            out.push_str(&line[ts..te], token_style);
            pos = te;
        }
        if pos < seg.end {
            out.push_str(&line[pos..seg.end], Style::default());
        }
        out
    }
}
