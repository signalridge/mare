//! Control messages for the TUI's built-in view-only web listener (`/web`).

/// Action requested by `/web [on|off|status]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebControlAction {
    Status,
    On,
    Off,
}

/// Reply returned to Lua from [`super::UiCmd::WebControl`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebControlReply {
    pub running: bool,
    pub url: Option<String>,
    pub viewers: usize,
    pub ui_installed: Option<bool>,
    pub message: Option<String>,
    pub error: Option<String>,
}

impl WebControlReply {
    pub fn no_tui() -> Self {
        Self {
            running: false,
            url: None,
            viewers: 0,
            ui_installed: None,
            message: None,
            error: Some("web viewer control is only available in the terminal UI".into()),
        }
    }
}
