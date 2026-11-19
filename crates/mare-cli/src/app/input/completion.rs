//! Completion: concurrent multi-source scheduling (`mare.ui.completion.register`) and popup accept.

use futures_util::future::join_all;
use mare_binding::ui::completion::{run_source, source_matches};
use mare_shared::ui::CompletionSourceMeta;

use crate::app::*;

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
    pub(in crate::app) fn request_completion(&mut self, force: bool) {
        let (start, token, row, raw_text) = {
            let ed = self.ed();
            let Some((start, token)) = ed.current_token() else {
                drop(ed);
                self.completion.invalidate();
                return;
            };
            let (row, _) = ed.cursor();
            // in shell mode the line starts after the `!` marks: a `/path` there is no command
            let start = if row == 0 { start + ed.shell_level() as usize } else { start };
            (start, token, row, ed.raw_text())
        };
        let matching: Vec<CompletionSourceMeta> = self
            .ui
            .completion_sources
            .read()
            .unwrap()
            .iter()
            .filter(|src| source_matches(src, &token, force))
            .cloned()
            .collect();
        if matching.is_empty() {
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
        });
        tokio::task::spawn_local(async move {
            let lua = h.lua();
            let mut per_source_futs = Vec::with_capacity(matching.len());
            for meta in &matching {
                let ev = mare_shared::lua::json_to_lua(lua, &payload).unwrap_or(mlua::Value::Nil);
                let ui_ref = ui.clone();
                per_source_futs.push(async move {
                    let results = run_source(lua, &ui_ref, meta, ev).await;
                    (meta.id, results)
                });
            }
            let per_source = join_all(per_source_futs).await;
            let mut ranked: Vec<(f64, usize, CompletionItem)> = Vec::new();
            for (source_id, entries) in per_source {
                for (score, t) in entries {
                    let s = |k: &str| t.get::<Option<String>>(k).ok().flatten();
                    let label = s("label").unwrap_or_default();
                    let insert = s("insert").unwrap_or_else(|| label.clone());
                    let auto_execute = t.get::<Option<bool>>("auto_execute").ok().flatten().unwrap_or(false);
                    let ord = ranked.len();
                    ranked.push((
                        score,
                        ord,
                        CompletionItem {
                            source_id,
                            icon: s("icon"),
                            style: s("style"),
                            label,
                            insert,
                            detail: s("detail"),
                            hint: s("hint"),
                            auto_execute,
                        },
                    ));
                }
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let items = ranked.into_iter().map(|(_, _, item)| item).collect();
            let _ = tx.send(AppMsg::Completions(seq, items));
        });
    }

    pub(super) fn accept_completion(&mut self, c: Completion) {
        if let Some(it) = c.items.get(c.selected) {
            self.ed().replace_current_token(&it.insert);
        }
    }
}
