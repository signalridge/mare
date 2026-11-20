//! The `?` key menus and key-conflict warnings.

use crate::app::view::modal::HelpAct;
use crate::app::*;

impl App {
    /// `?` inside a list overlay: rows from live bindings of its context chain; Enter runs the action.
    pub(super) fn open_modal_help(&mut self) {
        let vim = matches!(&self.modal, Some(Modal::Select { vim: true, .. }));
        let chain = super::select_chain(false, vim);
        let mut items: Vec<SelectItem> = Vec::new();
        let mut acts: Vec<HelpAct> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut push_action = |action: &str, desc: String| {
            let keys = self.keymap.hint(action, chain);
            if keys.is_empty() {
                return;
            }
            let label = keys.into_iter().map(mare_shared::bindings::key_label).collect::<Vec<_>>().join("/");
            items.push(SelectItem { label, detail: Some(desc), ..Default::default() });
            acts.push(HelpAct::Action(action.to_string()));
        };
        for a in mare_shared::bindings::CORE_ACTIONS {
            if a.name.starts_with("select.") && seen.insert(a.name.to_string()) {
                push_action(a.name, a.desc.to_string());
            }
        }
        for (_, action) in self.keymap.bindings_in_chain(chain) {
            if seen.insert(action.clone()) {
                let desc = if action.starts_with("fn:") { "(lua function)".to_string() } else { action.clone() };
                push_action(&action, desc);
            }
        }
        if let Some(m) = self.modal.take() {
            self.modal_stack.push(m);
        }
        self.modal = Some(Modal::Help { items, acts, filter: String::new(), selected: 0 });
    }

    /// `?` on an empty input (Claude Code): every key binding, searchable; Enter runs it.
    /// Bindings that a terminal / multiplexer is known to take first (SPEC §5.1).
    fn key_conflicts(&self) -> Vec<mare_tui::keyconflict::Conflict> {
        let mut binds: Vec<(String, String)> =
            self.keymap.bindable_contexts().into_iter().flat_map(|c| self.keymap.bindings(c)).collect();
        binds.sort();
        binds.dedup_by(|a, b| a.0 == b.0);
        let terms = mare_tui::keyconflict::terminal_id(&|k| std::env::var(k).ok());
        mare_tui::keyconflict::find(&binds, &self.conflict_table, &terms)
    }

    /// Bindings that can never be typed (a key that also starts a sequence).
    pub(in crate::app) fn ambiguous_keys(&self) -> Vec<String> {
        self.keymap
            .bindable_contexts()
            .into_iter()
            .flat_map(|c| mare_tui::keyconflict::ambiguous(&self.keymap.bindings(c)))
            .collect()
    }

    /// Startup: tell the user once per distinct set of conflicts (jcode's debounce by signature).
    pub(in crate::app) fn warn_key_conflicts(&mut self) {
        let c = self.key_conflicts();
        let path = mare_shared::paths::state_dir().join("key-conflicts");
        let sig = mare_tui::keyconflict::signature(&c);
        if c.is_empty() || std::fs::read_to_string(&path).ok().as_deref() == Some(sig.as_str()) {
            return;
        }
        let _ = std::fs::write(&path, &sig);
        let list: Vec<String> = c.iter().map(|c| format!("{} ({})", c.key, c.by)).collect();
        self.notices.push((
            format!("Some key bindings may never reach mare: {} — `?` shows how to fix them", list.join(", ")),
            "warning".into(),
            Instant::now(),
        ));
    }

    pub(super) fn open_keymap_help(&mut self) {
        let chain = self.editor_chain(false);
        let chain_refs: Vec<&str> = chain.iter().map(String::as_str).collect();
        let binds = self.keymap.bindings_in_chain(&chain_refs);
        let conflicts = self.key_conflicts();
        let reserved = mare_tui::keys::ctrl_c_event();
        let mut items = vec![SelectItem {
            label: mare_shared::bindings::key_label(&key_to_string(&reserved)),
            detail: Some("interrupt / clear input · twice to exit (reserved)".into()),
            ..Default::default()
        }];
        items.extend(binds.iter().map(|(key, action)| {
            let mut detail = if action.starts_with("fn:") { "(lua function)".to_string() } else { action.clone() };
            if let Some(c) = conflicts.iter().find(|c| &c.key == key) {
                let _ = std::fmt::Write::write_fmt(&mut detail, format_args!("  ⚠ taken by {} — {}", c.by, c.fix));
            }
            SelectItem { label: key.clone(), detail: Some(detail), ..Default::default() }
        }));
        let mut acts = vec![HelpAct::Key(reserved)];
        acts.extend(binds.into_iter().map(|(_, a)| HelpAct::Action(a)));
        self.modal = Some(Modal::Help { items, acts, filter: String::new(), selected: 0 });
    }
}
