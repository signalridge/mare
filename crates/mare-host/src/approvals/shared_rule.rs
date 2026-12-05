//! A shared "always allow" rule escalates every sub-agent whose configuration layers match
//! its parent's: a prefix `Allow` match skips approval and runs with `bypass_sandbox`, except where
//! the policy restricts reads — then it stays sandboxed.
//!
//! In mare the child shares its parent's rules when it runs with the parent's permission
//! configuration: no spawn-time `config.plugins.permissions`. The parent's own `permissions`
//! plugin then judges the child's call by its configured and remembered rules
//! (`permissions.rule_verdict`, its session-only rules excluded); a rule allow lifts the child's
//! inherited ceiling for that one call to the sandbox the rule grants (the rule's scope, as for
//! the main agent), host-side, so nothing in the child VM can grant itself one. A child with
//! spawn-time permission rules stays capped. Under a ceiling that restricts reads the lift still
//! widens what the rule grants (network, writable roots) but stays sandboxed with those reads
//! denied (`mare_binding::deny_read`, applied to every call's effective policy). Deny rules keep
//! blocking: the child's own vote and the parent's judgement both refuse a forbidden command.
//!
//! The same judgement resolves a child's queued approval request without a dialog once a rule
//! (saved by an earlier answer, for instance) covers it: evaluated like a fresh call, so a deny
//! rule refuses it and a read restriction keeps it sandboxed (no blanket "same action, approve
//! the rest" shortcut).

use std::path::{Path, PathBuf};

use mlua::{Function, Lua, Table, Value};
use serde_json::Value as J;
use tokio::sync::{mpsc, oneshot};

use crate::Host;
use crate::approvals::child_events::ChildEvent;
use mare_shared::lua::{json_to_lua_lossless, lua_to_json};

/// A child's question to its parent: what do your rules alone decide about this call?
pub struct RuleCheck {
    pub call: J,
    pub info: J,
    /// `{decision = "allow", sandbox}` | `{decision = "deny", reason}` | null (no rule decides)
    pub reply: oneshot::Sender<J>,
}

/// Does a child spawned with `spec` share its parent's permission configuration?
pub(crate) fn shares_parent_rules(spec: &J) -> bool {
    spec.get("config")
        .and_then(|c| c.get(mare_shared::PLUGINS_KEY))
        .and_then(|p| p.get(mare_shared::PERMISSIONS_SERVICE_NAME))
        .is_none()
}

pub(crate) fn permissions_service(kernel: &mare_kernel::Kernel) -> Option<Table> {
    crate::ui_wait::service_table_for_kernel(kernel, mare_shared::PERMISSIONS_SERVICE_NAME)
}

/// Parent side: the parent's `permissions` plugin judges the call by its rules.
/// Returns `Ok(None)` when no rule decides (or permissions is not loaded), and `Err` if
/// rule evaluation fails so callers fail closed.
pub(crate) fn validate_access(host: &Host, call: &J, info: &J) -> Result<(), String> {
    validate_access_lua(host.lua(), call, info)
}

/// The same check at the instant a one-time approval rule is consumed.
pub(crate) fn validate_access_lua(lua: &Lua, call: &J, info: &J) -> Result<(), String> {
    let access = call.get("access").and_then(J::as_object).ok_or("missing frozen access")?;
    let state = access.get("state").and_then(J::as_str).ok_or("missing access state")?;
    let info_state = info.get("access_state").and_then(J::as_str).ok_or("missing access state in policy info")?;
    if state != info_state
        || info.get("access_version") != info.get("tool_version")
        || info.get("tool_version").is_none()
        || call.get("snapshot").and_then(J::as_str).is_none_or(str::is_empty)
        || call.get("approval_key").and_then(J::as_str).is_none_or(str::is_empty)
    {
        return Err("frozen access binding changed".into());
    }
    match state {
        "declared" if access.get("entries").is_some_and(J::is_array) && access.get("entries") == info.get("access") => {
            for entry in access["entries"].as_array().ok_or("invalid access list")? {
                let logical = entry.get("logical").and_then(J::as_str).ok_or("missing logical path")?;
                let physical = entry.get("physical").and_then(J::as_str).ok_or("missing physical path")?;
                let identity = entry.get("identity").and_then(J::as_str).ok_or("missing path identity")?;
                let current = mare_binding::fs::resolve_policy_path(lua, Path::new(logical))
                    .map_err(|_| "child access path cannot be resolved")?;
                if current.logical != Path::new(logical)
                    || current.physical != Path::new(physical)
                    || mare_store::file_identity(&current.existing_ancestor).as_deref() != Some(identity)
                {
                    return Err("child access path changed".into());
                }
            }
        }
        "unknown" if access.get("entries").is_none() && info.get("access").is_none_or(J::is_null) => {}
        _ => return Err("frozen access declaration is invalid or changed".into()),
    }
    Ok(())
}

async fn call_permissions(host: &Host, method: &str, call: &J, info: &J) -> Result<Option<J>, String> {
    validate_access(host, call, info)?;
    let Some(svc) = permissions_service(&host.kernel) else {
        return Ok(None);
    };
    let lua = host.lua();
    let f: Function = svc.get(method).map_err(|e| format!("missing {method}: {e}"))?;
    let call_lua = json_to_lua_lossless(lua, call).map_err(|e| e.to_string())?;
    let info_lua = json_to_lua_lossless(lua, info).map_err(|e| e.to_string())?;
    let v: Value = f.call_async((svc, call_lua, info_lua)).await.map_err(|e| e.to_string())?;
    if v.is_nil() {
        return Ok(None);
    }
    Ok(Some(lua_to_json(lua, v).map_err(|e| e.to_string())?))
}

pub(crate) async fn evaluate(host: &Host, call: &J, info: &J) -> Result<Option<J>, String> {
    let Some(v) = call_permissions(host, "rule_verdict", call, info).await? else {
        return Ok(None);
    };
    match v.get("decision").and_then(|d| d.as_str()) {
        Some("allow" | "deny") => Ok(Some(v)),
        Some("ask") => Ok(None),
        _ => Err("unexpected permission rule verdict".into()),
    }
}

/// Parent side, a child's approval request: resolved by the parent's rules like a fresh call
/// (allow: no dialog, `rule_lift` carries the sandbox for the child's host; deny: refused), or
/// `Ok(None)` to ask as usual, or `Err` if the parent rule check failed.
pub(crate) async fn resolve_request(host: &Host, shares: bool, call: &J, info: &J) -> Result<Option<J>, String> {
    if !shares {
        return Ok(None);
    }
    let Some(v) = evaluate(host, call, info).await? else {
        return Ok(None);
    };
    Ok(Some(match v["decision"].as_str() {
        Some("allow") => serde_json::json!({ "decision": "allow", "grant": "allow",
            "reason": "allowed by a permission rule", "rule_lift": v.get("sandbox").cloned().unwrap_or(J::Null) }),
        _ => serde_json::json!({ "decision": "deny",
            "reason": v.get("reason").and_then(|r| r.as_str()).unwrap_or("forbidden by a permission rule") }),
    }))
}

fn has_non_empty_increment(v: &J) -> bool {
    let Some(inc) = v.get("increment").and_then(J::as_object) else {
        return false;
    };
    inc.get("read").and_then(J::as_array).is_some_and(|a| !a.is_empty())
        || inc.get("write").and_then(J::as_array).is_some_and(|a| !a.is_empty())
        || inc.get("network") == Some(&J::Bool(true))
        || inc.get("network").and_then(J::as_array).is_some_and(|a| !a.is_empty())
}

/// Returns true when the host's live or inherited approval policy is `"untrusted"` and applies
/// to this tool call (matching `approvals.lua`: non-read or unconfined operations require review).
/// Fails closed (`true`) if the `approvals` service cannot report its inheritance list.
pub(crate) fn untrusted_requires_review(approvals: &Table, info: &J) -> bool {
    let untrusted_applies =
        info.get("side_effect").and_then(J::as_str) != Some("read") || info.get("unconfined") == Some(&J::Bool(true));
    if !untrusted_applies {
        return false;
    }
    let Ok(f) = approvals.get::<Function>("inheritance") else {
        return true;
    };
    let Ok(list) = f.call::<Table>(approvals.clone()) else {
        return true;
    };
    list.sequence_values::<Value>().any(|v| match v {
        Ok(Value::String(s)) => s.as_bytes() == b"untrusted",
        Err(_) => true,
        _ => false,
    })
}

/// Parent side: check whether the parent's current live permission preset already allows an
/// unpinned child's request (without prompting). Dangerous commands, explicit `prompt` rules,
/// and parent-local session caches/grants still return `Ok(None)` so they ask normally;
/// `forbidden` rules still return `deny`.
pub(crate) async fn resolve_parent_preset(host: &Host, call: &J, info: &J) -> Result<Option<J>, String> {
    let Some(v) = call_permissions(host, "check", call, info).await? else {
        return Ok(None);
    };
    let lua = host.lua();
    match v.get("decision").and_then(J::as_str) {
        Some("deny") => Ok(Some(serde_json::json!({
            "decision": "deny",
            "reason": v.get("reason").and_then(J::as_str).unwrap_or("forbidden by parent permission policy"),
        }))),
        Some("allow") => {
            if v.get("own_rule").and_then(J::as_bool) == Some(true)
                || matches!(v.get("basis").and_then(J::as_str), Some("session approval" | "approved scope"))
                || has_non_empty_increment(&v)
            {
                return Ok(None);
            }
            let lift_spec = match v.get("sandbox") {
                Some(spec) if !spec.is_null() && *spec != J::Bool(false) => spec.clone(),
                _ => match mare_binding::ossandbox::current(lua) {
                    None => serde_json::json!("danger-full-access"),
                    Some(policy) => {
                        let tbl = policy.to_lua(lua).map_err(|e| e.to_string())?;
                        lua_to_json(lua, Value::Table(tbl)).map_err(|e| e.to_string())?
                    }
                },
            };
            let mut out = serde_json::json!({
                "decision": "allow",
                "grant": "allow",
                "reason": "allowed by parent permission preset",
                "rule_lift": lift_spec,
            });
            if call.pointer("/arguments/additional_permissions").is_some() {
                let scope = call
                    .pointer("/arguments/scope")
                    .and_then(J::as_str)
                    .filter(|s| *s == mare_shared::SESSION_SCOPE || *s == "turn")
                    .unwrap_or("turn");
                out["scope"] = scope.into();
                if scope == mare_shared::SESSION_SCOPE {
                    out["grant"] = "allow_session".into();
                }
            }
            Ok(Some(out))
        }
        Some("ask") => Ok(None),
        _ => Err("unexpected parent permission preset verdict".into()),
    }
}

/// Child side: lift the inherited ceiling for this one call to the sandbox a parent rule grants
/// (`spec`: a sandbox spec, `"danger-full-access"` = unconfined; `false` / null = none). Under a
/// ceiling that restricts reads the call still runs sandboxed with them:
/// `mare_binding::deny_read::keep`.
pub(crate) fn lift(lua: &Lua, call: &J, spec: &J) -> mlua::Result<bool> {
    let (Some(key), Some(id)) =
        (call.get("approval_key").and_then(|k| k.as_str()), call.get("id").and_then(|i| i.as_str()))
    else {
        return Ok(false);
    };
    if spec.is_null() || *spec == J::Bool(false) {
        return Ok(false);
    }
    let cwd = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<String>("cwd"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    let policy = mare_binding::ossandbox::Policy::from_lua(lua, &json_to_lua_lossless(lua, spec)?, &cwd)?;
    mare_binding::ossandbox::lift_ceiling(lua, Some(id), key, policy);
    Ok(true)
}

/// Child side: `mare.subagent.rule_lift(call, info) -> bool`, called by the tools service for a
/// call the child's own vote allowed with a per-call sandbox: asks the parent and lifts the
/// ceiling for this call when a parent rule allows it.
pub(crate) fn install(lua: &Lua, tx: mpsc::UnboundedSender<ChildEvent>) -> mlua::Result<()> {
    let f =
        mare_shared::lua::reg::async_fn(lua, "mare.subagent.rule_lift", move |lua, (call, info): (Value, Value)| {
            let tx = tx.clone();
            async move {
                let call = lua_to_json(&lua, call)?;
                let info = lua_to_json(&lua, info)?;
                let (reply, rx) = oneshot::channel();
                let check = RuleCheck { call: call.clone(), info, reply };
                if tx.send(ChildEvent::RuleCheck(Box::new(check))).is_err() {
                    return Ok(false);
                }
                match rx.await {
                    Ok(v) if v.get("decision").and_then(|d| d.as_str()) == Some("allow") => {
                        lift(&lua, &call, v.get("sandbox").unwrap_or(&J::Null))
                    }
                    _ => Ok(false),
                }
            }
        })?;
    crate::agent::subagent_table(lua)?.set("rule_lift", f)
}

/// Child side: `mare.subagent.sensitive_suppressed() -> bool`, called by `permissions.sensitive`
/// inside child VMs so read-only subagents (like `explore`, `plan`, `/review`) dynamically follow
/// the root session's live preset (`full-access` or explicitly disabled `permissions`) while
/// keeping their own read-only sandbox and write/danger/rule prompts intact.
pub(crate) fn install_sensitive_suppressed(lua: &Lua, tx: mpsc::UnboundedSender<ChildEvent>) -> mlua::Result<()> {
    let f = mare_shared::lua::reg::async_fn(lua, "mare.subagent.sensitive_suppressed", move |_, ()| {
        let tx = tx.clone();
        async move {
            let (reply, rx) = oneshot::channel();
            if tx.send(ChildEvent::SensitiveSuppressed(reply)).is_err() {
                return Ok(false);
            }
            let suppressed = tokio::time::timeout(std::time::Duration::from_secs(2), rx).await;
            Ok(matches!(suppressed, Ok(Ok(true))))
        }
    })?;
    crate::agent::subagent_table(lua)?.set("sensitive_suppressed", f)
}

/// Root side: returns `true` when the root session currently suppresses credential path reminders
/// (live `full-access` preset or `like = "full-access"` custom preset, or `permissions` explicitly
/// disabled in config with no active host OS sandbox). Fails closed (`false`) on error or reload.
pub(crate) async fn root_sensitive_suppressed(host: &Host) -> bool {
    if let Some(svc) = permissions_service(&host.kernel) {
        let Ok(preset_fn) = svc.get::<Function>("preset") else {
            return false;
        };
        let Ok(preset) = preset_fn.call_async::<String>(svc.clone()).await else {
            return false;
        };
        if preset == "full-access" {
            return true;
        }
        if let Ok(describe_fn) = svc.get::<Function>("describe")
            && let Ok(Value::Table(desc)) = describe_fn.call_async::<Value>((svc, preset)).await
            && desc.get::<Option<String>>("like").ok().flatten().as_deref() == Some("full-access")
        {
            return true;
        }
        return false;
    }
    let explicit_disabled = host
        .lua()
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<Table>("config"))
        .and_then(|c| c.get::<Table>(mare_shared::PLUGINS_KEY))
        .and_then(|p| p.get::<Table>(mare_shared::PERMISSIONS_SERVICE_NAME))
        .and_then(|perm| perm.get::<Option<bool>>("enabled"))
        .is_ok_and(|v| v == Some(false));
    explicit_disabled && mare_binding::ossandbox::current(host.lua()).is_none()
}

/// Intermediate child side: returns `true` only if this child may forward a grandchild's
/// `SensitiveSuppressed` query to its parent (`full-access`/`read-only` preset without an explicit
/// `sensitive.enabled = true`, or explicitly disabled `permissions` with no active host OS sandbox).
/// Any intermediate child narrowed to `"auto"`, `"custom"`, etc. stops inheritance here (`false`).
pub(crate) async fn intermediate_sensitive_suppression_allowed(host: &Host) -> bool {
    let lua = host.lua();
    if let Ok(mare) = lua.globals().get::<Table>("mare") {
        let explicit_enabled = mare
            .get::<Table>("config")
            .and_then(|c| c.get::<Table>(mare_shared::PLUGINS_KEY))
            .and_then(|p| p.get::<Table>(mare_shared::PERMISSIONS_SERVICE_NAME))
            .and_then(|perm| perm.get::<Table>("sensitive"))
            .and_then(|sens| sens.get::<Option<bool>>("enabled"))
            .is_ok_and(|v| v == Some(true));
        if explicit_enabled
            && let Ok(srcs_fn) = mare.get::<Function>("config_sources")
            && let Ok(srcs) = srcs_fn.call::<Table>(())
            && let Ok(Some(src)) = srcs.get::<Option<Table>>("plugins.permissions.sensitive.enabled")
            && src.get::<Option<String>>("layer").ok().flatten().as_deref() != Some("default")
        {
            return false;
        }
    }
    if let Some(svc) = permissions_service(&host.kernel) {
        let Ok(preset_fn) = svc.get::<Function>("preset") else {
            return false;
        };
        let Ok(preset) = preset_fn.call_async::<String>(svc.clone()).await else {
            return false;
        };
        if matches!(preset.as_str(), "full-access" | "read-only") {
            return true;
        }
        if let Ok(describe_fn) = svc.get::<Function>("describe")
            && let Ok(Value::Table(desc)) = describe_fn.call_async::<Value>((svc, preset)).await
            && matches!(desc.get::<Option<String>>("like").ok().flatten().as_deref(), Some("full-access" | "read-only"))
        {
            return true;
        }
        return false;
    }
    let explicit_disabled = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<Table>("config"))
        .and_then(|c| c.get::<Table>(mare_shared::PLUGINS_KEY))
        .and_then(|p| p.get::<Table>(mare_shared::PERMISSIONS_SERVICE_NAME))
        .and_then(|perm| perm.get::<Option<bool>>("enabled"))
        .is_ok_and(|v| v == Some(false));
    explicit_disabled && mare_binding::ossandbox::current(lua).is_none()
}
