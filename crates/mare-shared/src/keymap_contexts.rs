//! Core keymap contexts and action registry (SPEC §6.6).
//!
//! Kept free of `KeyCode::` and UI key-name literals (`scripts/check_ui_ratchet.py`).

/// A core action known to the keymap: name, `/hotkeys` description, and supported contexts.
pub struct CoreAction {
    pub name: &'static str,
    pub desc: &'static str,
    pub contexts: &'static [&'static str],
}

/// Every core action handled by `App::run_action_on` / `App::view_action`.
/// Descriptions intentionally name no key so rebinds stay accurate.
pub const CORE_ACTIONS: &[CoreAction] = &[
    CoreAction {
        name: "interrupt",
        desc: "interrupt the agent · twice when idle: rewind picker (/undo)",
        contexts: &["editor"],
    },
    CoreAction { name: "transcript", desc: "expanded transcript", contexts: &["editor"] },
    CoreAction { name: "keymap-help", desc: "all key bindings (on an empty input)", contexts: &["editor"] },
    CoreAction {
        name: "toggle-expand",
        desc: "toggle compact / expanded tool output and thinking",
        contexts: &["editor"],
    },
    CoreAction { name: "quit-if-empty", desc: "exit when the input is empty", contexts: &["editor"] },
    CoreAction { name: "quit", desc: "quit", contexts: &["editor"] },
    CoreAction {
        name: "suspend",
        #[cfg(windows)]
        desc: "suspend is not supported on Windows",
        #[cfg(not(windows))]
        desc: "suspend mare (resume with fg)",
        contexts: &["editor"],
    },
    CoreAction {
        name: "select-mode",
        desc: "select text in the live area with the mouse, release copies",
        contexts: &["editor"],
    },
    CoreAction { name: "redraw", desc: "redraw the screen", contexts: &["global"] },
    CoreAction { name: "steer", desc: "send the input into the running turn", contexts: &["editor"] },
    CoreAction { name: "history-search", desc: "search input history", contexts: &["editor"] },
    CoreAction { name: "follow-up", desc: "queue the input as a follow-up", contexts: &["editor"] },
    CoreAction { name: "complete", desc: "complete @file or /command", contexts: &["editor"] },
    CoreAction { name: "newline", desc: "insert a newline", contexts: &["editor"] },
    CoreAction { name: "external-editor", desc: "edit the input in $EDITOR", contexts: &["editor"] },
    CoreAction { name: "paste-image", desc: "paste an image from the clipboard", contexts: &["editor"] },
    CoreAction { name: "background", desc: "move the running command to the background", contexts: &["editor"] },
    CoreAction { name: "view.close", desc: "close the transcript", contexts: &["transcript"] },
    CoreAction { name: "view.back", desc: "clear the search, else close the transcript", contexts: &["transcript"] },
    CoreAction { name: "view.up", desc: "scroll up a line", contexts: &["transcript"] },
    CoreAction { name: "view.down", desc: "scroll down a line", contexts: &["transcript"] },
    CoreAction { name: "view.page_up", desc: "scroll up a page", contexts: &["transcript"] },
    CoreAction { name: "view.page_down", desc: "scroll down a page", contexts: &["transcript"] },
    CoreAction { name: "view.top", desc: "go to the top", contexts: &["transcript"] },
    CoreAction { name: "view.bottom", desc: "go to the bottom", contexts: &["transcript"] },
    CoreAction { name: "view.search", desc: "search", contexts: &["transcript"] },
    CoreAction { name: "view.copy", desc: "copy the message at the reading position", contexts: &["transcript"] },
    CoreAction { name: "view.next_match", desc: "next search match", contexts: &["transcript"] },
    CoreAction { name: "view.prev_match", desc: "previous search match", contexts: &["transcript"] },
];

/// A registered keymap context (core or plugin-declared).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextDef {
    pub parents: Vec<String>,
    pub core: bool,
    pub bindable: bool,
}

/// Core contexts installed in every `Keymap`: `(name, parents, bindable)`.
pub const CORE_CONTEXTS: &[(&str, &[&str], bool)] = &[
    ("global", &[], true),
    ("text", &[], true),
    ("editor", &["text", "global"], true),
    ("editor.completion", &["editor"], true),
    ("editor.queue", &["editor"], true),
    ("editor.history", &["editor"], true),
    ("editor.selection", &["editor"], true),
    ("transcript", &["global"], true),
    ("transcript.search", &["transcript"], true),
    ("select", &[], false),
    ("select.search", &["select"], false),
    ("input", &[], false),
    ("confirm", &[], false),
    ("help", &[], false),
    ("info", &[], false),
    ("startup", &[], false),
];

/// Look up a core action by name.
pub fn find_core_action(name: &str) -> Option<&'static CoreAction> {
    CORE_ACTIONS.iter().find(|a| a.name == name)
}

/// Whether `seg` matches `^[a-z][a-z0-9_-]*$`.
pub fn is_valid_context_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}
