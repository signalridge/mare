//! Prompt history: the history file, Ctrl+R search, a cleared draft kept.

use crate::app::*;

fn history_path() -> std::path::PathBuf {
    mare_shared::paths::state_dir().join("history.jsonl")
}

pub(in crate::app) fn load_history() -> Vec<String> {
    std::fs::read_to_string(history_path())
        .map(|s| s.lines().filter_map(|l| serde_json::from_str::<String>(l).ok()).collect())
        .unwrap_or_default()
}

pub(super) fn append_history(s: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(history_path()) {
        let _ = writeln!(f, "{}", serde_json::to_string(s).unwrap_or_default());
    }
}

impl App {
    /// Ctrl+C on a draft (SPEC §6.8.1 row 2, Kimi editor-keyboard.ts, jcode's recoverable clear):
    /// the draft goes into the history first and the editor's undo (Ctrl+_) brings it back.
    pub(super) fn clear_draft(&mut self) {
        let text = self.editor.text();
        // a bare `!` / `!!` (shell mode, nothing typed) is no entry worth keeping
        if !matches!(text.trim(), "" | "!" | "!!") && self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.editor.clear_undoable();
    }

    /// Ctrl+R: reverse history search (Claude Code). Reuses the filterable select popup:
    /// type to filter, Enter puts the entry in the editor.
    pub(super) fn history_search(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let entries: Vec<String> =
            self.history.iter().rev().filter(|h| seen.insert((*h).clone())).take(500).cloned().collect();
        let items =
            entries.iter().map(|h| SelectItem { label: h.replace('\n', " ⏎ "), ..Default::default() }).collect();
        let (tx, rx) = oneshot::channel();
        self.modal = Some(Modal::Select {
            title: "Search history (type to filter)".into(),
            title_right: vec![],
            split: Default::default(),
            items,
            filter: String::new(),
            selected: 0,
            tabs: vec![],
            tab: 0,
            kind: "list".into(),
            keys: vec![],
            body: vec![],
            searching: true,
            vim: false,
            count: 0,
            highlight: None,
            last_hl: None,
            reply: Some(tx),
            token: 0,
        });
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_local(async move {
            if let Ok(Some(r)) = rx.await
                && let Some(text) = entries.get(r.index)
            {
                let _ = app_tx.send(AppMsg::SetEditor(text.clone()));
            }
        });
    }
}
