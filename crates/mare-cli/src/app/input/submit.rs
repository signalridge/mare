//! Submitting the input: Enter, steer and follow-up.

use crate::app::*;

/// Input that is no message for the model: a slash command (the commands plugin's test: a
/// leading `/` whose first word has no further `/`, so `/usr/bin/env …` stays a prompt) or `!cmd`.
fn is_command_or_shell(text: &str) -> bool {
    text.starts_with('!')
        || text.strip_prefix('/').is_some_and(|rest| !rest.split_whitespace().next().unwrap_or("").contains('/'))
}

/// A submit or steer/follow-up request held until pending main-editor pastes are delivered.
#[derive(Clone, Copy)]
pub(in crate::app) enum PendingSubmit {
    Submit,
    Special(&'static str),
}

impl App {
    pub(super) fn submit(&mut self, text: String) {
        if self.defer_submit_if_pasting(PendingSubmit::Submit) {
            // Reached from a completion auto-execute path after the editor was cleared: put the
            // captured text back so pending pastes append to the full draft instead of replacing it.
            self.ed().set_text(&text);
            return;
        }
        self.submit_now(text);
    }

    fn submit_now(&mut self, text: String) {
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        self.record_editor_activity(app_now());
        self.bump_draft_generation();
        self.history.record(&text);
        self.history.reset();
        // a completion request still on its way is for the text just sent: it must not reopen
        // the menu over the empty input
        self.completion.invalidate();
        let elements = self.ed().take_submitted_elements();
        let (images, image_markers) = self.take_images(&elements);
        self.dispatch(text, images, image_markers);
        self.sync_editor_state();
    }

    /// Ctrl+S / Alt+Enter: `event` (`input/steer` or `input/follow-up`) with the input and its
    /// images; a slash command or a `!cmd` goes through [`Self::submit`] like Enter instead.
    pub(super) fn send_special(&mut self, event: &'static str) {
        if self.defer_submit_if_pasting(PendingSubmit::Special(event)) {
            return;
        }
        self.send_special_now(event);
    }

    fn send_special_now(&mut self, event: &'static str) {
        let (text, elements) = self.ed().text_with_elements();
        self.bump_draft_generation();
        self.ed().clear();
        if is_command_or_shell(&text) {
            self.ed().set_submitted_elements(elements);
            return self.submit_now(text);
        }
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            self.sync_editor_state();
            return;
        }
        self.record_editor_activity(app_now());
        if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
            self.cancel_queue_mode(true);
        }
        self.history.record(&text);
        self.history.reset();
        self.completion.invalidate();
        let (images, image_markers) = self.take_images(&elements);
        self.emit(event, serde_json::json!({ "text": text, "images": images, "image_markers":image_markers }));
        self.sync_editor_state();
    }

    pub(super) fn defer_submit(&mut self) -> bool {
        self.defer_submit_if_pasting(PendingSubmit::Submit)
    }

    fn defer_submit_if_pasting(&mut self, kind: PendingSubmit) -> bool {
        if self.external_editor.is_some() {
            return true;
        }
        if !self.pending_main_editor_pastes() {
            return false;
        }
        if self.pending_submit.is_none() {
            self.pending_submit = Some(kind);
        }
        true
    }

    /// Run a submit/steer/follow-up held while pastes were in flight, after the main-editor
    /// queue has drained. A modal or external editor taking over cancels it.
    pub(in crate::app) fn flush_pending_submit(&mut self) {
        if self.external_editor.is_some() || self.modal.is_some() || self.pending_main_editor_pastes() {
            return;
        }
        let Some(kind) = self.pending_submit.take() else {
            return;
        };
        match kind {
            PendingSubmit::Submit => {
                let (text, elements) = self.ed().text_with_elements();
                self.ed().set_submitted_elements(elements);
                self.ed().clear();
                self.submit_now(text);
            }
            PendingSubmit::Special(event) => self.send_special_now(event),
        }
    }
}
