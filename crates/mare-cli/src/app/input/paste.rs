//! Paste and image attachments.

use crate::app::*;

impl App {
    /// Images live in the input as an atomic `[Image #N]` marker; deleting the marker drops the
    /// attachment (SPEC §6.8). The marker stays in the text so the model can refer to it.
    fn fresh_image_marker(&mut self, reserved: &str) -> String {
        loop {
            self.image_counter += 1;
            let marker = format!("[Image #{}]", self.image_counter);
            if !reserved.contains(&marker)
                && !self.editor.text().contains(&marker)
                && !self.attachments.iter().any(|(existing, _)| existing == &marker)
            {
                return marker;
            }
        }
    }

    pub(super) fn attach(&mut self, img: mare_binding::image::Encoded) {
        let token = self.fresh_image_marker("");
        let block = serde_json::json!({ "type": "image", "data": img.data, "mime": img.mime });
        self.editor.insert_token(&token, &token);
        self.attachments.push((token, block));
    }

    /// Attachments whose marker is still in `text` (the rest were deleted by the user).
    pub(super) fn take_images(&mut self, text: &str) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let all = std::mem::take(&mut self.attachments);
        let mut selected: Vec<_> = all
            .into_iter()
            .filter_map(|(token, image)| text.find(&token).map(|position| (position, token, image)))
            .collect();
        selected.sort_by_key(|(position, _, _)| *position);
        let mut images = Vec::new();
        let mut markers = Vec::new();
        for (position, token, image) in selected {
            images.push(image);
            markers.push(serde_json::json!({"text":token,"offset":position}));
        }
        (images, markers)
    }

    /// Reclaim image ownership on a rejected submission. Marker IDs are never reused,
    /// so attachments pasted during preparation remain distinct from the returned draft.
    pub(in crate::app) fn restore_images(
        &mut self,
        text: &str,
        images: Vec<serde_json::Value>,
        markers: Vec<serde_json::Value>,
    ) -> String {
        let mut restored = String::new();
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
            let marker =
                if self.attachments.iter().any(|(token, _)| token == &marker) || self.editor.text().contains(&marker) {
                    self.fresh_image_marker(text)
                } else {
                    marker
                };
            restored.push_str(&marker);
            self.attachments.push((marker, image));
        }
        restored.push_str(rest);
        restored
    }

    pub(in crate::app) fn handle_paste(&mut self, text: &str) {
        self.paste_guard.pasted(Instant::now());
        match self.modal.as_mut() {
            Some(Modal::Input { editor, .. }) => editor.insert_str(text.trim_end_matches(['\n', '\r'])),
            Some(Modal::Select { filter, .. }) | Some(Modal::Help { filter, .. }) => {
                filter.push_str(text.lines().next().unwrap_or(""))
            }
            Some(Modal::Info { .. }) => {}
            None => {
                // Cmd+V of a copied image: many terminals deliver an *empty* bracketed paste —
                // fall back to reading the system clipboard for an image (SPEC §6.8)
                if text.trim().is_empty() {
                    if let Ok(Some(img)) = mare_binding::image::from_clipboard(2000) {
                        self.attach(img);
                    }
                    return;
                }
                // terminals paste dropped files as (quoted / backslash-escaped / file://) paths,
                // several at once separated by spaces: when every one is an image file, each
                // becomes an `[Image #N]` attachment (SPEC §6.8); anything else is pasted text
                let paths = mare_tui::paste::dropped_paths(text);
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
                                self.notices.push((format!("image: {e}"), "warning".into(), Instant::now()));
                                return self.editor.handle_paste(text);
                            }
                        }
                    }
                    for (i, img) in loaded.into_iter().enumerate() {
                        if i > 0 {
                            self.editor.insert_str(" ");
                        }
                        self.attach(img);
                    }
                    return;
                }
                self.editor.handle_paste(text)
            }
        }
    }
}
