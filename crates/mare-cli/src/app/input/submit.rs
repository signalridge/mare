//! Submitting the input: Enter, steer and follow-up.

use super::prompt_history::append_history;
use crate::app::*;

/// Input that is no message for the model: a slash command (the commands plugin's test: a
/// leading `/` whose first word has no further `/`, so `/usr/bin/env …` stays a prompt) or `!cmd`.
fn is_command_or_shell(text: &str) -> bool {
    text.starts_with('!')
        || text.strip_prefix('/').is_some_and(|rest| !rest.split_whitespace().next().unwrap_or("").contains('/'))
}

impl App {
    pub(super) fn submit(&mut self, text: String) {
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.completion = None;
        // a completion request still on its way is for the text just sent: it must not reopen
        // the menu over the empty input (where Esc would only close it, SPEC §6.8.1 row 7)
        self.completion_seq += 1;
        let images = self.take_images(&text);
        self.dispatch(text, images);
    }

    /// Ctrl+S / Alt+Enter: `event` (`input/steer` or `input/follow-up`) with the input and its
    /// images; a slash command or a `!cmd` goes through [`Self::submit`] like Enter instead.
    pub(super) fn send_special(&mut self, event: &'static str) {
        let text = self.editor.text();
        self.editor.clear();
        if is_command_or_shell(&text) {
            return self.submit(text);
        }
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.completion = None;
        self.completion_seq += 1;
        let images = self.take_images(&text);
        self.emit(event, serde_json::json!({ "text": text, "images": images }));
    }
}
