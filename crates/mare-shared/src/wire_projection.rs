//! Zero-overhead out-of-process wire projection hook stored in Lua `app_data`.
//!
//! Populated once by `mare_binding::projection::install` and read by core out-of-process
//! exit points (`encode_wire_event`, `service_rpc`, RPC `Conn::send`, `proc_rpc`, `headless`).
//! When no sensitive values have ever been registered in the VM, `has_entries` is `false` so
//! callers skip locking and JSON traversal completely.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use mlua::Lua;
use serde_json::Value;

type JsonProjectFn = Arc<dyn Fn(&mut Value) + Send + Sync>;
type StrProjectFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
type BytesProjectFn = Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

/// VM-local hook registered by `mare-binding` and invoked by kernel/CLI out-of-process boundaries.
#[derive(Clone)]
pub struct WireProjector {
    has_entries: Arc<AtomicBool>,
    json_fn: JsonProjectFn,
    str_fn: StrProjectFn,
    bytes_fn: BytesProjectFn,
}

impl WireProjector {
    pub fn new(
        has_entries: Arc<AtomicBool>,
        json_fn: JsonProjectFn,
        str_fn: StrProjectFn,
        bytes_fn: BytesProjectFn,
    ) -> Self {
        Self { has_entries, json_fn, str_fn, bytes_fn }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.has_entries.load(Ordering::Acquire)
    }

    pub fn project_json(&self, value: &mut Value) {
        if self.is_active() {
            (self.json_fn)(value);
        }
    }

    pub fn project_str(&self, input: &str) -> String {
        if self.is_active() { (self.str_fn)(input) } else { input.to_owned() }
    }

    pub fn project_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        if self.is_active() { (self.bytes_fn)(bytes) } else { bytes.to_vec() }
    }
}

/// Register the VM-local wire projector hook in `lua.app_data`.
pub fn install(lua: &Lua, projector: WireProjector) {
    lua.set_app_data(projector);
}

/// Clone the VM's projector handle (preserving the zero-cost `is_active` atomic flag).
pub fn hook(lua: &Lua) -> Option<WireProjector> {
    lua.app_data_ref::<WireProjector>().map(|p| (*p).clone())
}

/// Return the VM's projector only when sensitive entries are registered; `None` otherwise.
#[inline]
pub fn active_projector(lua: &Lua) -> Option<WireProjector> {
    lua.app_data_ref::<WireProjector>().and_then(|p| p.is_active().then(|| (*p).clone()))
}

/// Project `value` in place if sensitive entries exist in `lua`, or return without locking.
#[inline]
pub fn project_json(lua: &Lua, value: &mut Value) {
    if let Some(p) = active_projector(lua) {
        p.project_json(value);
    }
}

/// Project `input` if sensitive entries exist in `lua`, returning a fresh string when active.
pub fn project_str(lua: &Lua, input: &str) -> String {
    match active_projector(lua) {
        Some(p) => p.project_str(input),
        None => input.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_and_active_wire_projector_hooks_behave_as_expected() {
        let lua = Lua::new();
        assert!(hook(&lua).is_none());
        assert!(active_projector(&lua).is_none());
        let mut plain = serde_json::json!({ "text": "raw" });
        project_json(&lua, &mut plain);
        assert_eq!(plain["text"], "raw");
        assert_eq!(project_str(&lua, "raw"), "raw");

        let flag = Arc::new(AtomicBool::new(false));
        let proj = WireProjector::new(
            Arc::clone(&flag),
            Arc::new(|v| {
                if let Some(s) = v.get("text").and_then(Value::as_str).map(str::to_owned) {
                    v["text"] = Value::String(s.replace("SEC", "[REDACTED]"));
                }
            }),
            Arc::new(|s| s.replace("SEC", "[REDACTED]")),
            Arc::new(|b| String::from_utf8_lossy(b).replace("SEC", "[REDACTED]").into_bytes()),
        );
        install(&lua, proj.clone());
        assert!(hook(&lua).is_some());
        assert!(active_projector(&lua).is_none());
        assert_eq!(proj.project_bytes(b"SEC"), b"SEC");

        flag.store(true, Ordering::Release);
        assert!(active_projector(&lua).is_some());
        let mut msg = serde_json::json!({ "text": "keep SEC" });
        project_json(&lua, &mut msg);
        assert_eq!(msg["text"], "keep [REDACTED]");
        assert_eq!(project_str(&lua, "keep SEC"), "keep [REDACTED]");
        assert_eq!(proj.project_bytes(b"keep SEC"), b"keep [REDACTED]");
    }
}
