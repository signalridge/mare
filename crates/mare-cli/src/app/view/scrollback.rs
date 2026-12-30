//! Scrollback commits: `ui/commit-before` holds, replay after a resize.

use crate::app::*;

/// Lines waiting for `ui/commit-before` before they go into scrollback (shown in the live area
/// meanwhile, committed in order).
pub(in crate::app) struct HeldCommit {
    id: u64,
    /// Leading external output lines in `lines` (not backed by `self.blocks`).
    ext_count: usize,
    /// `self.committed` before this batch moved finished blocks into `held`.
    committed_before: usize,
    /// `self.committed` after this batch moved finished blocks into `held`.
    committed_after: usize,
    /// `(block_idx, partial_before, partial_after)` when this batch included streaming lines from `block_idx`.
    partial_slice: Option<(usize, usize, usize)>,
    pub(super) lines: Vec<Line>,
    ready: Option<Vec<Line>>,
}

impl App {
    fn spawn_commit_before(&self, id: u64, commit: &[Line]) {
        let texts: Vec<String> = commit.iter().map(Line::plain).collect();
        let (h, tx) = (self.host.clone(), self.app_tx.clone());
        tokio::task::spawn_local(async move {
            let run = async {
                let lua = h.lua();
                let v = mare_shared::lua::json_to_lua(lua, &serde_json::json!({ "lines": texts })).ok()?;
                let out = h.kernel.waterfall("ui/commit-before", v, mlua::MultiValue::new()).await;
                let j = mare_shared::lua::lua_to_json(lua, out).ok()?;
                let lines = j.get("lines")?.as_array()?;
                Some(lines.iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>())
            };
            // a stuck listener can't hold scrollback hostage: originals after 2s
            let lines = tokio::time::timeout(Duration::from_secs(2), run).await.ok().flatten();
            let _ = tx.send(AppMsg::CommitReady(id, lines));
        });
    }

    fn render_held_batch(
        &mut self,
        ext_lines: &[Line],
        committed_before: usize,
        committed_after: usize,
        partial_slice: Option<(usize, usize, usize)>,
    ) -> Vec<Line> {
        let theme = self.theme();
        let w = self.width.max(10);
        let frame = self.anim_frame();
        let expand_key = self.editor_action_key("toggle-expand");
        let mut out = ext_lines.to_vec();
        let _vp = mare_tui::image::viewport_rows(self.height.saturating_sub(1).max(1));
        for idx in committed_before..committed_after {
            let partial = self.blocks[idx].partial;
            if partial == 0 && (idx > 0 || !out.is_empty()) {
                out.push(Line::empty());
            }
            let lines = self.blocks[idx].render_tail(
                w,
                &theme,
                frame,
                Expand::View(self.expand_all),
                self.show_reasoning,
                self.height,
                expand_key.as_deref(),
                &self.ui.i18n,
            );
            let mut tail: Vec<Line> = lines.into_iter().skip(partial).collect();
            if partial > 0 {
                mare_tui::image::strip_clipped_raw_images(&mut tail);
            }
            out.extend(tail);
        }
        if let Some((idx, partial_before, partial_after)) = partial_slice {
            if partial_before == 0 && (idx > 0 || !out.is_empty()) {
                out.push(Line::empty());
            }
            let lines =
                self.blocks[idx].render_from(w, &theme, frame, partial_before, self.show_reasoning, &self.ui.i18n);
            out.extend(lines.into_iter().take(partial_after.saturating_sub(partial_before)));
        }
        out
    }

    /// Re-render pending `held` commits after an expand/reasoning toggle or visible block update so
    /// neither the live area nor `CommitReady` commits stale pre-toggle output.
    pub(in crate::app) fn refresh_held_commits(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let hooked = self.host.kernel.listener_count("ui/commit-before") > 0;
        let prev = std::mem::take(&mut self.held);
        for mut h in prev {
            let ext = h.lines[..h.ext_count.min(h.lines.len())].to_vec();
            let new_lines = self.render_held_batch(&ext, h.committed_before, h.committed_after, h.partial_slice);
            if new_lines != h.lines {
                h.lines = new_lines;
                if hooked {
                    self.held_seq += 1;
                    h.id = self.held_seq;
                    h.ready = None;
                    self.spawn_commit_before(h.id, &h.lines);
                } else {
                    h.ready = Some(h.lines.clone());
                }
            }
            self.held.push_back(h);
        }
    }

    /// Commits pass `ui/commit-before` listeners (if any) before they reach scrollback.
    pub(super) fn route_commit(
        &mut self,
        commit: Vec<Line>,
        ext_count: usize,
        committed_before: usize,
        committed_after: usize,
        partial_slice: Option<(usize, usize, usize)>,
    ) -> Vec<Line> {
        if !commit.is_empty() {
            let hooked = self.host.kernel.listener_count("ui/commit-before") > 0;
            if hooked || !self.held.is_empty() {
                self.held_seq += 1;
                let id = self.held_seq;
                let ready = if hooked { None } else { Some(commit.clone()) };
                if hooked {
                    self.spawn_commit_before(id, &commit);
                }
                self.held.push_back(HeldCommit {
                    id,
                    ext_count,
                    committed_before,
                    committed_after,
                    partial_slice,
                    lines: commit,
                    ready,
                });
            } else {
                self.after_commit(&commit);
                return commit;
            }
        }
        let mut out = vec![];
        while self.held.front().is_some_and(|h| h.ready.is_some()) {
            out.extend(self.held.pop_front().and_then(|h| h.ready).unwrap_or_default());
        }
        if !out.is_empty() {
            self.after_commit(&out);
        }
        out
    }

    /// `ui/commit-before` answered: unchanged lines keep their styles, rewritten or added ones
    /// are untrusted text (SGR colors parsed, every other escape removed).
    pub(in crate::app) fn commit_ready(&mut self, id: u64, lines: Option<Vec<String>>) {
        let Some(h) = self.held.iter_mut().find(|h| h.id == id) else { return };
        h.ready = Some(match lines {
            None => h.lines.clone(),
            Some(texts) => texts
                .iter()
                .enumerate()
                .map(|(i, t)| match h.lines.get(i) {
                    Some(l) if l.plain() == *t => l.clone(),
                    _ => mare_shared::ansi::sgr_line(&mare_shared::ansi::sanitize(t, true), Style::default()),
                })
                .collect(),
        });
    }

    fn after_commit(&self, lines: &[Line]) {
        if self.host.kernel.listener_count("ui/commit-after") > 0 {
            let texts: Vec<String> = lines.iter().map(Line::plain).collect();
            self.emit("ui/commit-after", serde_json::json!({ "lines": texts }));
        }
    }

    /// Everything still held, in order (exit: nothing may be lost).
    pub(in crate::app) fn drain_held(&mut self) -> Vec<Line> {
        self.held.drain(..).flat_map(|h| h.ready.unwrap_or(h.lines)).collect()
    }

    /// Take back every commit still held: none of it was written, so its blocks count as
    /// uncommitted again. Returns the held external output, which no block backs, anchored at the
    /// block it stood above.
    pub(super) fn uncommit_held(&mut self) -> Vec<(usize, Line)> {
        let mut external = Vec::new();
        for h in std::mem::take(&mut self.held).into_iter().rev() {
            if let Some((idx, before, _)) = h.partial_slice
                && let Some(b) = self.blocks.get_mut(idx)
                && b.partial > before
            {
                b.partial = before;
                b.sc = Default::default();
                b.sc.rewidth(before);
            }
            self.committed = h.committed_before;
            external.splice(0..0, h.lines.into_iter().take(h.ext_count).map(|l| (h.committed_before, l)));
        }
        external
    }

    pub(super) fn reflow_policy(&self) -> (mare_tui::reflow::ReflowMode, usize) {
        let cfg = self.host.kernel.config();
        let mode = cfg
            .pointer("/terminal/reflow/mode")
            .and_then(|v| v.as_str())
            .and_then(mare_tui::reflow::ReflowMode::parse)
            .unwrap_or_default();
        let configured_cap = cfg.pointer("/terminal/reflow/max_rows").and_then(|v| v.as_u64()).map(|n| n as usize);
        let cap = mare_tui::reflow::resolve_max_rows(configured_cap, self.reflow_cap);
        (mode, cap)
    }

    /// Resize reflow: re-render committed history at the current width from
    /// the in-memory records, clear the terminal's scrollback and screen, and replay all of it
    /// (up to the terminal's row cap). A streaming block's committed part is recomputed from its
    /// committed *source position*, not the old row count.
    pub(in crate::app) fn rebuild_history(&mut self) {
        self.rebuild_history_with_mode(mare_tui::reflow::RebuildTrigger::Force);
    }

    /// Debounced rebuild triggered by [`ReflowState::take_due`]: honors `terminal.reflow.mode`
    /// on width resizes and background content updates, and forces full replay on explicit user
    /// view toggles (`Ctrl+O`, `/show-reasoning`).
    pub(in crate::app) fn rebuild_history_from_reflow(&mut self) {
        self.rebuild_history_with_mode(self.reflow.last_rebuild_trigger());
    }

    fn rebuild_history_with_mode(&mut self, trigger: mare_tui::reflow::RebuildTrigger) {
        if self.is_fullscreen() {
            return;
        }
        // Merge any un-flushed staged replay's trigger priority before computing `preserve_scrollback`
        // so a lower-priority debounced rebuild never downgrades a pending Force replay.
        let trigger = self.renderer.pending_replay_trigger().map_or(trigger, |staged| staged.max(trigger));
        let force_replay = trigger == mare_tui::reflow::RebuildTrigger::Force;
        if self.transcript.is_open() {
            // Never emit CSI 3J or main-screen history while the alternate-screen overlay is active.
            self.transcript.frame.clear();
            self.reflow.requeue(trigger, app_now());
            return;
        }
        let (mode, configured_cap) = self.reflow_policy();
        let preserve_only = !force_replay && mode == mare_tui::reflow::ReflowMode::Preserve;
        let visible_tail_cap = self.renderer.visible_history_rows();
        let cap = if preserve_only { visible_tail_cap } else { configured_cap };
        // In `auto` mode, if `configured_cap < visible_tail_cap` (e.g. `max_rows = 2` on a 24-row
        // terminal), we must still collect at least `visible_tail_cap` rows before falling back to
        // preserve-mode viewport replay so `replay_visible_bytes` never wipes the upper viewport.
        let collect_cap = if preserve_only {
            visible_tail_cap
        } else if !force_replay && mode == mare_tui::reflow::ReflowMode::Auto {
            configured_cap.max(visible_tail_cap)
        } else {
            cap
        };
        // the scrollback can't be redrawn: its pictures are waited for, not reserved
        let _images = mare_tui::image::blocking();
        let theme = self.theme();
        let w = self.width.max(10);
        // Blocks still sitting in `self.held` have not cleared `ui/commit-before` yet and stay in
        // the live area until `CommitReady`; skip them here so they are neither bypassed nor
        // committed twice.
        let replay_committed =
            self.held.iter().map(|h| h.committed_before).min().unwrap_or(self.committed).min(self.committed);
        if self.committed < self.blocks.len() && replay_committed == self.committed {
            let b = &mut self.blocks[self.committed];
            if b.partial > 0 {
                b.rewidth_partial(w, &theme);
            }
        }
        let (expand, show_reasoning) = (Expand::View(self.expand_all), self.show_reasoning);
        let expand_key = self.editor_action_key("toggle-expand");
        let tail_partial = if replay_committed == self.committed
            && self.committed < self.blocks.len()
            && self.blocks[self.committed].partial > 0
        {
            let idx = self.committed;
            let held_partial = self
                .held
                .iter()
                .filter_map(|h| h.partial_slice)
                .filter(|(bi, _, _)| *bi == idx)
                .map(|(_, p, _)| p)
                .min();
            let p = held_partial.map_or(self.blocks[idx].partial, |hp| hp.min(self.blocks[idx].partial));
            if p > 0 {
                let mut r =
                    self.blocks[idx].render(w, &theme, 0, expand, show_reasoning, expand_key.as_deref(), &self.ui.i18n);
                r.truncate(p);
                Some((idx, r))
            } else {
                None
            }
        } else {
            None
        };
        let mut total_rows = tail_partial.as_ref().map_or(0, |(idx, r)| r.len() + usize::from(*idx > 0));
        let mut chunks: Vec<(usize, Vec<Line>)> = Vec::new();
        let mut truncated = false;
        let _vp = mare_tui::image::viewport_rows(self.height.saturating_sub(1).max(1));
        for idx in (0..replay_committed).rev() {
            if total_rows >= collect_cap {
                if total_rows >= cap {
                    truncated = true;
                }
                break;
            }
            // Historical image payloads are materialized only for the current visible tail.
            // Ctrl+T has its own observable viewport for older rows.
            let r = if !self.blocks[idx].has_images(expand, show_reasoning) {
                self.blocks[idx].render(w, &theme, 0, expand, show_reasoning, expand_key.as_deref(), &self.ui.i18n)
            } else {
                let measured = {
                    let _measure = mare_tui::image::measure_only();
                    self.blocks[idx].render(w, &theme, 0, expand, show_reasoning, expand_key.as_deref(), &self.ui.i18n)
                };
                if total_rows < self.height {
                    let _window = mare_tui::image::window(
                        measured.len().saturating_sub(self.height - total_rows),
                        measured.len(),
                    );
                    self.blocks[idx].render(w, &theme, 0, expand, show_reasoning, expand_key.as_deref(), &self.ui.i18n)
                } else {
                    measured
                }
            };
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
            total_rows += r.len() + usize::from(idx > 0);
            chunks.push((idx, r));
        }
        if total_rows > cap {
            truncated = true;
        }
        let preserve_scrollback =
            preserve_only || (!force_replay && mode == mare_tui::reflow::ReflowMode::Auto && truncated);
        let target_cap = if preserve_scrollback { visible_tail_cap } else { cap };
        let mut rows = Vec::with_capacity(total_rows.min(target_cap));
        let mut to_drop = total_rows.saturating_sub(target_cap);
        for (idx, r) in chunks.into_iter().rev() {
            if idx > 0 {
                if to_drop > 0 {
                    to_drop -= 1;
                } else {
                    rows.push(Line::empty());
                }
            }
            if to_drop >= r.len() {
                to_drop -= r.len();
            } else if to_drop > 0 {
                rows.extend(r.into_iter().skip(to_drop));
                to_drop = 0;
            } else {
                rows.extend(r);
            }
        }
        if let Some((idx, r)) = tail_partial {
            if idx > 0 {
                if to_drop > 0 {
                    to_drop -= 1;
                } else {
                    rows.push(Line::empty());
                }
            }
            if to_drop >= r.len() {
                // dropped
            } else if to_drop > 0 {
                rows.extend(r.into_iter().skip(to_drop));
            } else {
                rows.extend(r);
            }
        }
        mare_tui::image::strip_clipped_raw_images(&mut rows);
        self.renderer.stage_replay_with_trigger(&rows, preserve_scrollback, trigger);
        self.invalidate_cpr();
        self.sync_position_known();
        self.emit("ui/reflow", serde_json::json!({ "rows": rows.len(), "preserved": preserve_scrollback }));
    }
}
