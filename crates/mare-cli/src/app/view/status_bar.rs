//! The status bar: queue-selection hints, an open overlay's key hints, or the status segments.

use crate::app::*;

impl App {
    pub(super) fn status_line(&self, w: usize, theme: &Theme, frame: usize, drop_non_keep: bool) -> Line {
        let ascii = theme.icons == "ascii";
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let queued = self.ui.queued.load(std::sync::atomic::Ordering::Relaxed);
        let queue_mode = self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed);
        if queued > 0 && queue_mode == mare_tui::queue_keys::SELECTING {
            let entries: Vec<(String, String)> = [
                ("text.up", tx.tr("previous")),
                ("text.down", tx.tr("next")),
                ("editor.submit", tx.tr("edit")),
                ("text.delete_forward", tx.tr("remove")),
                ("interrupt", tx.tr("back")),
            ]
            .into_iter()
            .filter_map(|(action, label)| self.editor_action_key(action).map(|key| (key, label.into_owned())))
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
        if self.modal.is_none() && self.peek_focused_block_index().is_some() {
            let entries: Vec<(String, String)> = [
                ("blocks.prev", tx.tr("previous")),
                ("blocks.next", tx.tr("next")),
                ("blocks.toggle", tx.tr("toggle")),
                ("blocks.leave", tx.tr("back")),
            ]
            .into_iter()
            .filter_map(|(action, label)| {
                self.keymap
                    .hint(action, &["blocks"])
                    .first()
                    .map(|key| (mare_shared::bindings::key_label(key), label.into_owned()))
            })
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
        let mut hints: Vec<(String, String)> = self.modal_hints();
        // a select's extra action keys (`mare.ui.select{keys=…}`), before "cancel"
        let cancel_label = tx.tr("cancel");
        if let Some(Modal::Select { keys, searching: false, .. }) = &self.modal {
            let at = hints.iter().position(|(_, d)| d == cancel_label.as_ref()).unwrap_or(hints.len());
            for (i, sk) in keys.iter().enumerate() {
                hints.insert(
                    at + i,
                    (
                        key_name(sk.key),
                        if sk.label.is_empty() { tx.tr("action").into_owned() } else { sk.label.clone() },
                    ),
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
            // The approval prompt's own labels arrive translated.
            let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
            let (session, remember, interrupt) = (tx.tr("this session"), tx.tr("remember"), tx.tr("interrupt"));
            let (all_keys, preview, toggle_preview, scroll, search, switch_tab, move_lbl, toggle, transcript) = (
                tx.tr("all keys"),
                tx.tr("preview"),
                tx.tr("toggle preview"),
                tx.tr("scroll"),
                tx.tr("search"),
                tx.tr("switch tab"),
                tx.tr("move"),
                tx.tr("toggle"),
                tx.tr("transcript"),
            );
            let clear_search = tx.tr("clear search");
            let rank = |desc: &str| match desc {
                _ if desc == session || desc == remember => 5,
                _ if desc == interrupt || desc == cancel_label || desc == clear_search => 0,
                _ if desc == all_keys => 9,
                _ if desc == preview || desc == toggle_preview || desc == scroll => 8,
                _ if desc == search || desc == switch_tab => 7,
                _ if desc == move_lbl => 6,
                _ if desc == toggle => 4,
                _ if desc == transcript => 3,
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
            left_segs.push((false, vec![Span::styled(tx.tr("Startup blocked").into_owned(), theme.fg("dim"))]));
        }
        if !drop_non_keep && self.web.viewer_count() > 0 {
            let n = self.web.viewer_count().to_string();
            let label = tx.trf("{count} viewing", &[("count", &n)]);
            left_segs.push((false, vec![Span::styled(label, theme.fg("dim"))]));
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
            for (action, label) in [("text.up", tx.tr("to edit queued")), ("editor.submit", tx.tr("queue options"))] {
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
