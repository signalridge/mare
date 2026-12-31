//! Non-wrapping TUI shell mirror installation and broadcast fan-out.

use std::sync::Arc;

use mare_protocol::{
    UiEditorAttachment, UiEditorConfigParams, UiEditorStateParams, UiOverlayParams, UiStatusParams, UiWidgetParams,
};
use mare_shared::ui::{ShellMirrorEvent, ShellMirrorSink};
use tokio::sync::{Notify, mpsc};

use crate::Host;

/// Live shell update forwarded from [`UiShellState`](crate::UiShellState) to attached RPC runtimes.
#[derive(Clone, Debug)]
pub enum ShellBroadcast {
    Notify { session_id: Option<String>, text: String, level: String, id: Option<String> },
    SetEditor { session_id: Option<String>, text: String, keep_draft: bool, prepend: bool, state: UiEditorStateParams },
    EditorState(UiEditorStateParams),
    EditorHint { session_id: Option<String>, text: String },
    EditorConfig(UiEditorConfigParams),
    Widget(UiWidgetParams),
    Status(UiStatusParams),
    Working { session_id: Option<String>, label: Option<String>, detail: Option<String>, background: bool },
    Overlay(UiOverlayParams),
}

/// Callback registered by an [`RpcRuntime`] (keyed by monotonic ID so peer sockets and
/// web listeners coexist without clobbering each other).
pub type ShellBroadcastFn = Box<dyn Fn(ShellBroadcast)>;

fn current_sid(host: &Host, fallback: Option<&str>) -> Option<String> {
    host.kernel
        .event_log()
        .session_identity()
        .0
        .filter(|s| !s.is_empty())
        .or_else(|| fallback.filter(|s| !s.is_empty()).map(str::to_owned))
}

impl crate::UiShellState {
    pub(crate) fn set_mirror_rx(&self, rx: mpsc::UnboundedReceiver<ShellMirrorEvent>) {
        self.inner.borrow_mut().mirror_rx = Some(rx);
    }

    pub fn drain_mirror(&self, host: Option<&Host>, fallback_sid: Option<&str>) {
        let mut pending = Vec::new();
        {
            let mut guard = self.inner.borrow_mut();
            if let Some(rx) = guard.mirror_rx.as_mut() {
                while let Ok(ev) = rx.try_recv() {
                    pending.push(ev);
                }
            }
        }
        for ev in pending {
            self.apply_mirror_event(host, fallback_sid, ev);
        }
    }

    pub fn add_broadcast_sink(&self, f: ShellBroadcastFn) -> u64 {
        let mut guard = self.inner.borrow_mut();
        let id = guard.next_broadcast_id;
        guard.next_broadcast_id = guard.next_broadcast_id.wrapping_add(1);
        guard.broadcast_sinks.push((id, f));
        id
    }

    pub fn remove_broadcast_sink(&self, id: u64) {
        self.inner.borrow_mut().broadcast_sinks.retain(|(k, _)| *k != id);
    }

    pub fn sync_editor_state(
        &self,
        session_id: Option<&str>,
        text: String,
        cursor: usize,
        shell_mode: bool,
        image_markers: Vec<String>,
    ) -> UiEditorStateParams {
        let mut guard = self.inner.borrow_mut();
        if guard.editor_text != text
            || guard.editor_cursor != cursor
            || guard.editor_shell_mode != shell_mode
            || guard.editor_image_markers != image_markers
        {
            guard.editor_text = text;
            guard.editor_cursor = cursor;
            guard.editor_shell_mode = shell_mode;
            guard.editor_image_markers = image_markers;
            guard.editor_revision = guard.editor_revision.wrapping_add(1);
        }
        guard.editor_state(session_id)
    }

    pub(crate) fn notify_broadcast(&self, msg: ShellBroadcast) {
        let guard = self.inner.borrow();
        for (_, f) in &guard.broadcast_sinks {
            f(msg.clone());
        }
    }

    pub(crate) fn apply_mirror_event(&self, host: Option<&Host>, fallback_sid: Option<&str>, ev: ShellMirrorEvent) {
        let sid = host.and_then(|h| current_sid(h, fallback_sid)).or_else(|| fallback_sid.map(str::to_owned));
        match ev {
            ShellMirrorEvent::Print { text, node } => {
                if let Some(h) = host
                    && !self.attached_conns().is_empty()
                {
                    h.spawn_ui_print_node(&text, node);
                }
            }
            ShellMirrorEvent::Notify { text, level, id } => {
                self.notify_broadcast(ShellBroadcast::Notify { session_id: sid, text, level, id });
            }
            ShellMirrorEvent::SetEditor { text, keep_draft, prepend, image_markers, image_mimes } => {
                let mut attachments: Vec<UiEditorAttachment> = Vec::new();
                if !image_mimes.is_empty() {
                    let submission_id = uuid::Uuid::new_v4().simple();
                    for (idx, mime_type) in image_mimes.into_iter().enumerate() {
                        let label = image_markers.get(idx).cloned().unwrap_or_else(|| format!("[Image #{}]", idx + 1));
                        attachments.push(UiEditorAttachment {
                            attachment_id: format!("restored-image-{submission_id}-{}", idx + 1),
                            label: Some(label),
                            mime_type,
                            width: None,
                            height: None,
                        });
                    }
                }
                let (_changed, state) =
                    self.apply_set_editor(sid.as_deref(), &text, keep_draft, prepend, image_markers, attachments);
                self.notify_broadcast(ShellBroadcast::SetEditor { session_id: sid, text, keep_draft, prepend, state });
            }
            ShellMirrorEvent::EditorHint { text } => {
                self.set_editor_hint(&text);
                self.notify_broadcast(ShellBroadcast::EditorHint { session_id: sid, text });
            }
            ShellMirrorEvent::EditorConfig { prompt, placeholder, busy_placeholder, border, suggestion } => {
                let params =
                    UiEditorConfigParams { session_id: sid, prompt, placeholder, busy_placeholder, border, suggestion };
                self.set_editor_config(&params);
                self.notify_broadcast(ShellBroadcast::EditorConfig(params));
            }
            ShellMirrorEvent::Widget { id, slot, order, node } => {
                let params = UiWidgetParams { session_id: sid, widget_id: id, slot, order, node };
                self.set_widget(&params);
                self.notify_broadcast(ShellBroadcast::Widget(params));
            }
            ShellMirrorEvent::Status { id, align, order, keep, node } => {
                let params = UiStatusParams { session_id: sid, status_id: id, align, order, keep, node };
                self.set_status(&params);
                self.notify_broadcast(ShellBroadcast::Status(params));
            }
            ShellMirrorEvent::Working { label, detail, background } => {
                let snap = self.set_working(label, detail, background);
                let (label, detail, background) = match snap {
                    Some(s) => (s.label, s.detail, s.background),
                    None => (None, None, false),
                };
                self.notify_broadcast(ShellBroadcast::Working { session_id: sid, label, detail, background });
            }
            ShellMirrorEvent::Overlay { title, node, context } => {
                let open = node.is_some();
                let params = UiOverlayParams { session_id: sid, title, node, open, context, opening_id: None };
                let stored = self.set_overlay(&params);
                self.notify_broadcast(ShellBroadcast::Overlay(stored));
            }
            ShellMirrorEvent::OverlayClosed { title } => {
                if let Some(closed) = self.close_overlay(sid.as_deref(), Some(&title), None) {
                    self.notify_broadcast(ShellBroadcast::Overlay(closed));
                }
            }
            ShellMirrorEvent::Flag { name, value } => {
                self.set_flag(&name, value);
            }
            ShellMirrorEvent::EditorState { text, cursor, shell_mode, image_markers } => {
                let state = self.sync_editor_state(sid.as_deref(), text, cursor, shell_mode, image_markers);
                self.notify_broadcast(ShellBroadcast::EditorState(state));
            }
        }
    }
}

/// Install the non-wrapping shell mirror sink on a TUI-mode [`Host`].
/// Idempotent: calling it more than once is a no-op.
pub fn install_tui_mirror(host: &Arc<Host>) {
    if host.ui.has_shell_mirror() {
        return;
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let wake = Arc::new(Notify::new());
    host.shell.set_mirror_rx(rx);
    host.ui.set_shell_mirror(Some(ShellMirrorSink::new(tx, wake.clone())));

    let weak = Arc::downgrade(host);
    tokio::task::spawn_local(async move {
        loop {
            wake.notified().await;
            let Some(host) = weak.upgrade() else {
                break;
            };
            host.shell.drain_mirror(Some(&host), None);
        }
    });
}
