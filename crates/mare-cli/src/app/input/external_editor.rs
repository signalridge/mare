//! Ctrl+G: edit the input in an external editor.

use crate::app::*;

impl App {
    /// Ctrl+G: suspend the TUI, edit the input in $VISUAL/$EDITOR, put the result back.
    pub(super) fn external_editor(&mut self) {
        let editor = crate::editor_cmd::program(&self.host);
        let (exe, args) = match crate::editor_cmd::split_program(&editor) {
            Ok(parts) => parts,
            Err(msg) => {
                self.notices.push((msg, "error".into(), std::time::Instant::now()));
                return;
            }
        };
        let path = std::env::temp_dir().join(format!("mare-input-{}.md", std::process::id()));
        let raw = self.ed().raw_text();
        if let Err(e) = std::fs::write(&path, raw) {
            self.notices.push((
                format!("Could not create temp file for editor: {e}"),
                "error".into(),
                std::time::Instant::now(),
            ));
            return;
        }
        self.renderer.erase();
        // every mode off and our kitty entry popped while the editor owns the terminal; an exit
        // signal meanwhile writes no resets (SPEC §8.1, jcode app/commands.rs)
        hand_off_terminal();
        let status = std::process::Command::new(&exe).args(&args).arg(&path).status();
        take_back_terminal();
        self.renderer.invalidate();
        match status {
            Ok(s) if s.success() => {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    self.ed().set_text(text.trim_end_matches('\n'));
                    self.sync_editor_state();
                }
            }
            Ok(s) => {
                self.notices.push((
                    format!("Editor `{exe}` exited with {s}"),
                    "warning".into(),
                    std::time::Instant::now(),
                ));
            }
            Err(e) => {
                self.notices.push((
                    format!("Could not start editor `{exe}`: {e}"),
                    "error".into(),
                    std::time::Instant::now(),
                ));
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}
