//! Per-block disclosure: which blocks the user opened or closed on their own in fullscreen, and
//! the activation event that lets a plugin decide what a click on a block does.

use super::fullscreen::ScrollPos;
use crate::app::*;

impl App {
    /// The Ctrl+O view for every block; each block's own choice is dropped with it.
    pub(in crate::app) fn set_expand_all(&mut self, value: bool) {
        let mut changed = self.expand_all != value;
        for b in &mut self.blocks {
            changed |= b.disclosure.take().is_some();
        }
        if !changed {
            return;
        }
        self.expand_all = value;
        self.transcript.invalidate_cache();
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.invalidate_cache();
        }
        self.refresh_held_commits();
        self.reflow.force_invalidated(app_now());
    }

    /// `ui.set_expanded`: open or close one block, or (`None`) let it follow the view again.
    /// Fullscreen only: inline, a finished block is already in the terminal's scrollback.
    pub(super) fn set_block_disclosure(&mut self, id: u64, value: Option<bool>) {
        let Some(fs) = self.fullscreen.as_mut() else { return };
        let Some(index) = self.blocks.iter().rposition(|b| b.id == id) else { return };
        let block = &mut self.blocks[index];
        let view = Expand::View(self.expand_all);
        let before = block.effective_expanded(view, self.show_reasoning);
        block.disclosure = value;
        let hold = fs.take_hold(id);
        if block.effective_expanded(view, self.show_reasoning) == before {
            return;
        }
        fs.invalidate_cache();
        if let Some(screen_row) = hold {
            fs.hold_block(index, screen_row);
        }
        if fs.is_scrolled_up() && fs.is_below_viewport(index) {
            fs.unseen_output = true;
        }
    }

    /// The transcript block drawn at a screen row: its id and the 0-based row within it.
    pub(super) fn block_at(&self, screen_row: u16) -> Option<(u64, usize)> {
        let (index, row) = self.fullscreen.as_ref()?.block_at(screen_row as usize)?;
        Some((self.blocks.get(index)?.id, row))
    }

    /// Tell plugins a block was activated. If one answers with `ui.set_expanded`, the block's
    /// first row stays where it is on screen.
    pub(super) fn activate_block(&mut self, id: u64, row: usize, source: &str) {
        let Some(index) = self.blocks.iter().rposition(|b| b.id == id) else { return };
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.arm_hold(id, index);
        }
        let b = &self.blocks[index];
        self.emit(
            "ui/block-activate",
            serde_json::json!({
                "block_id": id,
                "kind": b.kind,
                "row": row,
                "source": source,
                "expandable": b.expandable(),
                "expanded": b.effective_expanded(Expand::View(self.expand_all), self.show_reasoning),
            }),
        );
    }

    /// Index of the currently focused expandable block, clearing stale focus if it vanished or
    /// stopped being expandable.
    pub(in crate::app) fn focused_block_index(&mut self) -> Option<usize> {
        let id = self.fullscreen.as_ref()?.focused_block?;
        let idx = self.blocks.iter().rposition(|b| b.id == id && b.expandable());
        if idx.is_none()
            && let Some(fs) = self.fullscreen.as_mut()
        {
            fs.focused_block = None;
            fs.pending_reveal = false;
        }
        idx
    }

    /// Immutable lookup of the focused expandable block index (for rendering/status hints).
    pub(super) fn peek_focused_block_index(&self) -> Option<usize> {
        let id = self.fullscreen.as_ref()?.focused_block?;
        self.blocks.iter().rposition(|b| b.id == id && b.expandable())
    }

    pub(super) fn screen_reader(&self) -> bool {
        self.a11y.screen_reader == Some(true)
            || self.ui.caps.read().unwrap().get("screen_reader").and_then(|v| v.as_bool()) == Some(true)
    }

    /// Enter block focus on the last visible expandable block, or else the newest expandable one.
    /// Declines (`false`) outside fullscreen; notifies if there are no expandable blocks.
    pub(in crate::app) fn focus_blocks(&mut self) -> bool {
        let Some(fs) = self.fullscreen.as_ref() else { return false };
        let vis_start = fs.last_top;
        let vis_end = fs.last_top.saturating_add(fs.last_viewport_h);
        let picked = fs
            .last_ranges
            .iter()
            .rev()
            .find(|&&(idx, start, len)| {
                len > 0
                    && start < vis_end
                    && start + len > vis_start
                    && self.blocks.get(idx).is_some_and(Block::expandable)
            })
            .map(|&(idx, _, _)| idx)
            .or_else(|| self.blocks.iter().rposition(Block::expandable));
        let Some(idx) = picked else {
            let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
            let msg = tx.tr("No expandable blocks").into_owned();
            self.push_notice_with_id((msg, "info".into(), app_now()), Some("blocks-focus".into()));
            return true;
        };
        if self.select.active() {
            self.leave_select_mode();
        }
        if self.completion.is_open() {
            self.completion.invalidate();
        }
        self.blur_tasks_dock();
        let id = self.blocks[idx].id;
        let fs = self.fullscreen.as_mut().expect("fullscreen checked");
        fs.clear_hold();
        fs.focused_block = Some(id);
        fs.pending_reveal = true;
        true
    }

    /// Move focus to the previous (`dir < 0`) or next (`dir > 0`) expandable block, staying put at
    /// either end.
    pub(in crate::app) fn step_block_focus(&mut self, dir: isize) -> bool {
        let Some(cur) = self.focused_block_index() else { return false };
        let next = if dir < 0 {
            self.blocks[..cur].iter().rposition(Block::expandable)
        } else {
            self.blocks[cur + 1..].iter().position(Block::expandable).map(|off| cur + 1 + off)
        };
        if let Some(next_idx) = next {
            let id = self.blocks[next_idx].id;
            let fs = self.fullscreen.as_mut().expect("fullscreen checked");
            fs.clear_hold();
            fs.focused_block = Some(id);
            fs.pending_reveal = true;
        }
        true
    }

    /// Activate the focused block as a keyboard action (`source = "key"`, `row = 0`).
    pub(in crate::app) fn toggle_focused_block(&mut self) -> bool {
        let Some(idx) = self.focused_block_index() else { return false };
        let id = self.blocks[idx].id;
        self.activate_block(id, 0, "key");
        true
    }

    /// Leave block focus and clear any pending `blocks` sequence prefix.
    pub(in crate::app) fn leave_block_focus(&mut self) {
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.focused_block = None;
            fs.pending_reveal = false;
        }
        if matches!(self.pending_prefix, Some((_, KeyFocus::Blocks))) {
            self.pending_prefix = None;
        }
    }

    /// Highlight the focused block's header row in `MareSelection` with a non-color marker badge,
    /// and place the hardware cursor on it when no modal is open so screen readers announce it.
    pub(super) fn paint_focused_block(
        &self,
        screen: &mut [Line],
        cursor: &mut Option<(usize, usize)>,
        theme: &Theme,
        content_w: usize,
        top: usize,
        viewport_h: usize,
    ) {
        let Some(fs) = self.fullscreen.as_ref() else { return };
        let Some(idx) = self.peek_focused_block_index() else { return };
        let Some(&(_, start, len)) = fs.last_ranges.iter().find(|r| r.0 == idx) else { return };
        if len == 0 || start < top || start >= top + viewport_h {
            return;
        }
        let screen_row = start - top;
        if screen_row >= screen.len() {
            return;
        }
        let block = &self.blocks[idx];
        let arrow = if theme.icons == "ascii" { "<" } else { "◂" };
        let badge = if self.screen_reader() {
            let (mut pos, mut total) = (0usize, 0usize);
            for (i, b) in self.blocks.iter().enumerate() {
                if b.expandable() {
                    total += 1;
                    if i == idx {
                        pos = total;
                    }
                }
            }
            let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
            let expanded = block.effective_expanded(Expand::View(self.expand_all), self.show_reasoning);
            let state = if expanded { tx.tr("expanded") } else { tx.tr("collapsed") };
            let kind = match block.kind.as_str() {
                "tool" => tx.tr("tool"),
                "reasoning" => tx.tr("reasoning"),
                "info" => tx.tr("info"),
                "assistant" => tx.tr("assistant"),
                "custom" => tx.tr("custom"),
                "entry" => tx.tr("entry"),
                other => std::borrow::Cow::Borrowed(other),
            };
            let full = format!(
                " {arrow} {}",
                tx.trf(
                    "{kind}, {state} ({pos} of {total})",
                    &[("kind", &kind), ("state", &state), ("pos", &pos.to_string()), ("total", &total.to_string()),],
                )
            );
            let short = format!(" {arrow} {state}");
            let tiny = format!(" {arrow}");
            [full, short, tiny]
                .into_iter()
                .find(|s| mare_shared::style::str_width(s) <= content_w)
                .unwrap_or_else(|| arrow.to_string())
        } else if content_w >= 2 {
            format!(" {arrow}")
        } else {
            arrow.to_string()
        };
        paint_block_focus_row(&mut screen[screen_row], content_w, theme.style("MareSelection"), &badge);
        if self.modal.is_none() {
            *cursor = Some((screen_row, 0));
        }
    }
}

fn apply_focus_style(mut st: Style, sel: Style) -> Style {
    if let Some(bg) = sel.bg {
        st.bg = Some(bg);
    }
    if let Some(fg) = sel.fg {
        st.fg = Some(fg);
    }
    st.bold |= sel.bold;
    st.italic |= sel.italic;
    st.underline |= sel.underline;
    st.dim |= sel.dim;
    st.reverse |= sel.reverse;
    st
}

fn paint_block_focus_row(slot: &mut Line, content_w: usize, sel: Style, badge: &str) {
    if content_w == 0 {
        return;
    }
    let badge_w = mare_shared::style::str_width(badge);
    let text_limit = content_w.saturating_sub(badge_w);
    let mut out = slice_cells(slot, 0, text_limit);
    out.raw = slot.raw.clone();
    out.fill_bg = None;
    for sp in &mut out.spans {
        sp.style = apply_focus_style(sp.style, sel);
    }
    let gap = text_limit.saturating_sub(out.width());
    if gap > 0 {
        out.push(Span::styled(" ".repeat(gap), sel));
    }
    let mut badge_style = sel;
    badge_style.bold = true;
    out.push(Span::styled(badge.to_string(), badge_style));
    *slot = out;
}

impl FullscreenState {
    /// Drop stale focus if the focused block vanished or stopped being expandable, and scroll
    /// only as far as needed when a reveal was requested.
    pub(super) fn prepare_focused_block(
        &mut self,
        blocks: &[Block],
        ranges: &[(usize, usize, usize)],
        total: usize,
        viewport_h: usize,
    ) {
        let Some(id) = self.focused_block else { return };
        let Some(fidx) = blocks.iter().rposition(|b| b.id == id && b.expandable()) else {
            self.focused_block = None;
            self.pending_reveal = false;
            return;
        };
        if !std::mem::take(&mut self.pending_reveal) || viewport_h == 0 {
            return;
        }
        let Some(&(_, start, len)) = ranges.iter().find(|r| r.0 == fidx) else { return };
        if len == 0 {
            return;
        }
        let max_top = total.saturating_sub(viewport_h);
        let cur = if matches!(self.scroll, ScrollPos::FollowBottom) { max_top } else { self.last_top.min(max_top) };
        let end = start.saturating_add(len.min(viewport_h));
        let next = if start < cur {
            start
        } else if end > cur + viewport_h {
            end.saturating_sub(viewport_h).min(max_top)
        } else {
            return;
        };
        if next >= max_top {
            self.scroll = ScrollPos::FollowBottom;
            self.unseen_output = false;
            self.last_top = max_top;
        } else {
            self.last_top = next;
            self.scroll = ranges.iter().find(|&&(_, s, l)| l > 0 && next >= s && next < s + l).map_or(
                ScrollPos::PinnedTop { row: next },
                |&(block_idx, s, block_len)| ScrollPos::Pinned { block_idx, row_in_block: next - s, block_len },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_block_focus_row_guards_wide_glyphs_no_color_and_images() {
        let mut line = Line::raw("12345你好世界");
        line.raw = Some("\r\x1b[1A\x1b_Ga=T,i=9,q=2;AAAA\x1b\\\x1b[1B".into());
        line.fill_bg = Some(Color::Rgb(10, 20, 30));
        let sel = Style::new().bold().reverse();
        paint_block_focus_row(&mut line, 10, sel, " ◂");
        assert_eq!(line.raw.as_deref(), Some("\r\x1b[1A\x1b_Ga=T,i=9,q=2;AAAA\x1b\\\x1b[1B"));
        assert!(line.fill_bg.is_none());
        assert_eq!(line.width(), 10, "width stays inside content_w");
        assert!(line.plain().ends_with(" ◂"), "marker preserved: {:?}", line.plain());
        assert!(line.spans.iter().all(|sp| sp.style.reverse && sp.style.bold));
    }
}
