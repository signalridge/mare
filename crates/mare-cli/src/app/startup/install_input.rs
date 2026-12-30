//! The input box while missing packages install.

use crate::app::*;

/// Input available while a missing package is being installed. Nothing is sent or kept for later
/// until the full host (including configured plugins and permissions) has started: Enter leaves
/// the text in the input box and says so.
pub(in crate::app) struct StartupInput {
    pub(in crate::app) editor: Editor,
    pub(in crate::app) renderer: Renderer,
    /// Enter was pressed: the status line says startup is still in progress
    refused: bool,
    pub(in crate::app) width: u16,
    pub(in crate::app) height: u16,
    margin: usize,
    /// the host's latest installation progress line
    pub(in crate::app) progress: Option<String>,
}

impl StartupInput {
    pub(in crate::app) fn new(width: u16, height: u16, margin: usize) -> Self {
        let mut renderer = Renderer::new((width as usize).saturating_sub(margin).max(1));
        renderer.height = height as usize;
        Self { editor: Editor::new(), renderer, refused: false, width, height, margin, progress: None }
    }

    pub(in crate::app) fn render(&mut self, ui: &UiShared) {
        let theme = ui.theme.read().unwrap().clone();
        let tx = ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let opts =
            EditorRenderOpts { placeholder: tx.tr("Type while plugins install").into_owned(), ..Default::default() };
        let edit = self.editor.render(self.renderer.width, &theme, &opts);
        let default_what = tx.tr("Installing required plugins…");
        let what = self.progress.as_deref().unwrap_or(default_what.as_ref());
        let status = if self.refused {
            tx.trf("{what} — startup is still in progress; press Enter once it's ready", &[("what", what)])
        } else {
            what.to_string()
        };
        let mut lines = vec![Line::raw(status)];
        lines.extend(edit.lines);
        let cursor = Some((edit.cursor.0 as usize + 1, edit.cursor.1 as usize));
        self.renderer.draw(&[], &lines, cursor);
    }

    /// Returns false when the user cancels startup.
    pub(in crate::app) fn handle(&mut self, event: Event, ui: &UiShared) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        match event {
            Event::Key(key) => {
                if key.kind == KeyEventKind::Press {
                    if mare_tui::keys::is_ctrl_c(&key) {
                        if self.editor.text().is_empty() {
                            return false;
                        }
                        self.editor.clear_undoable();
                        return true;
                    }
                    if key.modifiers == Modifiers::CONTROL
                        && key.code == KeyCode::Char('d')
                        && self.editor.text().is_empty()
                    {
                        return false;
                    }
                }
                if let EditorAction::Submit(text) = self.editor.handle_key(key) {
                    self.editor.set_text(&text);
                    self.refused |= !text.trim().is_empty();
                }
            }
            Event::Paste(text) => {
                self.editor.handle_paste(&text);
            }
            Event::FocusIn => {
                ui.focused.store(true, Relaxed);
                ui.focus_known.store(true, Relaxed);
            }
            Event::FocusOut => {
                ui.focused.store(false, Relaxed);
                ui.focus_known.store(true, Relaxed);
            }
            Event::WindowResized(size) => {
                self.width = size.cols.max(1);
                self.height = size.rows.max(1);
                let lw = (self.width as usize).saturating_sub(self.margin).max(1);
                ui.width.store(lw as u16, Relaxed);
                ui.height.store(self.height, Relaxed);
                if let (Some(pw), Some(ph)) = (size.pixel_width, size.pixel_height) {
                    let (cw, ch) = mare_tui::image::cell_size_from_terminal_pixels(pw, ph, self.width, self.height);
                    if cw > 0 && ch > 0 {
                        mare_tui::image::set_cell_px(cw, ch);
                    }
                }
                self.renderer.resize(lw, self.height as usize);
            }
            _ => {}
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_copy_shortcuts_do_not_clear_draft_or_cancel_startup_install_input() {
        let ui = UiShared::new();
        let mut input = StartupInput::new(80, 24, 0);
        input.editor.set_text("draft while installing");

        // Ctrl+Shift+C, Ctrl+Super+C, and Cyrillic Ctrl+Shift+С must not clear the draft.
        for key in [
            KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL | Modifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL | Modifiers::SUPER),
            KeyEvent::new(KeyCode::Char('С'), Modifiers::CONTROL | Modifiers::SHIFT).with_base_layout_key(Some('c')),
        ] {
            assert!(input.handle(Event::Key(key), &ui), "modified copy chord {key:?} must not cancel startup");
            assert_eq!(
                input.editor.text(),
                "draft while installing",
                "modified copy chord {key:?} must not clear startup draft"
            );
        }

        // Plain Ctrl+C clears non-empty draft, then cancels when empty.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL);
        assert!(input.handle(Event::Key(ctrl_c), &ui));
        assert!(input.editor.text().is_empty());

        // On an empty box, Ctrl+Super+C and Ctrl+Shift+C still must NOT cancel startup.
        assert!(
            input.handle(Event::Key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL | Modifiers::SUPER)), &ui)
        );
        assert!(
            input.handle(Event::Key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL | Modifiers::SHIFT)), &ui)
        );

        // Plain Ctrl+C on empty box cancels startup.
        assert!(!input.handle(Event::Key(ctrl_c), &ui));
    }

    #[test]
    fn cyrillic_ctrl_c_clears_draft_then_cancels_startup() {
        let ui = UiShared::new();
        let mut input = StartupInput::new(80, 24, 0);
        input.editor.set_text("draft while installing");
        // Issue #244: a Cyrillic layout reports `с` with base layout `c`; it must behave as Ctrl+C.
        let cyrillic_ctrl_c = KeyEvent::new(KeyCode::Char('с'), Modifiers::CONTROL).with_base_layout_key(Some('c'));

        assert!(input.handle(Event::Key(cyrillic_ctrl_c), &ui), "Cyrillic Ctrl+C must not cancel with a draft");
        assert!(input.editor.text().is_empty(), "Cyrillic Ctrl+C must clear the draft");
        assert!(!input.handle(Event::Key(cyrillic_ctrl_c), &ui), "Cyrillic Ctrl+C on an empty box cancels startup");
    }
}
