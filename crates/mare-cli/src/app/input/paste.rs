//! Paste and image attachments.

use crate::app::*;

pub(in crate::app) enum ClipboardPaste {
    Image(mare_binding::image::Encoded),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum PasteTarget {
    MainEditor { draft_generation: u64 },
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
        match &self.modal {
            None => PasteTarget::MainEditor {
                draft_generation: self.draft_generation.load(std::sync::atomic::Ordering::Relaxed),
            },
            Some(Modal::Input { .. }) => PasteTarget::ModalInput { modal_generation: self.modal_generation },
            Some(Modal::Select { kind, allow_search, .. }) if kind != "confirm" && *allow_search => {
                PasteTarget::ModalSelect { modal_generation: self.modal_generation }
            }
            Some(Modal::Help { .. }) => PasteTarget::ModalHelp { modal_generation: self.modal_generation },
            Some(_) => PasteTarget::Ignored,
        }
    }

    fn paste_target_matches(&self, target: PasteTarget) -> bool {
        match target {
            // A modal opening is a transient focus change: the main editor draft is still the
            // originating draft unless it was actually reset/replaced.
            PasteTarget::MainEditor { draft_generation } => {
                self.draft_generation.load(std::sync::atomic::Ordering::Relaxed) == draft_generation
            }
            PasteTarget::ModalInput { modal_generation } => {
                self.modal_generation == modal_generation && matches!(self.modal, Some(Modal::Input { .. }))
            }
            PasteTarget::ModalSelect { modal_generation } => {
                self.modal_generation == modal_generation
                    && matches!(
                        &self.modal,
                        Some(Modal::Select { kind, allow_search, .. }) if kind != "confirm" && *allow_search
                    )
            }
            PasteTarget::ModalHelp { modal_generation } => {
                self.modal_generation == modal_generation && matches!(self.modal, Some(Modal::Help { .. }))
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

    pub(super) fn paste_clipboard(&mut self) -> bool {
        let target = self.capture_paste_target();
        let sequence = self.begin_paste(target);
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = choose_clipboard_paste(
                || mare_binding::image::from_clipboard(2000),
                mare_binding::clipboard::read_text,
            )
            .map_err(|e| e.to_string());
            let _ = app_tx.send(AppMsg::ClipboardPasteReady { sequence, target, report_error: true, result });
        });
        true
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
                PendingPaste::Clipboard(p) => {
                    self.handle_clipboard_paste_result(p.target, p.report_error, p.result);
                }
                PendingPaste::TerminalText(text) => self.paste_text_into_target(target, &text),
            }
        }
        if !self.paste_target_matches(target) {
            self.paste_queues.remove(&target);
        }
    }

    pub(in crate::app) fn handle_clipboard_paste_result(
        &mut self,
        target: PasteTarget,
        report_error: bool,
        result: std::result::Result<Option<ClipboardPaste>, String>,
    ) {
        // The external editor owns (and replaces) the draft: hold the result until the handoff
        // finishes instead of writing to the hidden TUI editor where the returned text would
        // overwrite it. The replacement bumps the draft generation, so a result for the old
        // draft is then dropped rather than landing in the replaced one.
        if let Some(session) = self.external_editor.as_mut() {
            session.pending_pastes.push(PendingClipboardPaste { target, report_error, result });
            return;
        }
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
        let mut selected: Vec<_> = elements
            .iter()
            .filter_map(|elem| {
                self.attachments
                    .iter()
                    .find(|(id, _, _)| *id == elem.id)
                    .map(|(_, token, image)| (elem.range.start, token.clone(), image.clone()))
            })
            .collect();
        selected.sort_by_key(|(position, _, _)| *position);
        let live = self.ed().referenced_element_ids();
        self.attachments.retain(|(id, _, _)| live.contains(id));
        let mut images = Vec::new();
        let mut markers = Vec::new();
        for (position, token, image) in selected {
            images.push(image);
            markers.push(serde_json::json!({"text":token,"offset":position}));
        }
        (images, markers)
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
                restored.push(' ');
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
        if self.modal.is_none() {
            self.record_editor_activity(at);
        }
        // Genuine empty bracketed paste (`\x1b[200~\x1b[201~`): many terminals deliver this on
        // Cmd+V of a copied image — fall back to reading the system clipboard for an image before
        // text sanitization (an ANSI-only paste is not a genuine empty paste).
        if self.modal.is_none() && text.is_empty() {
            let target = self.capture_paste_target();
            let sequence = self.begin_paste(target);
            let app_tx = self.app_tx.clone();
            tokio::task::spawn_blocking(move || {
                let result = mare_binding::image::from_clipboard(2000)
                    .map(|img| img.map(ClipboardPaste::Image))
                    .map_err(|e| e.to_string());
                let _ = app_tx.send(AppMsg::ClipboardPasteReady { sequence, target, report_error: false, result });
            });
            return;
        }
        let target = self.capture_paste_target();
        if target == PasteTarget::Ignored {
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
            PasteTarget::ModalInput { .. } => {
                if let Some(Modal::Input { editor, .. }) = self.modal.as_mut() {
                    editor.paste_inline(clean.trim_end_matches('\n'));
                }
            }
            PasteTarget::ModalSelect { .. } => {
                if let Some(Modal::Select { filter, selected, tab, searching, .. }) = self.modal.as_mut() {
                    let (prev_selected, prev_tab) = (*selected, *tab);
                    let first_line = clean.lines().next().unwrap_or("");
                    if !first_line.is_empty() {
                        filter.push_str(first_line);
                        *searching = true;
                        *selected = 0;
                    }
                    self.finish_select_key(prev_selected, prev_tab, false);
                    self.notify_highlight();
                }
            }
            PasteTarget::ModalHelp { .. } => {
                if let Some(Modal::Help { filter, selected, .. }) = self.modal.as_mut() {
                    let first_line = clean.lines().next().unwrap_or("");
                    if !first_line.is_empty() {
                        filter.push_str(first_line);
                        *selected = 0;
                    }
                }
            }
            PasteTarget::Ignored => {}
        }
    }

    /// Paste already-sanitized text into the main editor, independent of any modal that may be
    /// active (an async clipboard result can outlive the modal that opened after it started).
    fn paste_into_main_editor(&mut self, clean: &str) {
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
                assert_eq!(app.notices.iter().count(), notices_before);
                app.handle_clipboard_paste_result(modal_b_target, true, Err("visible failure".into()));
                assert_eq!(app.notices.iter().count(), notices_before + 1);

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
        (tmp, host, app)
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
}
