//! Per-frame composition: live area, modals, cards, status bar.

use super::block::node_has_spinner;
use super::notices::icon_for;
use super::selection::highlight_selection;
use crate::app::*;

impl App {
    pub(in crate::app) fn animating(&self) -> bool {
        self.working.is_some()
            || self.stopping()
            || self.blocks[self.committed..].iter().any(|b| matches!(&b.node, Some(n) if node_has_spinner(n)))
    }

    /// SPEC §6.8.1 row 4b (Kimi `shell-run.ts` "ctrl+b to run in background"): under a running
    /// shell command, the key that moves it to the background. Inside tmux Ctrl+B is the prefix:
    /// tmux passes it on only when pressed twice (prefix, prefix), so the hint says so and names
    /// the conflict.
    fn background_hint(&self, background: bool) -> Option<String> {
        if !background {
            return None;
        }
        let key = *self.keymap.keys_for("background", Layer::Editor).first()?;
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
        let mut commit: Vec<Line> = vec![];
        let ext = mare_tui::capture::take_frame();
        if !ext.is_empty() {
            let base = theme.fg("dim");
            commit.extend(ext.iter().map(|t| mare_shared::ansi::sgr_line(t, base)));
            let plain: Vec<String> = ext.iter().map(|t| mare_shared::ansi::sanitize(t, false)).collect();
            self.emit("ui/external_output", serde_json::json!({ "lines": plain }));
        }

        // 1. commit finished leading blocks into scrollback
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            // a picture still being prepared: the block stays live (rows reserved) until it's
            // ready, or until the wait limit turns it into text (SPEC §6.5.1)
            let (block, expand_all) = (&mut self.blocks[idx], self.expand_all);
            let (lines, settled) = self
                .image_hold
                .draw(block.id, Instant::now(), || block.render_tail(w, &theme, frame, expand_all, self.height));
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

        // 1b. a streaming answer: its finished top-level blocks move into scrollback while it
        //     streams (the last block stays live — the next line may still change it); rows are
        //     paced by Codex's adaptive chunking: one per frame, or the whole backlog under a
        //     burst (SPEC §6.4.1 流式 Markdown)
        // the streaming block's rows from its committed part on, built once per frame and
        // reused for the live area below
        let mut stream_rows: Option<(usize, usize, Vec<Line>)> = None;
        if self.committed < self.blocks.len() {
            let idx = self.committed;
            let now = Instant::now();
            let b = &mut self.blocks[idx];
            if !b.finished && b.node.is_none() && b.expanded.is_none() && b.kind == "assistant" && b.md.is_some() {
                let skip = b.partial;
                let waited = mare_tui::image::waited();
                let lines = b.render_from(w, &theme, frame, skip);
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
                stream_rows = Some((idx, skip, lines));
            }
        }

        // 1c. `ui/commit:before` may rewrite or append to the lines (held until it answers;
        //     they stay visible in the live area meanwhile, and commits keep their order)
        let commit = self.route_commit(commit);

        // 2. live area
        let mut live: Vec<Line> = vec![];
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
                        .render_tail(w, &theme, frame, self.expand_all, self.height)
                        .into_iter()
                        .skip(partial),
                ),
            }
        }
        // the rows above hold the live stream (held commits, the answer and tools still running): a
        // card covering most of a row never overlays them (see the cards below)
        let stream_end = live.len();
        if !live.is_empty() || self.committed > 0 {
            live.push(Line::empty());
        }
        // working indicator: "esc to interrupt"; once interrupted and until it has stopped, how
        // to force the stop instead (SPEC §6.8.1). Its row is remembered: notification cards
        // never cover it (they push the live area up instead)
        let working_row = (self.stopping() || self.working.is_some()).then_some(live.len());
        if self.stopping() {
            live.push(Line::new(vec![
                Span::styled(format!("{} ", spinner_glyph(&theme, frame)), theme.fg("MareSpinner")),
                Span::styled(STOP_HINT, theme.fg("dim")),
            ]));
        } else if let Some((label, detail, started, background)) = &self.working {
            let secs = started.elapsed().as_secs();
            let bg = self.background_hint(*background);
            // a plugin's `mare.ui.Working:render` draws it (animated by the core); without one,
            // the built-in line
            let still = frame == STATIC_FRAME;
            if let Some(n) = self.working_node(label, detail.as_deref(), secs, bg.as_slice(), still, &theme) {
                live.extend(render_node(&n, w, &theme, frame).into_iter().take(1));
            } else {
                let mut l = Line::new(vec![
                    Span::styled(format!("{} ", spinner_glyph(&theme, frame)), theme.fg("MareSpinner")),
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
        for ((slot, _, _), n) in &self.widgets {
            if slot == "above-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        // notifications: expire old cards (drawn later, over the right of the live area)
        self.notices.expire();
        // the interrupted work has stopped: the next Ctrl+C is a normal one again
        if self.interrupted.is_some() && !self.stopping() {
            self.interrupted = None;
        }

        // completion popup: a rounded list with icons, file-type colors (Yazi cmp)
        if let Some(c) = &self.completion.popup
            && !c.items.is_empty()
        {
            let cw = w.min(72);
            let rows: Vec<Line> = c
                .items
                .iter()
                .map(|it| {
                    let mut l = Line::new(vec![]);
                    if let Some(ic) = &it.icon {
                        l.push(Span::styled(
                            format!("{ic} "),
                            it.style.as_deref().map(|s| theme.style(s)).unwrap_or_default(),
                        ));
                    }
                    let st = it.style.as_deref().map(|s| theme.style(s)).unwrap_or_default();
                    l.push(Span::styled(it.label.clone(), st));
                    if let Some(h) = &it.hint {
                        l.push(Span::styled(format!(" {h}"), theme.fg("MareHint")));
                    }
                    if let Some(d) = &it.detail {
                        // item descriptions are muted (dim is for hints, placeholders, versions)
                        l.push(Span::styled(format!("  {d}"), theme.fg("muted")));
                    }
                    l
                })
                .collect();
            let height = rows.len().min(10);
            let (list, scroll) = frame::list_rows(&rows, Some(c.selected), true, height, cw - 4, &theme);
            let mut o = frame::BoxOpts::new(frame::BorderSet::named(&theme.border), theme.style("MareBorder"));
            let commands = c.items.first().is_some_and(|i| i.insert.starts_with('/'));
            o.title = vec![Span::styled(if commands { "Commands" } else { "Files" }, theme.style("MareTitle"))];
            o.footer = Some(format!("{} of {}", c.selected + 1, c.items.len()));
            o.scroll = Some(scroll);
            o.scrollbar_style = theme.style("MareScrollbar");
            live.extend(frame::boxed(&list, cw, &o));
        }

        // Popups (select / confirm / help / input / info) are rounded panels composited over the
        // live area just above the editor (SPEC §6.1, §6.3.1); the area grows if needed.
        let set = frame::BorderSet::named(&theme.border);
        let (mut boxed, pop_cursor, mut pop_w) = self.modal_box(w, &theme, frame);
        // which-key popup: continuations of the pending prefix (Yazi `which`)
        if self.modal.is_none()
            && let Some(p) = &self.pending_prefix
        {
            let prefix = format!("{p} ");
            let next: Vec<(String, String)> = self
                .keymap
                .bindings(Layer::Editor)
                .into_iter()
                .filter_map(|(k, a)| k.strip_prefix(&prefix).map(|rest| (rest.to_string(), a)))
                .collect();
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
            let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
            o.title = vec![Span::styled(p.clone(), theme.style("MareTitle"))];
            pop_w = w.saturating_sub(4).clamp(20, 48);
            boxed = frame::boxed(&rows, pop_w, &o);
        }

        // editor (always drawn; popups sit above it)
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder
                .clone()
                .unwrap_or_else(|| "Steer the agent… (alt+enter: queue follow-up)".into())
        } else {
            self.editor_placeholder.clone().unwrap_or_else(|| "Ask mare anything… (@ files, / commands, ? keys)".into())
        };
        // shell mode (SPEC §6.8, Claude Code bash mode; the look comes from the plugin that owns
        // it): `!` on an empty input enters it; the marks become the prompt (`! ` / `!! `)
        let shell = self.editor.shell_level();
        let style = self.shell_style.as_ref().filter(|_| shell > 0);
        let placeholder = match style {
            None => placeholder,
            Some(s) if shell == 1 => s.placeholder.clone(),
            Some(s) => s.private_placeholder.clone(),
        };
        let opts = EditorRenderOpts {
            prompt: if style.is_some() {
                format!("{} ", "!".repeat(shell as usize))
            } else {
                self.editor_prompt.clone()
            },
            placeholder,
            max_height: (self.height / 3).max(3),
            border_color: match style {
                Some(s) => s.border.clone(),
                None => self.editor_border.clone(),
            },
        };
        let r = self.editor.render(w, &theme, &opts);
        let mut editor_top = live.len();
        let mut cursor: Option<(usize, usize)> =
            if self.modal.is_none() { Some((live.len() + r.cursor.0 as usize, r.cursor.1 as usize)) } else { None };
        live.extend(r.lines);

        // the popup's first row: notification cards stay above it, never over a dialog
        let mut pop_top: Option<usize> = None;
        if !boxed.is_empty() {
            let bw = boxed.iter().map(Line::width).max().unwrap_or(pop_w);
            // grow the live area if there is not enough room above the editor
            if editor_top < boxed.len() {
                let extra = boxed.len() - editor_top;
                for _ in 0..extra {
                    live.insert(editor_top, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            let x = (w.saturating_sub(bw)) / 2;
            let top = editor_top - boxed.len();
            pop_top = Some(top);
            for (i, b) in boxed.iter().enumerate() {
                live[top + i] = overlay_line(&live[top + i], x, b);
            }
            if let Some((cr, cc)) = pop_cursor {
                cursor = Some((top + 1 + cr, x + 2 + cc));
            }
        }
        for ((slot, _, _), n) in &self.widgets {
            if slot == "below-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        // status bar
        live.push(self.status_line(w, &theme, frame));
        let max_h = self.height.saturating_sub(1).max(4);

        // notification cards at the right of the live area, newest at the top (Yazi notify). With
        // a popup open (an approval, a select, a picker) a card never covers it and never grows
        // the live area (that would push the conversation into the scrollback): only the whole
        // cards that fit in the rows already above the popup show, and the rest wait — they
        // don't expire until the popup closes and they can be seen
        if !self.notices.is_empty() {
            // the rows above the popup that stay on screen
            let budget = pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(max_h)));
            // a card that covers more than half a row (a narrow terminal, or the widened first-run
            // card) would hide the live stream: like the working line, the stream is never
            // covered — such cards sit in rows added above it, only while the live area still
            // fits on screen, and otherwise wait (Codex and Claude Code never draw a notice over
            // the transcript: Codex inserts it as a history cell, Claude Code keeps it in the
            // footer)
            let covering_budget = (stream_end > 0).then(|| max_h.saturating_sub(live.len()));
            let mut covering = false;
            let mut deferred = false;
            let cw = (w / 2).clamp(24, 44).min(w);
            // (x, row): a widened first-run card starts further left
            let mut cards: Vec<(usize, Line)> = vec![];
            for (text, level, _) in self.notices.iter().rev() {
                let (style, name, icon) = match level.as_str() {
                    "error" => ("MareNotifyError", "Error", icon_for(&theme, "error")),
                    "warning" | "warn" => ("MareNotifyWarn", "Warning", icon_for(&theme, "warn")),
                    _ => ("MareNotifyInfo", if level == "success" { "Done" } else { "Info" }, icon_for(&theme, "info")),
                };
                let body_at = |cw: usize| {
                    let mut body = vec![];
                    for part in text.lines().take(4) {
                        body.extend(wrap_line(&Line::raw(expand_tabs(part)), cw - 4));
                    }
                    body
                };
                let mut card_w = cw;
                let mut body = body_at(cw);
                let mut max_rows = 5;
                if self.notices.is_first_card(text) && text.contains('\n') {
                    // the first-run card with extra lines (the Windows network caveat and terminal
                    // hint) is never taller than its first line alone: it widens instead, so a
                    // first launch doesn't push the conversation into the scrollback
                    let first = text.lines().next().unwrap_or_default();
                    max_rows = wrap_line(&Line::raw(expand_tabs(first)), cw - 4).len().clamp(1, 5);
                    while body.len() > max_rows && card_w < w {
                        card_w = (card_w + 4).min(w);
                        body = body_at(card_w);
                    }
                }
                body.truncate(max_rows);
                let mut o = frame::BoxOpts::new(set, theme.style(style));
                o.title = vec![Span::styled(format!("{icon} {name}"), theme.style(style))];
                let x = w.saturating_sub(card_w);
                let card = frame::boxed(&body, card_w, &o);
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
            let room = if covering && stream_end > 0 {
                0
            } else {
                pop_top.unwrap_or(editor_top).min(working_row.unwrap_or(usize::MAX))
            };
            if room < cards.len() {
                let extra = cards.len() - room;
                for _ in 0..extra {
                    live.insert(0, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            for (i, (x, c)) in cards.iter().enumerate() {
                live[i] = overlay_line(&live[i], *x, c);
            }
            let _ = editor_top;
            if deferred {
                let now = Instant::now();
                self.notices.defer(now);
            }
        }
        // cap to the terminal height (keep the bottom: editor + status)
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

    pub(super) fn status_line(&self, w: usize, theme: &Theme, frame: usize) -> Line {
        // an overlay is open: the status bar becomes its key hints (lazygit options bar)
        let mut hints: Vec<(String, String)> =
            self.modal_hints().into_iter().map(|(k, d)| (k.to_string(), d.to_string())).collect();
        // a select's extra action keys (`mare.ui.select{keys=…}`), before "Esc cancel"
        if let Some(Modal::Select { keys, searching: false, .. }) = &self.modal {
            let at = hints.iter().position(|(k, _)| k == "Esc").unwrap_or(hints.len());
            for (i, (c, label)) in keys.iter().enumerate() {
                hints.insert(at + i, (key_name(*c), if label.is_empty() { "action".into() } else { label.clone() }));
            }
        }
        if !hints.is_empty() {
            // the Lua component `mare.ui.KeyHints` (cached per hint set); this as the fallback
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
        for ((align, _, _), (n, keep)) in &self.status {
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
            if align != "right" && *keep {
                badge_end = left.len();
            }
        }
        if self.startup.error.is_some() {
            left.push(sep.clone());
            left.push(Span::styled("Startup blocked", theme.fg("dim")));
        }
        if let Some(h) = &self.hint {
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
