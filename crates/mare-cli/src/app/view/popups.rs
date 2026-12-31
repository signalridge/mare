//! Key popups in the live area: the completion popup and the which-key box.

use crate::app::*;

impl App {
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
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let title = if commands {
            tx.tr("Commands")
        } else if files {
            tx.tr("Files")
        } else {
            tx.tr("Completions")
        };
        let bare_slash = self.ed().raw_text().trim() == "/" && c.selected == 0;
        let move_hint = {
            let movement: Vec<_> =
                ["text.up", "text.down"].into_iter().filter_map(|action| self.editor_action_key(action)).collect();
            (!movement.is_empty()).then(|| tx.trf("{keys} move", &[("keys", &movement.join(""))]))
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
        let submit_label = if submit_runs { tx.tr("run") } else { tx.tr("insert") };
        let complete_hint = self.editor_action_key("complete").map(|k| tx.trf("{key} complete", &[("key", &k)]));
        let submit_hint = (!bare_slash)
            .then(|| self.editor_action_key("editor.submit").map(|k| format!("{k} {submit_label}")))
            .flatten();
        let close_hint = self.editor_action_key("interrupt").map(|k| tx.trf("{key} close", &[("key", &k)]));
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
            &title,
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
        opts.title = vec![Span::styled(title.into_owned(), theme.style("MareTitle"))];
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
            KeyFocus::Blocks => vec!["blocks", "global"],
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
                    let (raw, ns) = per_binding
                        .get(&(ctx.to_string(), k.to_string(), e.action.clone()))
                        .cloned()
                        .unwrap_or_else(|| crate::app::input::action_description_entry(&descriptions, &e.action));
                    let desc = ns.as_deref().map_or(raw.clone(), |ns| self.ui.i18n.bind(ns).tr(&raw).into_owned());
                    (key, desc)
                })
            })
            .collect();
        let pretty_prefix = p.split_whitespace().map(mare_shared::bindings::key_label).collect::<Vec<_>>().join(" ");
        let cancel_action = match focus {
            KeyFocus::Editor => "interrupt",
            KeyFocus::Blocks => "blocks.leave",
            KeyFocus::Transcript => "view.back",
            KeyFocus::Select => "select.back",
        };
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let cancel = self
            .keymap
            .hint(cancel_action, &chain)
            .first()
            .map(|key| tx.trf("{key} cancel", &[("key", &mare_shared::bindings::key_label(key))]));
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
}
