//! Main-screen TUI: finished content goes to native scrollback, a live area at the bottom
//! (streaming message, widgets, editor, status bar) is diff-rendered with synchronized output.

pub mod app;
pub mod diff;
pub mod editor;
pub mod highlight;
pub mod keys;
pub mod markdown;
pub mod render;
pub mod style;
pub mod term;
