//! Per-frame composition: stacks the regions, clips them to the height and places the overlays
//! (notices, modal, which-key). Region contents come from `live`, `popups` and `status_bar`; the
//! overlay placement helpers live in `overlay`.

use super::overlay::{NoticeLayout, NoticeTarget, OverlayBounds, overlay_popup};
use super::selection::highlight_selection;
use crate::app::*;
use mare_shared::layout::{RegionLines, StackRegion, clip_regions};

impl App {
    pub(super) fn editor_action_key(&self, action: &str) -> Option<String> {
        let chain = self.current_editor_chain();
        let chain: Vec<&str> = chain.iter().map(String::as_str).collect();
        self.keymap.hint(action, &chain).first().map(|key| mare_shared::bindings::key_label(key))
    }
    pub(super) fn modal_has_animation(&self) -> bool {
        if !self.modal_visible_in_current_view() {
            return false;
        }
        match self.modal.as_ref() {
            Some(Modal::Select { kind, .. }) if kind == "confirm" => self.component_caches.confirm_has_anim.get(),
            Some(m) => m.has_animation(),
            None => false,
        }
    }

    pub(in crate::app) fn image_hold_deadline(&self) -> Option<Instant> {
        if self.transcript.is_open() {
            return None;
        }
        let front = self.blocks.get(self.committed).filter(|b| b.finished).map(|b| b.id);
        self.image_hold.deadline_for(front)
    }

    pub(in crate::app) fn animating(&self) -> bool {
        if self.transcript.is_open() {
            return !self.reduce_motion && (self.transcript_has_visible_animation() || self.modal_has_animation());
        }
        self.working.is_some()
            || self.stopping()
            || (!self.reduce_motion
                && (self.blocks[self.committed..]
                    .iter()
                    .any(|b| b.has_animation(Expand::View(self.expand_all), self.show_reasoning))
                    || self.widgets.iter().any(|((slot, _, _), w)| {
                        w.has_anim
                            && match slot.as_str() {
                                "above-editor" => self.layout.is_region_active(StackRegion::AboveEditor),
                                "below-editor" => self.layout.is_region_active(StackRegion::BelowEditor),
                                _ => true,
                            }
                    })
                    || self.status.values().any(|s| s.has_anim)
                    || self.modal_has_animation()))
    }

    fn is_selected_dock_row(line: &Line) -> bool {
        line.spans.first().is_some_and(|s| s.text.ends_with("▸ "))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile_tasks_dock_clip(
        &mut self,
        regions: &[RegionLines],
        below_pre_global_lines: &[Line],
        below_post_mh_owners: &[bool],
        had_selected_before_clip: bool,
        tasks_submitted: usize,
        other_submitted: usize,
        other_priority_sig: u64,
        max_h: usize,
    ) {
        let final_below_len = regions.iter().find(|r| r.kind == StackRegion::BelowEditor).map_or(0, |r| r.lines.len());
        let total_final_rows: usize = regions.iter().map(|r| r.lines.len()).sum();
        let chrome_rows: usize = regions
            .iter()
            .filter(|r| !matches!(r.kind, StackRegion::Live | StackRegion::BelowEditor))
            .map(|r| r.lines.len())
            .sum();
        let (tasks_kept, has_selected_after_clip) = if below_pre_global_lines.len() > final_below_len {
            let kept =
                mare_shared::layout::kept_indices_preserving_priority(below_pre_global_lines, final_below_len, false);
            let mut kept_n = 0usize;
            let mut sel_after = false;
            for ((line, &is_t), &k) in below_pre_global_lines.iter().zip(below_post_mh_owners.iter()).zip(kept.iter()) {
                if is_t && k {
                    kept_n += 1;
                    if Self::is_selected_dock_row(line) {
                        sel_after = true;
                    }
                }
            }
            (kept_n, sel_after)
        } else {
            let mut kept_n = 0usize;
            let mut sel_after = false;
            for (line, &is_t) in below_pre_global_lines.iter().zip(below_post_mh_owners.iter()) {
                if is_t {
                    kept_n += 1;
                    if Self::is_selected_dock_row(line) {
                        sel_after = true;
                    }
                }
            }
            (kept_n, sel_after)
        };

        let below_hidden = !self.layout.is_region_active(StackRegion::BelowEditor);
        let layout_mh = self.layout.max_height(StackRegion::BelowEditor);
        if below_hidden
            || (tasks_submitted > 0 && tasks_kept == 0)
            || (had_selected_before_clip && !has_selected_after_clip)
        {
            self.blur_tasks_dock();
        }

        let prev_budget = self.tasks_dock_clip.and_then(|s| s.budget);
        let relaxed = self.tasks_dock_clip.is_none_or(|prev| {
            self.width != prev.width
                || self.height != prev.height
                || layout_mh != prev.layout_mh
                || below_hidden != prev.below_hidden
                || other_submitted < prev.other_submitted
                || other_priority_sig != prev.other_priority_sig
                || chrome_rows < prev.chrome_rows
                || (tasks_kept == tasks_submitted
                    && total_final_rows < max_h
                    && layout_mh.is_none_or(|m| final_below_len < m)
                    && (other_submitted + tasks_submitted) == final_below_len)
        });
        let next_budget = if below_hidden {
            Some(0)
        } else if tasks_submitted == 0 {
            if prev_budget == Some(0) && !relaxed { Some(0) } else { None }
        } else if tasks_kept < tasks_submitted {
            Some(tasks_kept)
        } else if relaxed || (prev_budget == Some(0) && tasks_kept > 0) {
            None
        } else {
            prev_budget
        };

        let next_state = TasksDockClipState {
            budget: next_budget,
            last_kept: if below_hidden { 0 } else { tasks_kept },
            width: self.width,
            height: self.height,
            layout_mh,
            below_hidden,
            other_submitted,
            other_priority_sig,
            chrome_rows,
        };
        if next_budget != prev_budget || (self.tasks_dock_clip.is_none() && next_budget.is_some()) {
            self.tasks_dock_clip = Some(next_state);
            self.emit_layout_changed(next_budget);
        } else {
            self.tasks_dock_clip = Some(next_state);
        }
    }

    // --------------------------------------------------------------
    // frame
    // --------------------------------------------------------------
    /// One line about what the current frame contains (slow-frame ring, `/profile`).
    pub(in crate::app) fn frame_summary(&self) -> String {
        format!(
            "blocks {} (live {}), widgets {}, held commits {}, {}x{}{}",
            self.blocks.len(),
            self.blocks.len() - self.committed,
            self.widgets.len(),
            self.held.len(),
            self.width,
            self.height,
            if self.transcript.is_open() { ", transcript open" } else { "" }
        )
    }

    pub(in crate::app) fn render(&mut self) {
        self.keymap.sync_from(&self.ui.keymap.read().unwrap());
        self.sync_component_locale();
        let now = mare_tui::render::clock_now();
        self.maybe_show_delayed_prompts(now);
        if self.quit_armed.is_some_and(|t| self.modal.is_some() || now.saturating_duration_since(t) >= QUIT_WINDOW) {
            self.disarm_quit();
        }
        self.stream_commit_pending = false;
        if self.transcript.is_open() {
            return self.render_transcript();
        }
        let theme = self.theme();
        let w = self.width.max(10);
        let frame = self.anim_frame();

        // Prepare expiring notices and clear stale interrupt markers before measuring regions.
        self.notices.prepare(now, self.modal.is_some());
        if self.interrupted.is_some() && !self.stopping() {
            self.interrupted = None;
        }
        const BOTTOM_BREATHING_MIN_HEIGHT: usize = 25;
        let bottom_pad = usize::from(self.height >= BOTTOM_BREATHING_MIN_HEIGHT);
        let max_h = self.height.saturating_sub(1 + bottom_pad).max(4);
        let order = self.layout.order.clone();
        let mut completion_list_h = 0usize;
        let mut regions: Vec<RegionLines> = Vec::with_capacity(order.len());
        let mut live_idx: Option<usize> = None;
        let mut live_stream_end = 0usize;
        let mut below_pre_global_lines: Vec<Line> = Vec::new();
        let mut below_post_mh_owners: Vec<bool> = Vec::new();
        let mut below_had_selected = false;
        let mut below_tasks_submitted = 0usize;
        let mut below_other_submitted = 0usize;
        let mut below_other_priority_sig: u64 = 0xcbf29ce484222325;
        // Build chrome regions first so `avail_live_rows` bounds inline image heights cleanly (#788).
        for kind in order {
            let mut lines = Vec::new();
            let mut region_cursor = None;
            match kind {
                StackRegion::Live => {
                    live_idx = Some(regions.len());
                }
                StackRegion::Working => {
                    if !self.layout.is_hidden(StackRegion::Working) {
                        self.append_working_indicator(&mut lines, w, &theme, frame);
                    }
                }
                StackRegion::AboveEditor => {
                    if !self.layout.is_hidden(StackRegion::AboveEditor) {
                        let mut region_lines = Vec::new();
                        for ((slot, _, _), item) in &self.widgets {
                            if slot == "above-editor" {
                                region_lines.extend(render_node(&item.node, w, &theme, frame));
                            }
                        }
                        if let Some(mh) = self.layout.max_height(StackRegion::AboveEditor) {
                            mare_shared::layout::truncate_preserving_priority(&mut region_lines, mh, true);
                        }
                        lines.extend(region_lines);
                    }
                }
                StackRegion::BelowEditor => {
                    if self.layout.is_region_active(StackRegion::BelowEditor) {
                        let mut region_lines = Vec::new();
                        let mut line_is_tasks: Vec<bool> = Vec::new();
                        for ((slot, _, widget_id), item) in &self.widgets {
                            if slot == "below-editor" {
                                let rendered = render_node(&item.node, w, &theme, frame);
                                let is_tasks = widget_id == "tasks";
                                if is_tasks {
                                    below_tasks_submitted += rendered.len();
                                    if rendered.iter().any(Self::is_selected_dock_row) {
                                        below_had_selected = true;
                                    }
                                } else {
                                    below_other_submitted += rendered.len();
                                    for l in &rendered {
                                        below_other_priority_sig = below_other_priority_sig.wrapping_mul(0x100000001b3)
                                            ^ u64::from(l.priority);
                                    }
                                }
                                line_is_tasks.resize(line_is_tasks.len() + rendered.len(), is_tasks);
                                region_lines.extend(rendered);
                            }
                        }
                        if let Some(mh) = self.layout.max_height(StackRegion::BelowEditor)
                            && region_lines.len() > mh
                        {
                            let kept = mare_shared::layout::kept_indices_preserving_priority(&region_lines, mh, false);
                            let mut idx = 0usize;
                            region_lines.retain(|_| {
                                let k = kept[idx];
                                idx += 1;
                                k
                            });
                            let mut idx2 = 0usize;
                            line_is_tasks.retain(|_| {
                                let k = kept[idx2];
                                idx2 += 1;
                                k
                            });
                        }
                        below_post_mh_owners = line_is_tasks;
                        below_pre_global_lines = region_lines.clone();
                        lines.extend(region_lines);
                    }
                }
                StackRegion::Completion => {
                    completion_list_h = self.append_completion_popup(
                        &mut lines,
                        w,
                        &theme,
                        self.layout.max_height(StackRegion::Completion),
                    );
                }
                StackRegion::Editor => {
                    let (ed_lines, ed_cur) = self.append_editor(w, &theme, self.layout.max_height(StackRegion::Editor));
                    lines = ed_lines;
                    region_cursor = Some(ed_cur);
                }
                StackRegion::Status => {
                    lines.push(self.status_line(w, &theme, frame, false));
                }
            }
            regions.push(RegionLines { kind, lines, cursor: region_cursor });
        }

        if self.fullscreen.is_some() {
            self.render_fullscreen(
                regions,
                &theme,
                w,
                frame,
                super::fullscreen::FullscreenDockMeta {
                    completion_list_h,
                    below_pre_global_lines,
                    below_post_mh_owners,
                    below_had_selected,
                    below_tasks_submitted,
                    below_other_submitted,
                    below_other_priority_sig,
                },
            );
            return;
        }

        let chrome_rows: usize = regions.iter().map(|r| r.lines.len()).sum();
        let avail_live_rows = max_h.saturating_sub(chrome_rows).max(1);
        let commit = {
            let _vp = mare_tui::image::viewport_rows(avail_live_rows);
            // 0. captured external output: at most 8 lines a frame, above everything else
            let mut commit = self.take_external_output(&theme);
            let ext_count = commit.len();

            // 1. commit finished leading blocks & streaming answer into scrollback
            let committed_before = self.committed;
            self.commit_finished_blocks(&mut commit, w, &theme, frame);
            let committed_after = self.committed;
            let partial_before =
                (self.committed < self.blocks.len()).then(|| (self.committed, self.blocks[self.committed].partial));
            let mut stream_rows = self.commit_streaming_block(&mut commit, w, &theme, frame);
            let partial_held = partial_before
                .filter(|&(idx, before)| idx < self.blocks.len() && self.blocks[idx].partial > before)
                .map(|(idx, before)| (idx, before, self.blocks[idx].partial));

            // 1c. `ui/commit-before` may rewrite or append to the lines (held until it answers;
            //     they stay visible in the live area meanwhile, and commits keep their order)
            let commit = self.route_commit(commit, ext_count, committed_before, committed_after, partial_held);
            if let Some(idx) = live_idx {
                live_stream_end =
                    self.append_live_blocks(&mut regions[idx].lines, stream_rows.take(), w, &theme, frame);
            }
            commit
        };

        // 3. height-insufficient clipping: `live` -> slots -> `working` -> `status` non-`keep`
        //    -> `editor` (keeping at least the cursor row)
        let pre_clip_completion_h =
            regions.iter().find(|r| r.kind == StackRegion::Completion).map_or(0, |r| r.lines.len());
        clip_regions(&mut regions, max_h, &mut live_stream_end, || self.status_line(w, &theme, frame, true));
        if let Some(idx) = live_idx {
            mare_tui::image::strip_clipped_raw_images(&mut regions[idx].lines);
        }
        let mut rendered_list_h = 0usize;
        let mut completion_visible = false;
        if let Some(r) = regions.iter_mut().find(|r| r.kind == StackRegion::Completion && !r.lines.is_empty()) {
            let post_clip_h = r.lines.len();
            if post_clip_h < pre_clip_completion_h {
                // Re-render at the clipped height so `CompletionPopup` / `Fallback` re-windows
                // around `c.selected`, keeps borders/footer when `post_clip_h >= 3`, and records
                // the exact visible list height for `completion.page_up` / `completion.page_down`.
                let mut re_lines = Vec::new();
                rendered_list_h = self.append_completion_popup(&mut re_lines, w, &theme, Some(post_clip_h));
                r.lines = re_lines;
            } else {
                rendered_list_h = completion_list_h;
            }
            completion_visible = rendered_list_h > 0 && !r.lines.is_empty();
        }
        self.completion.set_rendered(completion_visible, rendered_list_h);
        self.reconcile_tasks_dock_clip(
            &regions,
            &below_pre_global_lines,
            &below_post_mh_owners,
            below_had_selected,
            below_tasks_submitted,
            below_other_submitted,
            below_other_priority_sig,
            max_h,
        );

        let mut live: Vec<Line> = vec![];
        let mut stream_end = 0usize;
        let mut working_row: Option<usize> = None;
        let mut above_editor_top: Option<usize> = None;
        let mut completion_top: Option<usize> = None;
        let mut editor_top = 0usize;
        let mut editor_len = 0usize;
        let mut status_row: Option<usize> = None;
        let mut status_len = 0usize;
        let mut cursor: Option<(usize, usize)> = None;
        for r in regions {
            let start = live.len();
            match r.kind {
                StackRegion::Live => stream_end = start + live_stream_end.min(r.lines.len()),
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
            live.extend(r.lines);
        }

        // 4. overlays in fixed z-order: `notices` < `modal` < `which-key` (so select-modal which-key
        //    popups sit on top of the modal, and overlays do not change stacked region heights)
        let set = frame::BorderSet::for_theme(&theme.border, &theme.icons);
        // Reserve the bottom status/hint row so oversized modals on short terminals never erase it.
        let status_below = status_row.is_some_and(|sr| sr >= editor_top + editor_len);
        let modal_max_h = if status_below { max_h.saturating_sub(status_len).max(4) } else { max_h };
        let (boxed, pop_cursor, _pop_w) = self.modal_box(w, modal_max_h, &theme, frame);
        // Refresh the modal hint bar now that `modal_box` has updated scroll bounds.
        if self.modal.is_some()
            && let Some(sr) = status_row
            && sr < live.len()
        {
            live[sr] = self.status_line(w, &theme, frame, false);
        }
        let mut pop_top = None;
        let mut popup_anchor = editor_top;
        if !boxed.is_empty() {
            // Keep the 1-line working status row cleanly visible below the modal (above the editor)
            // whenever vertical room permits, instead of slicing it behind the modal borders.
            let below_working = working_row.filter(|&wr| wr < editor_top).map(|wr| live.len().saturating_sub(wr));
            if let (Some(wr), Some(below)) = (working_row, below_working)
                && boxed.len() + below <= max_h
            {
                popup_anchor = wr;
            }
            if popup_anchor < boxed.len() {
                let insert_at = popup_anchor;
                let extra = (boxed.len() - insert_at).min(max_h.saturating_sub(live.len()));
                for _ in 0..extra {
                    live.insert(insert_at, Line::empty());
                }
                popup_anchor += extra;
                for row_opt in [&mut working_row, &mut above_editor_top, &mut completion_top, &mut status_row] {
                    if let Some(row) = row_opt.as_mut()
                        && *row >= insert_at
                    {
                        *row += extra;
                    }
                }
                if editor_top >= insert_at {
                    editor_top += extra;
                }
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            let editor_end = editor_top + editor_len;
            let limit = status_row.filter(|&sr| sr >= editor_end && sr >= boxed.len()).unwrap_or(live.len());
            if popup_anchor < boxed.len() && popup_anchor == editor_top && editor_end <= limit {
                popup_anchor = editor_end;
            }
            pop_top = Some(popup_anchor.saturating_sub(boxed.len()).min(limit.saturating_sub(boxed.len())));
        }

        let layout = NoticeTarget::Live(NoticeLayout {
            stream_end,
            pop_top,
            working_row,
            above_editor_top,
            completion_top,
            editor_top,
            max_h,
        });
        self.flush_component_notices();
        let notice_pad = self.overlay_notices(&mut live, layout, w, &theme, set, &mut cursor);
        editor_top += notice_pad;
        popup_anchor += notice_pad;
        if let Some(sr) = status_row.as_mut() {
            *sr += notice_pad;
        }

        if !boxed.is_empty() {
            let editor_end = editor_top + editor_len;
            let overlay_max_h = status_row.filter(|&sr| sr >= editor_end && sr >= boxed.len()).unwrap_or(max_h);
            let placed_top = overlay_popup(
                &mut live,
                &boxed,
                pop_cursor,
                &mut popup_anchor,
                &mut cursor,
                OverlayBounds { w, max_h: overlay_max_h, clear_row: true },
            );
            // Suppress any partial/orphan editor border rows if the modal overlapped only part of the editor.
            if let Some(pt) = placed_top
                && editor_len > 0
            {
                let pop_end = (pt + boxed.len()).min(live.len());
                if pt < editor_end && pop_end > editor_top {
                    let live_end = editor_end.min(live.len());
                    for (r, line) in live.iter_mut().enumerate().take(live_end).skip(editor_top) {
                        if r < pt || r >= pop_end {
                            *line = Line::empty();
                        }
                    }
                }
            }
        }
        if let Some((wk_box, _wk_w)) = self.which_key_box(w, &theme, set) {
            overlay_popup(
                &mut live,
                &wk_box,
                None,
                &mut editor_top,
                &mut cursor,
                OverlayBounds { w, max_h, clear_row: false },
            );
        }
        if live.len() > max_h {
            let cut = live.len() - max_h;
            live.drain(..cut);
            mare_tui::image::strip_clipped_raw_images(&mut live);
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        if bottom_pad > 0 && !live.is_empty() {
            live.push(Line::empty());
        }
        // select mode: keep what's drawn (the text to copy) and where it sits on screen; the
        // selection shows in reverse video (frozen on the drag snapshot while a drag is active)
        let drawn = self.select.sel.map(|sel| {
            let drawn = live.clone();
            if let Some((snap, _, _)) = self
                .select
                .drag_snapshot
                .as_ref()
                .filter(|(lines, _, snap_w)| *snap_w == w && lines.len() <= max_h + bottom_pad)
            {
                live = snap.clone();
            }
            if let Some((a, b)) = sel.range() {
                highlight_selection(&mut live, a, b, w);
            }
            drawn
        });
        self.renderer.draw(&commit, &live, cursor);
        self.sync_position_known();
        self.maybe_request_cpr();
        if !boxed.is_empty() {
            self.mark_modal_drawn();
        }
        if let Some(drawn) = drawn {
            // the live area's top row: known from the startup probe; else it sits at the bottom
            // of a filled screen
            let top = self.renderer.top().unwrap_or_else(|| self.height.saturating_sub(live.len()) + 1);
            self.select.record(drawn, top, w);
        }
    }
}
