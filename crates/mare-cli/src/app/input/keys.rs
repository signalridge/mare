//! Key routing: the main input's actions and key handling.

use super::prompt_history::HistNav;
use crate::app::*;

impl App {
    /// Run an action (core, Lua, or `key/<name>` for a plugin): false when it declined the key.
    pub(in crate::app) fn run_action(&mut self, action: &str) -> bool {
        self.run_action_on(action, None)
    }

    /// [`Self::run_action`] for a key pressed in a context (a Lua action gets `{key, context}`).
    pub(in crate::app) fn run_action_on(&mut self, action: &str, key: Option<(&str, &str)>) -> bool {
        match action {
            // Esc (SPEC §6.8.1): a completion menu only closes (row 7); `!` with nothing after it
            // leaves shell mode (row 8, pi interactive-mode.ts onEscape); otherwise the plugins
            // decide — interrupt the running work, or the double-Esc /undo picker when idle
            "interrupt" => {
                if self.completion.is_open() {
                    self.completion.invalidate();
                } else if self.working.is_none() && matches!(self.ed().raw_text().trim(), "!" | "!!") {
                    self.ed().clear();
                } else {
                    self.interrupt();
                }
            }
            "transcript" => self.transcript_overlay(),
            // all key bindings, searchable (Claude Code "? for shortcuts", lazygit menu); `?`
            // runs it on an empty input (its default binding's `when`)
            "keymap-help" => self.open_keymap_help(),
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
                self.notices.push((format!("Tool output: {mode}"), "info".into(), Instant::now()));
            }
            // Ctrl+D (SPEC §6.8.1): nothing with a menu open (row 7); with a draft the editor
            // deletes the character after the cursor (rows 2, 11); while working it never exits
            // (rows 3, 4, 9 — Codex exits here, mare doesn't); on an empty input it exits
            "quit-if-empty" => {
                if self.completion.is_open() {
                    return true;
                }
                if !self.ed().is_empty() {
                    return false;
                }
                if self.working.is_some() {
                    self.notices.push(("Ctrl+C to stop".into(), "info".into(), Instant::now()));
                } else {
                    self.request_quit();
                }
            }
            "quit" => self.request_quit(),
            "suspend" if cfg!(windows) => self.notices.push((
                "Ctrl+Z (suspend) is not supported on Windows".into(),
                "info".into(),
                Instant::now(),
            )),
            "suspend" => self.suspend_requested = true,
            // select mode (SPEC §6.5): the mouse selects text in the live area, release copies
            "select-mode" => {
                if self.select.active() {
                    self.leave_select_mode();
                } else {
                    self.select.enter();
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
                if let Some(c) = self.completion.popup.take() {
                    self.accept_completion(c);
                } else {
                    self.request_completion(true);
                }
            }
            "newline" => {
                let act = self.ed().apply(mare_tui::editor::TextOp::Newline);
                return self.apply_editor_action(act);
            }
            "external-editor" => self.external_editor(),
            "paste-image" => match mare_binding::image::from_clipboard(2000) {
                Ok(Some(img)) => self.attach(img),
                Ok(None) => return false, // no image: let the editor handle the key
                Err(e) => self.notices.push((format!("clipboard: {e}"), "warning".into(), Instant::now())),
            },
            // Ctrl+B: move the running foreground command to the background (`key/background`,
            // the tools plugin); with nothing running the key stays the editor's (cursor left)
            "background" if self.working.is_none() => return false,
            "editor.submit" => {
                if self.modal.is_some() {
                    return false;
                }
                let act = self.ed().enter();
                return self.apply_editor_action(act);
            }
            "input.accept" => {
                let Some(Modal::Input { editor, reply, .. }) = self.modal.as_mut() else {
                    return false;
                };
                let (t, _) = editor.text_with_elements();
                if let Some(r) = reply.take() {
                    let _ = r.send(Ok(t));
                }
                self.modal = self.modal_stack.pop();
            }
            "input.cancel" => {
                let Some(Modal::Input { reply, .. }) = self.modal.as_mut() else {
                    return false;
                };
                if let Some(r) = reply.take() {
                    let _ = r.send(Err(Dismissed::Cancelled));
                }
                self.modal = self.modal_stack.pop();
            }
            other => {
                if let Some(op) = mare_tui::editor::TextOp::parse(other) {
                    if let Some(Modal::Input { editor, .. }) = self.modal.as_mut() {
                        return editor.apply(op) != EditorAction::Unhandled;
                    }
                    if self.modal.is_some() {
                        return false;
                    }
                    let act = self.ed().apply(op);
                    return self.apply_editor_action(act);
                }
                return self
                    .modal_action(other)
                    .or_else(|| self.view_action(other))
                    .unwrap_or_else(|| self.lua_action(other, key));
            }
        }
        true
    }

    /// Context lookup chain when the main editor has focus.
    pub(in crate::app) fn editor_chain(&self, select_active: bool) -> Vec<String> {
        let mut chain = Vec::with_capacity(8);
        if self.completion.is_open() {
            chain.push("editor.completion".into());
        }
        if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) != mare_tui::queue_keys::OFF {
            chain.push("editor.queue".into());
        }
        if self.history.browsing() {
            chain.push("editor.history".into());
        }
        if select_active {
            chain.push("editor.selection".into());
        }
        chain.extend(self.keymap.active_subcontexts_for("editor"));
        chain.push("editor".into());
        chain.push("text".into());
        chain.push("global".into());
        chain
    }

    /// Active context lookup chain for the focused editor (`select` mode or text selection).
    pub(in crate::app) fn current_editor_chain(&self) -> Vec<String> {
        let has_sel = self.ed().selection().is_some();
        self.editor_chain(self.select.active() || has_sel)
    }

    /// Start a key sequence when `ks` is a bound prefix along `chain`.
    pub(in crate::app) fn try_prefix(&mut self, chain: &[&str], ks: &str, focus: KeyFocus) -> bool {
        if self.keymap.is_prefix(chain, ks) {
            self.pending_prefix = Some((ks.to_string(), focus));
            true
        } else {
            false
        }
    }

    /// Consume a pending sequence prefix: Esc cancels it, any other key runs `"<prefix> <ks>"` along `chain`.
    pub(in crate::app) fn complete_prefix(
        &mut self,
        expected: KeyFocus,
        key: &KeyEvent,
        ks: &str,
        chain: &[&str],
    ) -> bool {
        let Some((p, focus)) = self.pending_prefix.take() else {
            return false;
        };
        if focus == expected && key.code != KeyCode::Escape {
            self.run_bindings(chain, &format!("{p} {ks}"), false);
        }
        true
    }

    pub(in crate::app) fn handle_key(&mut self, key: KeyEvent) {
        self.handle_key_inner(key);
        self.sync_editor_state();
    }

    fn handle_key_inner(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if mare_tui::keys::is_ctrl_c(&key) {
            self.handle_ctrl_c();
            return;
        }
        // an overlay (the transcript, a child's view) with a modal over it: the modal takes the
        // keys, Esc included; the overlay stays open underneath (SPEC §6.1)
        if self.transcript.is_open() {
            match self.modal {
                Some(_) => self.handle_modal_key(key),
                None => self.handle_transcript_key(key),
            }
            return;
        }
        if self.handle_paste_burst_key(key) {
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        // Esc leaves select mode; any other key leaves it and does what it does.
        let select_active = self.select.active();
        if select_active {
            self.leave_select_mode();
            if key.code == KeyCode::Escape {
                return;
            }
        }
        self.keymap.sync_from(&self.ui.keymap.read().unwrap());
        let ks = key_to_string(&key);
        let chain = self.current_editor_chain();
        let chain_refs: Vec<&str> = chain.iter().map(String::as_str).collect();
        // which-key (Yazi): after a prefix of multi-key bindings (`ctrl+x` of `ctrl+x g`), the next
        // key completes the sequence; Esc or an unbound key cancels
        if self.complete_prefix(KeyFocus::Editor, &key, &ks, &chain_refs) {
            return;
        }
        if self.try_prefix(&chain_refs, &ks, KeyFocus::Editor) {
            return;
        }
        if self.handle_completion_popup_key(&key) {
            return;
        }
        // Ctrl+R while browsing history (↑) searches it; otherwise Ctrl+R is whatever the keymap
        // says (the review page by default)
        if self.history.browsing() && ks == "ctrl+r" {
            self.history_search();
            return;
        }
        if self.route_queue_key(&key) {
            return;
        }
        // Editor/text bindings and the line editor's kernel keys take priority over `global` so
        // `global` bindings (e.g. `<Up>`) cannot steal editor navigation or typing.
        let (before_global, has_global) = match chain_refs.last() {
            Some(&"global") => (&chain_refs[..chain_refs.len() - 1], true),
            _ => (&chain_refs[..], false),
        };
        if self.dispatch_bindings_stops(before_global, &ks, false) {
            return;
        }
        let printable =
            mare_tui::keys::printable_char(&key).is_some() || mare_shared::bindings::is_printable_key_name(&ks);
        if printable && self.keymap.should_swallow_printable(before_global) {
            return;
        }
        if self.handle_editor_key(key) {
            return;
        }
        if has_global && !mare_shared::bindings::is_printable_key_name(&ks) {
            self.run_bindings(&["global"], &ks, false);
        }
    }

    /// The reserved interrupt key acts on the topmost focus before any keymap lookup.
    fn handle_ctrl_c(&mut self) {
        if let Some(modal) = self.modal.take() {
            if matches!(self.pending_prefix, Some((_, KeyFocus::Select))) {
                self.pending_prefix = None;
            }
            match modal {
                Modal::Select { reply: Some(reply), .. } => {
                    let _ = reply.send(Err(Dismissed::Interrupted));
                }
                Modal::Input { reply: Some(reply), .. } => {
                    let _ = reply.send(Err(Dismissed::Interrupted));
                }
                _ => {}
            }
            self.modal = self.modal_stack.pop();
            self.notify_highlight();
            return;
        }
        if self.pending_prefix.take().is_some() {
            return;
        }
        if self.transcript.is_open() {
            if !self.transcript.cancel_typing_search() {
                self.close_transcript();
            }
            return;
        }
        if self.completion.is_open() {
            self.completion.invalidate();
            return;
        }
        if self.select.active() {
            if self.copy_selection() {
                return;
            }
            self.leave_select_mode();
        }
        if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::SELECTING {
            self.ui.queue_mode.store(mare_tui::queue_keys::OFF, std::sync::atomic::Ordering::Relaxed);
            self.emit("input/queue-cancel", serde_json::json!({}));
        }
        if self.stopping() {
            mare_binding::stopping::force();
            self.notices.push(("Force-stopping (SIGKILL)".into(), "warning".into(), Instant::now()));
        } else if !self.ed().is_empty() {
            self.clear_draft();
        } else if self.working.is_some() {
            self.interrupt();
        } else if self.quit_armed.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
            self.quit_armed = None;
            self.request_quit();
        } else {
            self.quit_armed = Some(Instant::now());
            self.notices.push_for(QUIT_HINT, "info", QUIT_WINDOW);
        }
    }

    /// Pastes the terminal didn't bracket arrive as fast key streams: an Enter inside one is a
    /// newline, not a submit (Codex paste_burst); the Enter Windows Terminal sends right after
    /// a bracketed paste is dropped (jcode paste_guard).
    fn handle_paste_burst_key(&mut self, key: KeyEvent) -> bool {
        let now = Instant::now();
        let plain = !key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT);
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => {
                if self.paste_guard.swallow_enter(now) {
                    return true;
                }
                if self.burst_enabled && self.modal.is_none() && self.burst.enter_is_newline(now) {
                    self.ed().insert_str("\n");
                    return true;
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
        false
    }

    fn handle_completion_popup_key(&mut self, key: &KeyEvent) -> bool {
        let Some(c) = &mut self.completion.popup else { return false };
        match key.code {
            KeyCode::Up => {
                c.selected = c.selected.checked_sub(1).unwrap_or(c.items.len().saturating_sub(1));
                true
            }
            KeyCode::Down => {
                c.selected = (c.selected + 1) % c.items.len().max(1);
                true
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                let c = self.completion.popup.take().unwrap();
                let auto = c.items.get(c.selected).is_some_and(|i| i.insert.starts_with('/') && i.auto_execute);
                self.accept_completion(c);
                if auto && self.ed().raw_text().split_whitespace().count() == 1 {
                    // run a bare command immediately
                    let (text, elements) = self.ed().text_with_elements();
                    self.ed().set_submitted_elements(elements);
                    self.ed().clear();
                    self.submit(text.trim_end().to_string());
                }
                true
            }
            _ => false,
        }
    }

    /// Queued messages (SPEC §6.8): ↑ selects one, Enter edits it in place (`queue_keys`).
    fn route_queue_key(&mut self, key: &KeyEvent) -> bool {
        let empty = self.ed().is_empty();
        match mare_tui::queue_keys::route(
            self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed),
            self.ui.queued.load(std::sync::atomic::Ordering::Relaxed),
            empty,
            self.history.browsing(),
            self.completion.is_open(),
            key,
        ) {
            mare_tui::queue_keys::Route::Pass => false,
            mare_tui::queue_keys::Route::LeaveThenPass => {
                self.ui.queue_mode.store(mare_tui::queue_keys::OFF, std::sync::atomic::Ordering::Relaxed);
                self.emit("input/queue-cancel", serde_json::json!({}));
                false
            }
            mare_tui::queue_keys::Route::Emit { event, delta, mode } => {
                self.ui.queue_mode.store(mode, std::sync::atomic::Ordering::Relaxed);
                self.emit(event, delta.map_or_else(|| serde_json::json!({}), |d| serde_json::json!({ "delta": d })));
                true
            }
        }
    }

    fn apply_editor_action(&mut self, act: EditorAction) -> bool {
        match act {
            EditorAction::Submit(text) => self.submit(text),
            EditorAction::Changed => {
                self.history.reset();
                self.request_completion(false);
            }
            EditorAction::HistoryPrev => {
                let raw = self.ed().raw_text();
                if let Some(text) = self.history.prev(|| raw) {
                    self.ed().recall(&text, true);
                }
            }
            EditorAction::HistoryNext => match self.history.next() {
                HistNav::Recall(text) => self.ed().recall(&text, false),
                HistNav::Draft(d) => self.ed().set_text(&d),
                HistNav::Stay => {}
            },
            EditorAction::None => {}
            EditorAction::Unhandled => return false,
        }
        true
    }

    fn handle_editor_key(&mut self, key: KeyEvent) -> bool {
        let Some(c) = mare_tui::keys::printable_char(&key) else {
            return false;
        };
        let act = self.ed().insert_char(c);
        self.apply_editor_action(act)
    }
}
