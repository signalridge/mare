//! The live area's rows: captured external output, finished and streaming blocks committed to
//! scrollback, the live blocks, the working indicator and the editor region.

use crate::app::*;

impl App {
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
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let label = mare_shared::bindings::key_label(key);
        Some(if self.in_tmux && key == "ctrl+b" {
            tx.trf("{key} {key} to run in background (tmux prefix)", &[("key", &label)])
        } else {
            tx.trf("{key} to run in background", &[("key", &label)])
        })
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

    pub(super) fn commit_finished_blocks(&mut self, commit: &mut Vec<Line>, w: usize, theme: &Theme, frame: usize) {
        let expand_key = self.editor_action_key("toggle-expand");
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            // a picture still being prepared: the block stays live (rows reserved) until it's
            // ready, or until the wait limit turns it into text
            let (block, expand, show_reasoning) =
                (&mut self.blocks[idx], Expand::View(self.expand_all), self.show_reasoning);
            let (lines, settled) = self.image_hold.draw(block.id, mare_tui::render::clock_now(), || {
                block.render_tail(
                    w,
                    theme,
                    frame,
                    expand,
                    show_reasoning,
                    self.height,
                    expand_key.as_deref(),
                    &self.ui.i18n,
                )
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
    pub(super) fn commit_streaming_block(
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
        let lines = b.render_from(w, theme, frame, skip, show_reasoning, &self.ui.i18n);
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

    pub(super) fn append_live_blocks(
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
                            Expand::View(self.expand_all),
                            self.show_reasoning,
                            self.height,
                            expand_key.as_deref(),
                            &self.ui.i18n,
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
    pub(super) fn append_working_indicator(
        &self,
        live: &mut Vec<Line>,
        w: usize,
        theme: &Theme,
        frame: usize,
    ) -> Option<usize> {
        let stopping = self.stopping();
        if !stopping && self.working.is_none() {
            return None;
        }
        let working_row = live.len();
        let now = mare_tui::render::clock_now();
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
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
                tx.tr("stopping… (Ctrl+C again to force)").into_owned()
            } else {
                let mut extra = vec![format!("{secs}s")];
                if let Some(d) = detail {
                    extra.push(d.to_string());
                }
                if let Some(key) = interrupt_key {
                    extra.push(tx.trf("{key} to interrupt", &[("key", &key)]));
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

    pub(super) fn append_editor(
        &self,
        w: usize,
        theme: &Theme,
        max_height: Option<usize>,
    ) -> (Vec<Line>, (usize, usize)) {
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder.clone().unwrap_or_else(|| {
                let hints = [("steer", tx.tr("steer now")), ("interrupt", tx.tr("interrupt"))]
                    .into_iter()
                    .filter_map(|(action, description)| {
                        self.editor_action_key(action).map(|key| format!("{key} {description}"))
                    })
                    .collect::<Vec<_>>();
                if hints.is_empty() {
                    tx.tr("Queue a message…").into_owned()
                } else {
                    tx.trf("Queue a message… ({hints})", &[("hints", &hints.join(" · "))])
                }
            })
        } else {
            let own = self.editor_suggestion.clone().or_else(|| self.editor_placeholder.clone());
            own.unwrap_or_else(|| tx.tr("Ask mare anything… (@ files, / commands, ? keys)").into_owned())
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
}
