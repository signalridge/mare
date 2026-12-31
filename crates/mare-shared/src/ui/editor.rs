//! Settings of the input editor set from Lua through `mare.ui.editor_config`.

/// How the input looks in shell mode: set by the plugin that
/// owns shell mode through `mare.ui.editor_config{ shell = … }`.
#[derive(Debug, Clone, Default)]
pub struct ShellStyle {
    pub placeholder: String,
    pub private_placeholder: String,
    pub border: Option<String>,
}

/// `editor_config{ suggestion = string | false }`, a transient placeholder: `Some(Some(text))`
/// shows it, `Some(None)` removes it, `None` (absent) leaves it unchanged.
pub fn suggestion_arg(opts: &mlua::Table) -> mlua::Result<Option<Option<String>>> {
    Ok(match opts.get::<mlua::Value>("suggestion")? {
        mlua::Value::Nil => None,
        mlua::Value::String(s) => Some(Some(s.to_str()?.to_string())),
        _ => Some(None),
    })
}

/// Snapshot of the main editor state exposed synchronously to Lua (`mare.ui.get_editor` /
/// `mare.ui.editor_state` / `editor/changed`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorStateSnapshot {
    pub text: String,
    pub cursor: (usize, usize),
    pub selection: Option<((usize, usize), (usize, usize))>,
    pub anchor: Option<(usize, usize)>,
    pub head: Option<(usize, usize)>,
    pub selected_text: Option<String>,
    pub empty: bool,
    pub revision: u64,
    pub images: Vec<serde_json::Value>,
    pub image_markers: Vec<serde_json::Value>,
    /// The input is in shell mode (`!`).
    pub shell_mode: bool,
}

/// Synchronous mutation requested by `mare.ui` editor manipulation APIs.
#[derive(Clone, Debug)]
pub enum EditorSyncOp {
    SetText(String),
    SetCursor { row: usize, col: usize },
    SetSelection { anchor: Option<(usize, usize)>, head: Option<(usize, usize)> },
    Insert(String),
    Replace { start: Option<(usize, usize)>, end: Option<(usize, usize)>, text: String },
}

/// Bridge allowing `mare-binding` to read/mutate the live TUI `Editor` synchronously when attached.
pub trait EditorBridge: Send + Sync {
    fn snapshot(&self) -> EditorStateSnapshot;
    fn apply(&self, op: EditorSyncOp) -> Result<EditorStateSnapshot, String>;
    fn take_changed(&self) -> bool;
}

/// Convert a `(row, col)` byte cursor position into a flat byte offset within `text`.
pub fn cursor_byte_offset(text: &str, (row, col): (usize, usize)) -> usize {
    let mut offset = 0usize;
    for (idx, line) in text.split('\n').enumerate() {
        if idx == row {
            return offset + col.min(line.len());
        }
        offset += line.len() + 1;
    }
    text.len()
}
