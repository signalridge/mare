//! Opening, switching and closing the transcript overlay's views: Ctrl+T, plugin views
//! (`mare.ui.transcript`) with their saved scroll positions, and their composer drafts.

use super::PluginTranscriptSrc;
use crate::app::*;

impl App {
    /// Ctrl+T: expanded transcript on the alternate screen. Non-blocking — the event loop keeps
    /// running (streaming, agent, plugins); content refreshes as blocks change.
    pub(in crate::app) fn transcript_overlay(&mut self) {
        if self.select.active() {
            self.leave_select_mode();
        }
        self.leave_block_focus();
        self.pending_prefix = None;
        self.transcript.frame.clear();
        if !self.transcript.is_open() && !self.is_fullscreen() && !mare_tui::modes::handed_off() {
            self.erase_live_area(app_now());
        }
        mare_tui::modes::set_alt_screen(true);
        mare_tui::modes::set_wheel_mouse(true);
        let page = self.transcript_body_page_height();
        let n = self.transcript_lines().len();
        self.transcript.top = Some(n.saturating_sub(page));
    }

    pub(in crate::app) fn save_current_view_scroll(&mut self) {
        if !self.transcript.is_open() {
            return;
        }
        let Some(prev_id) = self.transcript.active_view_id().map(str::to_string) else {
            return;
        };
        let page = self.transcript_body_page_height();
        let total = self.transcript_lines().len();
        let top = self.transcript.top.unwrap_or(0).min(total.saturating_sub(page));
        let following = top + page >= total;
        self.transcript.view_tops.insert(prev_id, (top, following));
    }

    /// `mare.ui.transcript(title, node, opts)`: a plugin's content in the overlay (opened, or
    /// refreshed in place when it already shows that view ID; at the end it keeps following).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn show_plugin_transcript(
        &mut self,
        id: Option<String>,
        subagent_id: Option<String>,
        title: String,
        header: Option<Node>,
        footer: Option<Node>,
        node: Node,
        composer: Option<mare_shared::ui::TranscriptComposerSpec>,
        keys: Vec<mare_shared::ui::ViewKey>,
    ) {
        let resolved_id = id.unwrap_or_else(|| title.clone());
        let same = self.transcript.is_open() && self.transcript.active_view_id() == Some(resolved_id.as_str());
        let page = self.transcript_body_page_height();
        let at_end = same && self.transcript.top.unwrap_or(0) + page >= self.transcript_lines().len();
        if self.transcript.is_open() && !same {
            self.save_current_view_scroll();
            self.transcript.search = None;
        }
        if composer.as_ref().is_some_and(|c| c.readonly_reason.is_none()) {
            self.transcript.token_for(&resolved_id);
            self.transcript.ensure_draft_mut(&resolved_id);
        }
        *self.ui.transcript_title.write().unwrap() = Some(title.clone());
        *self.ui.transcript_view_id.write().unwrap() = Some(resolved_id.clone());
        self.transcript.subagent_id = subagent_id;
        self.transcript.src =
            Some(PluginTranscriptSrc { id: resolved_id.clone(), title, header, footer, node, composer });
        self.transcript.keys = keys;
        self.transcript.invalidate_search();
        if !same {
            let was_open = self.transcript.is_open();
            if self.select.active() {
                self.leave_select_mode();
            }
            self.leave_block_focus();
            self.pending_prefix = None;
            self.transcript.frame.clear();
            if !was_open && !self.is_fullscreen() && !mare_tui::modes::handed_off() {
                self.renderer.erase();
            }
            mare_tui::modes::set_alt_screen(true);
            mare_tui::modes::set_wheel_mouse(true);
            let body_page = self.transcript_body_page_height();
            let n = self.transcript_lines().len();
            let max_top = n.saturating_sub(body_page);
            let saved = self.transcript.view_tops.get(&resolved_id).copied();
            let top = match saved {
                Some((saved_top, false)) => saved_top.min(max_top),
                _ => max_top,
            };
            self.transcript.top = Some(top);
        } else {
            let body_page = self.transcript_body_page_height();
            let n = self.transcript_lines().len();
            let max_top = n.saturating_sub(body_page);
            if at_end {
                self.transcript.top = Some(max_top);
            } else if let Some(top) = self.transcript.top.as_mut() {
                *top = (*top).min(max_top);
            }
        }
    }

    /// `mare.ui.transcript_close(title_or_opts)`: closes the overlay when it shows that plugin view
    /// (matched by stable `id`, or `title`, or any plugin view when both are nil).
    pub(in crate::app) fn close_plugin_transcript(&mut self, id: Option<String>, title: Option<String>) {
        let open = self.transcript.is_open()
            && self.transcript.src.as_ref().is_some_and(|s| match (&id, &title) {
                (Some(want_id), _) => s.id == *want_id,
                (None, Some(want_title)) => s.title == *want_title,
                (None, None) => true,
            });
        if open {
            self.close_transcript();
        }
    }

    pub(in crate::app) fn clear_transcript_draft(&mut self, id: &str, revision: Option<u64>) {
        self.transcript.clear_draft(id, revision);
        self.prune_paste_queues();
    }

    pub(in crate::app) fn paste_into_transcript_composer(&mut self, clean: &str) {
        if clean.is_empty() {
            return;
        }
        let Some(view_id) = self.transcript.active_view_id().map(str::to_string) else {
            return;
        };
        if self.transcript.has_editable_composer() {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            draft.editor.handle_paste(clean);
        }
    }

    pub(super) fn submit_transcript_composer(&mut self) -> bool {
        let Some((view_id, action)) = self.transcript.src.as_ref().and_then(|s| {
            s.composer.as_ref().and_then(|c| c.submit_action.as_ref().map(|a| (s.id.clone(), a.clone())))
        }) else {
            return false;
        };
        if !self.transcript.has_editable_composer() {
            return false;
        }
        let (text, revision) = {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            let (text, _elems) = draft.editor.text_with_elements();
            let rev = draft.editor.text_revision();
            (text, rev)
        };
        self.lua_action_with_payload(&action, |_, ev| {
            ev.set("view_id", view_id.as_str())?;
            ev.set("revision", revision)?;
            ev.set("text", text.as_str())?;
            Ok(())
        })
    }

    pub(in crate::app) fn close_transcript(&mut self) {
        self.pending_prefix = None;
        self.save_current_view_scroll();
        let had_cursor = self.transcript.reset();
        *self.ui.transcript_title.write().unwrap() = None;
        *self.ui.transcript_view_id.write().unwrap() = None;
        if had_cursor && !mare_tui::modes::handed_off() {
            mare_tui::out::write(b"\x1b[?25l".to_vec());
        }
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.invalidate_frame();
            mare_tui::modes::set_mouse(true);
        } else {
            mare_tui::modes::set_wheel_mouse(false);
            mare_tui::modes::set_alt_screen(false);
            self.invalidate_live_area(app_now());
            self.invalidate_cpr();
            self.sync_position_known();
        }
        if let Some(mut modal) = self.suspended_approval.take().map(|b| *b) {
            if let Modal::Select { drawn, .. } = &mut modal {
                *drawn = false;
            }
            if self.modal.is_none() {
                self.set_modal(Some(modal));
                self.notify_highlight();
            } else {
                self.modal_stack.push(modal);
            }
        } else if self.modal.is_none() {
            self.pop_modal_or_promote_delayed();
        }
        if self.modal.is_some() {
            self.blur_tasks_dock();
        }
    }
}
