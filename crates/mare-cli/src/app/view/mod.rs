//! Drawing and what is drawn: blocks, modals, notices, the transcript, scrollback, UI commands.

mod alt_diff;
pub(in crate::app) mod block;
mod disclosure;
pub(in crate::app) mod fullscreen;
mod live;
pub(in crate::app) mod lua_components;
pub(in crate::app) mod modal;
mod mode_switch;
pub(in crate::app) mod notices;
mod overlay;
mod popups;
mod render;
pub(in crate::app) mod scrollback;
pub(in crate::app) mod select_filter;
mod select_update;
pub(in crate::app) mod selection;
mod status_bar;
pub(in crate::app) mod transcript;
mod ui_cmd;
