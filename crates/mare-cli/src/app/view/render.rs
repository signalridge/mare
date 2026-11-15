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
        let mut commit = self.take_external_output(&theme);

        // 1. commit finished leading blocks & streaming answer into scrollback
        self.commit_finished_blocks(&mut commit, w, &theme, frame);
        let stream_rows = self.commit_streaming_block(&mut commit, w, &theme, frame);

        // 1c. `ui/commit:before` may rewrite or append to the lines (held until it answers;
        //     they stay visible in the live area meanwhile, and commits keep their order)
        let commit = self.route_commit(commit);

        // 2. live area
        let mut live: Vec<Line> = vec![];
        let stream_end = self.append_live_blocks(&mut live, stream_rows, w, &theme, frame);
        let working_row = self.append_working_indicator(&mut live, w, &theme, frame);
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
        self.append_completion_popup(&mut live, w, &theme);

        // Popups (select / confirm / help / input / info) are rounded panels composited over the
        // live area just above the editor (SPEC §6.1, §6.3.1); the area grows if needed.
        let set = frame::BorderSet::named(&theme.border);
        let (mut boxed, pop_cursor, mut pop_w) = self.modal_box(w, &theme, frame);
        if let Some((wk_box, wk_w)) = self.which_key_box(w, &theme, set) {
            boxed = wk_box;
            pop_w = wk_w;
        }

        // editor (always drawn; popups sit above it)
        let (mut editor_top, mut cursor) = self.append_editor(&mut live, w, &theme);
        let pop_top = overlay_popup(&mut live, &boxed, pop_w, pop_cursor, w, &mut editor_top, &mut cursor);

        for ((slot, _, _), n) in &self.widgets {
            if slot == "below-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        live.push(self.status_line(w, &theme, frame));
        let max_h = self.height.saturating_sub(1).max(4);

        let layout = NoticeLayout { stream_end, pop_top, working_row, editor_top, max_h };
        self.overlay_notices(&mut live, layout, w, &theme, set, &mut cursor);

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

    /// Completion popup: a rounded list with icons, file-type colors (Yazi cmp).
    fn append_completion_popup(&self, live: &mut Vec<Line>, w: usize, theme: &Theme) {
        let Some(c) = &self.completion.popup else {
            return;
        };
        if c.items.is_empty() {
            return;
        }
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
        let (list, scroll) = frame::list_rows(&rows, Some(c.selected), true, height, cw - 4, theme);
        let mut o = frame::BoxOpts::new(frame::BorderSet::named(&theme.border), theme.style("MareBorder"));
        let commands = c.items.first().is_some_and(|i| i.insert.starts_with('/'));
        o.title = vec![Span::styled(if commands { "Commands" } else { "Files" }, theme.style("MareTitle"))];
        o.footer = Some(format!("{} of {}", c.selected + 1, c.items.len()));
        o.scroll = Some(scroll);
        o.scrollbar_style = theme.style("MareScrollbar");
        live.extend(frame::boxed(&list, cw, &o));
    }

    /// Which-key popup: continuations of the pending prefix (Yazi `which`).
    fn which_key_box(&self, w: usize, theme: &Theme, set: frame::BorderSet) -> Option<(Vec<Line>, usize)> {
        if self.modal.is_some() {
            return None;
        }
        let p = self.pending_prefix.as_ref()?;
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
        let pop_w = w.saturating_sub(4).clamp(20, 48);
        Some((frame::boxed(&rows, pop_w, &o), pop_w))
    }

    fn append_editor(&self, live: &mut Vec<Line>, w: usize, theme: &Theme) -> (usize, Option<(usize, usize)>) {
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
        let r = self.editor.render(w, theme, &opts);
        let editor_top = live.len();
        let cursor =
            if self.modal.is_none() { Some((live.len() + r.cursor.0 as usize, r.cursor.1 as usize)) } else { None };
        live.extend(r.lines);
        (editor_top, cursor)
    }

    /// Notification cards at the right of the live area, newest at the top (Yazi notify). With
    /// a popup open a card never covers it and never grows the live area; deferred cards wait
    /// without expiring until the popup closes.
    fn overlay_notices(
        &mut self,
        live: &mut Vec<Line>,
        layout: NoticeLayout,
        w: usize,
        theme: &Theme,
        set: frame::BorderSet,
        cursor: &mut Option<(usize, usize)>,
    ) {
        if self.notices.is_empty() {
            return;
        }
        // the rows above the popup that stay on screen
        let budget = layout.pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(layout.max_h)));
        // a card that covers more than half a row would hide the live stream: such cards sit in
        // rows added above it, only while the live area still fits on screen, and otherwise wait
        let covering_budget = (layout.stream_end > 0).then(|| layout.max_h.saturating_sub(live.len()));
        let mut covering = false;
        let mut deferred = false;
        let cw = (w / 2).clamp(24, 44).min(w);
        let mut cards: Vec<(usize, Line)> = vec![];
        for (text, level, _) in self.notices.iter().rev() {
            let is_first = self.notices.is_first_card(text);
            let (x, card) = build_notice_card(text, level, is_first, w, cw, theme, set);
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
        let room = if covering && layout.stream_end > 0 {
            0
        } else {
            layout.pop_top.unwrap_or(layout.editor_top).min(layout.working_row.unwrap_or(usize::MAX))
        };
        if room < cards.len() {
            let extra = cards.len() - room;
            for _ in 0..extra {
                live.insert(0, Line::empty());
            }
            *cursor = cursor.map(|(r, c)| (r + extra, c));
        }
        for (i, (x, c)) in cards.iter().enumerate() {
            live[i] = overlay_line(&live[i], *x, c);
        }
        if deferred {
            let now = Instant::now();
            self.notices.defer(now);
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

struct NoticeLayout {
    stream_end: usize,
    pop_top: Option<usize>,
    working_row: Option<usize>,
    editor_top: usize,
    max_h: usize,
}

fn overlay_popup(
    live: &mut Vec<Line>,
    boxed: &[Line],
    pop_w: usize,
    pop_cursor: Option<(usize, usize)>,
    w: usize,
    editor_top: &mut usize,
    cursor: &mut Option<(usize, usize)>,
) -> Option<usize> {
    if boxed.is_empty() {
        return None;
    }
    let bw = boxed.iter().map(Line::width).max().unwrap_or(pop_w);
    // grow the live area if there is not enough room above the editor
    if *editor_top < boxed.len() {
        let extra = boxed.len() - *editor_top;
        for _ in 0..extra {
            live.insert(*editor_top, Line::empty());
        }
        *editor_top += extra;
        *cursor = cursor.map(|(r, c)| (r + extra, c));
    }
    let x = (w.saturating_sub(bw)) / 2;
    let top = *editor_top - boxed.len();
    for (i, b) in boxed.iter().enumerate() {
        live[top + i] = overlay_line(&live[top + i], x, b);
    }
    if let Some((cr, cc)) = pop_cursor {
        *cursor = Some((top + 1 + cr, x + 2 + cc));
    }
    Some(top)
}

fn build_notice_card(
    text: &str,
    level: &str,
    is_first: bool,
    w: usize,
    cw: usize,
    theme: &Theme,
    set: frame::BorderSet,
) -> (usize, Vec<Line>) {
    let (style, name, icon) = match level {
        "error" => ("MareNotifyError", "Error", icon_for(theme, "error")),
        "warning" | "warn" => ("MareNotifyWarn", "Warning", icon_for(theme, "warn")),
        _ => ("MareNotifyInfo", if level == "success" { "Done" } else { "Info" }, icon_for(theme, "info")),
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
    if is_first && text.contains('\n') {
        // the first-run card with extra lines (the Windows network caveat and terminal hint) is
        // never taller than its first line alone: it widens instead, so a first launch doesn't
        // push the conversation into the scrollback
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
    (x, frame::boxed(&body, card_w, &o))
}
