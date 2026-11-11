//! Ctrl+G: edit the input in an external editor.

use crate::app::*;

impl App {
    /// Ctrl+G: suspend the TUI, edit the input in $VISUAL/$EDITOR, put the result back.
    pub(super) fn external_editor(&mut self) {
        let editor = crate::editor_cmd::program(&self.host);
        let path = std::env::temp_dir().join(format!("mare-input-{}.md", std::process::id()));
        if std::fs::write(&path, self.editor.raw_text()).is_err() {
            return;
        }
        self.renderer.erase();
        // every mode off and our kitty entry popped while the editor owns the terminal; an exit
        // signal meanwhile writes no resets (SPEC §8.1, jcode app/commands.rs)
        hand_off_terminal();
        let mut parts = editor.split_whitespace();
        let status = match parts.next() {
            Some(cmd) => std::process::Command::new(cmd).args(parts).arg(&path).status().ok(),
            None => None,
        };
        take_back_terminal();
        self.renderer.invalidate();
        if status.is_some_and(|s| s.success())
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            self.editor.set_text(text.trim_end_matches('\n'));
        }
        let _ = std::fs::remove_file(&path);
    }
}
