//! Per-frame composition: live area, modals, cards, status bar.

use super::notices::icon_for;
use super::selection::highlight_selection;
use crate::app::*;
use mare_shared::layout::{RegionLines, StackRegion, clip_regions};

impl App {
    pub(super) fn modal_has_animation(&self) -> bool {
        match self.modal.as_ref() {
            Some(Modal::Select { kind, .. }) if kind == "confirm" => self.confirm_has_anim.get(),
            Some(m) => m.has_animation(),
            None => false,
        }
    }

    pub(in crate::app) fn animating(&self) -> bool {
        if self.transcript.is_open() {
            return !self.reduce_motion && (self.transcript_has_visible_animation() || self.modal_has_animation());
        }
        self.working.is_some()
            || self.stopping()
            || (!self.reduce_motion
                && (self.blocks[self.committed..].iter().any(|b| b.has_animation(self.expand_all))
                    || self.widgets.iter().any(|((slot, _, _), w)| {
                        w.has_anim
                            && match slot.as_str() {
                                "above-editor" => !self.layout.is_hidden(StackRegion::AboveEditor),
                                "below-editor" => !self.layout.is_hidden(StackRegion::BelowEditor),
                                _ => true,
                            }
                    })
                    || self.status.values().any(|s| s.has_anim)
                    || self.modal_has_animation()))
    }

    /// SPEC §6.8.1 row 4b (Kimi `shell-run.ts` "ctrl+b to run in background"): under a running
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
            "ctrl+b ctrl+b to run in background (tmux prefix)".into()
        } else {
            format!("{key} to run in background")
        })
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
        if self.transcript.is_open() {
            return self.render_transcript();
        }
        let theme = self.theme();
        let w = self.width.max(10);
        let frame = self.anim_frame();

        // 0. captured external output: at most 8 lines a frame, above everything else
        let mut commit = self.take_external_output(&theme);

        // 1. commit finished leading blocks & streaming answer into scrollback
        self.commit_finished_blocks(&mut commit, w, &theme, frame);
        let mut stream_rows = self.commit_streaming_block(&mut commit, w, &theme, frame);

        // 1c. `ui/commit:before` may rewrite or append to the lines (held until it answers;
        //     they stay visible in the live area meanwhile, and commits keep their order)
        let commit = self.route_commit(commit);

        // 2. stacked regions in configured order (`ui.layout`)
        // notifications: expire old cards (drawn later in overlay z-order)
        self.notices.expire();
        // the interrupted work has stopped: the next Ctrl+C is a normal one again
        if self.interrupted.is_some() && !self.stopping() {
            self.interrupted = None;
        }
        let max_h = self.height.saturating_sub(1).max(4);
        let order = self.layout.order.clone();
        let mut regions: Vec<RegionLines> = Vec::with_capacity(order.len());
        let mut live_stream_end = 0usize;
        for kind in order {
            let mut lines = Vec::new();
            let mut region_cursor = None;
            match kind {
                StackRegion::Live => {
                    live_stream_end = self.append_live_blocks(&mut lines, stream_rows.take(), w, &theme, frame);
                }
                StackRegion::Working => {
                    if !self.layout.is_hidden(StackRegion::Working) {
                        self.append_working_indicator(&mut lines, w, &theme, frame);
                    }
                }
                StackRegion::AboveEditor => {
                    if !self.layout.is_hidden(StackRegion::AboveEditor) {
                        for ((slot, _, _), item) in &self.widgets {
                            if slot == "above-editor" {
                                lines.extend(render_node(&item.node, w, &theme, frame));
                            }
                        }
                        if let Some(mh) = self.layout.max_height(StackRegion::AboveEditor) {
                            lines.truncate(mh);
                        }
                    }
                }
                StackRegion::BelowEditor => {
                    if !self.layout.is_hidden(StackRegion::BelowEditor) {
                        for ((slot, _, _), item) in &self.widgets {
                            if slot == "below-editor" {
                                lines.extend(render_node(&item.node, w, &theme, frame));
                            }
                        }
                        if let Some(mh) = self.layout.max_height(StackRegion::BelowEditor) {
                            lines.truncate(mh);
                        }
                    }
                }
                StackRegion::Completion => {
                    self.append_completion_popup(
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

        // 3. height-insufficient clipping: `live` -> slots -> `working` -> `status` non-`keep`
        //    -> `editor` (keeping at least the cursor row)
        clip_regions(&mut regions, max_h, &mut live_stream_end, || self.status_line(w, &theme, frame, true));

        let mut live: Vec<Line> = vec![];
        let mut stream_end = 0usize;
        let mut working_row: Option<usize> = None;
        let mut editor_top = 0usize;
        let mut cursor: Option<(usize, usize)> = None;
        for r in regions {
            let start = live.len();
            match r.kind {
                StackRegion::Live => stream_end = start + live_stream_end.min(r.lines.len()),
                StackRegion::Working if !r.lines.is_empty() => working_row = Some(start),
                StackRegion::Editor => {
                    editor_top = start;
                    if self.modal.is_none()
                        && let Some((cr, cc)) = r.cursor
                    {
                        cursor = Some((start + cr, cc));
                    }
                }
                _ => {}
            }
            live.extend(r.lines);
        }

        // 4. overlays in fixed z-order: `which-key` < `notices` < `modal` (overlays do not
        //    change stacked region heights)
        let set = frame::BorderSet::named(&theme.border);
        let mut pop_top = None;
        if let Some((wk_box, _wk_w)) = self.which_key_box(w, &theme, set) {
            pop_top = overlay_popup(&mut live, &wk_box, None, w, &mut editor_top, max_h, &mut cursor);
        }

        let (boxed, pop_cursor, _pop_w) = self.modal_box(w, max_h, &theme, frame);
        if !boxed.is_empty() {
            if editor_top < boxed.len() {
                let extra = (boxed.len() - editor_top).min(max_h.saturating_sub(live.len()));
                for _ in 0..extra {
                    live.insert(editor_top, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            pop_top = Some(editor_top.saturating_sub(boxed.len()).min(live.len().saturating_sub(boxed.len())));
        }

        let layout = NoticeLayout { stream_end, pop_top, working_row, editor_top, max_h };
        self.flush_component_notices();
        let notice_pad = self.overlay_notices(&mut live, Some(layout), w, &theme, set, &mut cursor);
        editor_top += notice_pad;

        if !boxed.is_empty() {
            overlay_popup(&mut live, &boxed, pop_cursor, w, &mut editor_top, max_h, &mut cursor);
        }
        if live.len() > max_h {
            let cut = live.len() - max_h;
            live.drain(..cut);
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        // select mode: keep what's drawn (the text to copy) and where it sits on screen; the
        // selection shows in reverse video
        let drawn = self.select.sel.map(|sel| {
            let drawn = live.clone();
            if let Some((a, b)) = sel.range() {
                highlight_selection(&mut live, a, b, w);
            }
            drawn
        });
        self.renderer.draw(&commit, &live, cursor);
        if let Some(drawn) = drawn {
            // the live area's top row: known from the startup probe; else it sits at the bottom
            // of a filled screen
            let top = self.renderer.top().unwrap_or_else(|| self.height.saturating_sub(live.len()) + 1);
            self.select.record(drawn, top);
        }
    }

    fn take_external_output(&mut self, theme: &Theme) -> Vec<Line> {
        let mut commit = vec![];
        let ext = mare_tui::capture::take_frame();
        if !ext.is_empty() {
            let base = theme.fg("dim");
            commit.extend(ext.iter().map(|t| mare_shared::ansi::sgr_line(t, base)));
            let plain: Vec<String> = ext.iter().map(|t| mare_shared::ansi::sanitize(t, false)).collect();
            self.emit("ui/external_output", serde_json::json!({ "lines": plain }));
        }
        commit
    }

    fn commit_finished_blocks(&mut self, commit: &mut Vec<Line>, w: usize, theme: &Theme, frame: usize) {
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            // a picture still being prepared: the block stays live (rows reserved) until it's
            // ready, or until the wait limit turns it into text (SPEC §6.5.1)
            let (block, expand_all) = (&mut self.blocks[idx], self.expand_all);
            let (lines, settled) = self
                .image_hold
                .draw(block.id, Instant::now(), || block.render_tail(w, theme, frame, expand_all, self.height));
            if !settled {
                break;
            }
            if partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            commit.extend(lines.into_iter().skip(partial));
            // drop streaming caches of committed blocks to save memory
            // scrollback holds the final text; keep only the source (Ctrl+T re-renders on demand)
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
            self.committed += 1;
        }
    }

    /// A streaming answer: its finished top-level blocks move into scrollback while it streams
    /// (the last block stays live — the next line may still change it); rows are paced by Codex's
    /// adaptive chunking: one per frame, or the whole backlog under a burst (SPEC §6.4.1 流式 Markdown).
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
        let now = Instant::now();
        let b = &mut self.blocks[idx];
        if b.finished || b.node.is_some() || b.expanded.is_some() || b.kind != "assistant" || b.md.is_none() {
            return None;
        }
        let skip = b.partial;
        let waited = mare_tui::image::waited();
        let lines = b.render_from(w, theme, frame, skip);
        let (stable, src) = b.md.as_ref().map(|m| (m.stable_lines(), m.stable_src())).unwrap_or((0, 0));
        b.sc.sync_from(&lines, skip, stable, src, now);
        // nothing moves to the scrollback while a picture in it is being prepared
        let rows = if mare_tui::image::waited() == waited { b.sc.tick(now) } else { vec![] };
        if !rows.is_empty() {
            if b.partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            commit.extend(rows);
            b.partial = b.sc.drained;
        }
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
                    self.blocks[i].render_tail(w, theme, frame, self.expand_all, self.height).into_iter().skip(partial),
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

    /// Working indicator: "esc to interrupt"; once interrupted and until it has stopped, how to
    /// force the stop instead (SPEC §6.8.1). Returns its row so notification cards never cover it.
    fn append_working_indicator(&self, live: &mut Vec<Line>, w: usize, theme: &Theme, frame: usize) -> Option<usize> {
        let working_row = (self.stopping() || self.working.is_some()).then_some(live.len());
        if self.stopping() {
            live.push(Line::new(vec![
                Span::styled(format!("{} ", spinner_glyph(theme, frame)), theme.fg("MareSpinner")),
                Span::styled(STOP_HINT, theme.fg("dim")),
            ]));
        } else if let Some((label, detail, started, background)) = &self.working {
            let secs = started.elapsed().as_secs();
            let bg = self.background_hint(*background);
            // a plugin's `mare.ui.Working:render` draws it (animated by the core); without one,
            // the built-in line
            let still = frame == STATIC_FRAME;
            if let Some(n) = self.working_node(label, detail.as_deref(), secs, bg.as_slice(), still, theme) {
                live.extend(render_node(&n, w, theme, frame).into_iter().take(1));
            } else {
                let mut l = Line::new(vec![
                    Span::styled(format!("{} ", spinner_glyph(theme, frame)), theme.fg("MareSpinner")),
                    Span::styled(format!("{label}…"), theme.fg("MareSpinner")),
                ]);
                let mut extra = vec![format!("{secs}s")];
                if let Some(d) = detail {
                    extra.push(d.clone());
                }
                extra.push("esc to interrupt".into());
                if let Some(h) = bg {
                    extra.push(h);
                }
                l.push(Span::styled(format!(" ({})", extra.join(" · ")), theme.fg("dim")));
                live.push(l);
            }
        }
        working_row
    }

    /// Completion popup: Lua `mare.ui.CompletionPopup:render(p)` with generic `Fallback::Frame` + `Fallback::Lines`.
    fn append_completion_popup(&self, live: &mut Vec<Line>, w: usize, theme: &Theme, max_height: Option<usize>) {
        let Some(c) = &self.completion.popup else {
            *self.component_caches.completion_popup.borrow_mut() = None;
            return;
        };
        if c.items.is_empty() {
            return;
        }
        let cw = w.min(72);
        let cap = max_height.map(|mh| mh.saturating_sub(2).max(1)).unwrap_or(10);
        let height = c.items.len().min(10).min(cap);
        let commands = c.items.first().is_some_and(|i| i.insert.starts_with('/'));
        let files = c.items.first().is_some_and(|i| i.insert.starts_with('@') || i.label.contains('/'));
        let title = if commands {
            "Commands"
        } else if files {
            "Files"
        } else {
            "Completions"
        };
        let items_json: Vec<serde_json::Value> = c
            .items
            .iter()
            .map(|it| {
                serde_json::json!({
                    "label": it.label,
                    "detail": it.detail,
                    "hint": it.hint,
                    "icon": it.icon,
                    "style": it.style,
                })
            })
            .collect();
        if let Some(boxed) = self.completion_popup_lines(
            title,
            commands,
            &items_json,
            c.selected,
            cw,
            height,
            max_height,
            theme,
            STATIC_FRAME,
        ) {
            live.extend(boxed);
            return;
        }
        let fb_lines: Vec<Line> = c
            .items
            .iter()
            .enumerate()
            .skip(c.selected.saturating_sub(height.saturating_sub(1)))
            .take(height)
            .map(|(i, it)| {
                let marker = if i == c.selected {
                    mare_tui::fallback::Fallback::CHOICE_MARKER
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
        let fb = mare_tui::fallback::Fallback::frame(
            vec![Span::styled(title, theme.style("MareTitle"))],
            "MareBorder",
            vec![mare_tui::fallback::Fallback::lines(fb_lines)],
        );
        let mut boxed = mare_tui::fallback::render(&fb, cw, theme);
        if let Some(mh) = max_height {
            boxed.truncate(mh);
        }
        live.extend(boxed);
    }

    /// Which-key popup: Lua `mare.ui.WhichKey:render(p)` with `Fallback::Frame` + `Fallback::Lines`.
    pub(in crate::app) fn which_key_box(
        &self,
        w: usize,
        theme: &Theme,
        _set: frame::BorderSet,
    ) -> Option<(Vec<Line>, usize)> {
        if self.modal.is_some() {
            return None;
        }
        let Some((p, focus)) = self.pending_prefix.as_ref() else {
            *self.component_caches.which_key.borrow_mut() = None;
            return None;
        };
        let ed_chain;
        let chain: Vec<&str> = match focus {
            KeyFocus::Editor => {
                ed_chain = self.current_editor_chain();
                ed_chain.iter().map(String::as_str).collect()
            }
            KeyFocus::Transcript => self.transcript_chain(),
            KeyFocus::Select => vec!["select"],
        };
        let prefix = format!("{p} ");
        let next: Vec<(String, String)> = self
            .keymap
            .bindings_in_chain(&chain)
            .into_iter()
            .filter_map(|(k, a)| k.strip_prefix(&prefix).map(|rest| (rest.to_string(), a)))
            .collect();
        let pop_w = w.saturating_sub(4).clamp(20, 48);
        if let Some(res) = self.which_key_lines(p, &next, pop_w, theme, STATIC_FRAME) {
            return Some(res);
        }
        let rows: Vec<Line> = next
            .iter()
            .map(|(k, a)| {
                Line::new(vec![
                    Span::styled(format!("{k:<8}"), theme.style("MareKeyHint")),
                    Span::styled(
                        if a.starts_with("fn:") { "(lua function)".to_string() } else { a.clone() },
                        theme.fg("MareMuted"),
                    ),
                ])
            })
            .collect();
        let fb = mare_tui::fallback::Fallback::frame(
            vec![Span::styled(p.clone(), theme.style("MareTitle"))],
            "MareBorderActive",
            vec![mare_tui::fallback::Fallback::lines(rows)],
        );
        Some((mare_tui::fallback::render(&fb, pop_w, theme), pop_w))
    }

    fn append_editor(&self, w: usize, theme: &Theme, max_height: Option<usize>) -> (Vec<Line>, (usize, usize)) {
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder
                .clone()
                .unwrap_or_else(|| "Steer the agent… (alt+enter: queue follow-up)".into())
        } else {
            self.editor_placeholder.clone().unwrap_or_else(|| "Ask mare anything… (@ files, / commands, ? keys)".into())
        };
        // shell mode (SPEC §6.8, Claude Code bash mode; the look comes from the plugin that owns
        // it): `!` on an empty input enters it; the marks become the prompt (`! ` / `!! `)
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
            self.editor.is_empty(),
        );
        let content_max = match max_height {
            Some(mh) if mh >= 3 => mh - 2,
            Some(_) => 1,
            None => (self.height / 3).max(3),
        };
        let (prompt, placeholder, border_color, prompt_style, placeholder_style) = match chrome {
            Some(c) => (c.prompt, c.placeholder, c.border, c.prompt_style, c.placeholder_style),
            None => (prompt, placeholder, border_color, None, None),
        };
        let opts = EditorRenderOpts {
            prompt,
            placeholder,
            max_height: content_max,
            border_color,
            prompt_style,
            placeholder_style,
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

    /// Notification cards at the right of the live area, newest at the top (Yazi notify). With
    /// a popup open a card never covers it and never grows the live area; deferred cards wait
    /// without expiring until the popup closes.
    /// Notification cards at the right of the live area (or transcript when `layout` is `None`),
    /// newest at the top (Yazi notify). Deferred cards wait without expiring until room returns.
    pub(super) fn overlay_notices(
        &mut self,
        live: &mut Vec<Line>,
        layout: Option<NoticeLayout>,
        w: usize,
        theme: &Theme,
        set: frame::BorderSet,
        cursor: &mut Option<(usize, usize)>,
    ) -> usize {
        if self.notices.is_empty() {
            return 0;
        }
        if layout.is_none() && (self.modal.is_some() || live.len() <= 2) {
            self.notices.defer(Instant::now());
            return 0;
        }
        let budget = match &layout {
            Some(l) => l.pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(l.max_h))),
            None => Some(live.len() - 2),
        };
        let covering_budget =
            layout.as_ref().and_then(|l| (l.stream_end > 0).then(|| l.max_h.saturating_sub(live.len())));
        let mut covering = false;
        let mut deferred = false;
        let cw = (w / 2).clamp(24, 44).min(w).max(6);
        let mut cards: Vec<(usize, Line)> = vec![];
        for (text, level, _) in self.notices.iter().rev() {
            let is_first = self.notices.is_first_card(text);
            let (style, name, icon_key) = alert_style_keys(level);
            let icon = icon_for(theme, icon_key);
            let (card_w, max_rows) = box_fit_metrics(text, is_first, w, cw);
            let (x, card) = if let Some(lines) =
                self.notice_card_lines(text, level, icon, name, style, is_first, card_w, max_rows, theme, STATIC_FRAME)
            {
                (w.saturating_sub(card_w), lines)
            } else {
                build_notice_card(text, level, is_first, w, cw, theme, set)
            };
            let covers = x < w / 2;
            if budget.is_some_and(|b| cards.len() + card.len() > b)
                || covers && covering_budget.is_some_and(|b| cards.len() + card.len() > b)
            {
                deferred = true;
                break;
            }
            covering |= covers;
            cards.extend(card.into_iter().map(|l| (x, l)));
        }
        let mut extra = 0;
        let start_row = match layout {
            Some(layout) => {
                let room = if covering && layout.stream_end > 0 {
                    0
                } else {
                    layout.pop_top.unwrap_or(layout.editor_top).min(layout.working_row.unwrap_or(usize::MAX))
                };
                if room < cards.len() {
                    extra = (cards.len() - room).min(layout.max_h.saturating_sub(live.len()));
                    for _ in 0..extra {
                        live.insert(0, Line::empty());
                    }
                    *cursor = cursor.map(|(r, c)| (r + extra, c));
                }
                0
            }
            None => 1,
        };
        for (i, (x, c)) in cards.iter().take(live.len().saturating_sub(start_row)).enumerate() {
            live[start_row + i] = overlay_line(&live[start_row + i], *x, c);
        }
        if deferred {
            let now = Instant::now();
            self.notices.defer(now);
        }
        extra
    }

    pub(super) fn status_line(&self, w: usize, theme: &Theme, frame: usize, drop_non_keep: bool) -> Line {
        // an overlay is open: the status bar becomes its key hints (lazygit options bar)
        let mut hints: Vec<(String, String)> =
            self.modal_hints().into_iter().map(|(k, d)| (k, d.to_string())).collect();
        // a select's extra action keys (`mare.ui.select{keys=…}`), before "cancel"
        if let Some(Modal::Select { keys, searching: false, .. }) = &self.modal {
            let at = hints.iter().position(|(_, d)| d == "cancel").unwrap_or(hints.len());
            for (i, (c, label)) in keys.iter().enumerate() {
                hints.insert(at + i, (key_name(*c), if label.is_empty() { "action".into() } else { label.clone() }));
            }
        }
        if !hints.is_empty() {
            // the Lua component `mare.ui.KeyHints` (cached per hint set); generic Lines fallback
            if let Some(l) = self.hints_line(&hints, theme) {
                return truncate_line(&l, w);
            }
            let mut l = Line::new(vec![Span::raw(" ")]);
            for (i, (k, d)) in hints.iter().enumerate() {
                if i > 0 {
                    l.push(Span::styled(" │ ", theme.fg("MareSubtle")));
                }
                l.push(Span::styled(k.clone(), theme.style("MareKeyHint")));
                l.push(Span::styled(format!(" {d}"), theme.fg("MareDim")));
            }
            return truncate_line(&l, w);
        }
        let sep = Span::styled(" · ", theme.fg("subtle"));
        let mut left: Vec<Span> = vec![Span::raw("  ")];
        let mut right: Vec<Span> = vec![];
        // the left segments flagged `keep` (the permission-mode badge): whole when narrow
        let mut badge_end = 0;
        for ((align, _, _, _), seg) in &self.status {
            let (n, keep) = (&seg.node, seg.keep);
            if drop_non_keep && !keep {
                continue;
            }
            let spans: Vec<Span> =
                render_node(n, w, theme, frame).into_iter().next().map(|l| l.spans).unwrap_or_default();
            if spans.is_empty() {
                continue;
            }
            let target = if align == "right" { &mut right } else { &mut left };
            if target.len() > 1 || (align == "right" && !target.is_empty()) {
                target.push(sep.clone());
            }
            target.extend(spans);
            if align != "right" && keep {
                badge_end = left.len();
            }
        }
        if !drop_non_keep && self.startup.error.is_some() {
            left.push(sep.clone());
            left.push(Span::styled("Startup blocked", theme.fg("dim")));
        }
        if !drop_non_keep && let Some(h) = &self.hint {
            left.push(sep.clone());
            left.push(Span::styled(h.clone(), theme.fg("dim")));
        }
        let lw: usize = left.iter().map(Span::width).sum();
        let rw: usize = right.iter().map(Span::width).sum();
        if lw + rw + 2 < w {
            let mut l = Line::new(left);
            l.push(Span::raw(" ".repeat(w - lw - rw - 1)));
            for s in right {
                l.push(s);
            }
            return truncate_line(&l, w);
        }
        // too narrow (Codex `footer.rs` keeps its mode indicator): the mode badge stays whole,
        // the rest of the left side gives way first, then the right side is cut at its end
        let rest = left.split_off(badge_end.min(left.len()));
        let bw: usize = left.iter().map(Span::width).sum();
        let mut l = Line::new(left);
        let rest_room = w.saturating_sub(bw + rw + 1);
        if rest_room >= 6 {
            l.spans.extend(truncate_line(&Line::new(rest), rest_room).spans);
        }
        let used = l.width();
        let room = w.saturating_sub(used + 1);
        if room >= 4 && !right.is_empty() {
            let r = truncate_line(&Line::new(right), room);
            l.push(Span::raw(" ".repeat(w - used - r.width())));
            l.spans.extend(r.spans);
        }
        truncate_line(&l, w)
    }
}

/// How a select action key is shown: `d`, or `^D` for a Ctrl key (kept as a control character).
fn key_name(c: char) -> String {
    match c {
        '\t' => "Tab".into(),
        c if (c as u32) < 0x20 => format!("^{}", ((c as u8) | 0x40) as char),
        c => c.to_string(),
    }
}

pub(super) struct NoticeLayout {
    stream_end: usize,
    pop_top: Option<usize>,
    working_row: Option<usize>,
    editor_top: usize,
    max_h: usize,
}

fn overlay_popup(
    live: &mut Vec<Line>,
    boxed: &[Line],
    pop_cursor: Option<(usize, usize)>,
    w: usize,
    editor_top: &mut usize,
    max_h: usize,
    cursor: &mut Option<(usize, usize)>,
) -> Option<usize> {
    if boxed.is_empty() {
        return None;
    }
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
    for (i, b) in boxed.iter().take(live.len().saturating_sub(top)).enumerate() {
        live[top + i] = overlay_line(&live[top + i], x, b);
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
        for part in text.lines().take(4) {
            body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
        }
        body
    };
    let first = text.lines().next().unwrap_or_default();
    let max_rows = wrap_line(&Line::raw(expand_tabs(first)), cw.saturating_sub(4).max(1)).len().clamp(1, 5);
    let mut card_w = cw;
    let mut body = body_at(cw);
    while body.len() > max_rows && card_w < w {
        card_w = (card_w + 4).min(w);
        body = body_at(card_w);
    }
    (card_w, max_rows)
}

pub(super) fn build_notice_card(
    text: &str,
    level: &str,
    is_first: bool,
    w: usize,
    cw: usize,
    theme: &Theme,
    _set: frame::BorderSet,
) -> (usize, Vec<Line>) {
    let (style, name, icon_key) = alert_style_keys(level);
    let icon = icon_for(theme, icon_key);
    let cw = cw.max(6);
    let (card_w, max_rows) = box_fit_metrics(text, is_first, w, cw);
    let inner = card_w.saturating_sub(4).max(1);
    let mut body = vec![];
    for part in text.lines().take(4) {
        body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
    }
    body.truncate(max_rows);
    let fb = mare_tui::fallback::Fallback::frame(
        vec![Span::styled(format!("{icon} {name}"), theme.style(style))],
        style,
        vec![mare_tui::fallback::Fallback::lines(body)],
    );
    let x = w.saturating_sub(card_w);
    (x, mare_tui::fallback::render(&fb, card_w, theme))
}
