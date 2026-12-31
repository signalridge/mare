//! Paste and image attachments.

use crate::app::*;

pub(in crate::app) enum ClipboardPaste {
    Image(mare_binding::image::Encoded),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum PasteTarget {
    MainEditor { draft_generation: u64 },
    TranscriptComposer { view_token: u64, draft_generation: u64 },
    ModalInput { modal_generation: u64 },
    ModalSelect { modal_generation: u64 },
    ModalHelp { modal_generation: u64 },
    Ignored,
}

/// A finished clipboard read waiting for earlier pastes to be delivered first.
pub(in crate::app) struct PendingClipboardPaste {
    pub(in crate::app) target: PasteTarget,
    pub(in crate::app) report_error: bool,
    pub(in crate::app) result: std::result::Result<Option<ClipboardPaste>, String>,
}

/// One paste waiting for earlier pastes into the same still-valid target.
pub(in crate::app) enum PendingPaste {
    Clipboard(PendingClipboardPaste),
    TerminalText(String),
}

/// A pending paste held while the external editor owns the draft; target and payload travel
/// together so terminal text follows the same handoff/order rules as clipboard results.
pub(in crate::app) struct DeferredPaste {
    pub(in crate::app) target: PasteTarget,
    pub(in crate::app) pending: PendingPaste,
}

pub(in crate::app) type ClipboardReader =
    std::sync::Arc<dyn Fn(bool) -> std::result::Result<Option<ClipboardPaste>, String> + Send + Sync>;

pub(in crate::app) fn read_clipboard(read_text: bool) -> std::result::Result<Option<ClipboardPaste>, String> {
    choose_clipboard_paste(
        || mare_binding::image::from_clipboard(2000),
        || if read_text { mare_binding::clipboard::read_text() } else { Ok(None) },
    )
    .map_err(|e| e.to_string())
}

/// Start/delivery order for one editor or modal target. Targets carry their own generation, so
/// an invalidated target's queue can never block a newer one.
#[derive(Default)]
pub(in crate::app) struct PasteQueue {
    next_start: u64,
    next_deliver: u64,
    pending: std::collections::BTreeMap<u64, PendingPaste>,
}

fn choose_clipboard_paste(
    image: impl FnOnce() -> anyhow::Result<Option<mare_binding::image::Encoded>>,
    text: impl FnOnce() -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Option<ClipboardPaste>> {
    match image()? {
        Some(image) => Ok(Some(ClipboardPaste::Image(image))),
        None => Ok(text()?.map(ClipboardPaste::Text)),
    }
}

impl App {
    pub(in crate::app) fn capture_paste_target(&self) -> PasteTarget {
        if self.modal_visible_in_current_view() {
            return match &self.modal {
                Some(Modal::Input { .. }) => PasteTarget::ModalInput { modal_generation: self.modal_generation },
                Some(Modal::Select { kind, allow_search, .. }) if kind != "confirm" && *allow_search => {
                    PasteTarget::ModalSelect { modal_generation: self.modal_generation }
                }
                Some(Modal::Help { .. }) => PasteTarget::ModalHelp { modal_generation: self.modal_generation },
                _ => PasteTarget::Ignored,
            };
        }
        if self.transcript.is_open() {
            if self.transcript.is_typing_search() {
                return PasteTarget::Ignored;
            }
            return match self.transcript.active_composer_target() {
                Some((view_token, draft_generation)) => {
                    PasteTarget::TranscriptComposer { view_token, draft_generation }
                }
                None => PasteTarget::Ignored,
            };
        }
        PasteTarget::MainEditor { draft_generation: self.draft_generation.load(std::sync::atomic::Ordering::Relaxed) }
    }

    fn paste_target_matches(&self, target: PasteTarget) -> bool {
        match target {
            // A modal opening is a transient focus change: the main editor draft is still the
            // originating draft unless it was actually reset/replaced.
            PasteTarget::MainEditor { draft_generation } => {
                !self.transcript.is_open()
                    && self.draft_generation.load(std::sync::atomic::Ordering::Relaxed) == draft_generation
            }
            PasteTarget::TranscriptComposer { view_token, draft_generation } => {
                self.transcript.is_open()
                    && !self.modal_visible_in_current_view()
                    && self.transcript.active_composer_target() == Some((view_token, draft_generation))
            }
            PasteTarget::ModalInput { modal_generation } => {
                self.modal_visible_in_current_view()
                    && self.modal_generation == modal_generation
                    && matches!(self.modal, Some(Modal::Input { .. }))
            }
            PasteTarget::ModalSelect { modal_generation } => {
                self.modal_visible_in_current_view()
                    && self.modal_generation == modal_generation
                    && matches!(
                        &self.modal,
                        Some(Modal::Select { kind, allow_search, .. }) if kind != "confirm" && *allow_search
                    )
            }
            PasteTarget::ModalHelp { modal_generation } => {
                self.modal_visible_in_current_view()
                    && self.modal_generation == modal_generation
                    && matches!(self.modal, Some(Modal::Help { .. }))
            }
            PasteTarget::Ignored => false,
        }
    }

    /// Reserve the next start order for `target`; results for the same target are delivered in
    /// this order. Each target has its own sequence, so an invalid old target never blocks one.
    pub(in crate::app) fn begin_paste(&mut self, target: PasteTarget) -> u64 {
        if target == PasteTarget::Ignored {
            return 0;
        }
        let queue = self.paste_queues.entry(target).or_default();
        let sequence = queue.next_start;
        queue.next_start += 1;
        sequence
    }

    /// Drop queued pastes whose originating draft/modal no longer exists.
    pub(in crate::app) fn prune_paste_queues(&mut self) {
        let stale: Vec<PasteTarget> =
            self.paste_queues.keys().copied().filter(|target| !self.paste_target_matches(*target)).collect();
        for target in stale {
            self.paste_queues.remove(&target);
        }
    }

    pub(in crate::app) fn paste_clipboard(&mut self) -> bool {
        let target = self.capture_paste_target();
        let sequence = self.begin_paste(target);
        let reader = self.clipboard_reader.clone();
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = reader(true);
            let _ = app_tx.send(AppMsg::ClipboardPasteReady { sequence, target, report_error: true, result });
        });
        true
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::app) fn set_clipboard_reader(
        &mut self,
        reader: impl Fn(bool) -> std::result::Result<Option<ClipboardPaste>, String> + Send + Sync + 'static,
    ) {
        self.clipboard_reader = std::sync::Arc::new(reader);
    }

    /// Whether a paste into the current main-editor draft is still in flight or waiting to be
    /// delivered. Submitting then would send an incomplete draft and discard the rest.
    pub(in crate::app) fn pending_main_editor_pastes(&self) -> bool {
        let target = PasteTarget::MainEditor {
            draft_generation: self.draft_generation.load(std::sync::atomic::Ordering::Relaxed),
        };
        self.paste_queues.get(&target).is_some_and(|queue| queue.next_deliver < queue.next_start)
    }

    /// Buffer a completed clipboard read until every earlier paste into the same still-valid
    /// target has been delivered, then deliver the ready prefix.
    pub(in crate::app) fn handle_clipboard_paste_ready(
        &mut self,
        sequence: u64,
        target: PasteTarget,
        report_error: bool,
        result: std::result::Result<Option<ClipboardPaste>, String>,
    ) {
        if target == PasteTarget::Ignored || !self.paste_target_matches(target) {
            self.paste_queues.remove(&target);
            return;
        }
        {
            let Some(queue) = self.paste_queues.get_mut(&target) else { return };
            if sequence < queue.next_deliver {
                return;
            }
            queue
                .pending
                .insert(sequence, PendingPaste::Clipboard(PendingClipboardPaste { target, report_error, result }));
        }
        self.deliver_ready_pastes(target);
    }

    fn deliver_ready_pastes(&mut self, target: PasteTarget) {
        while self.paste_target_matches(target) {
            let Some(pending) = self.paste_queues.get_mut(&target).and_then(|queue| {
                let pending = queue.pending.remove(&queue.next_deliver)?;
                queue.next_deliver += 1;
                Some(pending)
            }) else {
                break;
            };
            match pending {
                PendingPaste::Clipboard(p) => self.deliver_pending_paste(target, PendingPaste::Clipboard(p)),
                PendingPaste::TerminalText(text) => {
                    self.deliver_pending_paste(target, PendingPaste::TerminalText(text));
                }
            }
        }
        if !self.paste_target_matches(target) {
            self.paste_queues.remove(&target);
        }
    }

    /// Deliver one ordered paste unless the external editor owns the draft; then hold both
    /// clipboard results and receipt-ready terminal text in the same deferred queue.
    pub(in crate::app) fn deliver_pending_paste(&mut self, target: PasteTarget, pending: PendingPaste) {
        if let Some(session) = self.external_editor.as_mut() {
            session.pending_pastes.push(DeferredPaste { target, pending });
            return;
        }
        match pending {
            PendingPaste::Clipboard(p) => {
                self.deliver_clipboard_paste_result(p.target, p.report_error, p.result);
            }
            PendingPaste::TerminalText(text) => self.paste_text_into_target(target, &text),
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn handle_clipboard_paste_result(
        &mut self,
        target: PasteTarget,
        report_error: bool,
        result: std::result::Result<Option<ClipboardPaste>, String>,
    ) {
        self.deliver_pending_paste(
            target,
            PendingPaste::Clipboard(PendingClipboardPaste { target, report_error, result }),
        );
    }

    fn deliver_clipboard_paste_result(
        &mut self,
        target: PasteTarget,
        report_error: bool,
        result: std::result::Result<Option<ClipboardPaste>, String>,
    ) {
        match result {
            Ok(Some(ClipboardPaste::Image(img))) => {
                if matches!(target, PasteTarget::MainEditor { .. }) && self.paste_target_matches(target) {
                    if self.modal.is_none() {
                        self.record_editor_activity(app_now());
                    }
                    self.attach(img, None);
                }
            }
            Ok(Some(ClipboardPaste::Text(text))) => {
                if !text.is_empty() && self.paste_target_matches(target) {
                    // A background completion is not a terminal input event: it must not restart
                    // the paste guard and swallow a later Enter meant for another control.
                    if matches!(target, PasteTarget::MainEditor { .. }) && self.modal.is_none() {
                        self.record_editor_activity(app_now());
                    }
                    self.paste_text_into_target(target, &text);
                }
            }
            Ok(None) => {}
            Err(e) => {
                if report_error {
                    self.push_notice((format!("clipboard: {e}"), "warning".into(), app_now()));
                }
            }
        }
    }
    /// Images live in the input as an atomic `[Image #N]` marker; deleting the marker drops the
    /// attachment. The marker stays in the text so the model can refer to it.
    fn fresh_image_marker(&mut self, reserved: &str) -> String {
        loop {
            self.image_counter += 1;
            let marker = format!("[Image #{}]", self.image_counter);
            if !reserved.contains(&marker)
                && !self.ed().text().contains(&marker)
                && !self.attachments.iter().any(|(_, existing, _)| existing == &marker)
            {
                return marker;
            }
        }
    }

    /// `path` is the dropped file's path (clipboard bitmaps have none): it stays on the block so
    /// a text-only model is told which file the image is.
    pub(super) fn attach(&mut self, img: mare_binding::image::Encoded, path: Option<&str>) {
        let token = self.fresh_image_marker("");
        let mut block = serde_json::json!({ "type": "image", "data": img.data, "mime": img.mime });
        if let Some(path) = path {
            block["path"] = path.into();
        }
        let id = self.ed().insert_token(&token, &token);
        self.attachments.push((id, token, block));
        self.sync_editor_state();
    }

    /// Attachments whose tracked editor element survived submission (deleted elements are dropped).
    /// Retains attachments still reachable via the editor's undo history or kill ring so post-submit
    /// undo and repeated/cross-submit yank keep their full image data.
    pub(super) fn take_images(
        &mut self,
        elements: &[mare_tui::editor::TextElementSnapshot],
    ) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let out = crate::app::editor_bridge::extract_images_and_markers(elements, &self.attachments);
        let live = self.ed().referenced_element_ids();
        self.attachments.retain(|(id, _, _)| live.contains(id));
        out
    }

    /// Reclaim image ownership on a rejected submission, returning the restored text and the
    /// exact byte range of each restored marker so registration never binds to lookalike prose.
    pub(in crate::app) fn restore_images(
        &mut self,
        text: &str,
        images: Vec<serde_json::Value>,
        markers: Vec<serde_json::Value>,
    ) -> (String, Vec<(std::ops::Range<usize>, String, serde_json::Value)>) {
        let (editor_text, active_elements) = self.ed().text_with_elements();
        let mut restored = String::new();
        let mut ranges = Vec::new();
        let mut rest = text;
        let mut consumed = 0;
        for (index, image) in images.into_iter().enumerate() {
            // Attachment identity comes from submission, never from a lookalike in prose.
            let found = markers.get(index).and_then(|identity| {
                let marker = identity.get("text")?.as_str()?;
                let offset = usize::try_from(identity.get("offset")?.as_u64()?).ok()?;
                if offset < consumed || text.get(offset..offset + marker.len())? != marker {
                    return None;
                }
                Some((offset - consumed, offset - consumed + marker.len(), marker.to_owned()))
            });
            let marker = if let Some((start, end, marker)) = found {
                restored.push_str(&rest[..start]);
                rest = &rest[end..];
                consumed += end;
                marker
            } else {
                restored.push_str(rest);
                consumed = text.len();
                rest = "";
                if !restored.is_empty() {
                    restored.push(' ');
                }
                self.fresh_image_marker(text)
            };
            // Only collide against markers active in the current editor buffer, not attachments
            // retained in undo/kill history for post-submit undo or yank.
            let has_active_marker = self
                .attachments
                .iter()
                .any(|(id, token, _)| token == &marker && active_elements.iter().any(|elem| elem.id == *id));
            let marker =
                if has_active_marker || editor_text.contains(&marker) { self.fresh_image_marker(text) } else { marker };
            let start = restored.len();
            restored.push_str(&marker);
            let end = restored.len();
            ranges.push((start..end, marker, image));
        }
        restored.push_str(rest);
        (restored, ranges)
    }

    pub(in crate::app) fn handle_paste(&mut self, text: &str) {
        self.handle_paste_at(text, app_now());
    }

    pub(in crate::app) fn handle_paste_at(&mut self, text: &str, at: Instant) {
        self.paste_guard.pasted(at);
        if !self.modal_visible_in_current_view() && !self.transcript.is_open() {
            self.leave_block_focus();
            self.record_editor_activity(at);
        }
        // Genuine empty bracketed paste (`\x1b[200~\x1b[201~`): many terminals deliver this on
        // Cmd+V of a copied image — fall back to reading the system clipboard for an image before
        // text sanitization (an ANSI-only paste is not a genuine empty paste).
        if !self.modal_visible_in_current_view() && !self.transcript.is_open() && text.is_empty() {
            let target = self.capture_paste_target();
            let sequence = self.begin_paste(target);
            let reader = self.clipboard_reader.clone();
            let app_tx = self.app_tx.clone();
            tokio::task::spawn_blocking(move || {
                let result = reader(false);
                let _ = app_tx.send(AppMsg::ClipboardPasteReady { sequence, target, report_error: false, result });
            });
            return;
        }
        let target = self.capture_paste_target();
        if target == PasteTarget::Ignored {
            if self.is_approval_modal() && !text.is_empty() {
                self.approval_unhandled_input = true;
                let msg = self
                    .ui
                    .i18n
                    .bind(mare_shared::i18n::CORE_NS)
                    .tr("Approval active — press y/n or ↑/↓ then Enter to decide")
                    .into_owned();
                self.push_notice_for_id(&msg, "info", Duration::from_secs(3), "approval-focus");
            }
            return;
        }
        let sequence = self.begin_paste(target);
        let ready = self.paste_queues.get(&target).is_some_and(|queue| queue.next_deliver == sequence);
        if ready {
            if let Some(queue) = self.paste_queues.get_mut(&target) {
                queue.next_deliver += 1;
            }
            self.paste_text_into_target(target, text);
        } else if let Some(queue) = self.paste_queues.get_mut(&target) {
            queue.pending.insert(sequence, PendingPaste::TerminalText(text.to_string()));
        }
    }

    /// Route already-originated paste text to the captured target. A main-editor target stays
    /// the main editor even when a modal opened after the paste started; modal targets only
    /// receive text while that modal instance is still active.
    fn paste_text_into_target(&mut self, target: PasteTarget, text: &str) {
        if !self.paste_target_matches(target) {
            return;
        }
        // Shared paste text normalization across every input control (main editor, modal input,
        // select search filter, and help filter).
        let clean = mare_shared::ansi::sanitize(text, false);
        match target {
            PasteTarget::MainEditor { .. } => self.paste_into_main_editor(&clean),
            PasteTarget::TranscriptComposer { .. } => self.paste_into_transcript_composer(&clean),
            PasteTarget::ModalInput { .. } => {
                if let Some(Modal::Input { editor, .. }) = self.modal.as_mut() {
                    editor.paste_inline(clean.trim_end_matches('\n'));
                }
            }
            PasteTarget::ModalSelect { .. } => {
                let single_line = crate::app::view::modal::normalize_search_text(&clean);
                if let Some(Modal::Select { filter, selected, tab, searching, .. }) = self.modal.as_mut() {
                    let (prev_selected, prev_tab) = (*selected, *tab);
                    if !single_line.is_empty() {
                        filter.paste_inline(single_line);
                        *searching = true;
                        *selected = 0;
                    }
                    self.finish_select_key(prev_selected, prev_tab, false);
                    self.notify_highlight();
                }
            }
            PasteTarget::ModalHelp { .. } => {
                let single_line = crate::app::view::modal::normalize_search_text(&clean);
                if let Some(Modal::Help { filter, .. }) = self.modal.as_mut()
                    && !single_line.is_empty()
                {
                    filter.paste_inline(single_line);
                    self.reset_help_selection();
                }
            }
            PasteTarget::Ignored => {}
        }
    }

    /// Paste already-sanitized text into the main editor, independent of any modal that may be
    /// active (an async clipboard result can outlive the modal that opened after it started).
    fn paste_into_main_editor(&mut self, clean: &str) {
        self.blur_tasks_dock();
        if clean.is_empty() {
            return;
        }
        // terminals paste dropped files as (quoted / backslash-escaped / file://) paths,
        // several at once separated by spaces: when every one is an image file, each
        // becomes an `[Image #N]` attachment; anything else is pasted text
        let paths = mare_tui::paste::dropped_paths(clean);
        let images = !paths.is_empty()
            && paths.iter().all(|p| {
                let p = std::path::Path::new(p);
                mare_binding::image::is_image_path(p) && p.is_file()
            });
        if images {
            let mut loaded = vec![];
            for p in &paths {
                match mare_binding::image::load_path(std::path::Path::new(p), 2000) {
                    Ok(img) => loaded.push((img, p)),
                    Err(e) => {
                        self.push_notice((format!("image: {e}"), "warning".into(), Instant::now()));
                        self.finish_editor_text_paste(clean);
                        return;
                    }
                }
            }
            for (i, (img, p)) in loaded.into_iter().enumerate() {
                if i > 0 {
                    self.ed().insert_str(" ");
                }
                self.attach(img, Some(p.as_str()));
            }
            return;
        }
        self.finish_editor_text_paste(clean);
    }

    /// Shared post-edit handling for every main-editor text paste path (regular bracketed paste,
    /// clipboard text paste, and undecodable-image fallback): inline pastes reset history and
    /// refresh completion; folded pastes invalidate any open completion popup.
    fn finish_editor_text_paste(&mut self, clean: &str) {
        let inline = self.ed().handle_paste(clean);
        self.sync_editor_state();
        if inline {
            self.history.reset();
            self.request_completion(false);
        } else {
            self.completion.invalidate();
        }
    }
}

#[cfg(test)]
#[path = "paste_tests.rs"]
mod clipboard_tests;
