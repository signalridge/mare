//! Key routing: the main input's actions, keys inside an open modal.

use crate::app::view::modal::HelpAct;
use crate::app::*;

impl App {
    pub(in crate::app) fn run_action(&mut self, action: &str) -> bool {
        match action {
            // Esc (SPEC §6.8.1): a completion menu only closes (row 7); `!` with nothing after it
            // leaves shell mode (row 8, pi interactive-mode.ts onEscape); otherwise the plugins
            // decide — interrupt the running work, or the double-Esc /undo picker when idle
            "interrupt" => {
                if self.completion.is_some() {
                    self.completion = None;
                } else if self.working.is_none() && matches!(self.editor.raw_text().trim(), "!" | "!!") {
                    self.editor.clear();
                } else {
                    self.interrupt();
                }
            }
            "transcript" => self.transcript_overlay(),
            "toggle-expand" => {
                // the latest tool call / thinking is already in the scrollback, which an inline
                // UI can't redraw: show it in the Ctrl+T transcript instead (expanded, scrolled
                // to it; Codex reads full output in its Ctrl+T overlay). SPEC §6.8
                let latest = self.blocks.iter().rposition(|b| b.kind == "tool" || b.kind == "thinking");
                if let Some(i) = latest
                    && i < self.committed.min(self.blocks.len())
                {
                    self.transcript_at(i);
                    return true;
                }
                // Ctrl+O: one switch for the whole conversation — live blocks re-render now,
                // later blocks commit in the chosen form (Ctrl+T still opens the full transcript)
                self.expand_all = !self.expand_all;
                let mode = if self.expand_all { "expanded" } else { "compact" };
                self.push_notice((format!("Tool output: {mode}"), "info".into(), Instant::now()));
            }
            // Ctrl+C (SPEC §6.8.1): clear, then interrupt, then exit — a menu closes first (row 7),
            // a stop under way is forced (row 4), a draft is cleared (rows 2, 3, 11), running work
            // is interrupted (rows 3, 4, 8, 9), and only then two presses within 2 s exit (row 1;
            // with background jobs the exit guard asks first, row 10)
            "clear-or-quit" => {
                if self.completion.is_some() {
                    self.completion = None;
                } else if self.stopping() {
                    mare_binding::stopping::force();
                    self.push_notice(("Force-stopping (SIGKILL)".into(), "warning".into(), Instant::now()));
                } else if !self.editor.is_empty() {
                    self.clear_draft();
                } else if self.working.is_some() {
                    self.interrupt();
                } else if self.quit_armed.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
                    self.quit_armed = None;
                    self.request_quit();
                } else {
                    self.quit_armed = Some(Instant::now());
                    self.push_notice_for(QUIT_HINT, "info", QUIT_WINDOW);
                }
            }
            // Ctrl+D (SPEC §6.8.1): nothing with a menu open (row 7); with a draft the editor
            // deletes the character after the cursor (rows 2, 11); while working it never exits
            // (rows 3, 4, 9 — Codex exits here, mare doesn't); on an empty input it exits
            "quit-if-empty" => {
                if self.completion.is_some() {
                    return true;
                }
                if !self.editor.is_empty() {
                    return false;
                }
                if self.working.is_some() {
                    self.push_notice(("Ctrl+C to stop".into(), "info".into(), Instant::now()));
                } else {
                    self.request_quit();
                }
            }
            "quit" => self.request_quit(),
            "suspend" if cfg!(windows) => {
                self.push_notice(("Ctrl+Z (suspend) is not supported on Windows".into(), "info".into(), Instant::now()))
            }
            "suspend" => self.suspend_requested = true,
            // select mode (SPEC §6.5): the mouse selects text in the live area, release copies
            "select-mode" => {
                if self.select.is_some() {
                    self.leave_select_mode();
                } else {
                    self.select = Some(Selection::default());
                    mare_tui::modes::set_mouse(true);
                }
            }
            "redraw" => {
                self.renderer.clear_screen();
                for b in &mut self.blocks[..self.committed] {
                    let _ = b;
                }
            }
            // Ctrl+S (steer: into the running turn) / Alt+Enter (follow-up): only a prompt goes to
            // the agent's queues; a slash command or a `!cmd` is no message for the model and
            // runs as Enter runs it; pasted images travel with either (SPEC §6.8)
            "steer" => self.send_special("input/steer"),
            "history-search" => self.history_search(),
            "follow-up" => self.send_special("input/follow-up"),
            "complete" => {
                if let Some(c) = self.completion.take() {
                    self.accept_completion(c);
                } else {
                    self.request_completion(true);
                }
            }
            "newline" => self.editor.insert_str("\n"),
            "external-editor" => self.external_editor(),
            "paste-image" => match mare_binding::image::from_clipboard(2000) {
                Ok(Some(img)) => self.attach(img),
                Ok(None) => return false, // no image: let the editor handle the key
                Err(e) => self.push_notice((format!("clipboard: {e}"), "warning".into(), Instant::now())),
            },
            // Ctrl+B: move the running foreground command to the background (`key/background`,
            // the tools plugin); with nothing running the key stays the editor's (cursor left)
            "background" if self.working.is_none() => return false,
            other => self.emit_key(other),
        }
        true
    }

    fn emit_key(&self, action: &str) {
        let h = self.host.clone();
        let action = action.to_string();
        tokio::task::spawn_local(async move {
            if action.starts_with("fn:") {
                // Lua function bound with mare.keymap.set
                h.emit_json("key/press", serde_json::json!({ "action": action })).await
            } else {
                h.emit_json(&format!("key/{action}"), serde_json::json!({})).await
            }
        });
    }

    pub(in crate::app) fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        // an overlay (the transcript, a child's view) with a modal over it: the modal takes the
        // keys, Esc included; the overlay stays open underneath (SPEC §6.1)
        if self.transcript.is_some() {
            match self.modal {
                Some(_) => self.handle_modal_key(key),
                None => self.handle_transcript_key(key),
            }
            return;
        }
        // pastes the terminal didn't bracket arrive as fast key streams: an Enter inside one is a
        // newline, not a submit (Codex paste_burst); the Enter Windows Terminal sends right after
        // a bracketed paste is dropped (jcode paste_guard)
        let now = Instant::now();
        let plain = !key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT);
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => {
                if self.paste_guard.swallow_enter(now) {
                    return;
                }
                if self.burst_enabled && self.modal.is_none() && self.burst.enter_is_newline(now) {
                    self.editor.insert_str("\n");
                    return;
                }
            }
            KeyCode::Char(_) if plain => {
                self.burst.on_char(now);
                self.paste_guard.clear();
            }
            _ => {
                self.burst.clear();
                self.paste_guard.clear();
            }
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        // select mode: Ctrl+C copies a selection (and does nothing else: no clear, no interrupt);
        // Esc leaves it; any other key leaves it and does what it does
        if self.select.is_some() {
            if key.code == KeyCode::Char('c') && key.modifiers == Modifiers::CONTROL && self.copy_selection() {
                return;
            }
            self.leave_select_mode();
            if key.code == KeyCode::Escape {
                return;
            }
        }
        let ks = key_to_string(&key);
        // which-key (Yazi): after a prefix of multi-key bindings (`ctrl+x` of `ctrl+x g`), the next
        // key completes the sequence; Esc or an unbound key cancels
        if let Some(p) = self.pending_prefix.take() {
            if key.code != KeyCode::Escape
                && let Some(a) = self.keymap.get(&format!("{p} {ks}")).cloned()
            {
                self.run_action(&a);
            }
            return;
        }
        if !self.keymap.contains_key(&ks) {
            let prefix = format!("{ks} ");
            if self.keymap.keys().any(|k| k.starts_with(&prefix)) {
                self.pending_prefix = Some(ks);
                return;
            }
        }
        // completion popup navigation
        if let Some(c) = &mut self.completion {
            match key.code {
                KeyCode::Up => {
                    c.selected = c.selected.checked_sub(1).unwrap_or(c.items.len().saturating_sub(1));
                    return;
                }
                KeyCode::Down => {
                    c.selected = (c.selected + 1) % c.items.len().max(1);
                    return;
                }
                KeyCode::Enter if key.modifiers.is_empty() => {
                    let c = self.completion.take().unwrap();
                    let auto = c.items.get(c.selected).is_some_and(|i| i.insert.starts_with('/') && i.auto_execute);
                    self.accept_completion(c);
                    if auto && self.editor.raw_text().split_whitespace().count() == 1 {
                        // run a bare command immediately
                        let text = self.editor.text();
                        self.editor.clear();
                        self.submit(text.trim_end().to_string());
                    }
                    return;
                }
                _ => {}
            }
        }
        // Ctrl+R while browsing history (↑) searches it; otherwise Ctrl+R is whatever the keymap
        // says (the review page by default)
        if self.hist_idx.is_some() && ks == "ctrl+r" {
            self.history_search();
            return;
        }
        // queued messages (SPEC §6.8): ↑ selects one, Enter edits it in place (`queue_keys`)
        match mare_tui::queue_keys::route(
            self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed),
            self.ui.queued.load(std::sync::atomic::Ordering::Relaxed),
            self.editor.is_empty(),
            self.hist_idx.is_some(),
            self.completion.is_some(),
            &key,
        ) {
            mare_tui::queue_keys::Route::Pass => {}
            mare_tui::queue_keys::Route::LeaveThenPass => {
                self.ui.queue_mode.store(mare_tui::queue_keys::OFF, std::sync::atomic::Ordering::Relaxed);
                self.emit("input/queue-cancel", serde_json::json!({}));
            }
            mare_tui::queue_keys::Route::Emit { event, delta, mode } => {
                self.ui.queue_mode.store(mode, std::sync::atomic::Ordering::Relaxed);
                self.emit(event, delta.map_or_else(|| serde_json::json!({}), |d| serde_json::json!({ "delta": d })));
                return;
            }
        }
        if let Some(action) = self.keymap.get(&ks).cloned()
            && self.run_action(&action)
        {
            return;
        }
        // `?` on an empty input: all key bindings (Claude Code "? for shortcuts", lazygit menu)
        if self.editor.is_empty()
            && self.completion.is_none()
            && !(self.burst_enabled && self.burst.active(now))
            && key.code == KeyCode::Char('?')
            && !key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT)
        {
            self.open_keymap_help();
            return;
        }
        match self.editor.handle_key(key) {
            EditorAction::Submit(text) => self.submit(text),
            EditorAction::Changed => {
                self.hist_idx = None;
                self.request_completion(false);
            }
            EditorAction::HistoryPrev => {
                if self.history.is_empty() {
                    return;
                }
                let idx = match self.hist_idx {
                    None => {
                        self.draft = self.editor.raw_text();
                        self.history.len() - 1
                    }
                    Some(i) => i.saturating_sub(1),
                };
                self.hist_idx = Some(idx);
                self.editor.recall(&self.history[idx].clone(), true);
            }
            EditorAction::HistoryNext => {
                if let Some(i) = self.hist_idx {
                    if i + 1 < self.history.len() {
                        self.hist_idx = Some(i + 1);
                        self.editor.recall(&self.history[i + 1].clone(), false);
                    } else {
                        self.hist_idx = None;
                        let d = std::mem::take(&mut self.draft);
                        self.editor.set_text(&d);
                    }
                }
            }
            EditorAction::None | EditorAction::Unhandled => {}
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        self.handle_modal_key_inner(key);
        self.notify_highlight();
    }

    fn handle_modal_key_inner(&mut self, key: KeyEvent) {
        let info_max = self.info_scroll_max;
        let Some(modal) = self.modal.as_mut() else { return };
        let mut close = false;
        let mut open_help = false;
        let mut help_choice: Option<Option<usize>> = None;
        match modal {
            Modal::Select { items, filter, selected, reply, tabs, tab, kind, searching, .. } if kind == "confirm" => {
                let answer = |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, i: Option<usize>| {
                    if let Some(r) = r.take() {
                        let _ = r.send(i.map(|index| SelectReply { index, tab: 0, key: None, filter: String::new() }));
                    }
                };
                let _ = (items, filter, tabs, tab, searching);
                match key.code {
                    KeyCode::Char('y' | 'Y') => {
                        answer(reply, Some(0));
                        close = true;
                    }
                    KeyCode::Char('n' | 'N') => {
                        answer(reply, Some(1));
                        close = true;
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('h' | 'l') => {
                        *selected = 1 - (*selected).min(1);
                    }
                    KeyCode::Enter => {
                        answer(reply, Some(*selected));
                        close = true;
                    }
                    KeyCode::Escape | KeyCode::Char('q') => {
                        answer(reply, None);
                        close = true;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                        answer(reply, None);
                        close = true;
                    }
                    _ => {}
                }
            }
            Modal::Select { items, filter, selected, reply, tabs, tab, searching, keys, vim, count, .. } => {
                let visible = filter_items(items, filter);
                let switch_tab = |items: &mut Vec<SelectItem>,
                                  selected: &mut usize,
                                  filter: &mut String,
                                  tabs: &mut Vec<SelectTab>,
                                  tab: &mut usize,
                                  next: usize| {
                    if tabs.len() < 2 {
                        return;
                    }
                    tabs[*tab].items = std::mem::take(items);
                    tabs[*tab].selected = *selected;
                    *tab = next % tabs.len();
                    *items = std::mem::take(&mut tabs[*tab].items);
                    *selected = tabs[*tab].selected;
                    filter.clear();
                };
                let n_tabs = tabs.len();
                let n = visible.len();
                // Ctrl+<letter> action keys are kept as control characters (`keys = {"ctrl+d"}`):
                // they work while typing a search too, so letters can always search
                let ctrl_char = match key.code {
                    KeyCode::Char(c) if key.modifiers.contains(Modifiers::CONTROL) && c.is_ascii_alphabetic() => {
                        Some(((c.to_ascii_lowercase() as u8) & 0x1f) as char)
                    }
                    _ => None,
                };
                // a count prefix (vim): digits while not searching
                let step = (*count).max(1);
                if !matches!(key.code, KeyCode::Char('0'..='9')) || *searching || !*vim {
                    *count = 0;
                }
                let reply_with =
                    |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, k: Option<char>| {
                        if let Some(r) = r.take() {
                            let pick = visible
                                .get(*selected)
                                .filter(|&&i| !items[i].header)
                                .map(|&index| SelectReply { index, tab: *tab, key: k, filter: filter.clone() });
                            let _ = r.send(pick);
                        }
                    };
                // moving lands on the next item that isn't a group heading
                let mv = |selected: &mut usize, to: usize, down: bool| {
                    *selected = skip_headers(items, &visible, to, down);
                };
                match key.code {
                    KeyCode::Escape if *searching && !filter.is_empty() => {
                        filter.clear();
                        *searching = false;
                        *selected = 0;
                    }
                    KeyCode::Escape => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    KeyCode::Enter => {
                        // Enter on a heading does nothing (and keeps the search)
                        if visible.get(*selected).is_some_and(|&i| items[i].header) {
                            return;
                        }
                        reply_with(reply, None);
                        close = true;
                    }
                    KeyCode::Char(_) if ctrl_char.is_some_and(|cc| keys.iter().any(|(k, _)| *k == cc)) => {
                        reply_with(reply, ctrl_char);
                        close = true;
                    }
                    // `keys = {"tab"}`: Tab is an action on the item (the model picker's
                    // parameters, SPEC §6.8), also while typing a filter
                    KeyCode::Tab if keys.iter().any(|(k, _)| *k == '\t') => {
                        reply_with(reply, Some('\t'));
                        close = true;
                    }
                    // an extra action key on the highlighted item (not while typing a filter)
                    KeyCode::Char(c)
                        if !*searching
                            && !key.modifiers.contains(Modifiers::CONTROL)
                            && keys.iter().any(|(k, _)| *k == c) =>
                    {
                        reply_with(reply, Some(c));
                        close = true;
                    }
                    KeyCode::Char(d @ '0'..='9') if *vim && !*searching && (d != '0' || *count > 0) => {
                        *count = (*count * 10 + d.to_digit(10).unwrap_or(0) as usize).min(9999);
                    }
                    KeyCode::Char('j') if *vim && !*searching => {
                        mv(selected, (*selected + step).min(n.saturating_sub(1)), true)
                    }
                    KeyCode::Char('k') if *vim && !*searching => mv(selected, selected.saturating_sub(step), false),
                    KeyCode::Char('g') if *vim && !*searching => mv(selected, 0, true),
                    KeyCode::Char('G') if *vim && !*searching => mv(selected, n.saturating_sub(1), false),
                    KeyCode::Char('l') if *vim && !*searching && n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::Char('h') if *vim && !*searching && n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
                    // ↑ / ↓ wrap around, past any headings
                    KeyCode::Up => {
                        let ok = |p: usize| visible.get(p).is_some_and(|&i| !items[i].header);
                        let to = (0..*selected).rev().find(|&p| ok(p)).or_else(|| (0..n).rev().find(|&p| ok(p)));
                        *selected = to.unwrap_or(*selected);
                    }
                    KeyCode::Down => {
                        let ok = |p: usize| visible.get(p).is_some_and(|&i| !items[i].header);
                        let to = (*selected + 1..n).find(|&p| ok(p)).or_else(|| (0..n).find(|&p| ok(p)));
                        *selected = to.unwrap_or(*selected);
                    }
                    KeyCode::PageUp => mv(selected, selected.saturating_sub(10), false),
                    KeyCode::PageDown => mv(selected, (*selected + 10).min(n.saturating_sub(1)), true),
                    KeyCode::Home => mv(selected, 0, true),
                    KeyCode::End => mv(selected, n.saturating_sub(1), false),
                    KeyCode::Tab | KeyCode::Right if n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::BackTab | KeyCode::Left if n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
                    KeyCode::Char(']') if n_tabs > 1 && !*searching => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::Char('[') if n_tabs > 1 && !*searching => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
                    KeyCode::Char('/') if !*searching => *searching = true,
                    KeyCode::Char('?') if !*searching && filter.is_empty() => open_help = true,
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                        if filter.is_empty() {
                            *searching = false;
                        }
                    }
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    // typing filters right away (the search border shows it); with vim keys a
                    // leading j/k/h/l/g/G/digit moves instead (`/` searches for those)
                    KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
                        filter.push(c);
                        *searching = true;
                        *selected = 0;
                    }
                    _ => {}
                }
                // after a filter / tab change the first row may be a heading
                if !close {
                    let vis = filter_items(items, filter);
                    *selected = skip_headers(items, &vis, (*selected).min(vis.len().saturating_sub(1)), true);
                }
            }
            Modal::Help { items, filter, selected, .. } => {
                let visible = filter_items(items, filter);
                match key.code {
                    KeyCode::Escape => help_choice = Some(None),
                    // Ctrl+C closes the topmost overlay like Esc (SPEC §6.8.1 row 6)
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => help_choice = Some(None),
                    KeyCode::Enter => help_choice = Some(visible.get(*selected).copied()),
                    KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
                    KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
                        filter.push(c);
                        *selected = 0;
                    }
                    _ => {}
                }
            }
            Modal::Input { editor, reply, .. } => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                    if let Some(r) = reply.take() {
                        let _ = r.send(None);
                    }
                    close = true;
                }
                KeyCode::Escape => {
                    if let Some(r) = reply.take() {
                        let _ = r.send(None);
                    }
                    close = true;
                }
                _ => {
                    if let EditorAction::Submit(t) = editor.handle_key(key) {
                        if let Some(r) = reply.take() {
                            let _ = r.send(Some(t));
                        }
                        close = true;
                    }
                }
            },
            Modal::Info { scroll, .. } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(info_max),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => *scroll = (*scroll + 10).min(info_max),
                // Ctrl+D does nothing over an overlay (SPEC §6.8.1 row 6)
                KeyCode::Char('d') if key.modifiers.contains(Modifiers::CONTROL) => {}
                _ => close = true,
            },
        }
        if open_help {
            self.open_modal_help();
            return;
        }
        if let Some(choice) = help_choice {
            let Some(Modal::Help { acts, .. }) = self.modal.take() else { return };
            self.modal = self.modal_stack.pop();
            let mut acts = acts;
            if let Some(i) = choice
                && i < acts.len()
            {
                match acts.swap_remove(i) {
                    HelpAct::Key(k) if self.modal.is_some() => self.handle_modal_key(k),
                    HelpAct::Key(k) => self.handle_key(k),
                    HelpAct::Action(a) => {
                        self.run_action(&a);
                    }
                }
            }
            return;
        }
        if close {
            self.modal = self.modal_stack.pop();
        }
    }
}
