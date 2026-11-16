//! Open `mare.ui` dialog waits (`ui/wait-start` / `ui/wait-end`), so a sub-agent's approval
//! never replaces a dialog that is already open.

use anyhow::Result;
use mlua::{MultiValue, Table, Value};

use crate::Host;

#[derive(Default)]
pub(crate) struct UiWaits {
    open: std::cell::Cell<usize>,
    /// waits started so far: a dialog that ended without an answer while another one started
    /// was replaced, not answered
    pub(crate) started: std::cell::Cell<u64>,
    idle: tokio::sync::Notify,
}

impl UiWaits {
    pub(crate) async fn until_idle(&self) {
        loop {
            let n = self.idle.notified();
            if self.open.get() == 0 {
                return;
            }
            n.await;
        }
    }
}

impl Host {
    /// `mare.ui.select/input/confirm` (whoever implements them) report "waiting for the user" as
    /// the public events `ui/wait-start` / `ui/wait-end` with `{kind, title}` — integrations such
    /// as herdr's pane state build on them.
    pub(crate) fn install_wait_hook(&self) -> Result<()> {
        let lua = self.lua();
        let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
        let k = self.kernel.clone();
        let hook_waits = self.waits.clone();
        let hook = lua.create_async_function(move |_, (phase, info): (String, Value)| {
            let k = k.clone();
            let emit_phase = if phase == "end_emit" { "end" } else { phase.as_str() };
            if phase == "start" {
                hook_waits.open.set(hook_waits.open.get() + 1);
                hook_waits.started.set(hook_waits.started.get() + 1);
            } else if phase == "end" {
                hook_waits.open.set(hook_waits.open.get().saturating_sub(1));
                if hook_waits.open.get() == 0 {
                    hook_waits.idle.notify_waiters();
                }
            }
            let event = format!("ui/wait-{emit_phase}");
            async move {
                k.emit(&event, MultiValue::from_vec(vec![info])).await;
                Ok(())
            }
        })?;
        ui.raw_set("_wait_hook", hook)?;
        // Synchronous counter release for Lua `__close` (which cannot yield when a coroutine is
        // dropped): `UiWaits::until_idle()` sees `open == 0` immediately even if `ui/wait-end`
        // event dispatch is spawned separately.
        let close_waits = self.waits.clone();
        let close = lua.create_function(move |_, ()| {
            close_waits.open.set(close_waits.open.get().saturating_sub(1));
            if close_waits.open.get() == 0 {
                close_waits.idle.notify_waiters();
            }
            Ok(())
        })?;
        ui.raw_set("_wait_close", close)?;
        Ok(())
    }
}
