//! Fullscreen alternate-screen viewport with a pinned bottom composer/dock.

use super::overlay::{NoticeTarget, OverlayBounds, overlay_popup};
use super::selection::{TranscriptRows, highlight_selection};
use crate::app::*;
use mare_shared::layout::{RegionLines, StackRegion, clip_regions};

const MIN_VIEWPORT_ROWS: usize = 3;
const MAX_EXTERNAL_LINES: usize = 2000;

/// Reading position in the fullscreen transcript viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum ScrollPos {
    #[default]
    FollowBottom,
    /// Anchored to `(block_idx, row_in_block, block_len)` so streaming and width resize keep the
    /// reading spot without jumping when a block's height doesn't change.
    Pinned { block_idx: usize, row_in_block: usize, block_len: usize },
    /// Fallback absolute row offset when anchored before/between blocks (e.g. external output).
    PinnedTop { row: usize },
    /// A block was just opened or closed in place: its first row stays on this screen row. Unlike
    /// the pins above, reaching the bottom resumes following only with `follow` (the view was
    /// following before), so closing a block never makes a parked view follow.
    Held { block_idx: usize, screen_row: usize, follow: bool },
}

struct FullscreenBlockCache {
    width: usize,
    viewport_rows: usize,
    theme_gen: u64,
    /// `mare_tui::image::generation()` the blocks were rendered at (image caps, cell size)
    image_gen: u64,
    locale: Option<String>,
    theme: Theme,
    expand_all: bool,
    show_reasoning: bool,
    expand_key: Option<String>,
    /// First cached block whose render read the image viewport clamp, as `(block_idx, prefix_len,
    /// ranges_len)` before it; a viewport height change re-renders only from there.
    viewport_dep: Option<(usize, usize, usize)>,
    blocks: usize,
    prefix: std::sync::Arc<Vec<Line>>,
    ranges: std::sync::Arc<Vec<(usize, usize, usize)>>,
}

/// What the main screen, hidden behind fullscreen, holds of this session: the finished blocks
/// before `block`, and the first [`Block::partial`] rows of the blocks from there on, wrapped at
/// `width`. The default is a main screen without any of it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MainMark {
    pub(super) block: usize,
    pub(super) width: usize,
}

/// Per-app state owned while the TUI runs in fullscreen alternate-screen mode.
pub(in crate::app) struct FullscreenState {
    pub(in crate::app) scroll: ScrollPos,
    pub(in crate::app) unseen_output: bool,
    /// Screen hit-rect `(row, col_start, col_end)` of the jump-to-bottom pill, when drawn.
    pub(in crate::app) jump_pill_rect: Option<(usize, usize, usize)>,
    pub(in crate::app) last_top: usize,
    pub(in crate::app) last_viewport_h: usize,
    pub(in crate::app) last_total_rows: usize,
    pub(in crate::app) last_width: usize,
    pub(super) last_ranges: Vec<(usize, usize, usize)>,
    /// The activated block `(id, screen row of its first row)` that the next disclosure change
    /// of it keeps in place.
    hold: Option<(u64, usize)>,
    /// Currently focused expandable block id (`blocks` context), fullscreen only.
    pub(super) focused_block: Option<u64>,
    /// Reveal [`Self::focused_block`]'s header row on the next frame once ranges are known.
    pub(super) pending_reveal: bool,
    /// the transcript rows of the last frame (cached prefix, live suffix) a drag selects over
    pub(in crate::app) last_rows: Option<TranscriptRows>,
    cache: Option<FullscreenBlockCache>,
    pub(in crate::app) external_lines: Vec<(usize, Line)>,
    /// Previously emitted ANSI rows for per-row diffing.
    pub(in crate::app) frame: Vec<String>,
    pub(in crate::app) frame_width: usize,
    pub(in crate::app) cursor: Option<(u16, u16)>,
    /// Emit `ui/reflow` after the next fullscreen rewrap following a resize.
    pub(in crate::app) pending_reflow_emit: bool,
    pub(super) main_mark: MainMark,
    /// Active scrollbar thumb drag: `(grab_row, start_top)`.
    thumb_drag: Option<(usize, usize)>,
}

impl FullscreenState {
    pub(in crate::app) fn new() -> Self {
        Self {
            scroll: ScrollPos::FollowBottom,
            unseen_output: false,
            jump_pill_rect: None,
            last_top: 0,
            last_viewport_h: 0,
            last_total_rows: 0,
            last_width: 0,
            last_ranges: Vec::new(),
            hold: None,
            focused_block: None,
            pending_reveal: false,
            last_rows: None,
            cache: None,
            external_lines: Vec::new(),
            frame: Vec::new(),
            frame_width: 0,
            cursor: None,
            pending_reflow_emit: false,
            main_mark: MainMark::default(),
            thumb_drag: None,
        }
    }

    pub(in crate::app) fn invalidate_cache(&mut self) {
        self.cache = None;
    }

    /// Rendered rows of the cached finished blocks.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::app) fn cached_prefix(&self) -> Option<std::sync::Arc<Vec<Line>>> {
        self.cache.as_ref().map(|c| c.prefix.clone())
    }

    pub(in crate::app) fn invalidate_frame(&mut self) {
        self.frame.clear();
        self.cursor = None;
    }

    pub(in crate::app) fn clear(&mut self) {
        self.scroll = ScrollPos::FollowBottom;
        self.unseen_output = false;
        self.jump_pill_rect = None;
        self.last_top = 0;
        self.last_total_rows = 0;
        self.last_ranges.clear();
        self.hold = None;
        self.focused_block = None;
        self.pending_reveal = false;
        self.last_rows = None;
        self.cache = None;
        self.external_lines.clear();
        self.main_mark = MainMark::default();
        self.thumb_drag = None;
        self.invalidate_frame();
    }

    pub(in crate::app) fn is_scrolled_up(&self) -> bool {
        !matches!(self.scroll, ScrollPos::FollowBottom)
    }

    pub(in crate::app) fn on_resize(&mut self) {
        self.cache = None;
        self.hold = None;
        self.thumb_drag = None;
        self.pending_reflow_emit = true;
        self.invalidate_frame();
    }

    /// The block drawn at a viewport row, as `(block_idx, row_in_block)`.
    pub(super) fn block_at(&self, screen_row: usize) -> Option<(usize, usize)> {
        if screen_row >= self.last_viewport_h {
            return None;
        }
        let row = self.last_top + screen_row;
        let &(idx, start, _) = self.last_ranges.iter().find(|&&(_, start, len)| row >= start && row < start + len)?;
        Some((idx, row - start))
    }

    pub(super) fn is_below_viewport(&self, block_idx: usize) -> bool {
        let end = self.last_top + self.last_viewport_h;
        self.last_ranges.iter().any(|&(idx, start, _)| idx == block_idx && start >= end)
    }

    /// Remember where an activated block starts on screen (the top row when it starts above).
    pub(super) fn arm_hold(&mut self, id: u64, block_idx: usize) {
        let start = self.last_ranges.iter().find(|r| r.0 == block_idx).map(|r| r.1);
        self.hold = start.map(|start| (id, start.saturating_sub(self.last_top)));
    }

    pub(super) fn clear_hold(&mut self) {
        self.hold = None;
    }

    /// The held screen row of this block, once.
    pub(super) fn take_hold(&mut self, id: u64) -> Option<usize> {
        self.hold.take_if(|h| h.0 == id).map(|h| h.1)
    }

    /// Keep a block's first row on `screen_row` when the next frame lays it out anew.
    pub(super) fn hold_block(&mut self, block_idx: usize, screen_row: usize) {
        let follow = matches!(self.scroll, ScrollPos::FollowBottom | ScrollPos::Held { follow: true, .. });
        self.scroll = ScrollPos::Held { block_idx, screen_row, follow };
    }

    fn anchor_for_top(&self, top: usize) -> ScrollPos {
        for &(block_idx, start, len) in &self.last_ranges {
            if len > 0 && top >= start && top < start + len {
                return ScrollPos::Pinned { block_idx, row_in_block: top - start, block_len: len };
            }
        }
        ScrollPos::PinnedTop { row: top }
    }

    fn resolve_top(
        &mut self,
        ranges: &[(usize, usize, usize)],
        total: usize,
        viewport_h: usize,
        width: usize,
    ) -> usize {
        let max_top = total.saturating_sub(viewport_h);
        let top = match self.scroll {
            ScrollPos::FollowBottom => {
                self.unseen_output = false;
                max_top
            }
            ScrollPos::Pinned { block_idx, row_in_block, block_len } => {
                let width_changed = self.last_width > 0 && self.last_width != width;
                let raw = ranges
                    .iter()
                    .find(|&&(idx, _, _)| idx == block_idx)
                    .map(|&(_, start, new_len)| {
                        let resolved_row = if width_changed && block_len > 0 && new_len != block_len {
                            let scaled = (row_in_block * new_len) / block_len;
                            self.scroll = ScrollPos::Pinned { block_idx, row_in_block: scaled, block_len: new_len };
                            scaled
                        } else {
                            if new_len != block_len {
                                let clamped = row_in_block.min(new_len.saturating_sub(1));
                                self.scroll =
                                    ScrollPos::Pinned { block_idx, row_in_block: clamped, block_len: new_len };
                            }
                            row_in_block
                        };
                        start + resolved_row.min(new_len.saturating_sub(1))
                    })
                    .unwrap_or(self.last_top);
                raw.min(max_top)
            }
            ScrollPos::PinnedTop { row } => row.min(max_top),
            ScrollPos::Held { block_idx, screen_row, follow } => {
                match ranges.iter().find(|r| r.0 == block_idx) {
                    Some(&(_, start, _)) => {
                        let top = start.saturating_sub(screen_row).min(max_top);
                        // where the row really landed, so later output below doesn't move it
                        self.scroll = ScrollPos::Held { block_idx, screen_row: start - top, follow };
                        top
                    }
                    None => self.last_top.min(max_top),
                }
            }
        };
        if top >= max_top {
            if !matches!(self.scroll, ScrollPos::Held { follow: false, .. }) {
                self.scroll = ScrollPos::FollowBottom;
            }
            self.unseen_output = false;
        }
        top
    }

    pub(in crate::app) fn scroll_by(&mut self, delta: isize) -> bool {
        self.hold = None;
        let max_top = self.last_total_rows.saturating_sub(self.last_viewport_h);
        if max_top == 0 {
            let changed = self.is_scrolled_up();
            self.scroll = ScrollPos::FollowBottom;
            self.unseen_output = false;
            return changed;
        }
        let cur = if matches!(self.scroll, ScrollPos::FollowBottom) { max_top } else { self.last_top.min(max_top) };
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize).min(max_top)
        };
        if next >= max_top {
            let changed = !matches!(self.scroll, ScrollPos::FollowBottom) || self.unseen_output;
            self.scroll = ScrollPos::FollowBottom;
            self.unseen_output = false;
            self.last_top = max_top;
            return changed;
        }
        let changed = next != cur || matches!(self.scroll, ScrollPos::FollowBottom);
        self.last_top = next;
        self.scroll = self.anchor_for_top(next);
        changed
    }

    pub(in crate::app) fn scroll_top(&mut self) -> bool {
        self.hold = None;
        let max_top = self.last_total_rows.saturating_sub(self.last_viewport_h);
        if max_top == 0 {
            return false;
        }
        let changed = self.last_top != 0 || matches!(self.scroll, ScrollPos::FollowBottom);
        self.last_top = 0;
        self.scroll = self.anchor_for_top(0);
        changed
    }

    pub(in crate::app) fn scroll_bottom(&mut self) -> bool {
        self.hold = None;
        let changed = self.is_scrolled_up() || self.unseen_output;
        self.scroll = ScrollPos::FollowBottom;
        self.unseen_output = false;
        self.last_top = self.last_total_rows.saturating_sub(self.last_viewport_h);
        changed
    }

    pub(in crate::app) fn hit_jump_pill(&self, row: u16, col: u16) -> bool {
        self.jump_pill_rect.is_some_and(|(r, c0, c1)| row as usize == r && (col as usize) >= c0 && (col as usize) < c1)
    }

    /// Jump to the previous (`dir < 0`) or next (`dir > 0`) `user` block.
    pub(super) fn jump_prompt(&mut self, blocks: &[Block], dir: isize) -> bool {
        self.hold = None;
        let max_top = self.last_total_rows.saturating_sub(self.last_viewport_h);
        let cur = if matches!(self.scroll, ScrollPos::FollowBottom) { max_top } else { self.last_top.min(max_top) };
        let is_prompt = |idx: usize, len: usize| len > 0 && blocks.get(idx).is_some_and(|b| b.kind == "user");
        if dir < 0 {
            let Some(&(idx, start, len)) =
                self.last_ranges.iter().rev().find(|&&(idx, start, len)| start < cur && is_prompt(idx, len))
            else {
                return false;
            };
            self.last_top = start.min(max_top);
            self.scroll = ScrollPos::Pinned { block_idx: idx, row_in_block: 0, block_len: len };
            return true;
        }
        if matches!(self.scroll, ScrollPos::FollowBottom) {
            return false;
        }
        if let Some(&(idx, start, len)) =
            self.last_ranges.iter().find(|&&(idx, start, len)| start > cur && is_prompt(idx, len))
            && start < max_top
        {
            self.last_top = start;
            self.scroll = ScrollPos::Pinned { block_idx: idx, row_in_block: 0, block_len: len };
            return true;
        }
        self.scroll_bottom()
    }

    fn set_top(&mut self, next: usize) -> bool {
        let max_top = self.last_total_rows.saturating_sub(self.last_viewport_h);
        let next = next.min(max_top);
        if next >= max_top {
            let changed = !matches!(self.scroll, ScrollPos::FollowBottom) || self.unseen_output;
            self.scroll = ScrollPos::FollowBottom;
            self.unseen_output = false;
            self.last_top = max_top;
            return changed;
        }
        let changed = next != self.last_top || matches!(self.scroll, ScrollPos::FollowBottom);
        self.last_top = next;
        self.scroll = self.anchor_for_top(next);
        changed
    }

    /// Press on the reserved scrollbar column: grab the thumb, or centre it on a track press.
    pub(super) fn grab_thumb(&mut self, col: u16, row: u16, screen_w: usize) -> bool {
        let (visible, total) = (self.last_viewport_h, self.last_total_rows);
        if screen_w < 2 || total <= visible || visible == 0 {
            return false;
        }
        let row = row as usize;
        if col as usize + 1 != screen_w || row >= visible {
            return false;
        }
        self.hold = None;
        let max_top = total - visible;
        let cur_top = if matches!(self.scroll, ScrollPos::FollowBottom) { max_top } else { self.last_top.min(max_top) };
        let bar = frame::thumb(frame::Scroll { top: cur_top, visible, total });
        if !bar.contains(&row) {
            let target_pos = row.saturating_sub(bar.len() / 2);
            self.set_top(frame::top_for_thumb(target_pos, visible, total));
        }
        self.thumb_drag = Some((row, self.last_top.min(max_top)));
        true
    }

    /// Drag an active scrollbar thumb; returns `true` when consumed.
    pub(super) fn drag_thumb(&mut self, row: u16) -> bool {
        let Some((from, start_top)) = self.thumb_drag else { return false };
        let (visible, total) = (self.last_viewport_h, self.last_total_rows);
        if total <= visible || visible == 0 {
            self.thumb_drag = None;
            return false;
        }
        let max_top = total - visible;
        let row = row as usize;
        let next = if row >= visible {
            max_top
        } else if row == from {
            start_top
        } else if row == 0 {
            0
        } else if row + 1 == visible {
            max_top
        } else {
            let start_pos = frame::thumb(frame::Scroll { top: start_top, visible, total }).start;
            let target_pos = (start_pos as isize + (row as isize - from as isize)).max(0) as usize;
            frame::top_for_thumb(target_pos, visible, total)
        };
        self.set_top(next);
        true
    }

    pub(super) fn end_thumb_drag(&mut self) -> bool {
        self.thumb_drag.take().is_some()
    }
}

/// Paint the scrollbar thumb in `bar_col` without losing raw image commands or letting full-row
/// backgrounds bleed into the reserved column.
fn paint_scrollbar(rows: &mut [Line], bar_col: usize, range: &std::ops::Range<usize>, ch: &str, style: Style) {
    for (r, slot) in rows.iter_mut().enumerate() {
        let on_thumb = range.contains(&r);
        if !on_thumb && slot.fill_bg.is_none() {
            continue;
        }
        let bg = slot.fill_bg;
        let mut out = slice_cells(slot, 0, bar_col);
        out.raw = slot.raw.clone();
        out.fill_bg = None;
        let gap = bar_col.saturating_sub(out.width());
        if gap > 0 {
            let pad = match bg {
                Some(bg) => Span::styled(" ".repeat(gap), Style::new().bg(bg)),
                None => Span::raw(" ".repeat(gap)),
            };
            out.push(pad);
        }
        if on_thumb {
            out.push(Span::styled(ch, style));
        } else {
            out.push(Span::raw(" "));
        }
        *slot = out;
    }
}

pub(super) struct FullscreenDockMeta {
    pub(super) completion_list_h: usize,
    pub(super) below_pre_global_lines: Vec<Line>,
    pub(super) below_post_mh_owners: Vec<bool>,
    pub(super) below_had_selected: bool,
    pub(super) below_tasks_submitted: usize,
    pub(super) below_other_submitted: usize,
    pub(super) below_other_priority_sig: u64,
}

impl App {
    pub(in crate::app) fn is_fullscreen(&self) -> bool {
        self.fullscreen.is_some()
    }

    pub(in crate::app) fn fullscreen_scroll_by(&mut self, delta: isize) -> bool {
        self.fullscreen.as_mut().is_some_and(|fs| fs.scroll_by(delta))
    }

    pub(in crate::app) fn fullscreen_scroll_page(&mut self, delta_pages: isize) -> bool {
        let Some(fs) = self.fullscreen.as_mut() else { return false };
        let page = fs.last_viewport_h.saturating_sub(1).max(1) as isize;
        fs.scroll_by(delta_pages * page)
    }

    pub(in crate::app) fn fullscreen_scroll_top(&mut self) -> bool {
        self.fullscreen.as_mut().is_some_and(|fs| fs.scroll_top())
    }

    pub(in crate::app) fn fullscreen_scroll_bottom(&mut self) -> bool {
        self.fullscreen.as_mut().is_some_and(|fs| fs.scroll_bottom())
    }

    pub(in crate::app) fn fullscreen_jump_prompt(&mut self, dir: isize) -> bool {
        let blocks = &self.blocks;
        self.fullscreen.as_mut().is_some_and(|fs| fs.jump_prompt(blocks, dir))
    }

    pub(in crate::app) fn fullscreen_is_scrolled_up(&self) -> bool {
        self.fullscreen.as_ref().is_some_and(|fs| fs.is_scrolled_up())
    }

    fn jump_pill_line(&self, unseen: bool, w: usize, theme: &Theme) -> Line {
        let style = theme.style("MareSelection");
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let candidates = if unseen {
            [tx.tr(" ↓ New output · Ctrl+End "), tx.tr(" ↓ New output ")]
        } else {
            [tx.tr(" ↓ Back to bottom · Ctrl+End "), tx.tr(" ↓ Bottom ")]
        };
        let label = candidates
            .into_iter()
            .find(|s| mare_shared::style::str_width(s) <= w)
            .unwrap_or(std::borrow::Cow::Borrowed(" ↓ "));
        Line::styled(label.into_owned(), style)
    }

    pub(super) fn render_fullscreen(
        &mut self,
        mut regions: Vec<RegionLines>,
        theme: &Arc<Theme>,
        w: usize,
        frame: usize,
        meta: FullscreenDockMeta,
    ) {
        // 1. Capture any external stdout/stderr anchored at the current block count so output
        // stays chronologically interleaved with blocks and wraps cleanly to the terminal width.
        let ext = self.take_external_output(theme);
        if !ext.is_empty()
            && let Some(fs) = self.fullscreen.as_mut()
        {
            if fs.is_scrolled_up() {
                fs.unseen_output = true;
            }
            let anchor = self.blocks.len();
            for line in ext {
                fs.external_lines.push((anchor, line));
            }
            // New lines anchor at or after every cached block, so they render outside the prefix;
            // only dropping old lines can change cached rows.
            if fs.external_lines.len() > MAX_EXTERNAL_LINES {
                let drop_n = fs.external_lines.len() - MAX_EXTERNAL_LINES;
                fs.external_lines.drain(..drop_n);
                fs.invalidate_cache();
            }
        }

        // 2. Advance `self.committed` on finished blocks so the prefix cache stays immutable.
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            self.committed += 1;
        }

        // 3. Clip the pinned bottom dock, reserving at least `MIN_VIEWPORT_ROWS` for the transcript.
        let min_vp = if self.height >= 8 { MIN_VIEWPORT_ROWS } else { 0 };
        let dock_max_h = self.height.saturating_sub(min_vp).max(4).min(self.height.max(1));
        let pre_clip_completion_h =
            regions.iter().find(|r| r.kind == StackRegion::Completion).map_or(0, |r| r.lines.len());
        let mut dummy_stream_end = 0usize;
        clip_regions(&mut regions, dock_max_h, &mut dummy_stream_end, || self.status_line(w, theme, frame, true));
        let mut rendered_list_h = 0usize;
        let mut completion_visible = false;
        if let Some(r) = regions.iter_mut().find(|r| r.kind == StackRegion::Completion && !r.lines.is_empty()) {
            let post_clip_h = r.lines.len();
            if post_clip_h < pre_clip_completion_h {
                let mut re_lines = Vec::new();
                rendered_list_h = self.append_completion_popup(&mut re_lines, w, theme, Some(post_clip_h));
                r.lines = re_lines;
            } else {
                rendered_list_h = meta.completion_list_h;
            }
            completion_visible = rendered_list_h > 0 && !r.lines.is_empty();
        }
        self.completion.set_rendered(completion_visible, rendered_list_h);
        self.reconcile_tasks_dock_clip(
            &regions,
            &meta.below_pre_global_lines,
            &meta.below_post_mh_owners,
            meta.below_had_selected,
            meta.below_tasks_submitted,
            meta.below_other_submitted,
            meta.below_other_priority_sig,
            dock_max_h,
        );

        let mut dock: Vec<Line> = Vec::new();
        let mut working_row: Option<usize> = None;
        let mut above_editor_top: Option<usize> = None;
        let mut completion_top: Option<usize> = None;
        let mut editor_top = 0usize;
        let mut editor_len = 0usize;
        let mut status_row: Option<usize> = None;
        let mut status_len = 0usize;
        let mut cursor: Option<(usize, usize)> = None;
        for r in regions {
            if r.kind == StackRegion::Live {
                continue;
            }
            let start = dock.len();
            match r.kind {
                StackRegion::Working if !r.lines.is_empty() => working_row = Some(start),
                StackRegion::AboveEditor if !r.lines.is_empty() => above_editor_top = Some(start),
                StackRegion::Completion if !r.lines.is_empty() => completion_top = Some(start),
                StackRegion::Editor => {
                    editor_top = start;
                    editor_len = r.lines.len();
                    if self.modal.is_none()
                        && let Some((cr, cc)) = r.cursor
                    {
                        cursor = Some((start + cr, cc));
                    }
                }
                StackRegion::Status if !r.lines.is_empty() => {
                    status_row = Some(start);
                    status_len = r.lines.len();
                }
                _ => {}
            }
            dock.extend(r.lines);
        }

        let screen_h = self.height.max(1);
        if dock.len() > screen_h {
            let cut = dock.len() - screen_h;
            dock.drain(..cut);
            working_row = working_row.and_then(|r| r.checked_sub(cut));
            above_editor_top = above_editor_top.and_then(|r| r.checked_sub(cut));
            completion_top = completion_top.and_then(|r| r.checked_sub(cut));
            editor_top = editor_top.saturating_sub(cut);
            status_row = status_row.and_then(|r| r.checked_sub(cut));
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        let viewport_h = screen_h.saturating_sub(dock.len());

        // 4. Render cached finished blocks + live suffix blocks into the top transcript viewport,
        // reserving the last column for the scrollbar so wrapping stays stable.
        let content_w = if w >= 2 { w - 1 } else { w.max(1) };
        let theme_gen = mare_shared::style::theme_gen();
        let image_gen = mare_tui::image::generation();
        let locale = self.ui.i18n.locale();
        let expand_key = self.editor_action_key("toggle-expand");
        let committed = self.committed.min(self.blocks.len());
        let (prefix, suffix, total, top, unseen, rows_below) = {
            let _vp = mare_tui::image::viewport_rows(viewport_h.max(1));
            let fs = self.fullscreen.as_mut().expect("fullscreen active");
            // Drop last frame's share of the cached prefix so the `make_mut` calls below append in
            // place instead of deep-copying the whole transcript.
            fs.last_rows = None;
            let stale = fs.cache.as_ref().is_none_or(|c| {
                c.width != content_w
                    || c.theme_gen != theme_gen
                    || c.image_gen != image_gen
                    || c.locale != locale
                    || c.theme != **theme
                    || c.expand_all != self.expand_all
                    || c.show_reasoning != self.show_reasoning
                    || c.expand_key != expand_key
                    || c.blocks > committed
            });
            if stale {
                fs.cache = Some(FullscreenBlockCache {
                    width: content_w,
                    viewport_rows: viewport_h,
                    theme_gen,
                    image_gen,
                    locale,
                    theme: (**theme).clone(),
                    expand_all: self.expand_all,
                    show_reasoning: self.show_reasoning,
                    expand_key: expand_key.clone(),
                    viewport_dep: None,
                    blocks: 0,
                    prefix: Default::default(),
                    ranges: Default::default(),
                });
            }
            let c = fs.cache.as_mut().expect("just set");
            if c.viewport_rows != viewport_h {
                if let Some((idx, prefix_len, ranges_len)) = c.viewport_dep.take() {
                    std::sync::Arc::make_mut(&mut c.prefix).truncate(prefix_len);
                    std::sync::Arc::make_mut(&mut c.ranges).truncate(ranges_len);
                    c.blocks = idx;
                }
                c.viewport_rows = viewport_h;
            }
            let ext_slice = &fs.external_lines;
            let push_ext = |out: &mut Vec<Line>, anchor: usize, at_end: bool| {
                for (a, line) in ext_slice {
                    let matches = if at_end { *a >= anchor } else { *a == anchor };
                    if matches {
                        out.extend(mare_shared::style::wrap_line(line, content_w));
                    }
                }
            };
            for (offset, b) in self.blocks[c.blocks..committed].iter_mut().enumerate() {
                let idx = c.blocks + offset;
                let prefix = std::sync::Arc::make_mut(&mut c.prefix);
                let ranges = std::sync::Arc::make_mut(&mut c.ranges);
                let (block_begin, reads) = ((idx, prefix.len(), ranges.len()), mare_tui::image::viewport_reads());
                push_ext(prefix, idx, false);
                if !prefix.is_empty() {
                    prefix.push(Line::empty());
                }
                let start = prefix.len();
                prefix.extend(b.render(
                    content_w,
                    theme,
                    frame,
                    Expand::View(self.expand_all),
                    self.show_reasoning,
                    expand_key.as_deref(),
                    &self.ui.i18n,
                ));
                ranges.push((idx, start, prefix.len() - start));
                if c.viewport_dep.is_none() && mare_tui::image::viewport_reads() != reads {
                    c.viewport_dep = Some(block_begin);
                }
            }
            c.blocks = committed;
            let prefix = c.prefix.clone();
            let mut all_ranges = (*c.ranges).clone();
            let mut suffix = Vec::new();
            for (offset, b) in self.blocks[committed..].iter_mut().enumerate() {
                let idx = committed + offset;
                push_ext(&mut suffix, idx, false);
                if !prefix.is_empty() || !suffix.is_empty() {
                    suffix.push(Line::empty());
                }
                let start = prefix.len() + suffix.len();
                suffix.extend(b.render(
                    content_w,
                    theme,
                    frame,
                    Expand::View(self.expand_all),
                    self.show_reasoning,
                    expand_key.as_deref(),
                    &self.ui.i18n,
                ));
                all_ranges.push((idx, start, (prefix.len() + suffix.len()) - start));
            }
            push_ext(&mut suffix, self.blocks.len(), true);
            let total = prefix.len() + suffix.len();
            fs.prepare_focused_block(&self.blocks, &all_ranges, total, viewport_h);
            let top = fs.resolve_top(&all_ranges, total, viewport_h, content_w);
            fs.last_top = top;
            fs.last_viewport_h = viewport_h;
            fs.last_total_rows = total;
            fs.last_width = content_w;
            fs.last_ranges = all_ranges;
            // a held view can sit at the very bottom, with nothing to jump to
            (prefix, suffix, total, top, fs.unseen_output, fs.is_scrolled_up() && top + viewport_h < total)
        };

        let mut screen: Vec<Line> = Vec::with_capacity(screen_h);
        for line in prefix.iter().chain(suffix.iter()).skip(top).take(viewport_h) {
            screen.push(line.clone());
        }
        mare_tui::image::strip_clipped_raw_images(&mut screen);
        while screen.len() < viewport_h {
            screen.push(Line::empty());
        }
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.last_rows = Some((prefix, Arc::new(suffix)));
        }

        let emit_reflow = self.fullscreen.as_mut().is_some_and(|fs| std::mem::take(&mut fs.pending_reflow_emit));
        if emit_reflow {
            self.emit("ui/reflow", serde_json::json!({ "rows": total, "preserved": true }));
        }

        // 5. Append pinned bottom dock and shift dock row coordinates by `viewport_h`.
        screen.extend(dock);
        working_row = working_row.map(|r| r + viewport_h);
        above_editor_top = above_editor_top.map(|r| r + viewport_h);
        completion_top = completion_top.map(|r| r + viewport_h);
        editor_top += viewport_h;
        status_row = status_row.map(|r| r + viewport_h);
        cursor = cursor.map(|(r, c)| (r + viewport_h, c));

        // Capture a clean pre-overlay screen copy for drag-selection copying so floating chrome
        // (focus marker, jump pill, scrollbar, notice toasts, which-key) is never copied.
        let mut clean_screen = screen.clone();
        clean_screen.truncate(screen_h);
        while clean_screen.len() < screen_h {
            clean_screen.push(Line::empty());
        }

        self.paint_focused_block(&mut screen, &mut cursor, theme, content_w, top, viewport_h);

        // Jump-to-bottom pill on the bottom row of the transcript viewport when scrolled up.
        let mut pill_rect = None;
        if rows_below && viewport_h >= 1 {
            let pill = self.jump_pill_line(unseen, content_w, theme);
            let pw = pill.width();
            let x = content_w.saturating_sub(pw) / 2;
            let pill_row = viewport_h - 1;
            screen[pill_row] = overlay_line(&screen[pill_row], x, &pill);
            pill_rect = Some((pill_row, x, x + pw));
        }
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.jump_pill_rect = pill_rect;
        }

        // Scrollbar in the reserved last column (before overlays so notices/modals/which-key cover it).
        let bar_thumb = (w >= 2 && total > viewport_h && viewport_h > 0).then(|| {
            let range = frame::thumb(frame::Scroll { top, visible: viewport_h, total });
            let ch = if theme.icons == "ascii" { "|" } else { "┃" };
            let style = theme.style("MareScrollbar");
            (range, ch, style)
        });
        if let Some((ref range, ch, style)) = bar_thumb {
            paint_scrollbar(&mut screen[..viewport_h], w - 1, range, ch, style);
        }

        // 6. Overlays in fixed z-order: notices < modal < which-key.
        let set = frame::BorderSet::for_theme(&theme.border, &theme.icons);
        let status_below = status_row.is_some_and(|sr| sr >= editor_top + editor_len);
        let modal_max_h = if status_below { screen_h.saturating_sub(status_len).max(4) } else { screen_h };
        let (boxed, pop_cursor, _pop_w) = self.modal_box(w, modal_max_h, theme, frame);
        if self.modal.is_some()
            && let Some(sr) = status_row
            && sr < screen.len()
        {
            screen[sr] = self.status_line(w, theme, frame, false);
        }
        let mut popup_anchor = editor_top;
        if !boxed.is_empty() {
            let below_working = working_row.filter(|&wr| wr < editor_top).map(|wr| screen.len().saturating_sub(wr));
            if let (Some(wr), Some(below)) = (working_row, below_working)
                && boxed.len() + below <= screen_h
            {
                popup_anchor = wr;
            }
            let editor_end = editor_top + editor_len;
            let limit = status_row.filter(|&sr| sr >= editor_end && sr >= boxed.len()).unwrap_or(screen.len());
            if popup_anchor < boxed.len() && popup_anchor == editor_top && editor_end <= limit {
                popup_anchor = editor_end;
            }
        }

        let dock_top = working_row
            .unwrap_or(usize::MAX)
            .min(above_editor_top.unwrap_or(usize::MAX))
            .min(completion_top.unwrap_or(usize::MAX))
            .min(editor_top);
        let safe_bottom = if pill_rect.is_some() { dock_top.saturating_sub(1) } else { dock_top };
        let notice_layout = NoticeTarget::Transcript { safe_top: 0, safe_bottom };
        self.flush_component_notices();
        let notice_pad = self.overlay_notices(&mut screen, notice_layout, w, theme, set, &mut cursor);
        if notice_pad > 0 && screen.len() > screen_h {
            screen.truncate(screen_h);
        }
        if !boxed.is_empty() {
            let editor_end = editor_top + editor_len;
            let overlay_max_h = status_row.filter(|&sr| sr >= editor_end && sr >= boxed.len()).unwrap_or(screen_h);
            let placed_top = overlay_popup(
                &mut screen,
                &boxed,
                pop_cursor,
                &mut popup_anchor,
                &mut cursor,
                OverlayBounds { w, max_h: overlay_max_h, clear_row: true },
            );
            if let Some(pt) = placed_top
                && editor_len > 0
            {
                let pop_end = (pt + boxed.len()).min(screen.len());
                if pt < editor_end && pop_end > editor_top {
                    let live_end = editor_end.min(screen.len());
                    for (r, line) in screen.iter_mut().enumerate().take(live_end).skip(editor_top) {
                        if r < pt || r >= pop_end {
                            *line = Line::empty();
                        }
                    }
                }
            }
        }
        if let Some((wk_box, _wk_w)) = self.which_key_box(w, theme, set) {
            overlay_popup(
                &mut screen,
                &wk_box,
                None,
                &mut editor_top,
                &mut cursor,
                OverlayBounds { w, max_h: screen_h, clear_row: false },
            );
        }
        screen.truncate(screen_h);
        while screen.len() < screen_h {
            screen.push(Line::empty());
        }

        // 7. Record the pre-overlay screen for drag-selection copying. While dragging, render from
        //    the frozen pre-overlay snapshot so the highlighted text matches what will be copied.
        if self.select.transcript_width().is_some_and(|sel_w| sel_w != w) {
            self.leave_select_mode();
        }
        if let Some(sel) = self.select.sel {
            if let Some((snap, _, _)) = self
                .select
                .drag_snapshot
                .as_ref()
                .filter(|(lines, _, snap_w)| *snap_w == w && lines.len() == screen.len())
            {
                screen = snap.clone();
            }
            if let Some((a, b)) = sel.range() {
                if !self.select.draw_transcript_selection(&mut screen, (a, b), w) {
                    highlight_selection(&mut screen, a, b, w);
                } else if let Some((ref range, ch, style)) = bar_thumb {
                    paint_scrollbar(&mut screen[..viewport_h], w - 1, range, ch, style);
                }
            }
        }
        self.select.record(clean_screen, 1, w);

        // 8. Per-row ANSI diff write to the alternate screen.
        let color = self.renderer.color;
        let next_frame: Vec<String> = screen.iter().map(|l| line_to_ansi(l, self.width, color)).collect();
        let fs = self.fullscreen.as_mut().expect("fullscreen active");
        let (mut out, full) = super::alt_diff::diff(&fs.frame, fs.frame_width, &next_frame, self.width);
        fs.frame = next_frame;
        fs.frame_width = self.width;
        match cursor {
            Some((r, c)) if !out.is_empty() || fs.cursor != Some((r as u16, c as u16)) => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\x1b[{};{}H\x1b[?25h", r + 1, c + 1));
                fs.cursor = Some((r as u16, c as u16));
            }
            None if full || fs.cursor.is_some() => {
                out.push_str("\x1b[?25l");
                fs.cursor = None;
            }
            _ => {}
        }
        if !out.is_empty() {
            if self.renderer.caps.sync {
                out.insert_str(0, "\x1b[?2026h");
                out.push_str("\x1b[?2026l");
            }
            mare_tui::out::write(out.into_bytes());
        }
        if !boxed.is_empty() {
            self.mark_modal_drawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_scrollbar_preserves_images_closes_links_and_guards_wide_and_bg() {
        let bar_style = Style::new().fg(Color::Rgb(120, 120, 120));
        let bg = Color::Rgb(30, 30, 50);
        // Row 0: OSC 8 link reaching bar_col (6), with thumb drawn.
        let r0 = Line::styled("abcdef", Style::new().link("https://example.com"));
        // Row 1: Kitty raw image placement on a thumb row.
        let mut r1 = Line::raw("img");
        r1.raw = Some("\r\x1b[1A\x1b_Ga=T,i=7,q=2;AAAA\x1b\\\x1b[1B".into());
        // Row 2: Wide CJK glyph straddling bar_col (cols 5..7).
        let r2 = Line::raw("12345你");
        // Row 3: Full-row fill_bg on a non-thumb row.
        let mut r3 = Line::raw("user");
        r3.fill_bg = Some(bg);

        let mut rows = vec![r0, r1, r2, r3];
        paint_scrollbar(&mut rows, 6, &(0..3), "┃", bar_style);

        let a0 = line_to_ansi(&rows[0], 7, ColorMode::TrueColor);
        let close = a0.find("\x1b]8;;\x1b\\").expect("OSC 8 link must be closed before thumb");
        let thumb_at = a0.find('┃').expect("thumb drawn");
        assert!(close < thumb_at, "link closed before scrollbar: {a0:?}");

        assert_eq!(rows[1].raw.as_deref(), Some("\r\x1b[1A\x1b_Ga=T,i=7,q=2;AAAA\x1b\\\x1b[1B"));
        assert!(rows[1].plain().ends_with('┃'));

        assert_eq!(rows[2].width(), 7, "wide glyph straddling bar_col replaced with space");
        assert_eq!(rows[2].plain(), "12345 ┃");

        assert!(rows[3].fill_bg.is_none(), "fill_bg must not bleed into scrollbar track");
        assert_eq!(rows[3].plain(), "user   ");
        assert!(rows[3].spans.iter().any(|s| s.text == "  " && s.style.bg == Some(bg)));
        assert_eq!(rows[3].spans.last().unwrap().style.bg, None);
    }
}
