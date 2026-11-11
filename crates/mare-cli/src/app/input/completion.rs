//! Completion: requesting and accepting popup completions.

use crate::app::*;

impl App {
    pub(super) fn request_completion(&mut self, force: bool) {
        let Some((start, token)) = self.editor.current_token() else {
            self.completion = None;
            return;
        };
        let (row, _) = self.editor.cursor();
        // in shell mode the line starts after the `!` marks: a `/path` there is no command
        let start = if row == 0 { start + self.editor.shell_level() as usize } else { start };
        let auto = token.starts_with('@') || (token.starts_with('/') && start == 0 && row == 0);
        if !auto && !force {
            self.completion = None;
            return;
        }
        self.completion_seq += 1;
        let seq = self.completion_seq;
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
