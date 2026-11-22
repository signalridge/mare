//! Completion: concurrent multi-source scheduling (`mare.ui.completion.register`) and popup accept.

use mare_binding::ui::completion::{collect_ranked, source_matches};

use crate::app::*;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::app) struct CompletionItem {
    /// Owning source id (for immediate withdrawal on `release()` or dispose).
    pub(in crate::app) source_id: u64,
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
    shell_level: u8,
}

impl CompletionState {
    pub(in crate::app) fn set_shell_level(&mut self, shell_level: u8) {
        if self.shell_level != shell_level {
            self.shell_level = shell_level;
            self.invalidate();
        }
    }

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
    pub(in crate::app) fn request_completion(&mut self, force: bool) {
        let (start, token, row, raw_text, shell_level) = {
            let ed = self.ed();
            let shell_level = ed.shell_level();
            let Some((start, token)) = ed.current_token() else {
                drop(ed);
                self.completion.invalidate();
                return;
            };
            let (row, _) = ed.cursor();
            // in shell mode the line starts after the `!` marks: a `/path` there is no command
            let start = if row == 0 { start + ed.shell_level() as usize } else { start };
            (start, token, row, ed.raw_text(), shell_level)
        };
        if shell_level > 0 && !force {
            self.completion.invalidate();
        }
        let has_match = self.ui.completion_sources.read().unwrap().iter().any(|src| source_matches(src, &token, force));
        if !has_match {
            self.completion.invalidate();
            return;
        }
        let seq = self.completion.next_seq();
        let h = self.host.clone();
        let ui = self.ui.clone();
        let tx = self.app_tx.clone();
        let payload = serde_json::json!({
            "token": token,
            "start": start,
            "line_index": row,
            "text": raw_text,
            "force": force,
            "shell_level": shell_level,
            "shell_mode": shell_level > 0,
        });
        tokio::task::spawn_local(async move {
            let lua = h.lua();
            let ev = mare_shared::lua::json_to_lua(lua, &payload).unwrap_or(mlua::Value::Nil);
            let ranked = collect_ranked(lua, &ui, &ev, &token, force).await;
            let mut items = Vec::with_capacity(ranked.len());
            for (source_id, t) in ranked {
                let s = |k: &str| t.get::<Option<String>>(k).ok().flatten();
                let label = s("label").unwrap_or_default();
                let insert = s("insert").unwrap_or_else(|| label.clone());
                let auto_execute = t.get::<Option<bool>>("auto_execute").ok().flatten().unwrap_or(false);
                items.push(CompletionItem {
                    source_id,
                    icon: s("icon"),
                    style: s("style"),
                    label,
                    insert,
                    detail: s("detail"),
                    hint: s("hint"),
                    auto_execute,
                });
            }
            let _ = tx.send(AppMsg::Completions(seq, items));
        });
    }

    pub(in crate::app) fn apply_completions(&mut self, seq: u64, mut items: Vec<CompletionItem>) {
        let active = self.ui.completion_sources.read().unwrap();
        items.retain(|it| active.iter().any(|s| s.id == it.source_id));
        drop(active);
        self.completion.apply(seq, items);
    }

    pub(super) fn accept_completion(&mut self, c: Completion) {
        if let Some(it) = c.items.get(c.selected) {
            self.ed().replace_current_token(&it.insert);
        }
    }
}
