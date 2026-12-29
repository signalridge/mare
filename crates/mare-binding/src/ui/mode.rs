//! The TUI's screen mode: fullscreen (alternate screen) or inline.

use std::sync::Arc;

use mlua::{Lua, Table};
use tokio::sync::oneshot;

use mare_shared::lua::reg;
use mare_shared::ui::{FullscreenOutcome, FullscreenReply};

use super::{UiCmd, UiShared};

pub(super) fn install(lua: &Lua, ui: &Table, shared: &Arc<UiShared>) -> mlua::Result<()> {
    let s = shared.clone();
    reg::set_async_fn(lua, ui, "ui", "set_fullscreen", move |lua, on: bool| {
        let s = s.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            s.send(UiCmd::SetFullscreen { on, reply });
            // without a TUI loop the command is dropped, and its reply with it
            let r = answer.await.unwrap_or(FullscreenReply::NO_TUI);
            let (status, reason) = match r.outcome {
                FullscreenOutcome::Switched => ("switched", None),
                FullscreenOutcome::Unchanged => ("unchanged", None),
                FullscreenOutcome::Blocked(reason) => ("blocked", Some(reason)),
            };
            let t = lua.create_table()?;
            t.set("status", status)?;
            t.set("fullscreen", r.fullscreen)?;
            t.set("reason", reason)?;
            Ok(t)
        }
    })
}
