//! Per-frame composition: live area, modals, cards, status bar.

use super::notices::icon_for;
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
                    .any(|b| b.has_animation(self.expand_all, self.show_reasoning))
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

    /// under a running
    /// shell command, the key that moves it to the background. Inside tmux Ctrl+B is the prefix:
    /// tmux passes it on only when pressed twice (prefix, prefix), so the hint says so and names
    /// the conflict.
    fn background_hint(&self, background: bool) -> Option<String> {
        if !background {
            return None;
        }
        let chain = self.current_editor_chain();
        let chain_refs: Vec<&str> = chain.iter().map(String::as_str).collect();
        let key = *self.keymap.hint("background", &chain_refs).first()?;
        Some(if self.in_tmux && key == "ctrl+b" {
            let label = mare_shared::bindings::key_label(key);
            format!("{label} {label} to run in background (tmux prefix)")
        } else {
            format!("{} to run in background", mare_shared::bindings::key_label(key))
        })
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

    pub(super) fn take_external_output(&mut self, theme: &Theme) -> Vec<Line> {
        let mut commit = vec![];
        let ext = mare_tui::capture::take_frame();
        if !ext.is_empty() {
            let base = theme.fg("dim");
            commit.extend(ext.iter().map(|t| mare_shared::ansi::sgr_line(t, base)));
            let plain: Vec<String> = ext.iter().map(|t| mare_shared::ansi::sanitize(t, false)).collect();
            self.emit("ui/external-output", serde_json::json!({ "lines": plain }));
        }
        commit
    }

    fn commit_finished_blocks(&mut self, commit: &mut Vec<Line>, w: usize, theme: &Theme, frame: usize) {
        let expand_key = self.editor_action_key("toggle-expand");
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            // a picture still being prepared: the block stays live (rows reserved) until it's
            // ready, or until the wait limit turns it into text
            let (block, expand_all, show_reasoning) = (&mut self.blocks[idx], self.expand_all, self.show_reasoning);
            let (lines, settled) = self.image_hold.draw(block.id, mare_tui::render::clock_now(), || {
                block.render_tail(w, theme, frame, expand_all, show_reasoning, self.height, expand_key.as_deref())
            });
            if !settled {
                break;
            }
            if partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            let mut tail: Vec<Line> = lines.into_iter().skip(partial).collect();
            if partial > 0 {
                mare_tui::image::strip_clipped_raw_images(&mut tail);
            }
            commit.extend(tail);
            // drop streaming caches of committed blocks to save memory
            // scrollback holds the final text; keep only the source (Ctrl+T re-renders on demand)
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
            self.committed += 1;
        }
    }

    /// A streaming answer: its finished top-level blocks move into scrollback while it streams
    /// (the last block stays live — the next line may still change it); rows are paced by
    /// adaptive chunking: one per frame, or the whole backlog under a burst.
    /// Returns the streaming block's rows from its committed part on, reused for the live area.
    fn commit_streaming_block(
        &mut self,
        commit: &mut Vec<Line>,
        w: usize,
        theme: &Theme,
        frame: usize,
    ) -> Option<(usize, usize, Vec<Line>)> {
        if self.committed >= self.blocks.len() {
            return None;
        }
        let idx = self.committed;
        let now = mare_tui::render::clock_now();
        let show_reasoning = self.show_reasoning;
        let b = &mut self.blocks[idx];
        if b.finished || b.node.is_some() || b.expanded.is_some() || b.kind != "assistant" || b.md.is_none() {
            return None;
        }
        let skip = b.partial;
        let waited = mare_tui::image::waited();
        let lines = b.render_from(w, theme, frame, skip, show_reasoning);
        let (stable, src) = b.md.as_ref().map(|m| (m.stable_lines(), m.stable_src())).unwrap_or((0, 0));
        b.sc.sync_from(&lines, skip, stable, src, now);
        // nothing moves to the scrollback while a picture in it is being prepared
        let image_ready = mare_tui::image::waited() == waited;
        let rows = if image_ready { b.sc.tick(now) } else { vec![] };
        if !rows.is_empty() {
            if b.partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            commit.extend(rows);
            b.partial = b.sc.drained;
        }
        // Self-drive smooth drain: if stable lines remain queued (not waiting on an image),
        // keep `dirty = true` so `sched.frame_delay` drains 1 line/frame even under
        // `reduce_motion`, unfocused, or standalone streaming blocks without `working`.
        self.stream_commit_pending = image_ready && b.sc.has_pending();
        Some((idx, skip, lines))
    }

    fn append_live_blocks(
        &mut self,
        live: &mut Vec<Line>,
        mut stream_rows: Option<(usize, usize, Vec<Line>)>,
        w: usize,
        theme: &Theme,
        frame: usize,
    ) -> usize {
        let expand_key = self.editor_action_key("toggle-expand");
        for h in &self.held {
            live.extend(h.lines.iter().cloned());
        }
        for i in self.committed..self.blocks.len() {
            let partial = self.blocks[i].partial;
            if i > 0 && partial == 0 {
                live.push(Line::empty());
            }
            match stream_rows.take_if(|(si, _, _)| *si == i) {
                Some((_, skip, rows)) => live.extend(rows.into_iter().skip(partial.saturating_sub(skip))),
                None => live.extend(
                    self.blocks[i]
                        .render_tail(
                            w,
                            theme,
                            frame,
                            self.expand_all,
                            self.show_reasoning,
                            self.height,
                            expand_key.as_deref(),
                        )
                        .into_iter()
                        .skip(partial),
                ),
            }
        }
        // the rows above hold the live stream (held commits, the answer and tools still running): a
        // card covering most of a row never overlays them
        let stream_end = live.len();
        if !live.is_empty() || self.committed > 0 {
            live.push(Line::empty());
        }
        stream_end
    }

    /// Working indicator: rendered through the single Lua component path `mare.ui.Working:render`
    /// , falling back to
    /// the generic `Fallback::Lines` text structure if Lua returns `nil` or errors.
    /// Returns its row so notification cards never cover it.
    fn append_working_indicator(&self, live: &mut Vec<Line>, w: usize, theme: &Theme, frame: usize) -> Option<usize> {
        let stopping = self.stopping();
        if !stopping && self.working.is_none() {
            return None;
        }
        let working_row = live.len();
        let now = mare_tui::render::clock_now();
        let (label, detail, secs, bg) = match &self.working {
            Some((l, d, started, background)) => (
                l.as_str(),
                d.as_deref(),
                now.saturating_duration_since(*started).as_secs(),
                self.background_hint(*background),
            ),
            None => ("Stopping", None, 0, None),
        };
        let still = frame == STATIC_FRAME;
        let interrupt_key = self.editor_action_key("interrupt");
        if let Some(n) =
            self.working_node(label, detail, secs, bg.as_slice(), interrupt_key.as_deref(), still, stopping, theme)
        {
            live.extend(render_node(&n, w, theme, frame).into_iter().take(1));
        } else {
            let text = if stopping {
                STOP_HINT.to_string()
            } else {
                let mut extra = vec![format!("{secs}s")];
                if let Some(d) = detail {
                    extra.push(d.to_string());
                }
                if let Some(key) = interrupt_key {
                    extra.push(format!("{key} to interrupt"));
                }
                if let Some(h) = bg {
                    extra.push(h);
                }
                format!("{label}… ({})", extra.join(" · "))
            };
            let fb = mare_tui::fallback::Fallback::lines(vec![Line::raw(text)]);
            live.extend(mare_tui::fallback::render(&fb, w, theme).into_iter().take(1));
        }
        Some(working_row)
    }

    /// Completion popup: Lua `mare.ui.CompletionPopup:render(p)` with generic `Fallback::Frame` + `Fallback::Lines`.
    pub(super) fn append_completion_popup(
        &self,
        live: &mut Vec<Line>,
        w: usize,
        theme: &Theme,
        max_height: Option<usize>,
    ) -> usize {
        let Some(c) = &self.completion.popup else {
            *self.component_caches.completion_popup.borrow_mut() = None;
            return 0;
        };
        if c.items.is_empty() {
            return 0;
        }
        let cw = w.min(72);
        let cap = max_height.map(|mh| mh.saturating_sub(2).max(1)).unwrap_or(10);
        let height = c.items.len().min(10).min(cap);
        let commands = c.items.first().is_some_and(|i| i.insert.starts_with('/'));
        let command_argument = {
            let editor = self.ed();
            let text = editor.raw_text();
            text.starts_with('/') && text.contains(char::is_whitespace)
        };
        let files = c.items.first().is_some_and(|i| {
            i.insert.starts_with('@')
                || ["./", "../", "~/"].iter().any(|prefix| i.insert.starts_with(prefix))
                || (!command_argument && i.label.contains('/'))
        });
        let title = if commands {
            "Commands"
        } else if files {
            "Files"
        } else {
            "Completions"
        };
        let bare_slash = self.ed().raw_text().trim() == "/" && c.selected == 0;
        let move_hint = {
            let movement: Vec<_> =
                ["text.up", "text.down"].into_iter().filter_map(|action| self.editor_action_key(action)).collect();
            (!movement.is_empty()).then(|| format!("{} move", movement.join("")))
        };
        let selected_item = c.items.get(c.selected);
        let exact_arg_match = command_argument
            && selected_item.is_some_and(|i| {
                if i.source_id.is_some()
                    || i.insert.is_empty()
                    || i.cursor_offset.is_some_and(|off| off < i.insert.len())
                {
                    return false;
                }
                let ed = self.ed();
                let (row, col) = ed.cursor();
                if row != 0 {
                    return false;
                }
                let line = ed.current_line_str();
                let before = line.get(..col).unwrap_or("");
                let token = before.rsplit(char::is_whitespace).next().unwrap_or("");
                let after = line.get(col..).unwrap_or("");
                token == i.insert
                    && after.chars().next().is_none_or(char::is_whitespace)
                    && i.consume_trailing.as_deref().is_none_or(|t| !after.starts_with(t))
            });
        let submit_runs = selected_item.is_some_and(|i| i.insert.starts_with('/') && i.auto_execute) || exact_arg_match;
        let submit_label = if submit_runs { "run" } else { "insert" };
        let complete_hint = self.editor_action_key("complete").map(|k| format!("{k} complete"));
        let submit_hint = (!bare_slash)
            .then(|| self.editor_action_key("editor.submit").map(|k| format!("{k} {submit_label}")))
            .flatten();
        let close_hint = self.editor_action_key("interrupt").map(|k| format!("{k} close"));
        let count_hint = format!("{}/{}", c.selected + 1, c.items.len());
        let budget = cw.saturating_sub(6);
        let footer = (0..=3)
            .map(|drop_stage| {
                let mut parts = Vec::new();
                if drop_stage < 1
                    && let Some(h) = &move_hint
                {
                    parts.push(h.as_str());
                }
                if drop_stage < 3
                    && let Some(h) = &complete_hint
                {
                    parts.push(h.as_str());
                }
                if let Some(h) = &submit_hint {
                    parts.push(h.as_str());
                }
                if drop_stage < 2
                    && let Some(h) = &close_hint
                {
                    parts.push(h.as_str());
                }
                parts.push(count_hint.as_str());
                parts.join(" · ")
            })
            .find(|cand| mare_shared::style::str_width(cand) <= budget)
            .unwrap_or_else(|| {
                let mut parts = Vec::new();
                if let Some(h) = &submit_hint {
                    parts.push(h.as_str());
                }
                parts.push(count_hint.as_str());
                parts.join(" · ")
            });
        if let Some(boxed) = self.completion_popup_lines(
            title,
            commands,
            &c.items,
            c.selected,
            cw,
            height,
            max_height,
            &footer,
            theme,
            STATIC_FRAME,
        ) {
            live.extend(boxed);
            return height;
        }
        let ascii = theme.icons == "ascii";
        let fb_lines: Vec<Line> = c
            .items
            .iter()
            .enumerate()
            .skip(c.selected.saturating_sub(height.saturating_sub(1)))
            .take(height)
            .map(|(i, it)| {
                let marker = if i == c.selected {
                    if ascii {
                        mare_tui::fallback::Fallback::CHOICE_MARKER_ASCII
                    } else {
                        mare_tui::fallback::Fallback::CHOICE_MARKER
                    }
                } else {
                    mare_tui::fallback::Fallback::CHOICE_PAD
                };
                let style = if i == c.selected { theme.style("MareSelection").bold().reverse() } else { Style::new() };
                let mut l = Line::new(vec![Span::styled(format!("{marker}{}", it.label), style)]);
                if let Some(d) = &it.detail {
                    l.push(Span::styled(format!("  {d}"), theme.fg("muted")));
                }
                l
            })
            .collect();
        let mut opts = frame::BoxOpts::for_theme(theme, theme.style("MareBorder"));
        opts.title = vec![Span::styled(title, theme.style("MareTitle"))];
        opts.footer = Some(footer);
        opts.footer_style = theme.style("MareDim");
        let mut boxed = frame::boxed(&fb_lines, cw, &opts);
        if let Some(mh) = max_height {
            boxed.truncate(mh);
        }
        live.extend(boxed);
        height
    }

    /// Which-key popup: Lua `mare.ui.WhichKey:render(p)` with `Fallback::Frame` + `Fallback::Lines`.
    pub(in crate::app) fn which_key_box(
        &self,
        w: usize,
        theme: &Theme,
        _set: frame::BorderSet,
    ) -> Option<(Vec<Line>, usize)> {
        let Some((p, focus)) = self.pending_prefix.as_ref() else {
            *self.component_caches.which_key.borrow_mut() = None;
            return None;
        };
        let allow_with_modal = match &self.modal {
            None => true,
            _ if !self.modal_visible_in_current_view() => true,
            Some(Modal::Select { kind, .. }) if kind != "confirm" && *focus == KeyFocus::Select => true,
            _ => false,
        };
        if !allow_with_modal {
            return None;
        }
        let ed_chain;
        let chain: Vec<&str> = match focus {
            KeyFocus::Editor => {
                ed_chain = self.current_editor_chain();
                ed_chain.iter().map(String::as_str).collect()
            }
            KeyFocus::Transcript => self.transcript_chain(),
            KeyFocus::Select => match &self.modal {
                Some(Modal::Select { searching, vim, approval, .. }) => {
                    crate::app::input::select_chain(*searching, *vim, *approval).to_vec()
                }
                _ => vec!["select"],
            },
        };
        let prefix = format!("{p} ");
        let state = self.key_state();
        let (descriptions, per_binding) = self.binding_descriptions();
        let mut seen_wk = std::collections::HashSet::new();
        let mut next: Vec<(String, String)> = self
            .keymap
            .reachable_in_chain(&chain)
            .into_iter()
            .filter(|(_, _, e)| e.when.holds(state))
            .filter_map(|(ctx, k, e)| {
                k.strip_prefix(&prefix).filter(|_| seen_wk.insert(k.to_string())).map(|rest| {
                    let key =
                        rest.split_whitespace().map(mare_shared::bindings::key_label).collect::<Vec<_>>().join(" ");
                    let desc = per_binding
                        .get(&(ctx.to_string(), k.to_string(), e.action.clone()))
                        .cloned()
                        .unwrap_or_else(|| crate::app::input::action_description(&descriptions, &e.action));
                    (key, desc)
                })
            })
            .collect();
        let pretty_prefix = p.split_whitespace().map(mare_shared::bindings::key_label).collect::<Vec<_>>().join(" ");
        let cancel_action = match focus {
            KeyFocus::Editor => "interrupt",
            KeyFocus::Transcript => "view.back",
            KeyFocus::Select => "select.back",
        };
        let cancel = self
            .keymap
            .hint(cancel_action, &chain)
            .first()
            .map(|key| format!("{} cancel", mare_shared::bindings::key_label(key)));
        let pop_w = w.saturating_sub(4).clamp(20, 96).min(w.max(1));
        let key_w = next.iter().map(|(key, _)| mare_shared::style::str_width(key)).max().unwrap_or(0);
        let action_w = next.iter().map(|(_, action)| mare_shared::style::str_width(action)).max().unwrap_or(0);
        let cell = key_w + 2 + action_w;
        let columns = ((pop_w.saturating_sub(4) + 2) / (cell + 2)).max(1);
        next.truncate(self.height.saturating_sub(5).max(1).saturating_mul(columns));
        if let Some(res) = self.which_key_lines(&pretty_prefix, &next, cancel.as_deref(), pop_w, theme, STATIC_FRAME) {
            return Some(res);
        }
        let rows: Vec<Line> = next
            .chunks(columns)
            .map(|entries| {
                let mut row = Line::default();
                for (index, (key, action)) in entries.iter().enumerate() {
                    row.push(Span::styled(
                        format!("{key}{}", " ".repeat(key_w - mare_shared::style::str_width(key) + 2)),
                        theme.style("MareKeyHint"),
                    ));
                    row.push(Span::styled(action.clone(), theme.fg("MareMuted")));
                    if index + 1 < entries.len() {
                        row.push(Span::raw(" ".repeat(action_w - mare_shared::style::str_width(action) + 2)));
                    }
                }
                row
            })
            .collect();
        let mut opts = frame::BoxOpts::for_theme(theme, theme.style("MareBorderActive"));
        opts.title = vec![Span::styled(format!("+{pretty_prefix}"), theme.style("MareTitle"))];
        opts.footer = cancel;
        opts.footer_style = theme.style("MareDim");
        Some((frame::boxed(&rows, pop_w, &opts), pop_w))
    }

    fn append_editor(&self, w: usize, theme: &Theme, max_height: Option<usize>) -> (Vec<Line>, (usize, usize)) {
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder.clone().unwrap_or_else(|| {
                let hints = [("steer", "steer now"), ("interrupt", "interrupt")]
                    .into_iter()
                    .filter_map(|(action, description)| {
                        self.editor_action_key(action).map(|key| format!("{key} {description}"))
                    })
                    .collect::<Vec<_>>();
                if hints.is_empty() {
                    "Queue a message…".into()
                } else {
                    format!("Queue a message… ({})", hints.join(" · "))
                }
            })
        } else {
            self.editor_placeholder.clone().unwrap_or_else(|| "Ask mare anything… (@ files, / commands, ? keys)".into())
        };
        // shell mode (look comes from the plugin that owns it): `!` on an empty input enters it
        let shell = self.ed().shell_level();
        let style = self.shell_style.as_ref().filter(|_| shell > 0);
        let placeholder = match style {
            None => placeholder,
            Some(s) if shell == 1 => s.placeholder.clone(),
            Some(s) => s.private_placeholder.clone(),
        };
        let prompt =
            if style.is_some() { format!("{} ", "!".repeat(shell as usize)) } else { self.editor_prompt.clone() };
        let border_color = match style {
            Some(s) => s.border.clone(),
            None => self.editor_border.clone(),
        };
        let chrome = self.editor_chrome_opts(
            &prompt,
            &placeholder,
            border_color.as_deref(),
            shell,
            self.working.is_some(),
            self.ed().is_empty(),
        );
        let content_max = match max_height {
            Some(mh) if mh >= 3 => mh - 2,
            Some(_) => 1,
            None => (self.height / 3).max(3),
        };
        let (prompt, placeholder, mut border_color, mut prompt_style, placeholder_style) = match chrome {
            Some(c) => (c.prompt, c.placeholder, c.border, c.prompt_style, c.placeholder_style),
            None => (prompt, placeholder, border_color, None, None),
        };
        if !self.ui.focused.load(std::sync::atomic::Ordering::Relaxed) {
            border_color = Some("MareDim".into());
            prompt_style = Some("MareDim".into());
        }
        let opts = EditorRenderOpts {
            prompt,
            placeholder,
            hint: self.completion.hint.as_ref().map(|(_, hint)| hint.clone()),
            max_height: content_max,
            border_color,
            prompt_style,
            placeholder_style,
            ..Default::default()
        };
        let mut r = self.ed().render(w, theme, &opts);
        let mut cr = r.cursor.0 as usize;
        let cc = r.cursor.1 as usize;
        if let Some(mh) = max_height
            && mh < 3
            && r.lines.len() > mh
        {
            let keep = mh.max(1);
            let start = cr.saturating_sub(keep - 1).min(r.lines.len() - keep);
            r.lines = r.lines.drain(start..start + keep).collect();
            cr -= start;
        }
        (r.lines, (cr, cc))
    }

    /// Notification cards at the right of the live area (or transcript), newest at the top (Yazi notify).
    /// With a popup, completion, or above-editor banner open, cards sit above it without covering it;
    /// deferred cards wait without expiring until room returns.
    pub(super) fn overlay_notices(
        &mut self,
        live: &mut Vec<Line>,
        target: NoticeTarget,
        w: usize,
        theme: &Theme,
        _set: frame::BorderSet,
        cursor: &mut Option<(usize, usize)>,
    ) -> usize {
        if self.notices.is_empty() {
            return 0;
        }
        let layout = match &target {
            NoticeTarget::Live(l) => Some(l),
            NoticeTarget::Transcript { safe_top, safe_bottom } => {
                if self.modal.is_some() || *safe_bottom <= *safe_top + 1 {
                    self.notices.defer(mare_tui::render::clock_now());
                    return 0;
                }
                None
            }
        };
        let protected_top = |l: &NoticeLayout| {
            l.pop_top
                .unwrap_or(l.editor_top)
                .min(l.working_row.unwrap_or(usize::MAX))
                .min(l.above_editor_top.unwrap_or(usize::MAX))
                .min(l.completion_top.unwrap_or(usize::MAX))
                .min(l.editor_top)
        };
        let max_above = layout.map(|l| protected_top(l) + l.max_h.saturating_sub(live.len()));
        let budget = match &target {
            NoticeTarget::Live(l) => l.pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(l.max_h))),
            NoticeTarget::Transcript { safe_top, safe_bottom } => Some(safe_bottom.saturating_sub(safe_top + 1)),
        };
        let half_cap = layout.map(|l| l.max_h / 2);
        let covering_budget = layout.and_then(|l| (l.stream_end > 0).then(|| l.max_h.saturating_sub(live.len())));
        let mut covering = false;
        let mut visible_cards = 0;
        let cw = (w / 2).clamp(24, 44).min(w).max(6);
        let mut cards: Vec<(usize, Line)> = vec![];
        for (text, level, _) in self.notices.iter().rev() {
            let is_first = self.notices.is_first_card(text);
            let (style, name, icon_key) = alert_style_keys(level);
            let icon = icon_for(theme, icon_key);
            let (card_w, mut max_rows) = box_fit_metrics(text, is_first, w, cw);
            // When space above the editor/working line is tight (e.g. narrow 24x10 terminals),
            // clip the newest card's body rows to fit the available height instead of suppressing it.
            if layout.is_some() && cards.is_empty() {
                let covers_est = w.saturating_sub(card_w) < w / 2;
                let mut cap = usize::MAX;
                if let Some(b) = budget {
                    cap = cap.min(b);
                }
                if let Some(b) = max_above {
                    cap = cap.min(b);
                }
                if covers_est && let Some(b) = covering_budget {
                    cap = cap.min(b);
                }
                if cap >= 3 {
                    max_rows = max_rows.min(cap - 2);
                }
            }
            let mut card = self
                .notice_card_lines(text, level, icon, name, style, is_first, card_w, max_rows, theme, STATIC_FRAME)
                .unwrap_or_else(|| build_notice_card(text, theme, (style, name, icon), (card_w, max_rows)));
            let max_w = card_w.min(w);
            for line in &mut card {
                if line.width() > max_w {
                    *line = truncate_line(line, max_w);
                }
            }
            let actual_w = card.iter().map(Line::width).max().unwrap_or(0).min(w);
            let x = w.saturating_sub(actual_w);
            let covers = x < w / 2;
            let next_len = cards.len() + card.len();
            if budget.is_some_and(|b| next_len > b)
                || max_above.is_some_and(|b| next_len > b)
                || (!cards.is_empty() && half_cap.is_some_and(|b| next_len > b))
                || covers && covering_budget.is_some_and(|b| next_len > b)
            {
                break;
            }
            visible_cards += 1;
            covering |= covers;
            cards.extend(card.into_iter().map(|l| (x, l)));
        }
        let mut extra = 0;
        let start_row = match target {
            NoticeTarget::Live(layout) => {
                let room = if covering && layout.stream_end > 0 { 0 } else { protected_top(&layout) };
                if room < cards.len() {
                    extra = (cards.len() - room).min(layout.max_h.saturating_sub(live.len()));
                    for _ in 0..extra {
                        live.insert(0, Line::empty());
                    }
                    *cursor = cursor.map(|(r, c)| (r + extra, c));
                }
                0
            }
            NoticeTarget::Transcript { safe_top, safe_bottom } => {
                let min_x = cards.iter().map(|(x, _)| *x).min().unwrap_or(w);
                let bottom_slot = safe_bottom.checked_sub(cards.len()).filter(|&start| {
                    start >= safe_top && live[start..safe_bottom].iter().all(|l| !line_has_ink_from(l, min_x))
                });
                bottom_slot.unwrap_or(safe_top)
            }
        };
        for (i, (x, c)) in cards.iter().take(live.len().saturating_sub(start_row)).enumerate() {
            let row = start_row + i;
            if live[row].width() > w {
                live[row] = slice_cells(&live[row], 0, w);
            }
            live[row] = overlay_line(&live[row], *x, c);
        }
        self.notices
            .set_visible_count(if self.modal.is_some() { 0 } else { visible_cards }, mare_tui::render::clock_now());
        extra
    }

    pub(super) fn status_line(&self, w: usize, theme: &Theme, frame: usize, drop_non_keep: bool) -> Line {
        let ascii = theme.icons == "ascii";
        let queued = self.ui.queued.load(std::sync::atomic::Ordering::Relaxed);
        let queue_mode = self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed);
        if queued > 0 && queue_mode == mare_tui::queue_keys::SELECTING {
            let entries: Vec<(String, String)> = [
                ("text.up", "previous"),
                ("text.down", "next"),
                ("editor.submit", "edit"),
                ("text.delete_forward", "remove"),
                ("interrupt", "back"),
            ]
            .into_iter()
            .filter_map(|(action, label)| self.editor_action_key(action).map(|key| (key, label.into())))
            .collect();
            if !entries.is_empty() {
                if let Some(line) = self.hints_line(&entries, theme) {
                    return truncate_line(&line, w);
                }
                let mut line = Line::empty();
                for (key, label) in entries {
                    if !line.spans.is_empty() {
                        line.push(Span::styled(if ascii { " - " } else { " · " }, theme.fg("MareDim")));
                    }
                    line.push(Span::styled(format!("{key} {label}"), theme.fg("MareDim")));
                }
                return truncate_line(&line, w);
            }
        }
        // an overlay is open: the status bar becomes its key hints (lazygit options bar)
        let mut hints: Vec<(String, String)> =
            self.modal_hints().into_iter().map(|(k, d)| (k, d.to_string())).collect();
        // a select's extra action keys (`mare.ui.select{keys=…}`), before "cancel"
        if let Some(Modal::Select { keys, searching: false, .. }) = &self.modal {
            let at = hints.iter().position(|(_, d)| d == "cancel").unwrap_or(hints.len());
            for (i, sk) in keys.iter().enumerate() {
                hints.insert(
                    at + i,
                    (key_name(sk.key), if sk.label.is_empty() { "action".into() } else { sk.label.clone() }),
                );
            }
        }
        if !hints.is_empty() {
            let render_hints = |entries: &[(String, String)]| {
                if let Some(line) = self.hints_line(entries, theme) {
                    return line;
                }
                let mut line = Line::new(vec![Span::raw(" ")]);
                for (i, (key, desc)) in entries.iter().enumerate() {
                    if i > 0 {
                        line.push(Span::styled(if ascii { " | " } else { " │ " }, theme.fg("MareSubtle")));
                    }
                    line.push(Span::styled(key.clone(), theme.style("MareKeyHint")));
                    line.push(Span::styled(format!(" {desc}"), theme.fg("MareDim")));
                }
                line
            };
            // Drop complete hints, preserving dismissal and interruption before optional navigation.
            let rank = |desc: &str| match desc {
                "all keys" => 9,
                "preview" | "toggle preview" | "scroll" => 8,
                "search" | "switch tab" => 7,
                "move" => 6,
                "this session" | "remember" => 5,
                "toggle" => 4,
                "transcript" => 3,
                "cancel" | "clear search" | "interrupt" => 0,
                _ => 2,
            };
            let line = render_hints(&hints);
            if line.width() <= w {
                return line;
            }
            let ellipsis = if ascii { "..." } else { "…" };
            let ew = mare_shared::style::str_width(ellipsis);
            // First drop optional lower-priority hints while keeping `│` separators intact (at least 2 hints).
            let mut spaced = hints.clone();
            while spaced.len() > 2 {
                let remove = spaced.iter().enumerate().max_by_key(|(_, (_, desc))| rank(desc)).map(|(i, _)| i).unwrap();
                spaced.remove(remove);
                let mut line = render_hints(&spaced);
                if line.width() + 1 + ew <= w {
                    line.push(Span::styled(format!(" {ellipsis}"), theme.fg("MareSubtle")));
                    return line;
                }
            }
            // Only at very narrow widths where even minimal separated hints exceed `w`, compact spaces.
            while !hints.is_empty() {
                let remove = hints.iter().enumerate().max_by_key(|(_, (_, desc))| rank(desc)).map(|(i, _)| i).unwrap();
                hints.remove(remove);
                let mut compact = Line::empty();
                for (i, (key, desc)) in hints.iter().enumerate() {
                    if i > 0 {
                        compact.push(Span::raw(" "));
                    }
                    compact.push(Span::styled(key.clone(), theme.style("MareKeyHint")));
                    compact.push(Span::styled(format!(" {desc}"), theme.fg("MareDim")));
                }
                if compact.width() + ew <= w {
                    compact.push(Span::styled(ellipsis, theme.fg("MareSubtle")));
                    return compact;
                }
            }
            return if w >= ew { Line::raw(ellipsis) } else { Line::empty() };
        }
        let sep = Span::styled(if ascii { " - " } else { " · " }, theme.fg("subtle"));
        let mut left_segs: Vec<(bool, Vec<Span>)> = vec![];
        let mut right: Vec<Vec<Span>> = vec![];
        for ((align, _, _, _), seg) in &self.status {
            let (n, keep) = (&seg.node, seg.keep);
            if drop_non_keep && !keep {
                continue;
            }
            let spans: Vec<Span> = match n {
                Node::Line(line) if align == "right" => line.resolve(theme).spans,
                _ => render_node(n, w, theme, frame).into_iter().next().map(|l| l.spans).unwrap_or_default(),
            };
            if spans.is_empty() {
                continue;
            }
            if align == "right" {
                let mut group = Vec::new();
                for span in spans {
                    if span.text == " · " || span.text == " - " {
                        if !group.is_empty() {
                            right.push(std::mem::take(&mut group));
                        }
                    } else {
                        group.push(span);
                    }
                }
                if !group.is_empty() {
                    right.push(group);
                }
            } else {
                left_segs.push((keep, spans));
            }
        }
        if !drop_non_keep && self.startup.error.is_some() {
            left_segs.push((false, vec![Span::styled("Startup blocked", theme.fg("dim"))]));
        }
        if !drop_non_keep && let Some(h) = &self.hint {
            left_segs.push((false, vec![Span::styled(h.clone(), theme.fg("dim"))]));
        }
        if !drop_non_keep
            && queued > 0
            && queue_mode == mare_tui::queue_keys::OFF
            && self.ed().is_empty()
            && !self.history.browsing()
            && !self.completion.is_open()
        {
            for (action, label) in [("text.up", "to edit queued"), ("editor.submit", "queue options")] {
                if let Some(key) = self.editor_action_key(action) {
                    left_segs.push((false, vec![Span::styled(format!("{key} {label}"), theme.fg("MareDim"))]));
                }
            }
        }
        let join_left = |groups: &[&[Span]], prefix_sep: bool| {
            let mut spans = Vec::new();
            for group in groups {
                if prefix_sep || !spans.is_empty() {
                    spans.push(sep.clone());
                }
                spans.extend(group.iter().cloned());
            }
            spans
        };
        let mut left: Vec<Span> = vec![Span::raw("  ")];
        let all_left_refs: Vec<&[Span]> = left_segs.iter().map(|(_, s)| s.as_slice()).collect();
        left.extend(join_left(&all_left_refs, false));
        let lw: usize = left.iter().map(Span::width).sum();
        let right_width = |groups: &[Vec<Span>]| {
            groups.iter().flatten().map(Span::width).sum::<usize>() + groups.len().saturating_sub(1) * sep.width()
        };
        let rw = right_width(&right);
        let join_right = |groups: Vec<Vec<Span>>| {
            let mut spans = Vec::new();
            for group in groups {
                if !spans.is_empty() {
                    spans.push(sep.clone());
                }
                spans.extend(group);
            }
            spans
        };
        if lw + rw + 2 < w {
            let mut l = Line::new(left);
            l.push(Span::raw(" ".repeat(w - lw - rw - 1)));
            for s in join_right(right) {
                l.push(s);
            }
            return truncate_line(&l, w);
        }
        // too narrow: kept segments (the mode badge) stay whole; trailing non-keep left segments
        // and leading right segments drop at segment boundaries instead of mid-word slicing
        let split_at = left_segs.iter().rposition(|(keep, _)| *keep).map_or(0, |i| i + 1);
        let kept_refs: Vec<&[Span]> = left_segs[..split_at].iter().map(|(_, s)| s.as_slice()).collect();
        let mut kept_spans: Vec<Span> = vec![Span::raw("  ")];
        kept_spans.extend(join_left(&kept_refs, false));
        let has_kept = split_at > 0;
        let bw: usize = kept_spans.iter().map(Span::width).sum();
        while !right.is_empty() && bw + right_width(&right) + 1 > w {
            right.remove(0);
        }
        let rw = right_width(&right);
        let mut l = Line::new(kept_spans);
        let rest_room = w.saturating_sub(bw + rw + 1);
        let mut rest_segs: Vec<Vec<Span>> = left_segs.into_iter().skip(split_at).map(|(_, s)| s).collect();
        let rest_width = |segs: &[Vec<Span>]| {
            if segs.is_empty() {
                0
            } else {
                segs.iter().flatten().map(Span::width).sum::<usize>()
                    + segs.len().saturating_sub(1) * sep.width()
                    + if has_kept { sep.width() } else { 0 }
            }
        };
        while !rest_segs.is_empty() && rest_width(&rest_segs) > rest_room {
            rest_segs.pop();
        }
        if !rest_segs.is_empty() {
            let rest_refs: Vec<&[Span]> = rest_segs.iter().map(Vec::as_slice).collect();
            l.spans.extend(join_left(&rest_refs, has_kept));
        }
        let used = l.width();
        let room = w.saturating_sub(used + 1);
        if room >= 4 && !right.is_empty() {
            let r = Line::new(join_right(right));
            l.push(Span::raw(" ".repeat(w - used - r.width())));
            l.spans.extend(r.spans);
        }
        truncate_line(&l, w)
    }
}

/// How a select action key is shown, including control characters as `Ctrl+D`.
fn key_name(c: char) -> String {
    match c {
        ' ' => mare_shared::bindings::key_label("space"),
        '\t' => mare_shared::bindings::key_label("tab"),
        c if (c as u32) < 0x20 => mare_shared::bindings::key_label(&format!("ctrl+{}", ((c as u8) | 0x60) as char)),
        c => c.to_string(),
    }
}

pub(super) enum NoticeTarget {
    Live(NoticeLayout),
    Transcript { safe_top: usize, safe_bottom: usize },
}

pub(super) struct NoticeLayout {
    pub(super) stream_end: usize,
    pub(super) pop_top: Option<usize>,
    pub(super) working_row: Option<usize>,
    pub(super) above_editor_top: Option<usize>,
    pub(super) completion_top: Option<usize>,
    pub(super) editor_top: usize,
    pub(super) max_h: usize,
}

fn line_has_ink_from(line: &Line, start_col: usize) -> bool {
    let w = line.width();
    w > start_col && slice_cells(line, start_col, w).spans.iter().any(|sp| !sp.text.trim().is_empty())
}

pub(super) struct OverlayBounds {
    pub(super) w: usize,
    pub(super) max_h: usize,
    pub(super) clear_row: bool,
}

pub(super) fn overlay_popup(
    live: &mut Vec<Line>,
    boxed: &[Line],
    pop_cursor: Option<(usize, usize)>,
    editor_top: &mut usize,
    cursor: &mut Option<(usize, usize)>,
    bounds: OverlayBounds,
) -> Option<usize> {
    if boxed.is_empty() {
        return None;
    }
    let OverlayBounds { w, max_h, clear_row } = bounds;
    let bw = boxed.iter().map(Line::width).max().unwrap_or(0);
    // Reserve space above the editor when the terminal has room (`<= max_h`), so modals sit
    // above the editor without covering it; on tiny terminals, float without exceeding `max_h`.
    if *editor_top < boxed.len() {
        let needed = boxed.len() - *editor_top;
        let extra = needed.min(max_h.saturating_sub(live.len()));
        for _ in 0..extra {
            live.insert(*editor_top, Line::empty());
        }
        *editor_top += extra;
        *cursor = cursor.map(|(r, c)| (r + extra, c));
    }
    let top = editor_top.saturating_sub(boxed.len()).min(live.len().saturating_sub(boxed.len()));
    let x = (w.saturating_sub(bw)) / 2;
    let empty = Line::empty();
    for (i, b) in boxed.iter().take(live.len().saturating_sub(top)).enumerate() {
        let base = if clear_row { &empty } else { &live[top + i] };
        live[top + i] = overlay_line(base, x, b);
    }
    if let Some((cr, cc)) = pop_cursor {
        *cursor = Some((top + 1 + cr, x + 2 + cc));
    }
    Some(top)
}

fn alert_style_keys(level: &str) -> (&'static str, &'static str, &'static str) {
    match level {
        "error" => ("MareNotifyError", "Error", "error"),
        "warning" | "warn" => ("MareNotifyWarn", "Warning", "warn"),
        _ => ("MareNotifyInfo", if level == "success" { "Done" } else { "Info" }, "info"),
    }
}

fn box_fit_metrics(text: &str, is_first: bool, w: usize, cw: usize) -> (usize, usize) {
    let cw = cw.max(6);
    if !(is_first && text.contains('\n')) {
        return (cw, 5);
    }
    let body_at = |cw: usize| {
        let inner = cw.saturating_sub(4).max(1);
        let mut body = vec![];
        for part in text.lines().take(5) {
            body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
        }
        body
    };
    let line_count = text.lines().count().clamp(1, 5);
    let first = text.lines().next().unwrap_or_default();
    let max_rows =
        wrap_line(&Line::raw(expand_tabs(first)), cw.saturating_sub(4).max(1)).len().max(line_count).clamp(1, 5);
    let mut card_w = cw;
    let mut body = body_at(cw);
    while body.len() > max_rows && card_w < w {
        card_w = (card_w + 4).min(w);
        body = body_at(card_w);
    }
    (card_w, max_rows.max(body.len()).clamp(1, 5))
}

fn build_notice_card(
    text: &str,
    theme: &Theme,
    (style, name, icon): (&str, &str, &str),
    (card_w, max_rows): (usize, usize),
) -> Vec<Line> {
    let set = frame::BorderSet::for_theme(&theme.border, &theme.icons);
    let vw = str_width(set.v);
    let inner = card_w.saturating_sub(vw * 2 + 2).max(1);
    let clean = sanitize(text);
    let mut body = vec![];
    for part in clean.split('\n') {
        body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
    }
    if body.len() > max_rows {
        let shown = max_rows.saturating_sub(1);
        let omitted = body.len() - shown;
        body.truncate(shown);
        body.push(Line::styled(format!("↓ {omitted} more lines"), theme.fg("MareDim")));
    }
    let fb = mare_tui::fallback::Fallback::frame(
        vec![Span::styled(format!("{icon} {name}"), theme.style(style))],
        style,
        vec![mare_tui::fallback::Fallback::lines(body)],
    );
    mare_tui::fallback::render(&fb, card_w, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_notice_reports_the_number_of_clipped_lines() {
        let text = (1..=8).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let lines = build_notice_card(&text, &Theme::default(), ("MareNotifyInfo", "Info", "i"), (40, 3));
        let rendered = lines.iter().map(Line::plain).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("line 1") && rendered.contains("line 2"), "{rendered}");
        assert!(rendered.contains("↓ 6 more lines"), "{rendered}");
    }

    #[test]
    fn fallback_notice_keeps_every_row_within_box_borders() {
        let theme = Theme::default();
        let samples = [
            "Retrying (1) in 0.5s: stream ended before response.completed",
            "https://api.example.com/v1/responses/very-long-unbreakable-path-segment-that-exceeds-card-width",
            "\x1b[31mred\x1b[0m\t中文宽字符测试超长提示信息不断行边界检查",
            "short",
        ];
        for w in [16usize, 44, 110] {
            let cw = (w / 2).clamp(24, 44).min(w);
            for text in samples {
                let (card_w, max_rows) = box_fit_metrics(text, false, w, cw);
                let lines = build_notice_card(text, &theme, ("MareNotifyWarn", "Warning", "⚠"), (card_w, max_rows));
                assert!(lines.len() >= 3, "box needs top/body/bottom for {text:?} at w={w}");
                for (idx, line) in lines.iter().enumerate() {
                    let plain = line.plain();
                    assert_eq!(
                        line.width(),
                        card_w,
                        "row {idx} width {} != card_w {card_w} (w={w}) for {text:?}:\n{plain}",
                        line.width()
                    );
                    if idx > 0 && idx + 1 < lines.len() {
                        assert!(
                            plain.starts_with('│') && plain.ends_with('│'),
                            "body row {idx} lost borders for {text:?}:\n{plain}"
                        );
                    }
                }
            }
        }
    }
}
