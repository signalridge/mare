//! Per-frame composition: live area, modals, cards, status bar.

use super::block::node_has_spinner;
use super::notices::{NOTICE_LIFE, icon_for};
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
    fn background_hint(&self, label: &str) -> Option<String> {
        if !matches!(label, "Running bash" | "Running powershell") {
            return None;
        }
        let mut keys: Vec<&String> = self.keymap.iter().filter(|(_, a)| *a == "background").map(|(k, _)| k).collect();
        keys.sort();
        let key = keys.first()?;
        Some(if self.in_tmux && key.as_str() == "ctrl+b" {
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
            if self.transcript.is_some() { ", transcript open" } else { "" }
        )
    }

    pub(in crate::app) fn render(&mut self) {
        if self.transcript.is_some() {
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
            let (lines, settled) =
                self.image_hold.draw(block.id, Instant::now(), || block.render(w, &theme, frame, expand_all));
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
                None => live.extend(self.blocks[i].render(w, &theme, frame, self.expand_all).into_iter().skip(partial)),
            }
        }
        if !live.is_empty() || self.committed > 0 {
            live.push(Line::empty());
        }
        // working indicator: "esc to interrupt"; once interrupted and until it has stopped, how
        // to force the stop instead (SPEC §6.8.1). Its row is remembered: notification cards
        // never cover it (they push the live area up instead)
        let working_row = (self.stopping() || self.working.is_some()).then_some(live.len());
        if self.stopping() {
            live.push(Line::new(vec![
                Span::styled(format!("{} ", spinner_glyph(frame)), theme.fg("MareSpinner")),
                Span::styled(STOP_HINT, theme.fg("dim")),
            ]));
        } else if let Some((label, detail, started)) = &self.working {
            let secs = started.elapsed().as_secs();
            let bg = self.background_hint(label);
            // a plugin's `mare.ui.Working:render` draws it (animated by the core); without one,
            // the built-in line
            if let Some(n) = self.working_node(label, detail.as_deref(), secs, bg.as_slice(), &theme) {
                live.extend(render_node(&n, w, &theme, frame).into_iter().take(1));
            } else {
                let mut l = Line::new(vec![
                    Span::styled(format!("{} ", spinner_glyph(frame)), theme.fg("MareSpinner")),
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
        self.notices.retain(|(_, _, at)| at.elapsed() < NOTICE_LIFE);
        // the interrupted work has stopped: the next Ctrl+C is a normal one again
        if self.interrupted.is_some() && !self.stopping() {
            self.interrupted = None;
        }

        // completion popup: a rounded list with icons, file-type colors (Yazi cmp)
        if let Some(c) = &self.completion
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
        let mut boxed: Vec<Line> = vec![];
        let mut pop_cursor: Option<(usize, usize)> = None;
        let mut pop_w = w.saturating_sub(4).clamp(20, 96);
        let list_height = (self.height / 2).clamp(5, 15);
        let render_list =
            |items: &[SelectItem], filter: &str, selected: usize, inner: usize| -> (Vec<Line>, frame::Scroll, usize) {
                let visible = filter_items(items, filter);
                let hl = theme.style("MareAccent").bold();
                let rows: Vec<Line> = visible
                    .iter()
                    .map(|&i| {
                        let it = &items[i];
                        if it.header {
                            return Line::styled(it.label.clone(), theme.fg("MareDim"));
                        }
                        let mut l = Line::new(frame::highlight_matches(&it.label, filter, Style::new(), hl));
                        if let Some(d) = &it.detail {
                            l.push(Span::styled("  ", Style::new()));
                            l.spans.extend(frame::highlight_matches(d, filter, theme.style("MareMuted"), hl));
                        }
                        l
                    })
                    .collect();
                let n = rows.len();
                let (list, scroll) =
                    frame::list_rows(&rows, Some(selected), true, list_height.min(n.max(1)), inner, &theme);
                (list, scroll, n)
            };
        match &self.modal {
            Some(Modal::Select { title, items, selected, kind, .. }) if kind == "confirm" => {
                // centered dialog: title, then [Y]es [N]o with the current one reversed (Yazi
                // confirm) — drawn by the Lua component `mare.ui.Confirm`, this as the fallback
                pop_w = w.saturating_sub(4).clamp(24, 60);
                let yes = items.first().map(|i| i.label.as_str()).unwrap_or("Yes");
                let no = items.get(1).map(|i| i.label.as_str()).unwrap_or("No");
                if let Some(rows) = self.confirm_rows(title, yes, no, *selected, pop_w, &theme) {
                    boxed = rows;
                } else {
                    let btn = |label: &str, on: bool| {
                        let st =
                            if on { theme.style("MareSelection").bold().reverse() } else { theme.style("MareMuted") };
                        Span::styled(format!(" {label} "), st)
                    };
                    let yes = items.first().map(|i| i.label.as_str()).unwrap_or("Yes");
                    let no = items.get(1).map(|i| i.label.as_str()).unwrap_or("No");
                    let fmt = |s: &str| match s.chars().next() {
                        Some(c) => format!("[{}]{}", c.to_uppercase(), &s[c.len_utf8()..]),
                        None => String::new(),
                    };
                    let buttons = Line::new(vec![
                        btn(&fmt(yes), *selected == 0),
                        Span::raw("   "),
                        btn(&fmt(no), *selected == 1),
                    ]);
                    let inner = pop_w - 4;
                    let pad = inner.saturating_sub(buttons.width()) / 2;
                    let mut content = vec![Line::empty()];
                    for part in wrap_line(&Line::raw(title.clone()), inner) {
                        content.push(part);
                    }
                    content.push(Line::empty());
                    content.push(buttons.prefixed(vec![Span::raw(" ".repeat(pad))]));
                    let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                    o.title = vec![Span::styled("Confirm", theme.style("MareTitle"))];
                    boxed = frame::boxed(&content, pop_w, &o);
                }
            }
            Some(Modal::Select { title, items, filter, selected, tabs, tab, searching, body, .. }) => {
                let preview = filter_items(items, filter).get(*selected).and_then(|&i| items[i].preview.as_ref());
                let wide = w >= 84;
                if preview.is_some() {
                    pop_w = w.saturating_sub(2).clamp(20, 140);
                }
                let list_w = if preview.is_some() && wide { (pop_w * 2 / 5).max(24) } else { pop_w };
                let (mut rows, scroll, n) = render_list(items, filter, *selected, list_w - 4);
                let names: Vec<String> = tabs.iter().map(|t| t.name.clone()).collect();
                let fr = self.select_frame(title, &names, *tab, *searching || !filter.is_empty(), &theme);
                if *searching || !filter.is_empty() {
                    let mut l = Line::new(fr.search.clone());
                    l.push(Span::raw(filter.clone()));
                    l.spans.extend(fr.cursor.iter().cloned());
                    rows.insert(0, l);
                }
                if n == 0 {
                    rows.push(fr.empty.clone());
                }
                if !body.is_empty() {
                    let mut head = vec![];
                    for b in body {
                        head.extend(wrap_line(&Line::raw(b.clone()), list_w.saturating_sub(4).max(8)));
                    }
                    head.push(Line::empty());
                    rows.splice(0..0, head);
                }
                let mut o = frame::BoxOpts::new(set, theme.style(&fr.border));
                o.title = fr.title.clone();
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style(&fr.footer_style);
                o.scroll = Some(scroll);
                o.scrollbar_style = theme.style("MareScrollbar");
                let list_box = frame::boxed(&rows, list_w, &o);
                boxed = match preview {
                    Some(pv) => {
                        let pw = if wide { pop_w - list_w - 1 } else { pop_w };
                        let mut lines = render_node(pv, pw - 4, &theme, frame);
                        let max = if wide { list_box.len().saturating_sub(2).max(3) } else { 8 };
                        lines.truncate(max);
                        while wide && lines.len() < max {
                            lines.push(Line::empty());
                        }
                        let mut po = frame::BoxOpts::new(set, theme.style(&fr.preview_border));
                        po.title = fr.preview_title.clone();
                        let pv_box = frame::boxed(&lines, pw, &po);
                        if wide {
                            frame::split(list_box, pv_box, 1)
                        } else {
                            let mut v = list_box;
                            v.extend(pv_box);
                            v
                        }
                    }
                    None => list_box,
                };
            }
            Some(Modal::Help { items, filter, selected, .. }) => {
                let (mut rows, scroll, n) = render_list(items, filter, *selected, pop_w - 4);
                let fr = self.select_frame("Keys", &[], 0, !filter.is_empty(), &theme);
                let mut l = Line::new(fr.search.clone());
                l.push(Span::raw(filter.clone()));
                l.spans.extend(fr.cursor.iter().cloned());
                rows.insert(0, l);
                if n == 0 {
                    rows.push(fr.empty.clone());
                }
                let mut o = frame::BoxOpts::new(set, theme.style(&fr.border));
                o.title = fr.title.clone();
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style(&fr.footer_style);
                o.scroll = Some(scroll);
                o.scrollbar_style = theme.style("MareScrollbar");
                boxed = frame::boxed(&rows, pop_w, &o);
            }
            Some(Modal::Input { title, editor, secret, placeholder, .. }) => {
                let iw = pop_w - 4;
                let opts = EditorRenderOpts { placeholder: placeholder.clone(), ..Default::default() };
                let r = if *secret {
                    let mut masked = Editor::new();
                    masked.set_text(&"•".repeat(editor.raw_text().chars().count()));
                    masked.render(iw, &theme, &opts)
                } else {
                    editor.render(iw, &theme, &opts)
                };
                pop_cursor = Some((r.cursor.0 as usize, r.cursor.1 as usize));
                let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                o.title = vec![Span::styled(title.clone(), theme.style("MareTitle"))];
                boxed = frame::boxed(&r.lines, pop_w, &o);
            }
            Some(Modal::Info { title, node, scroll }) => {
                let lines = render_node(node, pop_w - 4, &theme, frame);
                let max = self.height.saturating_sub(8).max(5);
                let sc = (*scroll).min(lines.len().saturating_sub(max));
                self.info_scroll_max = lines.len().saturating_sub(max);
                let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                o.title = vec![Span::styled(title.clone(), theme.style("MareTitle"))];
                if lines.len() > max {
                    o.scroll = Some(frame::Scroll { top: sc, visible: max, total: lines.len() });
                    o.scrollbar_style = theme.style("MareScrollbar");
                    o.footer = Some(format!("{} of {}", (sc + max).min(lines.len()), lines.len()));
                    o.footer_style = theme.style("MareDim");
                }
                let shown: Vec<Line> = lines.iter().skip(sc).take(max).cloned().collect();
                boxed = frame::boxed(&shown, pop_w, &o);
            }
            None => {}
        }
        // which-key popup: continuations of the pending prefix (Yazi `which`)
        if self.modal.is_none()
            && let Some(p) = &self.pending_prefix
        {
            let prefix = format!("{p} ");
            let mut next: Vec<(String, String)> = self
                .keymap
                .iter()
                .filter_map(|(k, a)| k.strip_prefix(&prefix).map(|rest| (rest.to_string(), a.clone())))
                .collect();
            next.sort();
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
        // shell mode (SPEC §6.8, Claude Code bash mode): `!` on an empty input enters it; the
        // marks become the prompt (`! ` / `!! `) and the border takes the accent color
        let shell = self.editor.shell_level();
        let bash_mode = shell > 0;
        let placeholder = match shell {
            0 => placeholder,
            1 => "Shell command… (esc to leave shell mode)".into(),
            _ => "Shell command, output kept out of the context… (esc to leave)".into(),
        };
        let opts = EditorRenderOpts {
            prompt: if bash_mode { format!("{} ", "!".repeat(shell as usize)) } else { self.editor_prompt.clone() },
            placeholder,
            max_height: (self.height / 3).max(3),
            border_color: if bash_mode { Some("MareAccent".into()) } else { self.editor_border.clone() },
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
        if let Some(l) = self.pending_approvals.line(&theme) {
            live.extend(wrap_line(&l, w));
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
                if self.first_card.as_deref() == Some(text.as_str()) && text.contains('\n') {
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
                if budget.is_some_and(|b| cards.len() + card.len() > b) {
                    deferred = true;
                    break;
                }
                cards.extend(card.into_iter().map(|l| (x, l)));
            }
            let room = pop_top.unwrap_or(editor_top).min(working_row.unwrap_or(usize::MAX));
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
                for n in &mut self.notices {
                    n.2 = now;
                }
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
        if let Some(sel) = self.select {
            self.sel_live = live.clone();
            if let Some((a, b)) = sel.range() {
                highlight_selection(&mut live, a, b, w);
            }
        }
        self.renderer.draw(&commit, &live, cursor);
        if self.select.is_some() {
            // the live area's top row: known from the startup probe; else it sits at the bottom
            // of a filled screen
            self.sel_top = self.renderer.top().unwrap_or_else(|| self.height.saturating_sub(live.len()) + 1);
        }
    }

    fn status_line(&self, w: usize, theme: &Theme, frame: usize) -> Line {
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
        // spans of the first left segment (the permission-mode badge): kept when narrow
        let mut badge_end = 0;
        for ((align, _, _), n) in &self.status {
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
            if align != "right" && badge_end == 0 {
                badge_end = left.len();
            }
        }
        if self.startup_error.is_some() {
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
