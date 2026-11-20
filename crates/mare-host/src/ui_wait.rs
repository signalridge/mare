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

pub(crate) fn service_table_for_kernel(kernel: &mare_kernel::Kernel, name: &str) -> Option<Table> {
    match kernel.service(name) {
        Some(Value::Table(t)) => Some(t),
        _ => None,
    }
}

fn active_session_id(kernel: &mare_kernel::Kernel) -> Option<String> {
    let info = crate::startup::session_info_for_kernel(kernel).ok().flatten()?;
    info.get::<Option<String>>("id").ok().flatten()
}

pub(crate) fn ui_print_payload(kernel: &mare_kernel::Kernel, text: &str) -> serde_json::Value {
    ui_print_payload_with_node(kernel, text, None)
}

pub(crate) fn ui_print_payload_with_node(
    kernel: &mare_kernel::Kernel,
    text: &str,
    node: Option<serde_json::Value>,
) -> serde_json::Value {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut payload = match node {
        Some(n) => serde_json::json!({ "text": text, "lines": lines, "node": n }),
        None => serde_json::json!({ "text": text, "lines": lines }),
    };
    if let Ok(projector) = mare_binding::projection::JsonProjector::from_lua(kernel.lua()) {
        projector.project_json(&mut payload);
    }
    payload
}

pub(crate) fn mare_ui_table(lua: &mlua::Lua) -> mlua::Result<Table> {
    lua.globals().get::<Table>("mare")?.get("ui")
}

impl Host {
    /// `mare.ui.select/input/confirm` (whoever implements them) report "waiting for the user" as
    /// the public events `ui/wait-start` / `ui/wait-end` with `{kind, title}`, plus the paired
    /// `interaction/requested` / `interaction/resolved` observation events and `ui/print`.
    pub(crate) fn install_wait_hook(&self) -> Result<()> {
        let lua = self.lua();
        let ui: Table = mare_ui_table(lua)?;
        let k = self.kernel.clone();
        let hook_waits = self.waits.clone();
        let hook = lua.create_async_function(move |_, (phase, info, interaction): (String, Value, Value)| {
            let k = k.clone();
            let is_print = phase == "print";
            let print_payload = if is_print {
                info.as_string().and_then(|s| s.to_str().ok().map(|v| ui_print_payload(&k, &v)))
            } else {
                None
            };
            let emit_phase = if phase == "end_emit" { "end" } else { phase.as_str() };
            if !is_print {
                if phase == "start" {
                    hook_waits.open.set(hook_waits.open.get() + 1);
                    hook_waits.started.set(hook_waits.started.get() + 1);
                } else if phase == "end" {
                    hook_waits.open.set(hook_waits.open.get().saturating_sub(1));
                    if hook_waits.open.get() == 0 {
                        hook_waits.idle.notify_waiters();
                    }
                }
                if let Value::Table(ref it) = interaction
                    && it.get::<Option<String>>("session_id").ok().flatten().is_none()
                    && let Some(sid) = active_session_id(&k)
                {
                    let _ = it.set("session_id", sid);
                }
            }
            let event = format!("ui/wait-{emit_phase}");
            let is_start = emit_phase == "start";
            async move {
                if is_print {
                    if let Some(payload) = print_payload {
                        k.emit_json("ui/print", payload).await;
                    }
                    return Ok(());
                }
                k.emit(&event, MultiValue::from_vec(vec![info])).await;
                if matches!(interaction, Value::Table(_)) {
                    let args = MultiValue::from_vec(vec![interaction]);
                    if is_start {
                        k.emit("interaction/requested", args).await;
                    } else {
                        k.emit("interaction/resolved", args).await;
                    }
                }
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
