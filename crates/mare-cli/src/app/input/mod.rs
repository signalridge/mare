//! Input: key routing, key help, completion, prompt history, submit, paste, the external editor.

pub(in crate::app) mod completion;
mod external_editor;
mod key_help;
mod keymap;
mod keys;
mod modal_keys;
mod paste;
pub(in crate::app) mod prompt_history;
mod submit;
