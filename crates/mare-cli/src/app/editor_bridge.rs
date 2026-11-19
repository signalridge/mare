//! Synchronous bridge between `App`'s live `Editor` and `mare_shared::ui::UiShared`.

use std::sync::{Arc, Mutex, MutexGuard};

use mare_shared::ui::{EditorBridge, EditorStateSnapshot, EditorSyncOp};
use mare_tui::editor::Editor;

type LastSnapshotKey = (String, (usize, usize), Option<((usize, usize), (usize, usize))>);

#[derive(Default)]
struct SharedEditorTracker {
    revision: u64,
    last: Option<LastSnapshotKey>,
    changed_from_lua: bool,
}

#[derive(Clone)]
pub(in crate::app) struct SharedEditor {
    editor: Arc<Mutex<Editor>>,
    tracker: Arc<Mutex<SharedEditorTracker>>,
}

impl Default for SharedEditor {
    fn default() -> Self {
        Self::new(Editor::new())
    }
}

impl SharedEditor {
    pub(in crate::app) fn new(editor: Editor) -> Self {
        Self { editor: Arc::new(Mutex::new(editor)), tracker: Arc::new(Mutex::new(SharedEditorTracker::default())) }
    }

    pub(in crate::app) fn lock(&self) -> MutexGuard<'_, Editor> {
        self.editor.lock().unwrap()
    }

    pub(in crate::app) fn replace_editor(&self, editor: Editor) {
        *self.editor.lock().unwrap() = editor;
    }

    fn build_snapshot(&self, editor: &Editor, mark_lua_change: bool) -> EditorStateSnapshot {
        let text = editor.raw_text();
        let shell_shift = editor.shell_level() as usize;
        let shift_out = |(r, c): (usize, usize)| (r, if r == 0 { c + shell_shift } else { c });
        let cursor = shift_out(editor.cursor());
        let selection = editor.selection().map(|(a, b)| (shift_out(a), shift_out(b)));
        let endpoints = editor.selection_endpoints().map(|(a, b)| (shift_out(a), shift_out(b)));
        let selected_text = editor.selected_text();
        let empty = editor.is_empty();
        let key: LastSnapshotKey = (text.clone(), cursor, selection);
        let mut tracker = self.tracker.lock().unwrap();
        if tracker.last.as_ref() != Some(&key) {
            tracker.revision += 1;
            tracker.last = Some(key);
        }
        if mark_lua_change {
            tracker.changed_from_lua = true;
        }
        EditorStateSnapshot {
            text,
            cursor,
            selection,
            anchor: endpoints.map(|x| x.0),
            head: endpoints.map(|x| x.1),
            selected_text,
            empty,
            revision: tracker.revision,
        }
    }
}

impl EditorBridge for SharedEditor {
    fn snapshot(&self) -> EditorStateSnapshot {
        let editor = self.editor.lock().unwrap();
        self.build_snapshot(&editor, false)
    }

    fn apply(&self, op: EditorSyncOp) -> Result<EditorStateSnapshot, String> {
        let mut editor = self.editor.lock().unwrap();
        let text_before = editor.raw_text();
        let shell_shift = editor.shell_level() as usize;
        let shift_in = |(r, c): (usize, usize)| (r, if r == 0 { c.saturating_sub(shell_shift) } else { c });
        match op {
            EditorSyncOp::SetText(t) => editor.set_text(&t),
            EditorSyncOp::SetCursor { row, col } => {
                let (r, c) = shift_in((row, col));
                editor.set_cursor(r, c);
            }
            EditorSyncOp::SetSelection { anchor, head } => {
                editor.set_selection(anchor.map(shift_in), head.map(shift_in));
            }
            EditorSyncOp::Insert(t) => editor.insert_at_cursor(&t),
            EditorSyncOp::Replace { start, end, text } => {
                editor.replace_range(start.map(shift_in), end.map(shift_in), &text);
            }
        }
        let text_changed = editor.raw_text() != text_before;
        Ok(self.build_snapshot(&editor, text_changed))
    }

    fn take_changed(&self) -> bool {
        let mut tracker = self.tracker.lock().unwrap();
        std::mem::take(&mut tracker.changed_from_lua)
    }
}
