//! Completion: requesting and accepting popup completions.

use crate::app::*;

pub(in crate::app) struct CompletionItem {
    /// icon and named style from the completion source (file type colors, SPEC §6.3.1)
    pub(in crate::app) icon: Option<String>,
    pub(in crate::app) style: Option<String>,
    pub(in crate::app) label: String,
    pub(in crate::app) insert: String,
    pub(in crate::app) detail: Option<String>,
    /// grey argument hint after the label (`/model [name]`)
    pub(in crate::app) hint: Option<String>,
    /// Enter on a bare command runs it right away (command metadata `auto_execute`)
    pub(in crate::app) auto_execute: bool,
}

pub(in crate::app) struct Completion {
    pub(in crate::app) items: Vec<CompletionItem>,
    pub(in crate::app) selected: usize,
}

/// The completion popup and the sequence number of the latest request: a result for an older
/// request (the text changed, or was sent, since it was asked for) is dropped.
#[derive(Default)]
pub(in crate::app) struct CompletionState {
    pub(in crate::app) popup: Option<Completion>,
    seq: u64,
}

impl CompletionState {
    /// The sequence number of a new request (results of earlier ones no longer apply).
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Close the popup and drop the results of requests still on their way.
    pub(in crate::app) fn invalidate(&mut self) {
        self.popup = None;
        self.seq += 1;
    }

    /// The results of request `seq`: they open the popup (no items close it) unless a later
    /// request or [`Self::invalidate`] superseded them.
    pub(in crate::app) fn apply(&mut self, seq: u64, items: Vec<CompletionItem>) {
        if seq == self.seq {
            self.popup = if items.is_empty() { None } else { Some(Completion { items, selected: 0 }) };
        }
    }

    pub(in crate::app) fn is_open(&self) -> bool {
        self.popup.is_some()
    }
}

impl App {
    pub(super) fn request_completion(&mut self, force: bool) {
        let Some((start, token)) = self.editor.current_token() else {
            self.completion.popup = None;
            return;
        };
        let (row, _) = self.editor.cursor();
        // in shell mode the line starts after the `!` marks: a `/path` there is no command
        let start = if row == 0 { start + self.editor.shell_level() as usize } else { start };
        let auto = token.starts_with('@') || (token.starts_with('/') && start == 0 && row == 0);
        if !auto && !force {
            self.completion.popup = None;
            return;
        }
        let seq = self.completion.next_seq();
        let h = self.host.clone();
        let tx = self.app_tx.clone();
        let payload =
            serde_json::json!({ "token": token, "start": start, "line_index": row, "text": self.editor.raw_text() });
        tokio::task::spawn_local(async move {
            let res = h.bail_json("input/complete", payload).await;
            let mut items = vec![];
            if let Some(serde_json::Value::Array(a)) = res {
                for it in a {
                    let label = it.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let insert =
                        it.get("insert").and_then(|v| v.as_str()).map(str::to_string).unwrap_or_else(|| label.clone());
                    let s = |k: &str| it.get(k).and_then(|v| v.as_str()).map(str::to_string);
                    let auto_execute = it.get("auto_execute").and_then(|v| v.as_bool()).unwrap_or(false);
                    items.push(CompletionItem {
                        icon: s("icon"),
                        style: s("style"),
                        label,
                        insert,
                        detail: s("detail"),
                        hint: s("hint"),
                        auto_execute,
                    });
                }
            }
            let _ = tx.send(AppMsg::Completions(seq, items));
        });
    }

    pub(super) fn accept_completion(&mut self, c: Completion) {
        if let Some(it) = c.items.get(c.selected) {
            self.editor.replace_current_token(&it.insert);
        }
    }
}
