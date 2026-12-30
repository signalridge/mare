//! Submitting the input: Enter, steer and follow-up.

use crate::app::*;

/// Input that is no message for the model: a slash command (the commands plugin's test: a
/// leading `/` whose first word has no further `/`, so `/usr/bin/env …` stays a prompt) or `!cmd`.
fn is_command_or_shell(text: &str) -> bool {
    text.starts_with('!')
        || text.strip_prefix('/').is_some_and(|rest| !rest.split_whitespace().next().unwrap_or("").contains('/'))
}

impl App {
    /// Whether recorded prompts also go to `history.jsonl`: never in a `--no-session` run, nor
    /// with `prompt_history = "memory"` (read at write time, so `/config` applies to the next one).
    pub(in crate::app) fn history_persists(&self) -> bool {
        !self.no_session && self.host.kernel.config().get("prompt_history").and_then(|v| v.as_str()) != Some("memory")
    }

    /// Record a non-blank submitted prompt in editor history and reset active history browsing.
    pub(in crate::app) fn record_submitted_history(&mut self, text: &str) {
        if !text.trim().is_empty() {
            let persist = self.history_persists();
            self.history.record(text, persist);
        }
        self.history.reset();
    }

    pub(super) fn submit(&mut self, text: String) {
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        self.record_editor_activity(app_now());
        self.bump_draft_generation();
        self.record_submitted_history(&text);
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
        if self.block_submit_while_pasting() {
            return;
        }
        let (text, elements) = self.ed().text_with_elements();
        self.bump_draft_generation();
        self.ed().clear();
        if is_command_or_shell(&text) {
            self.ed().set_submitted_elements(elements);
            return self.submit(text);
        }
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            self.sync_editor_state();
            return;
        }
        self.record_editor_activity(app_now());
        if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
            self.cancel_queue_mode(true);
        }
        self.record_submitted_history(&text);
        self.completion.invalidate();
        let (images, image_markers) = self.take_images(&elements);
        self.emit(event, serde_json::json!({ "text": text, "images": images, "image_markers":image_markers }));
        self.sync_editor_state();
    }

    /// Block submit/steer/follow-up while a main-editor paste is still encoding. The draft stays
    /// intact and the user confirms again after the paste lands; no held submit can fire after
    /// the user changes their mind.
    pub(super) fn block_submit_while_pasting(&mut self) -> bool {
        if !self.pending_main_editor_pastes() {
            return false;
        }
        let msg = self
            .ui
            .i18n
            .bind(mare_shared::i18n::CORE_NS)
            .tr("Paste is still in progress — try again when it finishes")
            .into_owned();
        self.push_notice_for_id(&msg, "info", Duration::from_secs(3), "paste-pending");
        true
    }
}
