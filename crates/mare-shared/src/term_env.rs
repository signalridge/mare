//! Terminal-identity environment overlay for detachable sessions.
//!
//! When a relay attaches to a detachable worker, it sends the attaching client's allowlisted
//! terminal-identity environment variables. [`set`] stores the sanitized map for the process;
//! once installed, [`var`] answers every allowlisted key from that map only (an absent key counts
//! as unset and never falls back to the worker's startup environment), while keys outside
//! [`ALLOWLIST`] keep reading the process environment.
//!
//! Subprocesses (such as the `bash` tool) do not see this overlay: they inherit the worker's own
//! process environment unchanged.

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

/// Maximum byte length accepted for a single overlay variable value.
pub const MAX_VALUE_LEN: usize = 1024;

/// Fixed allowlist of terminal-identity environment variables carried across attach.
///
/// Covers the variables named in the detach design plus the multiplexer and terminal markers read
/// by mare's color, image, hyperlink, notification, margin, reflow, and key-conflict detection.
pub const ALLOWLIST: &[&str] = &[
    // Core terminal identity & mare display overrides (detach design §4.5)
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "KITTY_WINDOW_ID",
    "WEZTERM_PANE",
    "ALACRITTY_WINDOW_ID",
    "VTE_VERSION",
    "MARE_COLOR",
    "NO_COLOR",
    "MARE_NERD_FONT",
    "MARE_WIDTH_METHOD",
    "MARE_NO_TERM_PROBE",
    "MARE_NO_OSC11",
    // Multiplexer markers (line-end margin, passthrough wrapping, image/hyperlink/width rules)
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    // Additional terminal-identity markers read by mare's detection helpers
    "GHOSTTY_RESOURCES_DIR",
    "WEZTERM_EXECUTABLE",
    "ALACRITTY_SOCKET",
    "WT_SESSION",
    "ITERM_SESSION_ID",
    "WARP_SESSION_ID",
    "KONSOLE_VERSION",
    "VSCODE_INJECTION",
    "LC_TERMINAL",
    "TERMINAL_EMULATOR",
    "NERD_FONT",
    // SSH session markers (clipboard backend selection, browser sign-in)
    "SSH_TTY",
    "SSH_CONNECTION",
];

fn overlay() -> &'static RwLock<Option<BTreeMap<String, String>>> {
    static OVERLAY: OnceLock<RwLock<Option<BTreeMap<String, String>>>> = OnceLock::new();
    OVERLAY.get_or_init(|| RwLock::new(None))
}

/// Whether `name` is in the terminal-identity allowlist.
pub fn is_allowed(name: &str) -> bool {
    ALLOWLIST.contains(&name)
}

/// Whether `value` is safe to carry in the terminal-identity overlay (bounded length and no
/// control characters).
pub fn is_valid_value(value: &str) -> bool {
    value.len() <= MAX_VALUE_LEN && !value.chars().any(char::is_control)
}

/// Filter `raw` to [`ALLOWLIST`] keys whose values pass [`is_valid_value`].
pub fn sanitize(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    raw.iter().filter(|(k, v)| is_allowed(k) && is_valid_value(v)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Collect the current process's valid allowlisted terminal-identity variables for a `hello` frame.
pub fn collect() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for &key in ALLOWLIST {
        if let Ok(val) = std::env::var(key)
            && is_valid_value(&val)
        {
            out.insert(key.to_string(), val);
        }
    }
    out
}

/// Replace the active overlay with a sanitized copy of `raw`.
///
/// An empty map still installs the overlay, so every allowlisted variable counts as unset.
pub fn set(raw: &BTreeMap<String, String>) {
    let clean = sanitize(raw);
    *overlay().write().unwrap_or_else(|e| e.into_inner()) = Some(clean);
}

/// Look up a terminal-identity variable through the active overlay.
///
/// For keys in [`ALLOWLIST`]: once an overlay is installed, returns only the overlay's value
/// (`None` when the latest attaching client did not have that variable). Before any overlay is
/// installed, reads the process environment. For keys outside [`ALLOWLIST`], always reads the
/// process environment.
pub fn var(name: &str) -> Option<String> {
    if is_allowed(name)
        && let Some(map) = overlay().read().unwrap_or_else(|e| e.into_inner()).as_ref()
    {
        return map.get(name).cloned();
    }
    std::env::var(name).ok()
}

/// Apply `keys` from [`var`] onto `cmd`, removing any key that is unset in the active overlay
/// (or process environment when no overlay is installed).
pub fn apply_to(cmd: &mut std::process::Command, keys: &[&str]) {
    for &key in keys {
        match var(key) {
            Some(val) => cmd.env(key, val),
            None => cmd.env_remove(key),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    #[test]
    fn sanitize_keeps_only_allowlisted_valid_values() {
        let too_long = "x".repeat(MAX_VALUE_LEN + 1);
        let max_ok = "y".repeat(MAX_VALUE_LEN);
        let input = map(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "kitty"),
            ("TMUX", "/tmp/tmux-1/default,1,0"),
            ("SSH_TTY", "/dev/pts/3"),
            ("SSH_CONNECTION", "10.0.0.1 12345 10.0.0.2 22"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("PATH", "/usr/bin"),
            ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
            ("COLORTERM", "truecolor\n"),
            ("NO_COLOR", "1\x1b[31m"),
            ("MARE_COLOR", "256\x00"),
            ("MARE_WIDTH_METHOD", "unicode\x7f"),
            ("TERM_PROGRAM_VERSION", &too_long),
            ("VTE_VERSION", &max_ok),
        ]);
        let clean = sanitize(&input);
        assert_eq!(clean.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(clean.get("TERM_PROGRAM").map(String::as_str), Some("kitty"));
        assert_eq!(clean.get("TMUX").map(String::as_str), Some("/tmp/tmux-1/default,1,0"));
        assert_eq!(clean.get("SSH_TTY").map(String::as_str), Some("/dev/pts/3"));
        assert_eq!(clean.get("SSH_CONNECTION").map(String::as_str), Some("10.0.0.1 12345 10.0.0.2 22"));
        assert_eq!(clean.get("VTE_VERSION").map(String::as_str), Some(max_ok.as_str()));
        for dropped in [
            "OPENAI_API_KEY",
            "PATH",
            "SSH_AUTH_SOCK",
            "COLORTERM",
            "NO_COLOR",
            "MARE_COLOR",
            "MARE_WIDTH_METHOD",
            "TERM_PROGRAM_VERSION",
        ] {
            assert!(!clean.contains_key(dropped), "{dropped} must be dropped: {clean:?}");
        }
    }

    #[test]
    fn overlay_treats_absent_allowlisted_key_as_unset_and_leaves_others_to_process_env() {
        // Test uses a local key/value check without mutating process env for unrelated tests:
        // verify through set() + var() with a key guaranteed to be outside/inside allowlist.
        let prev = overlay().write().unwrap_or_else(|e| e.into_inner()).take();
        struct Restore(Option<BTreeMap<String, String>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                *overlay().write().unwrap_or_else(|e| e.into_inner()) = self.0.take();
            }
        }
        let _restore = Restore(prev);

        // Install an overlay that sets TERM only: every other allowlisted key must return None
        // even if the test runner's process environment sets it.
        set(&map(&[("TERM", "xterm-256color"), ("PATH", "/fake")]));
        assert_eq!(var("TERM").as_deref(), Some("xterm-256color"));
        assert_eq!(var("COLORTERM"), None);
        assert_eq!(var("TERM_PROGRAM"), None);
        assert_eq!(var("KITTY_WINDOW_ID"), None);
        assert_eq!(var("TMUX"), None);
        assert_eq!(var("SSH_TTY"), None);
        assert_eq!(var("SSH_CONNECTION"), None);
        // Non-allowlisted key ignores overlay and reads process env.
        assert_ne!(var("PATH").as_deref(), Some("/fake"));

        // Installing an empty overlay replaces the previous overlay completely.
        set(&BTreeMap::new());
        assert_eq!(var("TERM"), None);
    }
}
