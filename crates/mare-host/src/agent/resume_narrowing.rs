//! The per-start narrowing a child keeps across resumes. An in-memory resume reuses the start
//! spec; a resume from the transcript on disk rebuilds the spec, so the narrowing the caller
//! applied at start (read-only permission and preset, approval policy and ceilings, tool
//! allowlist and ceiling, skills selection) is saved in the child header and put back from there.
//! `narrow_resume_spec_from_opts` then narrows the resumed spec further by the caller's resume
//! opts (tool allowlist intersection, denied-tool union, read-only permission and ceiling,
//! approval policy and ceilings, read-only permissions config).

use serde_json::{Map, Value};

const KEYS: [&str; 7] = [
    "tools",
    "tool_ceiling_denied",
    "permission",
    "permission_ceiling",
    "approval_policy",
    "approval_policy_ceilings",
    "skills",
];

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

pub(super) fn narrow_resume_spec_from_opts(raw_spec: &mut serde_json::Value, opts: &serde_json::Value) {
    let Some(spec_obj) = raw_spec.as_object_mut() else {
        return;
    };
    if let Some(opts_tools) = opts.get(crate::frontend::TOOLS).and_then(serde_json::Value::as_array) {
        let allowed: std::collections::HashSet<&str> =
            opts_tools.iter().filter_map(serde_json::Value::as_str).collect();
        let next = match spec_obj.get(crate::frontend::TOOLS).and_then(serde_json::Value::as_array) {
            Some(prev) => prev
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|name| allowed.contains(*name))
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            None => allowed.into_iter().map(str::to_owned).collect::<Vec<_>>(),
        };
        spec_obj.insert(crate::frontend::TOOLS.into(), serde_json::json!(next));
    }
    if let Some(opts_denied) = opts.get("tool_ceiling_denied").and_then(serde_json::Value::as_array) {
        let mut denied: Vec<String> = spec_obj
            .get("tool_ceiling_denied")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        let mut seen: std::collections::HashSet<String> = denied.iter().cloned().collect();
        for name in opts_denied.iter().filter_map(serde_json::Value::as_str) {
            if seen.insert(name.to_owned()) {
                denied.push(name.to_owned());
            }
        }
        spec_obj.insert("tool_ceiling_denied".into(), serde_json::json!(denied));
    }
    if opts.get("permission").and_then(serde_json::Value::as_str) == Some("read-only") {
        spec_obj.insert("permission".into(), serde_json::json!("read-only"));
    }
    if opts.get("permission_ceiling").and_then(serde_json::Value::as_str) == Some("read-only") {
        spec_obj.insert("permission_ceiling".into(), serde_json::json!("read-only"));
    }
    if let Some(opts_ceilings) = opts.get("approval_policy_ceilings").and_then(serde_json::Value::as_array) {
        let mut ceilings: Vec<serde_json::Value> =
            spec_obj.get("approval_policy_ceilings").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        for item in opts_ceilings {
            if !ceilings.contains(item) {
                ceilings.push(item.clone());
            }
        }
        spec_obj.insert("approval_policy_ceilings".into(), serde_json::Value::Array(ceilings));
    }
    if let Some(opts_policy) = opts.get("approval_policy").and_then(serde_json::Value::as_str) {
        match opts_policy {
            "never" => {
                spec_obj.insert("approval_policy".into(), serde_json::json!("never"));
            }
            "untrusted" => {
                let mut ceilings: Vec<serde_json::Value> = spec_obj
                    .get("approval_policy_ceilings")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let untrusted = serde_json::json!("untrusted");
                if !ceilings.contains(&untrusted) {
                    ceilings.push(untrusted);
                }
                spec_obj.insert("approval_policy_ceilings".into(), serde_json::Value::Array(ceilings));
            }
            _ => {}
        }
    }
    if let Some(ceilings) = spec_obj.get("approval_policy_ceilings").and_then(serde_json::Value::as_array) {
        if ceilings.iter().any(|v| v.as_str() == Some("never")) {
            spec_obj.insert("approval_policy".into(), serde_json::json!("never"));
        } else if ceilings.iter().any(|v| v.as_str() == Some("untrusted"))
            && spec_obj.get("approval_policy").and_then(serde_json::Value::as_str) == Some("ask")
        {
            spec_obj.insert("approval_policy".into(), serde_json::json!("untrusted"));
        }
    }
    if let Some(perm_cfg) = opts.pointer("/config/plugins/permissions")
        && opts.get("permission").and_then(serde_json::Value::as_str) == Some("read-only")
    {
        if !spec_obj.get("config").is_some_and(serde_json::Value::is_object) {
            spec_obj.insert("config".into(), serde_json::json!({}));
        }
        mare_config::merge_json(
            spec_obj.get_mut("config").unwrap(),
            serde_json::json!({ "plugins": { "permissions": perm_cfg } }),
        );
    }
}
