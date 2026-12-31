//! Per-session external UI attachment, widget/status/overlay/editor shell snapshot, takeover
//! tracking, and external-editor lock.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use mare_protocol::{
    UiEditorAttachment, UiEditorConfigParams, UiEditorStateParams, UiOverlayParams, UiShellSnapshot, UiStatusParams,
    UiViewport, UiWidgetParams, UiWorkingSnapshot,
};

use crate::ConnId;

/// Opaque identifier for a cleared editor draft offered during `input/submit`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DraftId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftState {
    Offered,
    Claimed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftAction {
    Restore,
    Discard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorError {
    Busy(String),
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for EditorError {}

#[derive(Clone, Debug)]
pub struct PendingDraft {
    pub session_id: String,
    pub session_epoch: String,
    pub cleared_revision: u64,
    pub text: String,
    pub markers: Vec<String>,
    pub attachments: Vec<UiEditorAttachment>,
    pub state: DraftState,
}

#[derive(Clone, Debug)]
pub struct RestoredDraft {
    pub session_id: String,
    pub text: String,
    pub state: UiEditorStateParams,
}

#[derive(Clone, Debug)]
pub enum DraftSettlement {
    Discarded,
    Restored(RestoredDraft),
}

/// One UI frontend attachment attached to this session's `Host`.
#[derive(Clone, Debug)]
pub struct UiAttachment {
    pub conn_id: ConnId,
    pub responder: bool,
    pub takeover: BTreeSet<String>,
    pub viewport: Option<UiViewport>,
}

pub(super) struct Inner {
    attachments: HashMap<ConnId, UiAttachment>,
    viewport_seq: u64,
    viewport_order: HashMap<ConnId, u64>,
    widgets: BTreeMap<String, UiWidgetParams>,
    statuses: BTreeMap<String, UiStatusParams>,
    working: Option<UiWorkingSnapshot>,
    editor_config: Option<UiEditorConfigParams>,
    editor_hint: Option<String>,
    overlay: Option<UiOverlayParams>,
    overlay_incarnation: String,
    overlay_seq: u64,
    flags: BTreeMap<String, bool>,
    pub(super) editor_text: String,
    pub(super) editor_cursor: usize,
    pub(super) editor_shell_mode: bool,
    pub(super) editor_image_markers: Vec<String>,
    editor_attachments: Vec<UiEditorAttachment>,
    /// Per-submission draft snapshots keyed by [`DraftId`], scoped to the originating session
    /// identity (`session_id`, `session_epoch`) and transitioned atomically `offered -> claimed -> settled`.
    pending_submitted_drafts: HashMap<String, PendingDraft>,
    next_submit_seq: u64,
    pub(super) editor_revision: u64,
    external_editor_owner: Option<ConnId>,
    callback_editor_active: bool,
    mirror_installed: bool,
    pub(super) mirror_rx: Option<tokio::sync::mpsc::UnboundedReceiver<mare_shared::ui::ShellMirrorEvent>>,
    pub(super) next_broadcast_id: u64,
    pub(super) broadcast_sinks: Vec<(u64, crate::ui_shell_mirror::ShellBroadcastFn)>,
}

impl Default for Inner {
    fn default() -> Self {
        let mut inc = uuid::Uuid::new_v4().simple().to_string();
        inc.truncate(12);
        Self {
            attachments: HashMap::new(),
            viewport_seq: 0,
            viewport_order: HashMap::new(),
            widgets: BTreeMap::new(),
            statuses: BTreeMap::new(),
            working: None,
            editor_config: None,
            editor_hint: None,
            overlay: None,
            overlay_incarnation: inc,
            overlay_seq: 0,
            flags: BTreeMap::new(),
            editor_text: String::new(),
            editor_cursor: 0,
            editor_shell_mode: false,
            editor_image_markers: Vec::new(),
            editor_attachments: Vec::new(),
            pending_submitted_drafts: HashMap::new(),
            next_submit_seq: 0,
            editor_revision: 0,
            external_editor_owner: None,
            callback_editor_active: false,
            mirror_installed: false,
            mirror_rx: None,
            next_broadcast_id: 1,
            broadcast_sinks: Vec::new(),
        }
    }
}

impl Inner {
    pub(super) fn editor_state(&self, session_id: Option<&str>) -> UiEditorStateParams {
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
            overlays: self.overlay.iter().cloned().collect(),
            flags: self.flags.clone(),
        }
    }
}

/// Per-host shell state cache and external UI attachment registry.
#[derive(Default)]
pub struct UiShellState {
    pub(super) inner: RefCell<Inner>,
}

impl UiShellState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, att: UiAttachment, session_id: Option<&str>) -> (Vec<String>, UiShellSnapshot) {
        self.drain_mirror(None, session_id);
        let mut guard = self.inner.borrow_mut();
        let takeover: Vec<String> = att.takeover.iter().cloned().collect();
        let conn_id = att.conn_id;
        let has_viewport = att.viewport.is_some();
        guard.attachments.insert(conn_id, att);
        if has_viewport {
            guard.viewport_seq = guard.viewport_seq.wrapping_add(1);
            let seq = guard.viewport_seq;
            guard.viewport_order.insert(conn_id, seq);
        } else {
            guard.viewport_order.remove(&conn_id);
        }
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
        guard.viewport_order.remove(&conn_id);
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

    /// Return a UI snapshot only if `conn_id` is currently attached, without mutating attachments
    /// or advancing shared viewport ordering.
    pub fn snapshot_if_attached(&self, conn_id: ConnId, session_id: Option<&str>) -> Option<UiShellSnapshot> {
        self.drain_mirror(None, session_id);
        let guard = self.inner.borrow();
        guard.attachments.contains_key(&conn_id).then(|| guard.snapshot(session_id))
    }

    pub fn is_responder(&self, conn_id: ConnId) -> bool {
        self.inner.borrow().attachments.get(&conn_id).is_some_and(|a| a.responder)
    }

    pub fn clear_responder(&self, conn_id: ConnId) {
        if let Some(att) = self.inner.borrow_mut().attachments.get_mut(&conn_id) {
            att.responder = false;
        }
    }

    pub fn set_responder(&self, conn_id: ConnId, responder: bool) {
        if let Some(att) = self.inner.borrow_mut().attachments.get_mut(&conn_id) {
            att.responder = responder;
        }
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn peek_editor(&self) -> (String, Vec<UiEditorAttachment>) {
        let guard = self.inner.borrow();
        (guard.editor_text.clone(), guard.editor_attachments.clone())
    }

    pub fn peek_editor_with_revision(&self) -> (String, Vec<UiEditorAttachment>, u64) {
        let guard = self.inner.borrow();
        (guard.editor_text.clone(), guard.editor_attachments.clone(), guard.editor_revision)
    }

    pub fn set_viewport(&self, conn_id: ConnId, viewport: UiViewport) {
        let mut guard = self.inner.borrow_mut();
        if let Some(att) = guard.attachments.get_mut(&conn_id) {
            let merged = match att.viewport.take() {
                Some(mut prev) => {
                    if viewport.width.is_some() {
                        prev.width = viewport.width;
                    }
                    if viewport.height.is_some() {
                        prev.height = viewport.height;
                    }
                    if viewport.supports_images.is_some() {
                        prev.supports_images = viewport.supports_images;
                    }
                    if viewport.supports_artifact_images.is_some() {
                        prev.supports_artifact_images = viewport.supports_artifact_images;
                    }
                    prev
                }
                None => viewport,
            };
            att.viewport = Some(merged);
            guard.viewport_seq = guard.viewport_seq.wrapping_add(1);
            let seq = guard.viewport_seq;
            guard.viewport_order.insert(conn_id, seq);
        }
    }

    /// Return the most recently updated viewport among currently attached UI clients.
    pub fn active_viewport(&self) -> Option<UiViewport> {
        let guard = self.inner.borrow();
        guard
            .attachments
            .values()
            .filter_map(|att| {
                let vp = att.viewport.as_ref()?;
                let order = guard.viewport_order.get(&att.conn_id).copied().unwrap_or(0);
                Some(((order, att.conn_id.0), vp))
            })
            .max_by_key(|(key, _)| *key)
            .map(|(_, vp)| vp.clone())
    }

    /// Clear session-scoped visual shell state when the underlying host switches
    /// in-place to a different session (`/new`, `/resume`), preserving client
    /// attachments, viewport tracking, and editor configuration.
    pub fn reset_for_session_switch(&self) {
        let mut guard = self.inner.borrow_mut();
        guard.widgets.clear();
        guard.statuses.clear();
        guard.working = None;
        guard.overlay = None;
        guard.flags.clear();
        guard.editor_hint = None;
        guard.pending_submitted_drafts.clear();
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
            guard.widgets.remove(&params.widget_id);
        } else {
            guard.widgets.insert(params.widget_id.clone(), params.clone());
        }
    }

    pub fn set_status(&self, params: &UiStatusParams) {
        let mut guard = self.inner.borrow_mut();
        if params.node.is_none() {
            guard.statuses.remove(&params.status_id);
        } else {
            guard.statuses.insert(params.status_id.clone(), params.clone());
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

    /// Merge one call's fields: an absent field keeps its value, as it does for live clients.
    pub fn set_editor_config(&self, params: &UiEditorConfigParams) {
        let mut guard = self.inner.borrow_mut();
        let config = guard.editor_config.get_or_insert_default();
        let UiEditorConfigParams { session_id, prompt, placeholder, busy_placeholder, border, suggestion } =
            params.clone();
        config.session_id = session_id.or(config.session_id.take());
        config.prompt = prompt.or(config.prompt.take());
        config.placeholder = placeholder.or(config.placeholder.take());
        config.busy_placeholder = busy_placeholder.or(config.busy_placeholder.take());
        config.border = border.or(config.border.take());
        config.suggestion = suggestion.or(config.suggestion.take());
    }

    pub fn set_editor_hint(&self, text: &str) {
        let mut guard = self.inner.borrow_mut();
        if text.is_empty() {
            guard.editor_hint = None;
        } else {
            guard.editor_hint = Some(text.to_string());
        }
    }

    /// Update the single retained overlay slot and assign a monotonic `opening_id` on open.
    pub fn set_overlay(&self, params: &UiOverlayParams) -> UiOverlayParams {
        let mut guard = self.inner.borrow_mut();
        if !params.open {
            let mut closed = params.clone();
            if let Some(cur) = guard.overlay.as_ref()
                && cur.title == params.title
                && params.opening_id.as_ref().is_none_or(|id| cur.opening_id.as_deref() == Some(id.as_str()))
            {
                if closed.opening_id.is_none() {
                    closed.opening_id = cur.opening_id.clone();
                }
                guard.overlay = None;
            }
            return closed;
        }
        guard.overlay_seq = guard.overlay_seq.wrapping_add(1);
        let mut stored = params.clone();
        if stored.opening_id.is_none() {
            stored.opening_id = Some(format!("ov-{}-{}", guard.overlay_incarnation, guard.overlay_seq));
        }
        guard.overlay = Some(stored.clone());
        stored
    }

    /// Close the retained overlay if present and all provided `title` / `opening_id`
    /// constraints match. Returns the close notification payload on match.
    pub fn close_overlay(
        &self,
        session_id: Option<&str>,
        title: Option<&str>,
        opening_id: Option<&str>,
    ) -> Option<UiOverlayParams> {
        let mut guard = self.inner.borrow_mut();
        let cur = guard.overlay.as_ref()?;
        if let Some(t) = title
            && cur.title != t
        {
            return None;
        }
        if let Some(id) = opening_id
            && cur.opening_id.as_deref() != Some(id)
        {
            return None;
        }
        let closed = guard.overlay.take()?;
        Some(UiOverlayParams {
            session_id: session_id.map(str::to_owned).or(closed.session_id),
            title: closed.title,
            node: None,
            open: false,
            context: None,
            opening_id: closed.opening_id,
        })
    }

    pub fn set_flag(&self, name: &str, value: bool) {
        self.inner.borrow_mut().flags.insert(name.to_string(), value);
    }

    /// Apply Lua `mare.ui.set_editor(text, {keep_draft, prepend, image_markers, ...})` onto the
    /// tracked draft state, returning the updated `UiEditorStateParams`.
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
            if text.is_empty() && image_markers.is_empty() && attachments.is_empty() {
                return (false, guard.editor_state(session_id));
            }
            if !text.is_empty() {
                guard.editor_text = format!("{text}\n\n{}", guard.editor_text);
            }
        } else {
            guard.editor_text = text.to_string();
        }
        guard.editor_cursor = guard.editor_text.chars().count();
        if prepend {
            if !image_markers.is_empty() {
                let mut merged = image_markers;
                merged.extend(std::mem::take(&mut guard.editor_image_markers));
                guard.editor_image_markers = merged;
            }
            if !attachments.is_empty() {
                let mut merged = attachments;
                merged.extend(std::mem::take(&mut guard.editor_attachments));
                guard.editor_attachments = merged;
            }
        } else {
            guard.editor_image_markers = image_markers;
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

    pub fn editor_is_empty(&self) -> bool {
        self.inner.borrow().editor_text.is_empty()
    }

    pub fn editor_revision(&self) -> u64 {
        self.inner.borrow().editor_revision
    }

    /// Snapshot and clear the shared draft if `editor_revision == expected_revision`, returning
    /// the saved draft fields alongside the cleared `UiEditorStateParams`.
    pub fn take_editor_draft_if_revision(
        &self,
        session_id: Option<&str>,
        expected_revision: u64,
    ) -> Option<(String, Vec<String>, Vec<UiEditorAttachment>, UiEditorStateParams)> {
        let mut guard = self.inner.borrow_mut();
        if guard.editor_revision != expected_revision {
            return None;
        }
        let text = std::mem::take(&mut guard.editor_text);
        let markers = std::mem::take(&mut guard.editor_image_markers);
        let attachments = std::mem::take(&mut guard.editor_attachments);
        guard.editor_cursor = 0;
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        let state = guard.editor_state(session_id);
        Some((text, markers, attachments, state))
    }

    /// Record a cleared shared draft under a unique [`DraftId`] scoped to `(session_id, session_epoch)`.
    pub fn record_pending_draft(
        &self,
        session_id: String,
        session_epoch: String,
        cleared_revision: u64,
        text: String,
        markers: Vec<String>,
        attachments: Vec<UiEditorAttachment>,
    ) -> DraftId {
        let mut guard = self.inner.borrow_mut();
        guard.next_submit_seq = guard.next_submit_seq.wrapping_add(1);
        let id = format!("draft-{}", guard.next_submit_seq);
        guard.pending_submitted_drafts.insert(
            id.clone(),
            PendingDraft {
                session_id,
                session_epoch,
                cleared_revision,
                text,
                markers,
                attachments,
                state: DraftState::Offered,
            },
        );
        DraftId(id)
    }

    /// Atomically transition an offered draft in `(session_id, session_epoch)` to `Claimed`.
    pub fn claim_draft(&self, session_id: &str, session_epoch: &str, id: &DraftId) -> bool {
        let mut guard = self.inner.borrow_mut();
        let Some(draft) = guard.pending_submitted_drafts.get_mut(&id.0) else {
            return false;
        };
        if draft.session_id != session_id || draft.session_epoch != session_epoch || draft.state != DraftState::Offered
        {
            return false;
        }
        draft.state = DraftState::Claimed;
        true
    }

    /// Expire an unclaimed offer when `input/submit` dispatch ends. Claimed drafts stay owned by
    /// their claiming handler until settled or invalidated by session switch.
    pub fn expire_unclaimed_draft(&self, id: &DraftId) -> bool {
        let mut guard = self.inner.borrow_mut();
        if guard.pending_submitted_drafts.get(&id.0).is_some_and(|draft| draft.state == DraftState::Offered) {
            guard.pending_submitted_drafts.remove(&id.0);
            true
        } else {
            false
        }
    }

    /// Atomically settle a claimed draft in `(session_id, session_epoch)` by restoring (prepended)
    /// or discarding it. Repeated settlement or mismatched session identity returns `Ok(None)`.
    pub fn settle_draft(
        &self,
        session_id: &str,
        session_epoch: &str,
        id: &DraftId,
        action: DraftAction,
    ) -> Result<Option<DraftSettlement>, EditorError> {
        let draft = {
            let mut guard = self.inner.borrow_mut();
            let Some(existing) = guard.pending_submitted_drafts.get(&id.0) else {
                return Ok(None);
            };
            if existing.session_id != session_id
                || existing.session_epoch != session_epoch
                || existing.state != DraftState::Claimed
            {
                return Ok(None);
            }
            if action == DraftAction::Restore && guard.external_editor_owner.is_some() {
                return Err(EditorError::Busy("editor buffer is locked while external editor is active".into()));
            }
            guard.pending_submitted_drafts.remove(&id.0).expect("checked present")
        };
        match action {
            DraftAction::Discard => Ok(Some(DraftSettlement::Discarded)),
            DraftAction::Restore => {
                let (_changed, state) = self.apply_set_editor(
                    Some(&draft.session_id),
                    &draft.text,
                    false,
                    true,
                    draft.markers,
                    draft.attachments,
                );
                Ok(Some(DraftSettlement::Restored(RestoredDraft {
                    session_id: draft.session_id,
                    text: draft.text,
                    state,
                })))
            }
        }
    }

    /// Restore a previously taken draft only if `editor_revision` has not changed since clearing,
    /// avoiding clobbering input written by a submit handler or another client.
    pub fn restore_editor_if_revision(
        &self,
        session_id: Option<&str>,
        expected_revision: u64,
        text: String,
        image_markers: Vec<String>,
        attachments: Vec<UiEditorAttachment>,
    ) -> Option<UiEditorStateParams> {
        let mut guard = self.inner.borrow_mut();
        if guard.editor_revision != expected_revision {
            return None;
        }
        guard.editor_cursor = text.chars().count();
        guard.editor_text = text;
        guard.editor_image_markers = image_markers;
        guard.editor_attachments = attachments;
        guard.editor_revision = guard.editor_revision.wrapping_add(1);
        Some(guard.editor_state(session_id))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_viewport_tracks_recency_and_restores_remaining_client_on_detach() {
        let shell = UiShellState::new();
        assert!(shell.active_viewport().is_none());

        shell.attach(
            UiAttachment {
                conn_id: ConnId(1),
                responder: true,
                takeover: BTreeSet::new(),
                viewport: Some(UiViewport { width: Some(120), height: Some(40), ..Default::default() }),
            },
            Some("s1"),
        );
        shell.attach(
            UiAttachment {
                conn_id: ConnId(2),
                responder: false,
                takeover: BTreeSet::new(),
                viewport: Some(UiViewport { width: Some(45), height: Some(20), ..Default::default() }),
            },
            Some("s1"),
        );
        let active = shell.active_viewport().expect("active viewport");
        assert_eq!((active.width, active.height), (Some(45), Some(20)));

        // Updating conn 1 makes it the most recent viewport.
        shell.set_viewport(ConnId(1), UiViewport { width: Some(100), height: Some(35), ..Default::default() });
        let active = shell.active_viewport().expect("active viewport after update");
        assert_eq!((active.width, active.height), (Some(100), Some(35)));

        // Detaching conn 1 falls back to conn 2's stored viewport.
        let _ = shell.detach(ConnId(1), Some("s1"));
        let active = shell.active_viewport().expect("fallback viewport");
        assert_eq!((active.width, active.height), (Some(45), Some(20)));

        // Detaching the final client yields None.
        let _ = shell.detach(ConnId(2), Some("s1"));
        assert!(shell.active_viewport().is_none());
    }

    #[test]
    fn reset_for_session_switch_clears_visual_state_and_preserves_attachments() {
        let shell = UiShellState::new();
        shell.attach(
            UiAttachment {
                conn_id: ConnId(1),
                responder: true,
                takeover: BTreeSet::new(),
                viewport: Some(UiViewport { width: Some(120), height: Some(40), ..Default::default() }),
            },
            Some("s1"),
        );
        shell.set_widget(&UiWidgetParams {
            session_id: Some("s1".into()),
            widget_id: "w1".into(),
            slot: "above-editor".into(),
            order: 1,
            node: Some(serde_json::json!({"type":"text","text":"w"})),
        });
        shell.set_status(&UiStatusParams {
            session_id: Some("s1".into()),
            status_id: "st1".into(),
            align: "right".into(),
            order: 1,
            keep: false,
            node: Some(serde_json::json!({"type":"text","text":"s"})),
        });
        shell.set_working(Some("running".into()), Some("detail".into()), false);
        shell.set_overlay(&UiOverlayParams {
            session_id: Some("s1".into()),
            title: "Help".into(),
            node: Some(serde_json::json!({"type":"text","text":"o"})),
            open: true,
            context: None,
            opening_id: None,
        });
        shell.set_flag("f1", true);
        shell.set_editor_hint("hint");

        shell.reset_for_session_switch();

        assert!(shell.is_attached(ConnId(1)));
        assert_eq!(shell.active_viewport().and_then(|v| v.width), Some(120));
        let (_, snap) = shell.attach(
            UiAttachment { conn_id: ConnId(2), responder: false, takeover: BTreeSet::new(), viewport: None },
            Some("s2"),
        );
        assert!(snap.widgets.is_empty());
        assert!(snap.statuses.is_empty());
        assert!(snap.working.is_none());
        assert!(snap.overlays.is_empty());
        assert!(snap.flags.is_empty());
        assert!(snap.editor_hint.is_none());
    }

    #[test]
    fn pending_draft_lifecycle_enforces_ownership_epoch_and_idempotent_settlement() {
        let shell = UiShellState::new();
        let id = shell.record_pending_draft(
            "s1".into(),
            "epoch-1".into(),
            4,
            "draft body".into(),
            vec!["[Image #1]".into()],
            vec![UiEditorAttachment {
                attachment_id: "att-1".into(),
                label: Some("[Image #1]".into()),
                mime_type: Some("image/png".into()),
                width: Some(1),
                height: Some(1),
            }],
        );

        // Wrong session/epoch cannot claim or settle, and settling before claiming is rejected.
        assert!(!shell.claim_draft("s2", "epoch-1", &id));
        assert!(!shell.claim_draft("s1", "epoch-2", &id));
        assert!(matches!(shell.settle_draft("s1", "epoch-1", &id, DraftAction::Discard), Ok(None)));

        // Offered -> Claimed succeeds once; second claim fails; expire_unclaimed_draft keeps claimed drafts.
        assert!(shell.claim_draft("s1", "epoch-1", &id));
        assert!(!shell.claim_draft("s1", "epoch-1", &id));
        assert!(!shell.expire_unclaimed_draft(&id));

        // Wrong session/epoch cannot settle a claimed draft.
        assert!(matches!(shell.settle_draft("s2", "epoch-1", &id, DraftAction::Restore), Ok(None)));
        assert!(matches!(shell.settle_draft("s1", "epoch-2", &id, DraftAction::Restore), Ok(None)));

        // Claimed -> Settled (Restore) restores editor text, markers, and attachments; repeat is a no-op.
        let settled = shell.settle_draft("s1", "epoch-1", &id, DraftAction::Restore).expect("restore succeeds");
        match settled {
            Some(DraftSettlement::Restored(restored)) => {
                assert_eq!(restored.session_id, "s1");
                assert_eq!(restored.text, "draft body");
                assert_eq!(restored.state.text, "draft body");
                assert_eq!(restored.state.image_markers, vec!["[Image #1]"]);
                assert_eq!(restored.state.attachments.len(), 1);
            }
            other => panic!("expected Restored settlement, got {other:?}"),
        }
        assert!(matches!(shell.settle_draft("s1", "epoch-1", &id, DraftAction::Discard), Ok(None)));

        // Unclaimed offered drafts expire immediately when dispatch finishes.
        let unclaimed = shell.record_pending_draft("s1".into(), "epoch-1".into(), 5, "stale".into(), vec![], vec![]);
        assert!(shell.expire_unclaimed_draft(&unclaimed));
        assert!(!shell.claim_draft("s1", "epoch-1", &unclaimed));
    }

    #[test]
    fn single_overlay_slot_replaces_prior_and_closes_only_when_opening_id_matches() {
        let shell = UiShellState::new();
        let help = shell.set_overlay(&UiOverlayParams {
            session_id: Some("s1".into()),
            title: "Help".into(),
            node: Some(serde_json::json!({"type":"text","text":"help"})),
            open: true,
            context: None,
            opening_id: None,
        });
        let help_id = help.opening_id.clone().expect("first overlay must assign opening_id");

        // Opening a second overlay replaces the first (single modal slot).
        let status = shell.set_overlay(&UiOverlayParams {
            session_id: Some("s1".into()),
            title: "Status".into(),
            node: Some(serde_json::json!({"type":"text","text":"status"})),
            open: true,
            context: None,
            opening_id: None,
        });
        let status_id = status.opening_id.clone().expect("second overlay must assign opening_id");
        assert_ne!(help_id, status_id);

        let (_, snap) = shell.attach(
            UiAttachment { conn_id: ConnId(1), responder: false, takeover: BTreeSet::new(), viewport: None },
            Some("s1"),
        );
        assert_eq!(snap.overlays.len(), 1);
        assert_eq!(snap.overlays[0].title, "Status");
        assert_eq!(snap.overlays[0].opening_id.as_deref(), Some(status_id.as_str()));

        // Delayed close for prior Help opening_id or wrong title must not close Status.
        assert!(shell.close_overlay(Some("s1"), Some("Help"), None).is_none());
        assert!(shell.close_overlay(Some("s1"), Some("Status"), Some(&help_id)).is_none());
        assert_eq!(shell.snapshot_if_attached(ConnId(1), Some("s1")).unwrap().overlays.len(), 1);

        // Matching opening_id closes the active slot and returns open=false broadcast params.
        let closed = shell.close_overlay(Some("s1"), Some("Status"), Some(&status_id)).expect("matching close");
        assert!(!closed.open);
        assert_eq!(closed.title, "Status");
        assert_eq!(closed.opening_id.as_deref(), Some(status_id.as_str()));
        assert!(shell.snapshot_if_attached(ConnId(1), Some("s1")).unwrap().overlays.is_empty());

        // Separate UiShellState incarnations (e.g. closing and reopening a saved session)
        // must not collide on initial overlay opening_id values.
        let reopened_shell = UiShellState::new();
        let reopened_help = reopened_shell.set_overlay(&UiOverlayParams {
            session_id: Some("s1".into()),
            title: "Help".into(),
            node: Some(serde_json::json!({"type":"text","text":"help"})),
            open: true,
            context: None,
            opening_id: None,
        });
        let reopened_help_id = reopened_help.opening_id.expect("reopened overlay must assign opening_id");
        assert!(reopened_help_id.starts_with("ov-") && reopened_help_id.ends_with("-1"), "{reopened_help_id}");
        assert_ne!(help_id, reopened_help_id);
    }
}
