//! The frontend mare runs with, and the TUI's screen mode.

/// How mare is running; plugins adapt (e.g. no UI in print mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Tui,
    Print,
    Json,
    Rpc,
    Acp,
    Child,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Print => "print",
            Self::Json => "json",
            Self::Rpc => "rpc",
            Self::Acp => "acp",
            Self::Child => "child",
        }
    }
}

/// How [`super::UiCmd::SetFullscreen`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenOutcome {
    Switched,
    /// The TUI already ran in the asked mode.
    Unchanged,
    /// Nothing changed; the reason is `"transcript-open"`, `"handed-off"` or `"no-tui"`.
    Blocked(&'static str),
}

/// The answer to [`super::UiCmd::SetFullscreen`]: what happened, and the mode the TUI is in now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullscreenReply {
    pub outcome: FullscreenOutcome,
    pub fullscreen: bool,
}

impl FullscreenReply {
    /// There is no TUI whose mode could change (headless, RPC, the plain frontend).
    pub const NO_TUI: Self = Self { outcome: FullscreenOutcome::Blocked("no-tui"), fullscreen: false };
}
