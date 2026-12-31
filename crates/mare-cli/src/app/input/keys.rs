//! Key routing: the main input's actions and key handling.

use super::prompt_history::HistNav;
use crate::app::*;

/// Modified character input (Windows AltGr `Ctrl+Alt`, Option-composed `Alt+<non-ASCII>`)
/// that must check editor/global/modal shortcuts before falling back to text insertion.
pub(in crate::app) fn modified_text_char(key: &KeyEvent) -> Option<char> {
    if key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT) {
        mare_tui::keys::printable_char(key)
    } else {
        None
    }
}

/// Filter line-editing ops to single-line actions so multi-line navigation/newlines pass through
/// to dialog list handlers (up/down, accept).
fn is_single_line_text_op(op: mare_tui::editor::TextOp) -> bool {
    !matches!(
        op,
        mare_tui::editor::TextOp::Newline
            | mare_tui::editor::TextOp::Up
            | mare_tui::editor::TextOp::Down
            | mare_tui::editor::TextOp::SelectUp
            | mare_tui::editor::TextOp::SelectDown
    )
}

impl App {
    /// Whether the first active binding of a key is the requested core action.
    pub(in crate::app) fn key_selects_action(&self, chain: &[&str], key: &str, action: &str) -> bool {
        let state = if self.keymap.chain_needs_state(chain, key) { self.key_state() } else { 0 };
        self.keymap.chain_resolve(chain, key, state, false).0.first().is_some_and(|(_, name)| *name == action)
    }

    /// Run an action (core or Lua): false when it declined the key.
    pub(in crate::app) fn run_action(&mut self, action: &str) -> bool {
        self.run_action_on(action, None)
    }

    /// [`Self::run_action`] for a key pressed in a context (a Lua action gets `{key, context}`).
    pub(in crate::app) fn run_action_on(&mut self, action: &str, key: Option<(&str, &str)>) -> bool {
        match action {
            // Esc: a completion menu only closes (row 7); `!` with nothing after it
            // leaves shell mode (row 8 onEscape); otherwise the plugins
            // decide — interrupt the running work, or the double-Esc /undo picker when idle
            "interrupt" => {
                if self.completion.is_open() {
                    self.completion.invalidate();
                } else if self.working.is_none() && self.fullscreen_is_scrolled_up() {
                    self.fullscreen_scroll_bottom();
                } else if self.working.is_none() && matches!(self.ed().raw_text().trim(), "!" | "!!") {
                    self.bump_draft_generation();
                    self.ed().clear();
                } else {
                    self.interrupt();
                }
            }
            "transcript" => self.transcript_overlay(),
            "transcript.page_up" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_scroll_page(-1);
            }
            "transcript.page_down" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_scroll_page(1);
            }
            "transcript.top" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_scroll_top();
            }
            "transcript.bottom" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_scroll_bottom();
            }
            "transcript.prev_prompt" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_jump_prompt(-1);
            }
            "transcript.next_prompt" => {
                if !self.is_fullscreen() {
                    return false;
                }
                self.fullscreen_jump_prompt(1);
            }
            "transcript.focus_blocks" => return self.focus_blocks(),
            "blocks.prev" => return self.step_block_focus(-1),
            "blocks.next" => return self.step_block_focus(1),
            "blocks.toggle" => return self.toggle_focused_block(),
            "blocks.leave" => {
                if self.focused_block_index().is_none() {
                    return false;
                }
                self.leave_block_focus();
            }
            // all key bindings, searchable; `?`
            // runs it on an empty input (its default binding's `when`)
            "keymap-help" => self.open_keymap_help(),
            "toggle-expand" => {
                // Ctrl+O: toggle compact/expanded tool output and thinking across both committed
                // scrollback (via debounced reflow) and live blocks.
                self.set_expand_all(!self.expand_all);
                let ui = self.ui.clone();
                let tx = ui.i18n.bind(mare_shared::i18n::CORE_NS);
                let mode = if self.expand_all { tx.tr("expanded") } else { tx.tr("compact") };
                self.push_notice_with_id(
                    (tx.trf("Tool output: {mode}", &[("mode", &mode)]), "info".into(), app_now()),
                    Some("toggle-expand".into()),
                );
            }
            // Ctrl+D: nothing with a menu open (row 7); with a draft the editor
            // deletes the character after the cursor (rows 2, 11); while working it never exits
            // (rows 3, 4, 9 exits here, mare doesn't); on an empty input it exits
            "quit-if-empty" => {
                if self.completion.is_open() {
                    return true;
                }
                if !self.ed().is_empty() {
                    return false;
                }
                if self.working.is_some() {
                    let msg = self.ui.i18n.bind(mare_shared::i18n::CORE_NS).tr("Ctrl+C to stop").into_owned();
                    self.push_notice((msg, "info".into(), Instant::now()));
                } else {
                    self.request_quit();
                }
            }
            "quit" => self.request_quit(),
            "suspend" if cfg!(windows) => {
                let ui = self.ui.clone();
                let tx = ui.i18n.bind(mare_shared::i18n::CORE_NS);
                let label = key
                    .map(|(k, _)| format!("{} ({})", mare_shared::bindings::key_label(k), tx.tr("suspend")))
                    .unwrap_or_else(|| tx.tr("Suspend").into_owned());
                self.push_notice((
                    tx.trf("{label} is not supported on Windows", &[("label", &label)]),
                    "info".into(),
                    Instant::now(),
                ))
            }
            "suspend" => self.suspend_requested = true,
            "detach" => {
                if crate::detach::is_worker() {
                    self.detach_terminal();
                } else {
                    let msg = self
                        .ui
                        .i18n
                        .bind(mare_shared::i18n::CORE_NS)
                        .tr("This session is not detachable (start with MARE_DETACHABLE=1 or --set detachable=true)")
                        .into_owned();
                    self.push_notice((msg, "info".into(), Instant::now()));
                }
            }
            // select mode: the mouse selects text in the live area, release copies
            "select-mode" => {
                if self.select.active() {
                    self.leave_select_mode();
                } else {
                    self.select.enter();
                    mare_tui::modes::set_mouse(true);
                }
            }
            "redraw" => {
                if self.transcript.is_open() {
                    self.transcript.frame.clear();
                } else if let Some(fs) = self.fullscreen.as_mut() {
                    fs.invalidate_cache();
                    fs.invalidate_frame();
                } else {
                    self.rebuild_history();
                }
            }
            // Ctrl+S (steer: into the running turn) / Alt+Enter (follow-up): only a prompt goes to
            // the agent's queues; a slash command or a `!cmd` is no message for the model and
            // runs as Enter runs it; pasted images travel with either
            "steer" => self.send_special("input/steer"),
            "history-search" => self.history_search(),
            "follow-up" => self.send_special("input/follow-up"),
            "complete" => {
                if self.completion.is_rendered_visible() && self.completion_matches_current_token() {
                    if let Some(c) = self.completion.popup.take() {
                        self.completion.invalidate();
                        self.accept_completion(c);
                    }
                } else {
                    self.completion.invalidate();
                    self.request_completion(true);
                }
            }
            "newline" => {
                let act = self.ed().apply(mare_tui::editor::TextOp::Newline);
                return self.apply_editor_action(act);
            }
            "external-editor" => self.external_editor_requested = true,
            "paste-image" => return self.paste_clipboard(),
            "text.up" | "text.down" if self.completion.is_rendered_visible() => {
                let c = self.completion.popup.as_mut().expect("open completion");
                c.selected = if action == "text.up" {
                    c.selected.checked_sub(1).unwrap_or(c.items.len().saturating_sub(1))
                } else {
                    (c.selected + 1) % c.items.len().max(1)
                };
            }
            "completion.page_up" | "completion.page_down" => {
                if !self.completion.is_rendered_visible() {
                    return false;
                }
                let page = self.completion.rendered_height().max(1);
                let c = self.completion.popup.as_mut().expect("open completion");
                c.selected = if action == "completion.page_up" {
                    c.selected.saturating_sub(page)
                } else {
                    (c.selected + page).min(c.items.len().saturating_sub(1))
                };
            }
            "editor.submit" => {
                if self.modal.is_some() {
                    return false;
                }
                if self.completion.is_rendered_visible() {
                    if self.completion_exact_argument_match() {
                        if self.block_submit_while_pasting() {
                            return true;
                        }
                        self.completion.invalidate();
                        let act = self.ed().enter();
                        return self.apply_editor_action(act);
                    }
                    if self.completion_matches_current_token() {
                        let verbatim_auto_command = self.completion.popup.as_ref().is_some_and(|c| {
                            c.items.get(c.selected).is_some_and(|i| {
                                i.insert.starts_with('/')
                                    && i.auto_execute
                                    && i.cursor_offset.is_none()
                                    && i.consume_trailing.as_deref().is_none_or(str::is_empty)
                                    && self.ed().raw_text() == i.insert.trim_end()
                            })
                        });
                        if verbatim_auto_command {
                            if self.block_submit_while_pasting() {
                                return true;
                            }
                            self.completion.invalidate();
                            let act = self.ed().enter();
                            return self.apply_editor_action(act);
                        }
                        if let Some(c) = self.completion.popup.take() {
                            self.completion.invalidate();
                            if self.ed().raw_text().trim() == "/" && c.selected == 0 {
                                let msg = self
                                    .ui
                                    .i18n
                                    .bind(mare_shared::i18n::CORE_NS)
                                    .tr("Type a command name after / (or /help)")
                                    .into_owned();
                                self.push_notice((msg, "info".into(), app_now()));
                                return true;
                            }
                            let auto =
                                c.items.get(c.selected).is_some_and(|i| i.insert.starts_with('/') && i.auto_execute);
                            self.accept_completion(c);
                            if auto && self.ed().raw_text().split_whitespace().count() == 1 {
                                if self.block_submit_while_pasting() {
                                    return true;
                                }
                                let (text, elements) = self.ed().text_with_elements();
                                self.ed().set_submitted_elements(elements);
                                self.ed().clear();
                                self.submit(text.trim_end().to_string());
                            }
                            return true;
                        }
                    } else {
                        self.completion.invalidate();
                        return true;
                    }
                }
                if self.block_submit_while_pasting() {
                    return true;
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
                self.pop_modal_or_promote_delayed();
            }
            "input.cancel" => {
                let Some(Modal::Input { reply, .. }) = self.modal.as_mut() else {
                    return false;
                };
                if let Some(r) = reply.take() {
                    let _ = r.send(Err(Dismissed::Cancelled));
                }
                self.pop_modal_or_promote_delayed();
            }
            other => {
                if let Some(op) = mare_tui::editor::TextOp::parse(other) {
                    if let Some(Modal::Input { editor, .. }) = self.modal.as_mut() {
                        return editor.apply(op) != EditorAction::Unhandled;
                    }
                    if let Some(Modal::Select { filter, searching, selected, .. }) = self.modal.as_mut()
                        && *searching
                    {
                        if !is_single_line_text_op(op) {
                            return false;
                        }
                        let act = filter.apply(op);
                        if act == EditorAction::Changed {
                            *selected = 0;
                        }
                        if op == mare_tui::editor::TextOp::DeleteBack && filter.is_empty() {
                            *searching = false;
                        }
                        return act != EditorAction::Unhandled;
                    }
                    if let Some(Modal::Help { filter, .. }) = self.modal.as_mut() {
                        if !is_single_line_text_op(op) {
                            return false;
                        }
                        let act = filter.apply(op);
                        if act == EditorAction::Changed {
                            self.reset_help_selection();
                        }
                        return act != EditorAction::Unhandled;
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
        let state = self.key_state();
        if self.keymap.is_prefix_for_state(chain, ks, state) {
            self.pending_prefix = Some((ks.to_string(), focus));
            true
        } else {
            false
        }
    }

    /// Consume a pending sequence prefix: the focused context's cancel binding cancels it.
    /// Returns `true` if the key was consumed by an active prefix matching `expected` focus
    /// (including extending into a deeper multi-key prefix chain).
    pub(in crate::app) fn complete_prefix(
        &mut self,
        expected: KeyFocus,
        _key: &KeyEvent,
        ks: &str,
        chain: &[&str],
    ) -> bool {
        let Some((p, focus)) = self.pending_prefix.take() else {
            return false;
        };
        if focus != expected {
            return false;
        }
        let cancel_action = match expected {
            KeyFocus::Editor => "interrupt",
            KeyFocus::Blocks => "blocks.leave",
            KeyFocus::Transcript => "view.back",
            KeyFocus::Select => "select.back",
        };
        if self.key_selects_action(chain, ks, cancel_action) {
            return true;
        }
        let seq = format!("{p} {ks}");
        let state = self.key_state();
        if self.keymap.is_prefix_for_state(chain, &seq, state) {
            self.pending_prefix = Some((seq, expected));
            return true;
        }
        self.run_bindings(chain, &seq, false);
        true
    }

    pub(in crate::app) fn pending_burst_deadline(&self) -> Option<Instant> {
        self.burst_enabled.then(|| self.burst.pending_help_deadline()).flatten()
    }

    pub(in crate::app) fn flush_pending_burst_at(&mut self, _now: Instant) -> bool {
        let Some((held, held_at)) = self.burst.take_pending_help() else {
            return false;
        };
        if self.burst_enabled && self.modal.is_none() && !self.transcript.is_open() && !self.select.active() {
            self.dispatch_held_help(held, held_at);
            return true;
        }
        false
    }

    fn dispatch_held_help(&mut self, ch: char, at: Instant) {
        self.handle_key_inner(KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE), at, false);
        self.sync_editor_state();
    }

    pub(in crate::app) fn handle_key(&mut self, key: KeyEvent) {
        self.handle_key_at(key, mare_tui::render::clock_now());
    }

    pub(in crate::app) fn handle_key_at(&mut self, key: KeyEvent, at: Instant) {
        if key.kind == KeyEventKind::Release || matches!(key.code, KeyCode::Modifier(_)) {
            return;
        }
        if let Some((held, held_at)) = self.burst.take_pending_help()
            && self.burst_enabled
            && self.modal.is_none()
            && !self.transcript.is_open()
            && !self.select.active()
            && !mare_tui::keys::is_ctrl_c(&key)
        {
            if modified_text_char(&key).is_none()
                && mare_tui::keys::printable_char(&key).is_some()
                && at.saturating_duration_since(held_at) <= mare_tui::paste::CHAR_INTERVAL
            {
                self.burst.promote_pending_help(at);
                let act = self.ed().insert_char(held);
                self.apply_editor_action(act);
                self.record_editor_activity(at);
            } else {
                self.dispatch_held_help(held, held_at);
            }
        }
        self.handle_key_inner(key, at, true);
        self.sync_editor_state();
    }

    fn handle_key_inner(&mut self, key: KeyEvent, at: Instant, allow_hold_help: bool) {
        if key.kind == KeyEventKind::Release || matches!(key.code, KeyCode::Modifier(_)) {
            return;
        }
        if mare_tui::keys::is_ctrl_c(&key) {
            self.handle_ctrl_c_at(at);
            return;
        }
        self.disarm_quit();
        self.keymap.sync_from(&self.ui.keymap.read().unwrap());
        // an overlay (the transcript, a child's view) with a visible modal over it: the modal takes
        // the keys, Esc included; the overlay stays open underneath. A child approval belonging to a
        // different subagent is hidden and non-interactive while another child view is open.
        if self.transcript.is_open() {
            if self.modal_visible_in_current_view() {
                let _ = self.handle_modal_key_at(key, at);
            } else {
                self.handle_transcript_key(key);
            }
            return;
        }
        if self.modal.is_none() && self.focused_block_index().is_some() {
            let ks = key_to_string(&key);
            if self.complete_prefix(KeyFocus::Blocks, &key, &ks, &["blocks", "global"]) {
                return;
            }
            if self.try_prefix(&["blocks", "global"], &ks, KeyFocus::Blocks) {
                return;
            }
            let printable_key = modified_text_char(&key).is_none() && mare_shared::bindings::is_printable_key_name(&ks);
            let blocks_chain: &[&str] = if printable_key { &["blocks"] } else { &["blocks", "global"] };
            if self.dispatch_bindings_stops(blocks_chain, &ks, printable_key) {
                return;
            }
            self.leave_block_focus();
        }
        let is_modified_text = modified_text_char(&key).is_some();
        let editor_modified_text = self.modal.is_none() && is_modified_text;
        let modal_modified_text = self.modal.is_some() && is_modified_text;
        if allow_hold_help
            && self.burst_enabled
            && self.modal.is_none()
            && !self.select.active()
            && self.pending_prefix.is_none()
            && !self.burst.active(at)
            && !is_modified_text
            && mare_tui::keys::printable_char(&key) == Some('?')
        {
            let chain = self.current_editor_chain();
            let refs: Vec<&str> = chain.iter().map(String::as_str).collect();
            if self.key_selects_action(&refs, "?", "keymap-help") {
                self.burst.hold_help('?', at);
                self.blur_tasks_dock();
                return;
            }
        }
        if !editor_modified_text && !modal_modified_text && self.handle_paste_burst_key(key, at) {
            self.blur_tasks_dock();
            return;
        }
        if self.modal.is_some() {
            if modal_modified_text {
                // Match modal shortcuts before treating modified composed text (AltGr/Option) as paste text.
                // If the modal falls back to text, restore the prior burst and classify it then.
                self.paste_guard.clear();
                let saved_burst = std::mem::take(&mut self.burst);
                if !self.handle_modal_key_at(key, at) {
                    self.burst = saved_burst;
                    self.handle_paste_burst_key(key, at);
                }
            } else {
                self.handle_modal_key_at(key, at);
            }
            return;
        }
        let ks = key_to_string(&key);
        self.last_key_select = None;
        // The interrupt or select-mode toggle binding leaves select mode; other keys leave it and
        // keep their normal action.
        let select_active = self.select.active();
        if select_active {
            let chain = self.current_editor_chain();
            let refs: Vec<&str> = chain.iter().map(String::as_str).collect();
            let stay_off =
                self.key_selects_action(&refs, &ks, "interrupt") || self.key_selects_action(&refs, &ks, "select-mode");
            self.leave_select_mode();
            if stay_off {
                return;
            }
        }
        // Treat a modified key as a shortcut while resolving bindings; restore the
        // prior burst only if the key actually falls back to text.
        let saved_burst = editor_modified_text.then(|| {
            self.paste_guard.clear();
            std::mem::take(&mut self.burst)
        });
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
        // Editor/text bindings and the line editor's kernel keys take priority over `global` so
        // `global` bindings (e.g. `<Up>`) cannot steal editor navigation or typing.
        let (before_global, has_global) = match chain_refs.last() {
            Some(&"global") => (&chain_refs[..chain_refs.len() - 1], true),
            _ => (&chain_refs[..], false),
        };
        let prev_rev = self.ed().text_revision();
        let modified_text = modified_text_char(&key);
        let printable = modified_text.is_some()
            || mare_tui::keys::printable_char(&key).is_some()
            || mare_shared::bindings::is_printable_key_name(&ks);
        let mut handled_in_editor = false;
        if self.dispatch_editor_bindings_stops(before_global, &ks) {
            handled_in_editor = true;
        } else if modified_text.is_none() && printable && self.keymap.should_swallow_printable(before_global) {
            handled_in_editor = true;
        } else if modified_text.is_none() && self.handle_editor_key(key) {
            handled_in_editor = true;
        }
        let is_enter = ks == "enter" || ks.ends_with("+enter");
        if self.ed().text_revision() != prev_rev || printable || is_enter {
            self.record_editor_activity(app_now());
        }
        if handled_in_editor {
            return;
        }
        if has_global
            && (modified_text.is_some() || !mare_shared::bindings::is_printable_key_name(&ks))
            && self.dispatch_bindings_stops(&["global"], &ks, false)
        {
            return;
        }
        if let Some(burst) = saved_burst
            && !self.keymap.should_swallow_printable(before_global)
        {
            self.burst = burst;
            self.handle_paste_burst_key(key, at);
            self.handle_editor_key(key);
        }
    }

    /// The reserved interrupt key acts on the topmost focus before any keymap lookup.
    fn handle_ctrl_c_at(&mut self, now: Instant) {
        if (!self.transcript.is_open() || self.modal_visible_in_current_view())
            && let Some(modal) = self.take_modal()
        {
            self.disarm_quit();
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
            self.pop_modal_or_promote_delayed();
            return;
        }
        if self.pending_prefix.take().is_some() {
            self.disarm_quit();
            return;
        }
        self.leave_block_focus();
        if self.transcript.is_open() {
            self.disarm_quit();
            if !self.transcript.cancel_typing_search() {
                if self.transcript.is_plugin_view() {
                    let _ = self.lua_action("tasks.parent", None);
                }
                self.close_transcript();
            }
            return;
        }
        if self.completion.is_open() {
            self.disarm_quit();
            self.completion.invalidate();
            return;
        }
        if self.select.active() {
            self.disarm_quit();
            if !self.copy_selection() {
                self.leave_select_mode();
            }
            return;
        }
        let prev_qmode = self.cancel_queue_mode(true);
        if prev_qmode != mare_tui::queue_keys::OFF {
            if prev_qmode == mare_tui::queue_keys::EDITING && !self.ed().is_empty() {
                self.clear_draft();
            }
            return;
        }
        let ui = self.ui.clone();
        let tx = ui.i18n.bind(mare_shared::i18n::CORE_NS);
        if self.stopping() {
            let killed = mare_binding::stopping::force();
            if killed > 0 || mare_binding::stopping::active() {
                self.disarm_quit();
                self.push_notice((tx.tr("Force-stopping (SIGKILL)").into_owned(), "warning".into(), now));
            } else if self.quit_armed.is_some_and(|t| now.saturating_duration_since(t) < QUIT_WINDOW) {
                self.disarm_quit();
                self.request_quit();
            } else {
                self.quit_armed = Some(now);
                self.push_notice_for_id(&tx.tr("Press Ctrl+C again to exit"), "info", QUIT_WINDOW, QUIT_NOTICE_ID);
            }
        } else if !self.ed().is_empty() {
            self.disarm_quit();
            self.clear_draft();
        } else if self.working.is_some() {
            self.disarm_quit();
            self.interrupt();
        } else if self.quit_armed.is_some_and(|t| now.saturating_duration_since(t) < QUIT_WINDOW) {
            self.disarm_quit();
            self.request_quit();
        } else {
            self.quit_armed = Some(now);
            self.push_notice_for_id(&tx.tr("Press Ctrl+C again to exit"), "info", QUIT_WINDOW, QUIT_NOTICE_ID);
        }
    }

    /// Pastes the terminal didn't bracket arrive as fast key streams: an Enter inside one is a
    /// newline, not a submit; the Enter Windows Terminal sends right after
    /// a bracketed paste is dropped. Timed by arrival timestamp (`now`), not processing time.
    fn handle_paste_burst_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let printable = mare_tui::keys::printable_char(&key).is_some();
        let is_approval_or_confirm =
            self.is_approval_modal() || matches!(&self.modal, Some(Modal::Select { kind, .. }) if kind == "confirm");
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => {
                if self.paste_guard.swallow_enter(now) {
                    return true;
                }
                if self.burst_enabled
                    && (self.burst.enter_is_newline(now)
                        || (is_approval_or_confirm && self.burst.in_burst_sequence(now)))
                {
                    if self.modal.is_none() {
                        self.ed().insert_str("\n");
                        self.record_editor_activity(now);
                    }
                    return true;
                }
            }
            KeyCode::Tab if key.modifiers.is_empty() => {
                self.paste_guard.clear();
                if self.burst_enabled
                    && (self.burst.tab_is_literal(now) || (is_approval_or_confirm && self.burst.in_burst_sequence(now)))
                {
                    if self.modal.is_none() {
                        self.completion.invalidate();
                        self.history.reset();
                        self.ed().insert_str("\t");
                        self.record_editor_activity(now);
                    }
                    return true;
                }
                self.burst.clear();
            }
            KeyCode::Char(_) if printable => {
                self.burst.on_char(now);
                self.paste_guard.clear();
                if self.burst_enabled && is_approval_or_confirm && self.burst.in_burst_sequence(now) {
                    return true;
                }
            }
            _ => {
                self.burst.clear();
                self.paste_guard.clear();
            }
        }
        false
    }

    /// Queued messages: ↑ selects one, Enter edits it in place (`queue_keys`).
    pub(super) fn route_queue_action(&mut self, action: Option<&str>) -> bool {
        let empty = self.ed().is_empty();
        if self.queue_edit_loading && action == Some("editor.submit") && empty {
            return true;
        }
        match mare_tui::queue_keys::route(
            self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed),
            self.ui.queued.load(std::sync::atomic::Ordering::Relaxed),
            empty,
            self.history.browsing(),
            self.completion.is_open(),
            action,
        ) {
            mare_tui::queue_keys::Route::Pass => false,
            mare_tui::queue_keys::Route::LeaveThenPass => {
                self.cancel_queue_mode(true);
                false
            }
            mare_tui::queue_keys::Route::Emit { event, delta, mode } => {
                self.queue_edit_loading = event == "input/queue-edit";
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
                    if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
                        self.cancel_queue_mode(true);
                    }
                    self.bump_draft_generation();
                    self.ed().recall(&text, true);
                }
            }
            EditorAction::HistoryNext => match self.history.next() {
                HistNav::Recall(text) => {
                    if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
                        self.cancel_queue_mode(true);
                    }
                    self.bump_draft_generation();
                    self.ed().recall(&text, false);
                }
                HistNav::Draft(d) => {
                    if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
                        self.cancel_queue_mode(true);
                    }
                    self.bump_draft_generation();
                    self.ed().set_text(&d);
                }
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
