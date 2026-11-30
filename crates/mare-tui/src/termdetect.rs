//! Terminal detection and Windows Terminal settings parsing: pure functions over
//! environment lookups and settings text, so they are testable on every platform.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermKind {
    WindowsTerminal,
    /// VS Code, WezTerm, Alacritty, ConEmu, mintty… — modern enough, not checked further
    OtherModern,
    /// the built-in conhost window (known issues: `;0;rgb:` fragments in the input, a full
    /// redraw per key press)
    LegacyConhost,
}

pub fn detect(var: &dyn Fn(&str) -> Option<String>) -> TermKind {
    if var("WT_SESSION").is_some() {
        return TermKind::WindowsTerminal;
    }
    let modern = ["TERM_PROGRAM", "WEZTERM_PANE", "ALACRITTY_WINDOW_ID", "ConEmuPID", "MSYSTEM", "KITTY_WINDOW_ID"];
    if modern.iter().any(|k| var(k).is_some()) {
        return TermKind::OtherModern;
    }
    TermKind::LegacyConhost
}

/// Windows Terminal's settings.json locations (stable, preview, unpackaged).
pub fn settings_candidates(local_app_data: &Path) -> Vec<PathBuf> {
    vec![
        local_app_data.join(r"Packages\Microsoft.WindowsTerminal_8wekyb3d8bbwe\LocalState\settings.json"),
        local_app_data.join(r"Packages\Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe\LocalState\settings.json"),
        local_app_data.join(r"Microsoft\Windows Terminal\settings.json"),
    ]
}

const JSONC_OPTIONS: jsonc_parser::ParseOptions = jsonc_parser::ParseOptions {
    allow_comments: true,
    allow_trailing_commas: true,
    allow_loose_object_property_names: false,
    allow_missing_commas: false,
    allow_single_quoted_strings: false,
    allow_hexadecimal_numbers: false,
    allow_unary_plus_numbers: false,
    allow_bare_decimal_point_numbers: false,
    allow_non_finite_numbers: false,
    allow_extended_string_escapes: false,
};

/// Which of the keys mare needs are forwarded: a `sendInput` action, or `unbound` (the key then
/// reaches the application). Returns `(shift_enter, alt_enter)`; None if the file isn't JSONC.
pub fn forwarded_keys(settings: &str) -> Option<(bool, bool)> {
    let v = jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(
        mare_shared::strip_utf8_bom(settings),
        &JSONC_OPTIONS,
    )
    .ok()??;
    let mut found = (false, false);
    let mut by_id = std::collections::HashMap::new();
    for list in ["actions", "keybindings"] {
        for a in v.get(list).and_then(|x| x.as_array()).into_iter().flatten() {
            if let (Some(id), Some(cmd)) = (a.get("id").and_then(|x| x.as_str()), a.get("command")) {
                by_id.insert(id.to_string(), cmd.clone());
            }
        }
    }
    let forwards = |cmd: &serde_json::Value| match cmd {
        serde_json::Value::String(s) => s == "unbound",
        serde_json::Value::Object(o) => o.get("action").and_then(|x| x.as_str()) == Some("sendInput"),
        _ => false,
    };
    for list in ["actions", "keybindings"] {
        for a in v.get(list).and_then(|x| x.as_array()).into_iter().flatten() {
            let keys: Vec<String> = match a.get("keys") {
                Some(serde_json::Value::String(k)) => vec![k.to_ascii_lowercase()],
                Some(serde_json::Value::Array(ks)) => {
                    ks.iter().filter_map(|k| k.as_str().map(str::to_ascii_lowercase)).collect()
                }
                _ => continue,
            };
            // newer settings split actions ({id, command}) and keybindings ({id, keys})
            let cmd = match a.get("command") {
                Some(c) => c.clone(),
                None => a.get("id").and_then(|x| x.as_str()).and_then(|id| by_id.get(id).cloned()).unwrap_or_default(),
            };
            if forwards(&cmd) {
                found.0 |= keys.iter().any(|k| k == "shift+enter");
                found.1 |= keys.iter().any(|k| k == "alt+enter");
            }
        }
    }
    Some(found)
}

pub const SETUP: &str = r#"In Windows Terminal open settings.json (Ctrl+Shift+,) and add to "actions":
  { "command": { "action": "sendInput", "input": "\u001b[13;2u" }, "keys": "shift+enter" },
  { "command": { "action": "sendInput", "input": "\u001b\r" }, "keys": "alt+enter" }
then restart Windows Terminal. Without them: Ctrl+J inserts a newline, Ctrl+Q queues a follow-up."#;

/// One finding: (ok, detail).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_terminals() {
        assert_eq!(detect(&|k| (k == "WT_SESSION").then(|| "x".into())), TermKind::WindowsTerminal);
        assert_eq!(detect(&|k| (k == "TERM_PROGRAM").then(|| "vscode".into())), TermKind::OtherModern);
        assert_eq!(detect(&|_| None), TermKind::LegacyConhost);
    }

    #[test]
    fn reads_forwarded_keys_from_jsonc() {
        let s = "\u{feff}{\n\
            // comment with \"quotes\" and a url http://x\n\
            \"actions\": [\n\
                { \"command\": { \"action\": \"sendInput\", \"input\": \"\\u001b[13;2u\" }, \"keys\": \"Shift+Enter\", },\n\
                /* block */ { \"command\": \"toggleFullscreen\", \"keys\": \"alt+enter\" },\n\
            ],\n\
        }";
        assert_eq!(forwarded_keys(s), Some((true, false)));
        let split = r#"{ "actions": [ { "id": "User.fwd", "command": { "action": "sendInput", "input": "\u001b\r" } } ],
                        "keybindings": [ { "id": "User.fwd", "keys": ["ctrl+a", "alt+enter"] }, { "command": "unbound", "keys": "shift+enter" } ] }"#;
        assert_eq!(forwarded_keys(split), Some((true, true)));
        assert_eq!(forwarded_keys("not json"), None);
        assert_eq!(forwarded_keys(""), None);
        assert_eq!(forwarded_keys("  \n  // only a comment"), None);
        assert_eq!(forwarded_keys(r#"{ "actions": [ }"#), None);
        // JSON5 extensions beyond comments and trailing commas stay rejected.
        assert_eq!(forwarded_keys("{ actions: [] }"), None);
        assert_eq!(forwarded_keys("{ 'actions': [] }"), None);
        assert_eq!(forwarded_keys("{ \"a\": [1 2] }"), None);
        assert_eq!(forwarded_keys("{ \"a\": 0x1 }"), None);
        assert_eq!(forwarded_keys("{ \"a\": +1 }"), None);
        assert_eq!(forwarded_keys("{ \"a\": .5 }"), None);
        assert_eq!(forwarded_keys("{ \"a\": Infinity }"), None);
    }
}
