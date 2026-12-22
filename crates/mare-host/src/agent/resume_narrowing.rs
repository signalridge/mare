//! The per-start narrowing a child keeps across resumes. An in-memory resume reuses the start
//! spec; a resume from the transcript on disk rebuilds the spec, so the narrowing the caller
//! applied at start (read-only permission and preset, approval policy and ceilings, tool
//! allowlist and ceiling) is saved in the child header and put back from there.

use serde_json::{Map, Value};

const KEYS: [&str; 6] =
    ["tools", "tool_ceiling_denied", "permission", "permission_ceiling", "approval_policy", "approval_policy_ceilings"];

/// The narrowing fields of a start spec (before inheritance), or `None` when it has none.
pub(crate) fn capture(raw_spec: &Value) -> Option<Value> {
    let mut out = Map::new();
    for key in KEYS {
        if let Some(v) = raw_spec.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(perm) = raw_spec.pointer("/config/plugins/permissions").filter(|v| v.is_object()) {
        out.insert("config".into(), serde_json::json!({ "plugins": { "permissions": perm } }));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// Put saved narrowing back into a spec rebuilt from disk, as the start spec had it.
pub(crate) fn restore(raw_spec: &mut Value, saved: &Value) {
    let (Some(spec), Some(saved)) = (raw_spec.as_object_mut(), saved.as_object()) else {
        return;
    };
    for key in KEYS {
        if let Some(v) = saved.get(key).filter(|v| !v.is_null()) {
            spec.insert(key.into(), v.clone());
        }
    }
    if let Some(perm) = saved.get("config").and_then(|c| c.pointer("/plugins/permissions")).filter(|v| v.is_object()) {
        spec.insert("config".into(), serde_json::json!({ "plugins": { "permissions": perm } }));
    }
}
