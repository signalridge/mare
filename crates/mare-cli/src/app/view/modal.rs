//! Modal overlays: their types, highlight reports, status-bar hints.

use crate::app::*;

pub(in crate::app) enum Modal {
    Select {
        title: String,
        items: Vec<SelectItem>,
        filter: String,
        selected: usize,
        /// tabbed views; `items`/`selected` hold the active tab's (SPEC §6.3.1)
        tabs: Vec<SelectTab>,
        tab: usize,
        /// "list" | "confirm"
        kind: String,
        /// extra action keys (`mare.ui.select{keys=…}`)
        keys: Vec<(char, String)>,
        /// explanatory lines above the options (`mare.ui.select{body=…}`)
        body: Vec<String>,
        /// `/` pressed (or typing): the border turns to the search color
        searching: bool,
        /// vim-style keys while not searching (`mare.ui.select{vim=true}`)
        vim: bool,
        /// pending count prefix for j/k (vim)
        count: usize,
        /// told the highlighted (tab, item) when it changes (lazily loaded previews)
        highlight: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
        last_hl: Option<(usize, usize)>,
        reply: Option<oneshot::Sender<Option<SelectReply>>>,
        /// names it for `UiCmd::SelectUpdate` (0: none)
        token: u64,
    },
    /// `?`: every key of the current context, searchable; Enter runs it (lazygit keybindings menu)
    Help {
        items: Vec<SelectItem>,
        acts: Vec<HelpAct>,
        filter: String,
        selected: usize,
    },
    Input {
        title: String,
        editor: Editor,
        secret: bool,
        placeholder: String,
        reply: Option<oneshot::Sender<Option<String>>>,
    },
    Info {
        title: String,
        node: Node,
        scroll: usize,
    },
}

/// What a `?` help entry does when chosen.
pub(in crate::app) enum HelpAct {
    /// replay a key in the context the help was opened from
    Key(KeyEvent),
    /// run a keymap action
    Action(String),
}

impl App {
    /// Tell a select's owner which item is highlighted now, when that changed (lazily loaded
    /// preview panes: `mare.ui.select{on_highlight=…}`).
    pub(in crate::app) fn notify_highlight(&mut self) {
        if let Some(Modal::Select { items, filter, selected, tab, highlight: Some(h), last_hl, .. }) =
            self.modal.as_mut()
            && let Some(&i) = filter_items(items, filter).get(*selected)
            && !items[i].header
            && *last_hl != Some((*tab, i))
        {
            *last_hl = Some((*tab, i));
            let _ = h.send((*tab, i));
        }
    }

    /// Key hints for the status bar while an overlay is open (lazygit options bar).
    pub(super) fn modal_hints(&self) -> Vec<(&'static str, &'static str)> {
        match &self.modal {
            Some(Modal::Select { kind, .. }) if kind == "confirm" => {
                vec![("y", "yes"), ("n", "no"), ("←→", "choose"), ("Enter", "confirm"), ("Esc", "cancel")]
            }
            Some(Modal::Select { tabs, searching, .. }) => {
                let mut h = vec![("Enter", "select"), ("↑↓", "move")];
                if *searching {
                    h.push(("Esc", "clear search"));
                } else {
                    h.push(("/", "search"));
                }
                if tabs.len() > 1 {
                    h.push(("Tab", "switch tab"));
                }
                h.push(("Esc", "cancel"));
                h.push(("?", "all keys"));
                h
            }
            Some(Modal::Help { .. }) => vec![("Enter", "run"), ("type", "search"), ("Esc", "back")],
            Some(Modal::Input { .. }) => vec![("Enter", "confirm"), ("Esc", "cancel")],
            Some(Modal::Info { .. }) => vec![("↑↓", "scroll"), ("any key", "close")],
            None if self.select.is_some() => vec![("drag", "select text"), ("release", "copy"), ("Esc", "cancel")],
            None => vec![],
        }
    }
}
