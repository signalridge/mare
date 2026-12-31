//! Non-wrapping shell mirror events emitted by `mare.ui.*` in TUI hosts.
//!
//! When a TUI host installs a mirror channel on [`super::UiShared`], `mare-binding`
//! forwards shell state updates after sending to the TUI command channel so the Lua
//! `mare.ui.*` functions and `mare.ui.frontend` remain untouched.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{Notify, mpsc};

/// Component name used when broadcasting status updates over RPC.
pub const STATUS_COMPONENT: &str = "status";

/// One shell update observed after the TUI command channel accepted it.
#[derive(Clone, Debug)]
pub enum ShellMirrorEvent {
    Print {
        text: String,
        node: Option<Value>,
    },
    Notify {
        text: String,
        level: String,
        id: Option<String>,
    },
    SetEditor {
        text: String,
        keep_draft: bool,
        prepend: bool,
        image_markers: Vec<String>,
        image_mimes: Vec<Option<String>>,
    },
    EditorHint {
        text: String,
    },
    EditorConfig {
        prompt: Option<String>,
        placeholder: Option<String>,
        busy_placeholder: Option<String>,
        border: Option<String>,
        suggestion: Option<Option<String>>,
    },
    Widget {
        id: String,
        slot: String,
        order: i64,
        node: Option<Value>,
    },
    Status {
        id: String,
        align: String,
        order: i64,
        keep: bool,
        node: Option<Value>,
    },
    Working {
        label: Option<String>,
        detail: Option<String>,
        background: bool,
    },
    Overlay {
        title: String,
        node: Option<Value>,
        context: Option<String>,
    },
    OverlayClosed {
        title: String,
    },
    Flag {
        name: String,
        value: bool,
    },
    EditorState {
        text: String,
        cursor: usize,
        shell_mode: bool,
        image_markers: Vec<String>,
    },
}

/// Sender + wake handle installed by a TUI host on [`super::UiShared`].
#[derive(Clone)]
pub struct ShellMirrorSink {
    tx: mpsc::UnboundedSender<ShellMirrorEvent>,
    wake: Arc<Notify>,
}

impl ShellMirrorSink {
    pub fn new(tx: mpsc::UnboundedSender<ShellMirrorEvent>, wake: Arc<Notify>) -> Self {
        Self { tx, wake }
    }

    pub fn send(&self, ev: ShellMirrorEvent) {
        if self.tx.send(ev).is_ok() {
            self.wake.notify_one();
        }
    }
}
