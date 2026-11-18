//! The `?` key menus and key-conflict warnings.

use crate::app::view::modal::HelpAct;
use crate::app::*;

impl App {
    /// `?` inside a list overlay: its keys, searchable; Enter replays the key in the list.
    pub(super) fn open_modal_help(&mut self) {
        let tabs = matches!(&self.modal, Some(Modal::Select { tabs, .. }) if tabs.len() > 1);
        let k = |c: KeyCode| KeyEvent::new(c, Modifiers::NONE);
        let mut rows: Vec<(&str, &str, KeyEvent)> = vec![
            ("↑", "previous item", k(KeyCode::Up)),
            ("↓", "next item", k(KeyCode::Down)),
            ("PgUp", "page up", k(KeyCode::PageUp)),
            ("PgDn", "page down", k(KeyCode::PageDown)),
            ("Home", "first item", k(KeyCode::Home)),
            ("End", "last item", k(KeyCode::End)),
            ("Enter", "choose the selected item", k(KeyCode::Enter)),
            ("/", "search (fuzzy)", k(KeyCode::Char('/'))),
            ("Esc", "clear search / close", k(KeyCode::Escape)),
        ];
        if tabs {
            rows.push(("Tab ] →", "next tab", k(KeyCode::Tab)));
            rows.push(("S-Tab [ ←", "previous tab", k(KeyCode::BackTab)));
        }
        if matches!(&self.modal, Some(Modal::Select { vim: true, .. })) {
            rows.push(("j / k", "next / previous (a number first moves that many)", k(KeyCode::Down)));
            rows.push(("g / G", "first / last", k(KeyCode::Home)));
            if tabs {
                rows.push(("h / l", "previous / next tab", k(KeyCode::Tab)));
            }
        }
        let items = rows
            .iter()
            .map(|(key, desc, _)| SelectItem {
                label: (*key).to_string(),
                detail: Some((*desc).to_string()),
                ..Default::default()
            })
            .collect();
        let acts = rows.into_iter().map(|(_, _, e)| HelpAct::Key(e)).collect();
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
        let binds = self.keymap.bindings_in_chain(&chain);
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
