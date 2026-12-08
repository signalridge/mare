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
                    self.attach(img);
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

    pub(super) fn attach(&mut self, img: mare_binding::image::Encoded) {
        let token = self.fresh_image_marker("");
        let block = serde_json::json!({ "type": "image", "data": img.data, "mime": img.mime });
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
                self.push_notice_for_id(
                    "Approval active — press y/n or ↑/↓ then Enter to decide",
                    "info",
                    Duration::from_secs(3),
                    "approval-focus",
                );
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
                    Ok(img) => loaded.push(img),
                    Err(e) => {
                        self.push_notice((format!("image: {e}"), "warning".into(), Instant::now()));
                        self.finish_editor_text_paste(clean);
                        return;
                    }
                }
            }
            for (i, img) in loaded.into_iter().enumerate() {
                if i > 0 {
                    self.ed().insert_str(" ");
                }
                self.attach(img);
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
mod clipboard_tests {
    use super::*;

    #[test]
    fn missing_image_falls_back_to_text_and_errors_remain_errors() {
        let result = choose_clipboard_paste(|| Ok(None), || Ok(Some("pasted text".into()))).unwrap();
        assert!(matches!(result, Some(ClipboardPaste::Text(ref text)) if text == "pasted text"));
        assert!(choose_clipboard_paste(|| Err(anyhow::anyhow!("clipboard failure")), || Ok(None)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn repro_227_clipboard_paste_blocks_tui_event_loop_synchronously() {
        use std::net::TcpListener;
        use std::time::Duration;

        // Bind a local X11 display TCP port (6000 + N) that accepts a client and stalls 300ms
        // before closing, simulating a slow X11 clipboard owner without needing an external display.
        let (listener, display_num) = (100u16..200)
            .find_map(|n| TcpListener::bind(("127.0.0.1", 6000 + n)).ok().map(|l| (l, n)))
            .expect("bind local X11 display port");
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept() {
                    std::thread::sleep(Duration::from_millis(300));
                    drop(stream);
                }
            }
        });

        let prev_display = std::env::var_os("DISPLAY");
        let prev_wayland = std::env::var_os("WAYLAND_DISPLAY");
        unsafe {
            std::env::set_var("DISPLAY", format!("127.0.0.1:{display_num}"));
            std::env::remove_var("WAYLAND_DISPLAY");
        }
        struct RestoreEnv(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("DISPLAY", v),
                        None => std::env::remove_var("DISPLAY"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("WAYLAND_DISPLAY", v),
                        None => std::env::remove_var("WAYLAND_DISPLAY"),
                    }
                }
            }
        }
        let _restore = RestoreEnv(prev_display, prev_wayland);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);

                let t0 = std::time::Instant::now();
                app.handle_paste_at("", Instant::now());
                let empty_paste_elapsed = t0.elapsed();

                let t1 = std::time::Instant::now();
                let _ = app.paste_clipboard();
                let paste_action_elapsed = t1.elapsed();

                host.shutdown().await;
                assert!(
                    empty_paste_elapsed < Duration::from_millis(100)
                        && paste_action_elapsed < Duration::from_millis(100),
                    "clipboard paste must not block the TUI event loop synchronously \
                     (empty_paste={empty_paste_elapsed:?}, paste_clipboard={paste_action_elapsed:?})"
                );
            })
            .await;
        let _ = server.join();
    }

    #[tokio::test]
    async fn async_clipboard_paste_result_delivers_image_text_error_and_drops_stale_target() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
                app.startup.starting = false;
                // Isolate the first-launch hint: on Windows the next warning can merge into that
                // card, so a card-count assertion is not a cross-platform behavior contract.
                app.notices = Notices::new(None);
                let target = app.capture_paste_target();

                // Text delivery inserts into the main editor.
                app.handle_clipboard_paste_result(target, true, Ok(Some(ClipboardPaste::Text("hello".into()))));
                assert_eq!(app.ed().text(), "hello");

                // Image delivery attaches an [Image #1] marker and stores the payload.
                app.handle_clipboard_paste_result(
                    target,
                    false,
                    Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                        mime: "image/png",
                        data: "AAAA".into(),
                        width: 1,
                        height: 1,
                    }))),
                );
                assert!(app.ed().text().contains("[Image #1]"), "editor={:?}", app.ed().text());
                assert_eq!(app.attachments.len(), 1);

                // Submitting the draft advances `draft_generation`, so late paste replies (text or image)
                // started against the old draft are dropped instead of landing in the new empty draft.
                let (submitted_text, _) = app.ed().text_with_elements();
                app.ed().clear();
                app.submit(submitted_text);
                app.handle_clipboard_paste_result(
                    target,
                    true,
                    Ok(Some(ClipboardPaste::Text("stale-after-submit".into()))),
                );
                app.handle_clipboard_paste_result(
                    target,
                    false,
                    Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                        mime: "image/png",
                        data: "BBBB".into(),
                        width: 1,
                        height: 1,
                    }))),
                );
                assert_eq!(app.ed().text(), "", "stale paste after draft submit must not land in new draft");

                // Replacing a modal with another modal of the same kind advances `modal_generation`,
                // so an in-flight paste captured for modal A is dropped and cannot land in modal B.
                let (reply_a, _rx_a) = oneshot::channel();
                app.set_modal(Some(Modal::Input {
                    title: "Input A".into(),
                    editor: Editor::new(),
                    secret: false,
                    placeholder: String::new(),
                    reply: Some(reply_a),
                    modal_id: 1,
                    approval_subagent_id: None,
                }));
                let modal_a_target = app.capture_paste_target();
                app.pop_modal_or_promote_delayed();
                let (reply_b, _rx_b) = oneshot::channel();
                app.set_modal(Some(Modal::Input {
                    title: "Input B".into(),
                    editor: Editor::new(),
                    secret: false,
                    placeholder: String::new(),
                    reply: Some(reply_b),
                    modal_id: 2,
                    approval_subagent_id: None,
                }));
                app.handle_clipboard_paste_result(
                    modal_a_target,
                    true,
                    Ok(Some(ClipboardPaste::Text("from-modal-a".into()))),
                );
                let modal_b_text = match &app.modal {
                    Some(Modal::Input { editor, .. }) => editor.text(),
                    _ => panic!("expected Modal::Input B"),
                };
                assert_eq!(modal_b_text, "", "paste targeted at closed Modal::Input A must not land in Modal::Input B");

                // Paste targeted at active modal B succeeds.
                let modal_b_target = app.capture_paste_target();
                app.handle_clipboard_paste_result(
                    modal_b_target,
                    true,
                    Ok(Some(ClipboardPaste::Text("for-modal-b".into()))),
                );
                let modal_b_text = match &app.modal {
                    Some(Modal::Input { editor, .. }) => editor.text(),
                    _ => panic!("expected Modal::Input B"),
                };
                assert_eq!(modal_b_text, "for-modal-b");

                // Error notice is pushed only when report_error is true.
                let notices_before = app.notices.iter().count();
                app.handle_clipboard_paste_result(modal_b_target, false, Err("silent failure".into()));
                assert_eq!(app.notices.iter().count(), notices_before, "silent fallback must not add a notice");
                assert!(
                    !app.notices.iter().any(|n| n.0.contains("silent failure")),
                    "silent fallback must not surface its error text"
                );
                app.handle_clipboard_paste_result(modal_b_target, true, Err("visible failure".into()));
                assert_eq!(app.notices.iter().count(), notices_before + 1);
                let visible = app.notices.iter().last().expect("visible failure notice");
                assert!(visible.0.contains("clipboard: visible failure"), "notice text: {:?}", visible.0);
                assert_eq!(visible.1, "warning", "clipboard errors are warnings");

                host.shutdown().await;
            })
            .await;
    }

    fn assert_late_main_editor_paste_is_dropped(app: &mut App, target: PasteTarget, expected: &str) {
        app.handle_clipboard_paste_result(
            target,
            false,
            Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                mime: "image/png",
                data: "AAAA".into(),
                width: 1,
                height: 1,
            }))),
        );
        app.handle_clipboard_paste_result(target, true, Ok(Some(ClipboardPaste::Text("late clipboard text".into()))));
        assert_eq!(app.ed().text(), expected, "late text paste changed the navigated draft");
        assert!(app.attachments.is_empty(), "late image paste attached to the navigated draft");
    }

    async fn paste_test_app() -> (tempfile::TempDir, std::sync::Arc<mare_host::Host>, App) {
        let (tmp, host, app, _app_rx) = paste_test_app_channel().await;
        (tmp, host, app)
    }

    async fn paste_test_app_channel()
    -> (tempfile::TempDir, std::sync::Arc<mare_host::Host>, App, tokio::sync::mpsc::UnboundedReceiver<AppMsg>) {
        let tmp = tempfile::tempdir().unwrap();
        let opts = mare_host::HostOptions {
            cwd: tmp.path().to_path_buf(),
            mode: mare_shared::ui::Mode::Tui,
            config: serde_json::json!({}),
            load_init: false,
            project_trusted: false,
            args: serde_json::json!({ "no_session": true }),
            no_user_plugins: true,
        };
        let ui = UiShared::new();
        let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
        let (app_tx, app_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
        app.startup.starting = false;
        (tmp, host, app, app_rx)
    }

    fn install_submit_probe(host: &mare_host::Host) {
        let ctx = mare_kernel::test_ctx(&host.kernel).unwrap();
        host.lua().globals().set("C", ctx).unwrap();
        host.kernel.expose_test_boot();
        host.lua()
            .load(
                r#"
                SUBMITTED = {}
                local function record(kind, ev)
                    SUBMITTED[#SUBMITTED + 1] = {
                        kind = kind,
                        text = ev.text or "",
                        images = ev.images or {},
                        markers = ev.image_markers or {},
                    }
                    ev.handled = true
                end
                C.cordis:on("input/submit", function(ev) record("submit", ev) end)
                C.cordis:on("input/steer", function(ev) record("steer", ev) end)
                C.cordis:on("input/follow-up", function(ev) record("follow-up", ev) end)
                "#,
            )
            .set_name("=submit-probe")
            .exec()
            .unwrap();
    }

    async fn wait_for_submissions(host: &mare_host::Host, expected: i64) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let count: i64 = host.lua().load("return #SUBMITTED").eval().unwrap();
            if count >= expected {
                return count;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {expected} submitted events; got {count}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn assert_no_submissions(host: &mare_host::Host) {
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let count: i64 = host.lua().load("return #SUBMITTED").eval().unwrap();
        assert_eq!(count, 0, "expected no submitted events, got {count}");
    }

    fn submitted_text(host: &mare_host::Host, index: i64) -> String {
        host.lua().load(format!("return SUBMITTED[{index}].text")).eval().unwrap()
    }

    fn submitted_kind(host: &mare_host::Host, index: i64) -> String {
        host.lua().load(format!("return SUBMITTED[{index}].kind")).eval().unwrap()
    }

    fn submitted_image(host: &mare_host::Host, index: i64, field: &str) -> String {
        host.lua().load(format!("return SUBMITTED[{index}].images[1].{field}")).eval().unwrap()
    }

    fn submitted_image_count(host: &mare_host::Host, index: i64) -> i64 {
        host.lua().load(format!("return #SUBMITTED[{index}].images")).eval().unwrap()
    }

    fn submitted_marker_count(host: &mare_host::Host, index: i64) -> i64 {
        host.lua().load(format!("return #SUBMITTED[{index}].markers")).eval().unwrap()
    }

    fn set_blocked_image_reader(app: &mut App) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        app.set_clipboard_reader({
            let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
            let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
            move |_read_text| {
                started_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().ok();
                Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                    mime: "image/png",
                    data: "AAAA".into(),
                    width: 1,
                    height: 1,
                })))
            }
        });
        (release_tx, started_rx)
    }

    fn set_blocked_text_reader(
        app: &mut App,
        text: &'static str,
    ) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        app.set_clipboard_reader({
            let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
            let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
            move |_read_text| {
                started_tx.lock().unwrap().send(()).unwrap();
                release_rx.lock().unwrap().recv().ok();
                Ok(Some(ClipboardPaste::Text(text.into())))
            }
        });
        (release_tx, started_rx)
    }

    #[tokio::test]
    async fn async_main_editor_paste_survives_transient_modal_open() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app) = paste_test_app().await;
                let target = app.capture_paste_target();
                let image_sequence = app.begin_paste(target);

                // A modal opens while the main-editor image is still encoding.
                let (reply, _rx) = oneshot::channel();
                app.set_modal(Some(Modal::Input {
                    title: "Approval".into(),
                    editor: Editor::new(),
                    secret: false,
                    placeholder: String::new(),
                    reply: Some(reply),
                    modal_id: 1,
                    approval_subagent_id: None,
                }));

                app.handle_clipboard_paste_ready(
                    image_sequence,
                    target,
                    true,
                    Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                        mime: "image/png",
                        data: "AAAA".into(),
                        width: 1,
                        height: 1,
                    }))),
                );
                assert!(
                    app.ed().text().contains("[Image #1]"),
                    "image paste must reach the still-valid main editor: {:?}",
                    app.ed().text()
                );
                assert_eq!(app.attachments.len(), 1);

                let text_sequence = app.begin_paste(target);
                app.handle_clipboard_paste_ready(
                    text_sequence,
                    target,
                    true,
                    Ok(Some(ClipboardPaste::Text("main-text".into()))),
                );
                assert!(app.ed().text().contains("main-text"), "text paste must reach the main editor");
                let modal_text = match &app.modal {
                    Some(Modal::Input { editor, .. }) => editor.text(),
                    _ => panic!("expected the opened Modal::Input"),
                };
                assert_eq!(modal_text, "", "paste for the main editor must not be diverted into the opened modal");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn async_clipboard_pastes_deliver_in_start_order_when_later_finishes_first() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app) = paste_test_app().await;
                let target = app.capture_paste_target();
                let first = app.begin_paste(target);
                let second = app.begin_paste(target);

                // The smaller second paste finishes first but must wait for the first paste.
                app.handle_clipboard_paste_ready(second, target, true, Ok(Some(ClipboardPaste::Text("B".into()))));
                assert_eq!(app.ed().text(), "", "the later paste must not overtake the earlier one");

                app.handle_clipboard_paste_ready(first, target, true, Ok(Some(ClipboardPaste::Text("A".into()))));
                assert_eq!(app.ed().text(), "AB", "pastes into the same draft must keep their start order");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn actual_paste_entries_preserve_order_across_out_of_order_completion() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                app.set_clipboard_reader({
                    let calls = calls.clone();
                    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
                    let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
                    move |read_text| {
                        let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if call == 0 {
                            started_tx.lock().unwrap().send(()).unwrap();
                            release_rx.lock().unwrap().recv().ok();
                            Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                                mime: "image/png",
                                data: "AAAA".into(),
                                width: 1,
                                height: 1,
                            })))
                        } else {
                            assert!(read_text);
                            Ok(Some(ClipboardPaste::Text("B".into())))
                        }
                    }
                });

                // A: the empty bracketed-paste entry (image read only).
                app.handle_paste_at("", Instant::now());
                started_rx.recv_timeout(Duration::from_secs(5)).expect("image paste read started");
                // B: the paste-action entry (clipboard text).
                app.paste_clipboard();

                let b = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("B completion")
                    .expect("B message");
                crate::app::event_loop::handle_app_msg(&mut app, b);
                assert_eq!(app.ed().text(), "", "B must wait for the earlier image paste");

                release_tx.send(()).unwrap();
                let a = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("A completion")
                    .expect("A message");
                crate::app::event_loop::handle_app_msg(&mut app, a);
                assert!(
                    app.ed().text().contains("[Image #1]B"),
                    "actual entries must deliver A then B: {:?}",
                    app.ed().text()
                );

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn actual_paste_entry_drops_old_target_after_history_navigation() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                app.set_clipboard_reader({
                    let calls = calls.clone();
                    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
                    let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
                    move |_read_text| {
                        let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if call == 0 {
                            started_tx.lock().unwrap().send(()).unwrap();
                            release_rx.lock().unwrap().recv().ok();
                            Ok(Some(ClipboardPaste::Text("old draft paste".into())))
                        } else {
                            Ok(Some(ClipboardPaste::Text("new draft paste".into())))
                        }
                    }
                });

                app.history.record("older entry");
                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("old paste read started");

                assert!(app.run_action("text.up"), "history navigation must recall the older draft");
                app.paste_clipboard();

                let fresh = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("new-target completion")
                    .expect("new-target message");
                crate::app::event_loop::handle_app_msg(&mut app, fresh);
                assert!(
                    app.ed().text().contains("new draft paste"),
                    "new target must not wait for the invalid old one: {:?}",
                    app.ed().text()
                );
                let after_fresh = app.ed().text();

                release_tx.send(()).unwrap();
                let stale = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("old-target completion")
                    .expect("old-target message");
                crate::app::event_loop::handle_app_msg(&mut app, stale);
                assert_eq!(app.ed().text(), after_fresh, "old-target paste must be dropped");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn actual_slow_clipboard_reader_delivers_after_returning() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                app.set_clipboard_reader(|_read_text| {
                    std::thread::sleep(Duration::from_millis(200));
                    Ok(Some(ClipboardPaste::Text("slow text".into())))
                });

                let started = Instant::now();
                app.paste_clipboard();
                assert!(
                    started.elapsed() < Duration::from_millis(100),
                    "clipboard paste must not block the event loop"
                );

                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("slow completion")
                    .expect("slow message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);
                assert_eq!(app.ed().text(), "slow text", "slow background paste must reach the main editor");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn enter_blocks_while_pasting_then_submits_full_draft_once() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                install_submit_probe(&host);
                let (release_tx, started_rx) = set_blocked_image_reader(&mut app);

                app.ed().set_text("prompt ");
                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("image paste read started");
                app.handle_paste_at("B", Instant::now());

                // Enter while the image is still encoding keeps the draft; it does not hold a
                // submit that later fires on its own.
                assert!(app.run_action("editor.submit"));
                assert_eq!(app.ed().text(), "prompt ", "blocked Enter must not alter the draft");
                assert_no_submissions(&host).await;

                release_tx.send(()).unwrap();
                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("paste completion")
                    .expect("paste message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);
                assert!(app.ed().text().contains("[Image #1]B"), "editor: {:?}", app.ed().text());
                assert_no_submissions(&host).await;

                // The user confirms after the paste lands; the full draft goes out once.
                assert!(app.run_action("editor.submit"));
                assert_eq!(wait_for_submissions(&host, 1).await, 1);
                assert_eq!(submitted_kind(&host, 1), "submit");
                let text = submitted_text(&host, 1);
                assert!(text.starts_with("prompt "), "submitted text: {text:?}");
                assert!(text.contains("[Image #1]"), "submitted text: {text:?}");
                assert!(text.ends_with('B'), "submitted text: {text:?}");
                assert!(
                    text.find("[Image #1]") < text.rfind('B'),
                    "attachment must precede the terminal paste: {text:?}"
                );
                assert_eq!(submitted_image_count(&host, 1), 1);
                assert_eq!(submitted_image(&host, 1, "data"), "AAAA");
                assert_eq!(submitted_marker_count(&host, 1), 1);
                assert_eq!(app.ed().text(), "");

                // The normal Enter snapshot still restores the submitted draft and image on undo.
                assert!(app.run_action("text.undo"));
                assert!(app.ed().text().contains("prompt "), "undo text: {:?}", app.ed().text());
                assert!(app.ed().text().contains("[Image #1]"), "undo text: {:?}", app.ed().text());
                assert!(!app.attachments.is_empty(), "undo must keep the submitted image attachment");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn cancel_after_blocked_enter_does_not_auto_submit() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                install_submit_probe(&host);
                let (release_tx, started_rx) = set_blocked_image_reader(&mut app);

                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("image paste read started");
                assert!(app.run_action("editor.submit"));
                assert_no_submissions(&host).await;

                // Ctrl+C on the still-empty editor must not leave a submit that fires later.
                app.handle_key_at(mare_tui::keys::ctrl_c_event(), Instant::now());
                release_tx.send(()).unwrap();
                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("paste completion")
                    .expect("paste message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);
                assert!(app.ed().text().contains("[Image #1]"));
                assert_no_submissions(&host).await;

                // Confirming afterwards still submits normally.
                assert!(app.run_action("editor.submit"));
                assert_eq!(wait_for_submissions(&host, 1).await, 1);
                assert_eq!(submitted_image(&host, 1, "data"), "AAAA");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn pending_paste_preserves_backslash_continuation() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                install_submit_probe(&host);
                let (release_tx, started_rx) = set_blocked_text_reader(&mut app, "past\\");

                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("text paste read started");
                assert!(app.run_action("editor.submit"));
                assert_no_submissions(&host).await;

                release_tx.send(()).unwrap();
                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("paste completion")
                    .expect("paste message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);
                assert_eq!(app.ed().text(), "past\\");

                // The real Editor::enter path turns a trailing backslash into a newline.
                assert!(app.run_action("editor.submit"));
                assert_eq!(app.ed().text(), "past\n");
                assert_no_submissions(&host).await;

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn steer_and_follow_up_block_while_pasting_and_send_full_draft() {
        for action in ["steer", "follow-up"] {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                    install_submit_probe(&host);
                    let (release_tx, started_rx) = set_blocked_image_reader(&mut app);

                    app.ed().set_text("prompt ");
                    app.paste_clipboard();
                    started_rx.recv_timeout(Duration::from_secs(5)).expect("image paste read started");
                    app.handle_paste_at("B", Instant::now());

                    assert!(app.run_action(action));
                    assert_eq!(app.ed().text(), "prompt ", "{action} must not alter the draft");
                    assert_no_submissions(&host).await;

                    release_tx.send(()).unwrap();
                    let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                        .await
                        .expect("paste completion")
                        .expect("paste message");
                    crate::app::event_loop::handle_app_msg(&mut app, msg);

                    assert!(app.run_action(action));
                    assert_eq!(wait_for_submissions(&host, 1).await, 1);
                    assert_eq!(submitted_kind(&host, 1), action);
                    let text = submitted_text(&host, 1);
                    assert!(text.contains("[Image #1]") && text.ends_with('B'), "{action} text: {text:?}");
                    assert!(text.find("[Image #1]") < text.rfind('B'), "{action} attachment order: {text:?}");
                    assert_eq!(submitted_image_count(&host, 1), 1);
                    assert_eq!(submitted_image(&host, 1, "data"), "AAAA");
                    assert_eq!(submitted_marker_count(&host, 1), 1);

                    host.shutdown().await;
                })
                .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_and_clipboard_pastes_obey_external_editor_cancel() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                app.set_clipboard_reader({
                    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
                    let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
                    move |_read_text| {
                        started_tx.lock().unwrap().send(()).unwrap();
                        release_rx.lock().unwrap().recv().ok();
                        Ok(Some(ClipboardPaste::Text("A".into())))
                    }
                });

                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("clipboard paste read started");
                app.handle_paste_at("B", Instant::now());
                assert_eq!(app.ed().text(), "", "B waits for the earlier clipboard paste");

                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("draft.md");
                std::fs::write(&path, "returned text").unwrap();
                let child = tokio::process::Command::new("sh").arg("-c").arg("exit 1").spawn().unwrap();
                app.external_editor =
                    Some(crate::app::input::external_editor::ExternalEditorSession::for_test(path, child));

                release_tx.send(()).unwrap();
                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("paste completion")
                    .expect("paste message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);
                assert_eq!(app.ed().text(), "", "hidden editor must not be modified during handoff");
                assert_eq!(
                    app.external_editor.as_ref().map(|s| s.pending_pastes.len()),
                    Some(2),
                    "both paste kinds must defer on the external editor"
                );

                let mut session = app.external_editor.take().expect("external editor session");
                let status = session.child.wait().await.unwrap();
                app.finish_external_editor(session, Ok(status));
                assert_eq!(app.ed().text(), "AB", "canceled handoff must deliver A then B");

                host.shutdown().await;
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_and_clipboard_pastes_are_dropped_after_external_editor_success() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let (started_tx, started_rx) = std::sync::mpsc::channel();
                app.set_clipboard_reader({
                    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
                    let started_tx = std::sync::Arc::new(std::sync::Mutex::new(started_tx));
                    move |_read_text| {
                        started_tx.lock().unwrap().send(()).unwrap();
                        release_rx.lock().unwrap().recv().ok();
                        Ok(Some(ClipboardPaste::Text("A".into())))
                    }
                });

                app.paste_clipboard();
                started_rx.recv_timeout(Duration::from_secs(5)).expect("clipboard paste read started");
                app.handle_paste_at("B", Instant::now());

                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("draft.md");
                std::fs::write(&path, "returned text").unwrap();
                let child = tokio::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
                app.external_editor =
                    Some(crate::app::input::external_editor::ExternalEditorSession::for_test(path, child));

                release_tx.send(()).unwrap();
                let msg = tokio::time::timeout(Duration::from_secs(5), app_rx.recv())
                    .await
                    .expect("paste completion")
                    .expect("paste message");
                crate::app::event_loop::handle_app_msg(&mut app, msg);

                let mut session = app.external_editor.take().expect("external editor session");
                let status = session.child.wait().await.unwrap();
                app.finish_external_editor(session, Ok(status));
                assert_eq!(app.ed().text(), "returned text", "old pastes must not overwrite returned text");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn invalidated_paste_target_does_not_block_a_new_target() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app) = paste_test_app().await;
                let old_target = app.capture_paste_target();
                let old_sequence = app.begin_paste(old_target);

                app.bump_draft_generation();
                let new_target = app.capture_paste_target();
                let new_sequence = app.begin_paste(new_target);

                app.handle_clipboard_paste_ready(
                    new_sequence,
                    new_target,
                    true,
                    Ok(Some(ClipboardPaste::Text("new draft paste".into()))),
                );
                assert_eq!(app.ed().text(), "new draft paste", "new target must not wait for the invalid old one");

                app.handle_clipboard_paste_ready(
                    old_sequence,
                    old_target,
                    true,
                    Ok(Some(ClipboardPaste::Text("old draft paste".into()))),
                );
                assert_eq!(app.ed().text(), "new draft paste", "invalid old target result must be dropped");
                assert!(!app.paste_queues.contains_key(&old_target), "invalid target queue must be released");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn async_clipboard_paste_result_drops_targets_after_history_navigation() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
                app.startup.starting = false;
                app.history.record("older history entry");
                app.history.record("newer history entry");

                let target = app.capture_paste_target();
                assert!(app.run_action("text.up"));
                assert_eq!(app.ed().text(), "newer history entry");
                assert_late_main_editor_paste_is_dropped(&mut app, target, "newer history entry");

                let target = app.capture_paste_target();
                assert!(app.run_action("text.up"));
                assert_eq!(app.ed().text(), "older history entry");
                assert_late_main_editor_paste_is_dropped(&mut app, target, "older history entry");

                let target = app.capture_paste_target();
                assert!(app.run_action("text.down"));
                assert_eq!(app.ed().text(), "newer history entry");
                assert_late_main_editor_paste_is_dropped(&mut app, target, "newer history entry");

                let target = app.capture_paste_target();
                assert!(app.run_action("text.down"));
                assert_eq!(app.ed().text(), "");
                assert_late_main_editor_paste_is_dropped(&mut app, target, "");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn empty_paste_and_paste_clipboard_respect_choose_clipboard_paste_for_image_and_non_image() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let pic = tmp.path().join("finder.png");
                let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
                img.save(&pic).unwrap();

                let image_available = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = image_available.clone();
                let pic_path = pic.clone();
                app.set_clipboard_reader(move |read_text| {
                    choose_clipboard_paste(
                        || {
                            if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                Ok(Some(mare_binding::image::load_path(&pic_path, 2000)?))
                            } else {
                                Ok(None)
                            }
                        },
                        || if read_text { Ok(Some("fallback.txt".into())) } else { Ok(None) },
                    )
                    .map_err(|e| e.to_string())
                });

                // 1. Empty bracketed paste (`read_text = false`) when clipboard has no supported image: no text fallback.
                app.handle_paste_at("", Instant::now());
                let AppMsg::ClipboardPasteReady { sequence, target, report_error, result } =
                    app_rx.recv().await.expect("clipboard paste result")
                else {
                    panic!("expected ClipboardPasteReady");
                };
                app.handle_clipboard_paste_ready(sequence, target, report_error, result);
                assert_eq!(app.ed().text(), "");
                assert!(app.attachments.is_empty());

                // 2. Explicit clipboard paste (`read_text = true`) when clipboard has no supported image: falls back to text.
                assert!(app.paste_clipboard());
                let AppMsg::ClipboardPasteReady { sequence, target, report_error, result } =
                    app_rx.recv().await.expect("clipboard paste result")
                else {
                    panic!("expected ClipboardPasteReady");
                };
                app.handle_clipboard_paste_ready(sequence, target, report_error, result);
                assert_eq!(app.ed().text(), "fallback.txt");
                assert!(app.attachments.is_empty());

                // 3. When bounded image load succeeds, both empty paste and paste_clipboard attach `[Image #N]`.
                app.ed().clear();
                image_available.store(true, std::sync::atomic::Ordering::Relaxed);
                app.handle_paste_at("", Instant::now());
                let AppMsg::ClipboardPasteReady { sequence, target, report_error, result } =
                    app_rx.recv().await.expect("clipboard paste result")
                else {
                    panic!("expected ClipboardPasteReady");
                };
                app.handle_clipboard_paste_ready(sequence, target, report_error, result);
                assert_eq!(app.ed().text(), "[Image #1]");
                assert_eq!(app.attachments.len(), 1);
                assert_eq!(app.attachments[0].2["mime"], "image/png");

                assert!(app.paste_clipboard());
                let AppMsg::ClipboardPasteReady { sequence, target, report_error, result } =
                    app_rx.recv().await.expect("second clipboard paste result")
                else {
                    panic!("expected ClipboardPasteReady");
                };
                app.handle_clipboard_paste_ready(sequence, target, report_error, result);
                assert_eq!(app.ed().text(), "[Image #1][Image #2]");
                assert_eq!(app.attachments.len(), 2);

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn slow_clipboard_image_read_stays_off_ui_event_loop_and_attaches_async() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (_tmp, host, mut app, mut app_rx) = paste_test_app_channel().await;
                let (started_tx, started_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let release_rx = Mutex::new(release_rx);
                app.set_clipboard_reader(move |_read_text| {
                    let _ = started_tx.send(());
                    // Bounded wait: a synchronous regression fails cleanly after 2s instead of
                    // deadlocking, and dropping `release_tx` on panic unblocks worker shutdown.
                    if release_rx.lock().unwrap().recv_timeout(Duration::from_secs(2)).is_err() {
                        return Err("test clipboard reader cancelled".into());
                    }
                    Ok(Some(ClipboardPaste::Image(mare_binding::image::Encoded {
                        mime: "image/jpeg",
                        data: "AAAA".into(),
                        width: 6,
                        height: 4,
                    })))
                });

                let t0 = std::time::Instant::now();
                assert!(app.paste_clipboard());
                assert!(t0.elapsed() < Duration::from_millis(500), "paste_clipboard must return immediately");
                started_rx.recv_timeout(Duration::from_secs(2)).expect("background clipboard reader must start");
                assert!(app.pending_main_editor_pastes(), "paste must remain tracked as in-flight");

                // Release the blocked background worker and verify async attachment delivery.
                release_tx.send(()).expect("release background clipboard reader");
                let AppMsg::ClipboardPasteReady { sequence, target, report_error, result } =
                    tokio::time::timeout(Duration::from_secs(2), app_rx.recv())
                        .await
                        .expect("background clipboard read must complete")
                        .expect("clipboard paste message")
                else {
                    panic!("expected ClipboardPasteReady");
                };
                app.handle_clipboard_paste_ready(sequence, target, report_error, result);
                assert!(!app.pending_main_editor_pastes());
                assert_eq!(app.ed().text(), "[Image #1]");
                assert_eq!(app.attachments.len(), 1);
                assert_eq!(app.attachments[0].2["mime"], "image/jpeg");

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn dropped_file_url_attaches_valid_image_via_paste_into_main_editor() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (tmp, host, mut app, _app_rx) = paste_test_app_channel().await;
                let dir = tmp.path().join("with space");
                std::fs::create_dir_all(&dir).unwrap();
                let img_path = dir.join("shot 1.png");
                let mut png = Vec::new();
                ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(
                    2,
                    2,
                    ::image::Rgba([0, 255, 0, 255]),
                ))
                .write_to(&mut std::io::Cursor::new(&mut png), ::image::ImageFormat::Png)
                .unwrap();
                std::fs::write(&img_path, &png).unwrap();

                let file_url = url::Url::from_file_path(&img_path).unwrap().to_string();
                app.paste_into_main_editor(&file_url);
                assert_eq!(app.ed().text(), "[Image #1]");
                assert_eq!(app.attachments.len(), 1);
                assert_eq!(app.attachments[0].2["mime"], "image/png");

                host.shutdown().await;
            })
            .await;
    }
}
