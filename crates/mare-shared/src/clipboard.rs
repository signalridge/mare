//! Clipboard types shared by the binding layer (`mare.clipboard`) and the host: the backend
//! preference held by [`crate::ui::UiShared`] (re-exported as `mare_shared::ui::ClipboardBackend`).

/// Clipboard backend selection (`terminal.clipboard` / `mare.clipboard.copy(..., { backend = ... })`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipboardBackend {
    /// Automatic selection (SSH -> terminal; local -> native/WSL, then terminal fallback).
    #[default]
    Auto = 0,
    /// Always copy through the terminal (tmux clipboard or OSC 52), skipping native/WSL tools.
    Terminal = 1,
}

impl ClipboardBackend {
    /// Parse a config/Lua string value (`"auto"` or `"terminal"`).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "terminal" => Ok(Self::Terminal),
            other => Err(format!("invalid clipboard backend {other:?}: expected \"auto\" or \"terminal\"")),
        }
    }

    /// Parse an optional config string value, falling back to [`Self::Auto`] when unset/invalid.
    pub fn from_config_str(s: Option<&str>) -> Self {
        match s {
            Some("terminal") => Self::Terminal,
            _ => Self::Auto,
        }
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Terminal,
            _ => Self::Auto,
        }
    }
}
