//! Transcript overlay keys: routing (search typing, a plugin view's composer, the transcript
//! layer's bindings), the core `view.*` actions and the message copy.

use super::search::{search_anchor, step_active};
use super::{TranscriptSearch, VIEW_ACTIONS};
use crate::app::*;

impl App {
    /// Ctrl+T `y`: the message at the reading position (a third down the page, like search) as
    /// `copy/request {text, kind, from = "transcript"}` for the `copy` plugin —
    /// the Markdown source when the block has one, else its text.
    fn copy_transcript_message(&mut self) {
        if self.transcript.src.is_some() {
            return;
        }
        let page = self.transcript_body_page_height();
        let at = self.transcript.top.unwrap_or(0) + page / 3;
        let lines = self.transcript_lines();
        let found = {
            let it = lines.first_intersecting(at.saturating_sub(1));
            it.into_iter()
                .find(|&(_, start, count)| at < start + count + 1)
                .map(|(block, _, _)| block)
                .or_else(|| self.blocks.len().checked_sub(1))
        };
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        let show_reasoning = self.show_reasoning;
        let Some(b) = found.and_then(|i| self.blocks.get_mut(i)) else { return };
        let text = match &b.md {
            Some(md) => md.text().to_string(),
            None => b
                .render(w, &theme, frame, Expand::All, show_reasoning, None, &self.ui.i18n)
                .iter()
                .map(|l| l.plain())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if text.trim().is_empty() {
            return;
        }
        let kind = b.kind.clone();
        self.emit("copy/request", serde_json::json!({ "text": text, "kind": kind, "from": "transcript" }));
    }

    pub(in crate::app) fn handle_transcript_key(&mut self, k: KeyEvent) {
        let page = self.transcript_body_page_height();
        let ks = key_to_string(&k);
        let typing = self.transcript.search.as_ref().is_some_and(|se| se.typing);
        let active_chain = self.transcript_chain();
        if self.complete_prefix(KeyFocus::Transcript, &k, &ks, &active_chain) {
            return;
        }
        // typing a search query: `transcript.search` -> printable -> query -> Esc/Backspace/Enter ->
        // `transcript` -> `global` (a mask in `transcript.search` stops the whole chain)
        if typing {
            if self.try_prefix(&["transcript.search"], &ks, KeyFocus::Transcript) {
                return;
            }
            if self.dispatch_bindings_stops(&["transcript.search"], &ks, false) {
                return;
            }
            if crate::app::input::modified_text_char(&k).is_some() {
                let tail: Vec<String> = self
                    .keymap
                    .chain_for("transcript")
                    .map(|c| c.into_iter().map(str::to_owned).collect())
                    .unwrap_or_default();
                let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();
                if self.try_prefix(&tail_refs, &ks, KeyFocus::Transcript)
                    || self.dispatch_bindings_stops(&tail_refs, &ks, false)
                {
                    return;
                }
            }
            if let Some(c) = mare_tui::keys::printable_char(&k) {
                if let Some(se) = self.transcript.search.as_mut() {
                    se.query.push(c);
                }
                return;
            }
            match k.code {
                KeyCode::Escape => {
                    self.transcript.search = None;
                    return;
                }
                KeyCode::Backspace => {
                    if let Some(se) = self.transcript.search.as_mut() {
                        se.query.pop();
                    }
                    return;
                }
                KeyCode::Enter => {
                    let lines = self.transcript_lines();
                    let max_top = lines.len().saturating_sub(page);
                    let width = self.width;
                    let tgen = mare_shared::style::theme_gen();
                    let se = self.transcript.search.as_mut().expect("checked");
                    se.typing = false;
                    se.matches = lines.find(&se.query);
                    se.dirty = false;
                    se.width = width;
                    se.theme_gen = tgen;
                    se.lines_len = lines.len();
                    let anchor = search_anchor(self.transcript.top.unwrap_or(0).min(max_top), page);
                    se.active = step_active(&se.matches, None, anchor, false);
                    if let Some(m) = se.active.map(|i| se.matches[i]) {
                        self.transcript.top = Some(m.saturating_sub(page / 3).min(max_top));
                    }
                    return;
                }
                _ => {}
            }
            let tail: Vec<String> = self
                .keymap
                .chain_for("transcript")
                .map(|c| c.into_iter().map(str::to_owned).collect())
                .unwrap_or_default();
            let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();
            if self.try_prefix(&tail_refs, &ks, KeyFocus::Transcript) {
                return;
            }
            self.run_bindings(&tail_refs, &ks, false);
            return;
        }
        if self.transcript.has_editable_composer() && self.handle_transcript_composer_key(k, &ks, &active_chain) {
            return;
        }
        let chain = self.transcript_chain();
        if self.try_prefix(&chain, &ks, KeyFocus::Transcript) {
            return;
        }
        self.run_bindings(&chain, &ks, false);
    }

    fn handle_transcript_composer_key(&mut self, k: KeyEvent, ks: &str, active_chain: &[&str]) -> bool {
        let Some(view_id) = self.transcript.active_view_id().map(str::to_string) else {
            return false;
        };
        if ks == "enter" {
            self.submit_transcript_composer();
            return true;
        }
        let modified_text = crate::app::input::modified_text_char(&k);
        if modified_text.is_none()
            && !k.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT)
            && let Some(c) = mare_tui::keys::printable_char(&k)
        {
            self.transcript.ensure_draft_mut(&view_id).editor.insert_char(c);
            return true;
        }
        if self.key_selects_action(&["editor"], ks, "paste-image") {
            let _ = self.paste_clipboard();
            return true;
        }
        if ks == "up" {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            if draft.editor.cursor().0 > 0 {
                draft.editor.apply(mare_tui::editor::TextOp::Up);
                return true;
            }
            return false;
        }
        if ks == "down" {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            if draft.editor.cursor().0 + 1 < draft.editor.line_count() {
                draft.editor.apply(mare_tui::editor::TextOp::Down);
                return true;
            }
            return false;
        }
        // Let navigation, sibling switching, cancel, and Esc go to transcript bindings first,
        // except explicit text-editing keys (`text.*`).
        let is_navigation_override = matches!(ks, "home" | "end" | "alt+left" | "alt+right");
        if !is_navigation_override {
            let text_chain = ["text"];
            let state = self.key_state();
            let (raw, _) = self.keymap.chain_resolve(&text_chain, ks, state, false);
            for (_, action) in raw {
                if let Some(op) = mare_tui::editor::TextOp::parse(action) {
                    self.transcript.ensure_draft_mut(&view_id).editor.apply(op);
                    return true;
                }
            }
        }
        if self.try_prefix(active_chain, ks, KeyFocus::Transcript)
            || self.dispatch_bindings_stops(active_chain, ks, false)
        {
            return true;
        }
        if let Some(c) = modified_text {
            self.transcript.ensure_draft_mut(&view_id).editor.insert_char(c);
            return true;
        }
        true
    }

    /// The transcript layer's core actions (`view.*`); None for any other name. False when the
    /// action doesn't apply (no overlay open, `n` with no search), so the key goes on.
    pub(in crate::app) fn view_action(&mut self, action: &str) -> Option<bool> {
        if !VIEW_ACTIONS.contains(&action) {
            return None;
        }
        if !self.transcript.is_open() {
            return Some(false);
        }
        let page = self.transcript_body_page_height();
        match action {
            "view.search" => self.transcript.search = Some(TranscriptSearch { typing: true, ..Default::default() }),
            "view.copy" => self.copy_transcript_message(),
            "view.prev_prompt" | "view.next_prompt" => {
                if self.transcript.src.is_some() {
                    return Some(true);
                }
                let lines = self.transcript_lines();
                let max_top = lines.len().saturating_sub(page);
                let cur = self.transcript.top.unwrap_or(0).min(max_top);
                let back = action == "view.prev_prompt";
                *self.transcript.top.as_mut().expect("checked") = lines.jump_prompt(&self.blocks, cur, max_top, back);
            }
            "view.next_match" | "view.prev_match" => {
                if self.transcript.search.is_none() {
                    return Some(false);
                }
                let lines = self.transcript_lines();
                self.refresh_transcript_search(&lines);
                let max_top = lines.len().saturating_sub(page);
                let top = self.transcript.top.unwrap_or(0);
                let se = self.transcript.search.as_mut().expect("checked");
                let back = action == "view.prev_match";
                se.active = step_active(&se.matches, se.active, search_anchor(top.min(max_top), page), back);
                if let Some(m) = se.active.map(|i| se.matches[i]) {
                    self.transcript.top = Some(m.saturating_sub(page / 3).min(max_top));
                }
            }
            // Esc: an active search is cleared first, then the overlay closes; `q` / Ctrl+T close
            // it at once
            "view.back" if self.transcript.search.is_some() => self.transcript.search = None,
            "view.back" | "view.close" => {
                if self.transcript.is_plugin_view() {
                    let _ = self.lua_action("tasks.parent", None);
                }
                self.close_transcript();
            }
            _ => {
                let max_top = self.transcript_lines().len().saturating_sub(page);
                let top = self.transcript.top.as_mut().expect("checked");
                *top = match action {
                    "view.up" => top.saturating_sub(1),
                    "view.down" => (*top + 1).min(max_top),
                    "view.page_up" => top.saturating_sub(page),
                    "view.page_down" => (*top + page).min(max_top),
                    "view.top" => 0,
                    "view.bottom" => max_top,
                    _ => return None,
                };
            }
        }
        Some(true)
    }
}
