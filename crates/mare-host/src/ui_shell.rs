//! Per-session external UI attachment, widget/status/overlay/editor shell snapshot, takeover
//! tracking, and external-editor lock (`C9-4`, `C9-5`, `C9-6b`, `SPEC §6.9`).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use mare_protocol::{
    UiEditorAttachment, UiEditorConfigParams, UiEditorStateParams, UiOverlayParams, UiShellSnapshot, UiStatusParams,
    UiViewport, UiWidgetParams, UiWorkingSnapshot,
};

use crate::ConnId;

/// One UI frontend attachment attached to this session's `Host`.
#[derive(Clone, Debug)]
pub struct UiAttachment {
    pub conn_id: ConnId,
    pub responder: bool,
    pub takeover: BTreeSet<String>,
    pub viewport: Option<UiViewport>,
}

#[derive(Default)]
struct Inner {
    attachments: HashMap<ConnId, UiAttachment>,
    widgets: BTreeMap<String, UiWidgetParams>,
    statuses: BTreeMap<String, UiStatusParams>,
    working: Option<UiWorkingSnapshot>,
    editor_config: Option<UiEditorConfigParams>,
    editor_hint: Option<String>,
    overlays: BTreeMap<String, UiOverlayParams>,
    flags: BTreeMap<String, bool>,
    editor_text: String,
    editor_cursor: usize,
    editor_shell_mode: bool,
    editor_image_markers: Vec<String>,
    editor_attachments: Vec<UiEditorAttachment>,
    editor_revision: u64,
    external_editor_owner: Option<ConnId>,
    callback_editor_active: bool,
    mirror_installed: bool,
}

impl Inner {
    fn editor_state(&self, session_id: Option<&str>) -> UiEditorStateParams {
        UiEditorStateParams {
            session_id: session_id.map(str::to_string),
            text: self.editor_text.clone(),
            cursor: self.editor_cursor,
            shell_mode: self.editor_shell_mode,
            image_markers: self.editor_image_markers.clone(),
            attachments: self.editor_attachments.clone(),
            external_editor_running: self.external_editor_owner.is_some() || self.callback_editor_active,
            revision: self.editor_revision,
        }
    }

    fn snapshot(&self, session_id: Option<&str>) -> UiShellSnapshot {
        UiShellSnapshot {
            widgets: self.widgets.values().cloned().collect(),
            statuses: self.statuses.values().cloned().collect(),
            working: self.working.clone(),
            editor_config: self.editor_config.clone(),
            editor_hint: self.editor_hint.clone(),
            editor_state: self.editor_state(session_id),
            overlays: self.overlays.values().cloned().collect(),
            flags: self.flags.clone(),
        }
    }
}

/// Per-host shell state cache and external UI attachment registry.
#[derive(Default)]
pub struct UiShellState {
    inner: RefCell<Inner>,
}

impl UiShellState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, att: UiAttachment, session_id: Option<&str>) -> (Vec<String>, UiShellSnapshot) {
        let mut guard = self.inner.borrow_mut();
        let takeover: Vec<String> = att.takeover.iter().cloned().collect();
        guard.attachments.insert(att.conn_id, att);
        (takeover, guard.snapshot(session_id))
    }

    /// Remove `conn_id`'s attachment; returns `(removed_attachment, editor_state_if_unlocked)`.
    pub fn detach(
        &self,
        conn_id: ConnId,
        session_id: Option<&str>,
    ) -> (Option<UiAttachment>, Option<UiEditorStateParams>) {
        let mut guard = self.inner.borrow_mut();
        let removed = guard.attachments.remove(&conn_id);
        let editor_changed = if guard.external_editor_owner == Some(conn_id) {
            guard.external_editor_owner = None;
            guard.editor_revision = guard.editor_revision.wrapping_add(1);
            Some(guard.editor_state(session_id))
        } else {
            None
        };
        (removed, editor_changed)
    }

    pub fn is_attached(&self, conn_id: ConnId) -> bool {
        self.inner.borrow().attachments.contains_key(&conn_id)
    }

    pub fn try_mark_mirror_installed(&self) -> bool {
        let mut guard = self.inner.borrow_mut();
        if guard.mirror_installed {
            false
        } else {
            guard.mirror_installed = true;
            true
        }
    }

    pub fn is_external_editor_running(&self) -> bool {
        let guard = self.inner.borrow();
        guard.external_editor_owner.is_some() || guard.callback_editor_active
    }

    pub fn peek_editor(&self) -> (String, Vec<UiEditorAttachment>) {
        let guard = self.inner.borrow();
        (guard.editor_text.clone(), guard.editor_attachments.clone())
    }

    pub fn set_viewport(&self, conn_id: ConnId, viewport: UiViewport) {
        if let Some(att) = self.inner.borrow_mut().attachments.get_mut(&conn_id) {
            att.viewport = Some(viewport);
        }
    }

    pub fn attached_conns(&self) -> Vec<ConnId> {
        self.inner.borrow().attachments.keys().copied().collect()
    }

    /// Return connection ids that explicitly took over `component` (supporting `widget:*` wildcard).
    pub fn takeover_holders(&self, component: &str) -> Vec<ConnId> {
        let guard = self.inner.borrow();
        let is_widget = component.starts_with("widget:");
        guard
            .attachments
            .values()
            .filter(|att| att.takeover.contains(component) || (is_widget && att.takeover.contains("widget:*")))
            .map(|att| att.conn_id)
            .collect()
    }

    pub fn has_takeover(&self, conn_id: ConnId, component: &str) -> bool {
        let guard = self.inner.borrow();
        let is_widget = component.starts_with("widget:");
        guard
            .attachments
            .get(&conn_id)
            .is_some_and(|att| att.takeover.contains(component) || (is_widget && att.takeover.contains("widget:*")))
    }

    pub fn set_widget(&self, params: &UiWidgetParams) {
        let mut guard = self.inner.borrow_mut();
        if params.node.is_none() {
            guard.widgets.remove(&params.id);
        } else {
            guard.widgets.insert(params.id.clone(), params.clone());
        }
    }

    pub fn set_status(&self, params: &UiStatusParams) {
        let mut guard = self.inner.borrow_mut();
        if params.node.is_none() {
            guard.statuses.remove(&params.id);
        } else {
            guard.statuses.insert(params.id.clone(), params.clone());
        }
    }

    pub fn set_working(
        &self,
        label: Option<String>,
        detail: Option<String>,
        background: bool,
    ) -> Option<UiWorkingSnapshot> {
        let mut guard = self.inner.borrow_mut();
        if label.is_none() && detail.is_none() {
            guard.working = None;
        } else {
            guard.working = Some(UiWorkingSnapshot { label, detail, background });
        }
        guard.working.clone()
    }

    pub fn is_working(&self) -> bool {
        self.inner.borrow().working.is_some()
    }

    pub fn set_editor_config(&self, params: &UiEditorConfigParams) {
        self.inner.borrow_mut().editor_config = Some(params.clone());
    }

    pub fn set_editor_hint(&self, text: &str) {
        let mut guard = self.inner.borrow_mut();
        if text.is_empty() {
            guard.editor_hint = None;
        } else {
            guard.editor_hint = Some(text.to_string());
        }
    }

    pub fn set_overlay(&self, params: &UiOverlayParams) {
        let mut guard = self.inner.borrow_mut();
        if !params.open {
            guard.overlays.remove(&params.title);
        } else {
            guard.overlays.insert(params.title.clone(), params.clone());
        }
    }

    pub fn set_flag(&self, name: &str, value: bool) {
        self.inner.borrow_mut().flags.insert(name.to_string(), value);
    }

    /// Apply Lua `mare.ui.set_editor(text, {keep_draft, prepend, image_markers, ...})` onto the
    /// tracked draft state (`C9-6b`), returning the updated `UiEditorStateParams`.
    pub fn apply_set_editor(
        &self,
        session_id: Option<&str>,
        text: &str,
        keep_draft: bool,
        prepend: bool,
        image_markers: Vec<String>,
        attachments: Vec<UiEditorAttachment>,
    ) -> (bool, UiEditorStateParams) {
        let mut guard = self.inner.borrow_mut();
        if keep_draft && !guard.editor_text.is_empty() {
            return (false, guard.editor_state(session_id));
        }
        if prepend && !guard.editor_text.is_empty() {
            if text.is_empty() {
                return (false, guard.editor_state(session_id));
            }
            guard.editor_text = format!("{text}\n\n{}", guard.editor_text);
        } else {
            guard.editor_text = text.to_string();
        }
        guard.editor_cursor = guard.editor_text.chars().count();
        if !image_markers.is_empty() || !prepend {
            guard.editor_image_markers = image_markers;
        }
        if !attachments.is_empty() || !prepend {
            guard.editor_attachments = attachments;
        }
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        (true, guard.editor_state(session_id))
    }

    pub fn update_editor_input(
        &self,
        session_id: Option<&str>,
        text: String,
        cursor: Option<usize>,
        shell_mode: Option<bool>,
        image_markers: Option<Vec<String>>,
        attachments: Option<Vec<UiEditorAttachment>>,
    ) -> Result<UiEditorStateParams, &'static str> {
        let mut guard = self.inner.borrow_mut();
        if guard.external_editor_owner.is_some() {
            return Err("editor buffer is locked while external editor is active");
        }
        let char_len = text.chars().count();
        guard.editor_text = text;
        guard.editor_cursor = cursor.unwrap_or(char_len).min(char_len);
        if let Some(sh) = shell_mode {
            guard.editor_shell_mode = sh;
        }
        if let Some(markers) = image_markers {
            guard.editor_image_markers = markers;
        }
        if let Some(atts) = attachments {
            guard.editor_attachments = atts;
        }
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Ok(guard.editor_state(session_id))
    }

    pub fn take_editor_submit(
        &self,
        session_id: Option<&str>,
        override_text: Option<String>,
    ) -> (String, Vec<UiEditorAttachment>, UiEditorStateParams) {
        let mut guard = self.inner.borrow_mut();
        let submitted = override_text.unwrap_or_else(|| guard.editor_text.clone());
        let attachments = std::mem::take(&mut guard.editor_attachments);
        guard.editor_text.clear();
        guard.editor_cursor = 0;
        guard.editor_image_markers.clear();
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        let state = guard.editor_state(session_id);
        (submitted, attachments, state)
    }

    pub fn editor_is_empty(&self) -> bool {
        self.inner.borrow().editor_text.is_empty()
    }

    pub fn set_callback_editor_active(
        &self,
        session_id: Option<&str>,
        active: bool,
    ) -> Result<UiEditorStateParams, &'static str> {
        let mut guard = self.inner.borrow_mut();
        if active && guard.external_editor_owner.is_some() {
            return Err("external editor is already active");
        }
        guard.callback_editor_active = active;
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Ok(guard.editor_state(session_id))
    }

    pub fn start_external_editor(
        &self,
        session_id: Option<&str>,
        conn_id: ConnId,
    ) -> Result<UiEditorStateParams, &'static str> {
        let mut guard = self.inner.borrow_mut();
        if guard.callback_editor_active {
            return Err("callback editor dialog is currently active");
        }
        if let Some(owner) = guard.external_editor_owner
            && owner != conn_id
        {
            return Err("external editor is already active on another connection");
        }
        guard.external_editor_owner = Some(conn_id);
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Ok(guard.editor_state(session_id))
    }

    pub fn commit_external_editor(
        &self,
        session_id: Option<&str>,
        conn_id: ConnId,
        text: Option<String>,
    ) -> Result<UiEditorStateParams, &'static str> {
        let mut guard = self.inner.borrow_mut();
        match guard.external_editor_owner {
            Some(owner) if owner == conn_id => {}
            Some(_) => return Err("external editor is owned by another connection"),
            None => return Err("external editor is not active"),
        }
        guard.external_editor_owner = None;
        if let Some(t) = text {
            guard.editor_cursor = t.chars().count();
            guard.editor_text = t;
        }
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Ok(guard.editor_state(session_id))
    }

    pub fn cancel_external_editor(
        &self,
        session_id: Option<&str>,
        conn_id: ConnId,
    ) -> Result<UiEditorStateParams, &'static str> {
        let mut guard = self.inner.borrow_mut();
        match guard.external_editor_owner {
            Some(owner) if owner == conn_id => {}
            Some(_) => return Err("external editor is owned by another connection"),
            None => return Err("external editor is not active"),
        }
        guard.external_editor_owner = None;
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Ok(guard.editor_state(session_id))
    }
}
