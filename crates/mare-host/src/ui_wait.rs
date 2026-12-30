//! Open `mare.ui` dialog waits (`ui/wait-started` / `ui/wait-completed`), so a sub-agent's approval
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
    /// negative ids for host-initiated waits, disjoint from the Lua wrapper's positive counter
    next_host_id: std::cell::Cell<i64>,
    idle: tokio::sync::Notify,
}

impl UiWaits {
    pub(crate) fn begin(&self) {
        self.open.set(self.open.get() + 1);
        self.started.set(self.started.get() + 1);
    }

    pub(crate) fn end(&self) {
        self.open.set(self.open.get().saturating_sub(1));
        if self.open.get() == 0 {
            self.idle.notify_waiters();
        }
    }

    pub(crate) fn next_host_id(&self) -> i64 {
        let id = self.next_host_id.get().wrapping_sub(1);
        let id = if id >= 0 { -1 } else { id };
        self.next_host_id.set(id);
        id
    }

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

/// Guard for a host-initiated UI wait (such as an RPC-forwarded approval or elicitation).
/// Shares [`UiWaits`] and the `ui/wait-started` / `ui/wait-completed` events with the Lua
/// `mare.ui` wrapper; dropping the guard without [`Self::finish`] still releases the counter
/// synchronously and schedules `ui/wait-completed`.
pub struct UiWaitGuard {
    kernel: mare_kernel::Kernel,
    waits: std::rc::Rc<UiWaits>,
    wait_id: i64,
    kind: String,
    title: Option<String>,
    closed: bool,
}

impl UiWaitGuard {
    fn new(kernel: mare_kernel::Kernel, waits: std::rc::Rc<UiWaits>, kind: String, title: Option<String>) -> Self {
        let wait_id = waits.next_host_id();
        waits.begin();
        Self { kernel, waits, wait_id, kind, title, closed: false }
    }

    fn info_value(&self) -> mlua::Result<Value> {
        let t = self.kernel.lua().create_table()?;
        t.set("kind", self.kind.as_str())?;
        if let Some(title) = self.title.as_deref() {
            t.set("title", title)?;
        }
        t.set("wait_id", self.wait_id)?;
        Ok(Value::Table(t))
    }

    async fn emit_started(&self) {
        if let Ok(info) = self.info_value() {
            self.kernel.emit("ui/wait-started", MultiValue::from_vec(vec![info])).await;
        }
    }

    fn close_counter(&mut self) -> Option<mlua::Result<Value>> {
        if self.closed {
            return None;
        }
        self.closed = true;
        self.waits.end();
        Some(self.info_value())
    }

    /// End the wait and await `ui/wait-completed` before returning.
    pub async fn finish(mut self) {
        if let Some(Ok(info)) = self.close_counter() {
            self.kernel.emit("ui/wait-completed", MultiValue::from_vec(vec![info])).await;
        }
    }
}

impl Drop for UiWaitGuard {
    fn drop(&mut self) {
        if let Some(Ok(info)) = self.close_counter()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let k = self.kernel.clone();
            tokio::task::spawn_local(async move {
                k.emit("ui/wait-completed", MultiValue::from_vec(vec![info])).await;
            });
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
    info.get::<Option<String>>("session_id").ok().flatten()
}

pub(crate) fn ui_print_payload(text: &str) -> serde_json::Value {
    ui_print_payload_with_node(text, None)
}

pub(crate) fn ui_print_payload_with_node(text: &str, node: Option<serde_json::Value>) -> serde_json::Value {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    match node {
        Some(n) => serde_json::json!({ "text": text, "lines": lines, "node": n }),
        None => serde_json::json!({ "text": text, "lines": lines }),
    }
}

impl Host {
    /// Report a host-initiated wait for the user (`ui/wait-started` now, `ui/wait-completed`
    /// with the same `wait_id` on [`UiWaitGuard::finish`] or drop), sharing [`UiWaits`] with
    /// the Lua `mare.ui` wrapper.
    pub async fn begin_ui_wait(&self, kind: &str, title: Option<String>) -> UiWaitGuard {
        let guard = UiWaitGuard::new(self.kernel.clone(), self.waits.clone(), kind.to_owned(), title);
        guard.emit_started().await;
        guard
    }

    /// `mare.ui.select/input/confirm` (whoever implements them) report "waiting for the user" as
    /// the public events `ui/wait-started` / `ui/wait-completed` with `{kind, title}`, plus the paired
    /// `interaction/requested` / `interaction/resolved` observation events and `ui/print`.
    pub(crate) fn install_wait_hook(&self) -> Result<()> {
        let lua = self.lua();
        let k = self.kernel.clone();
        let hook_waits = self.waits.clone();
        let hook = mare_shared::lua::reg::internal_async_fn(
            lua,
            move |_, (phase, info, interaction): (String, Value, Value)| {
                let k = k.clone();
                let is_print = phase == "print";
                let print_payload = if is_print {
                    info.as_string().and_then(|s| s.to_str().ok().map(|v| ui_print_payload(&v)))
                } else {
                    None
                };
                let emit_phase = if phase == "end_emit" { "end" } else { phase.as_str() };
                if !is_print {
                    if phase == "start" {
                        hook_waits.begin();
                    } else if phase == "end" {
                        hook_waits.end();
                    }
                    if let Value::Table(ref it) = interaction
                        && it.get::<Option<String>>("session_id").ok().flatten().is_none()
                        && let Some(sid) = active_session_id(&k)
                    {
                        let _ = it.set("session_id", sid);
                    }
                }
                let is_start = emit_phase == "start";
                async move {
                    if is_print {
                        if let Some(payload) = print_payload {
                            k.emit_json("ui/print", payload).await;
                        }
                        return Ok(());
                    }
                    let wait_args = MultiValue::from_vec(vec![info]);
                    if is_start {
                        k.emit("ui/wait-started", wait_args).await;
                    } else {
                        k.emit("ui/wait-completed", wait_args).await;
                    }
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
            },
        )?;
        mare_shared::lua::core::ui::set_wait_hook(lua, hook)?;
        // Synchronous counter release for Lua `__close` (which cannot yield when a coroutine is
        // dropped): `UiWaits::until_idle()` sees `open == 0` immediately even if `ui/wait-end`
        // event dispatch is spawned separately.
        let close_waits = self.waits.clone();
        let close = mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
            close_waits.end();
            Ok(())
        })?;
        mare_shared::lua::core::ui::set_wait_close(lua, close)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ui_waits_until_idle_suspends_until_open_count_reaches_zero() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let waits = std::rc::Rc::new(UiWaits::default());
                waits.open.set(1);
                let w2 = waits.clone();
                let waiter = tokio::task::spawn_local(async move {
                    w2.until_idle().await;
                });
                tokio::task::yield_now().await;
                assert!(!waiter.is_finished());
                waits.open.set(0);
                waits.idle.notify_waiters();
                waiter.await.unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn ui_wait_guard_uses_negative_ids_and_closes_on_drop() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = mare_kernel::Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
                let waits = std::rc::Rc::new(UiWaits::default());
                let g1 = UiWaitGuard::new(kernel.clone(), waits.clone(), "approval".into(), Some("Allow bash?".into()));
                assert!(g1.wait_id < 0);
                assert_eq!(waits.open.get(), 1);
                assert_eq!(waits.started.get(), 1);
                let g2 = UiWaitGuard::new(kernel, waits.clone(), "approval".into(), None);
                assert!(g2.wait_id < 0 && g2.wait_id != g1.wait_id);
                assert_eq!(waits.open.get(), 2);
                assert_eq!(waits.started.get(), 2);
                drop(g1);
                assert_eq!(waits.open.get(), 1);
                g2.finish().await;
                assert_eq!(waits.open.get(), 0);
            })
            .await;
    }
}
