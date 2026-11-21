use mlua::{Function, Lua, Table, Value};

use super::ParentHost;
use crate::child_params::{carry_param_rules, inherit_params};
use mare_shared::lua::{lua_to_json, rt_err};

const LEVEL_RANK: [(&str, u8); 3] = [("read-only", 1), ("workspace-write", 2), ("danger-full-access", 3)];
type PermissionRank = (u8, u8);

fn approval_rank(name: &str) -> Option<u8> {
    match name {
        "read-only" => Some(1),
        "auto" => Some(2),
        "full-access" | "yolo" => Some(3),
        _ => None,
    }
}

fn within(rank: PermissionRank, limit: PermissionRank) -> bool {
    rank.0 <= limit.0 && rank.1 <= limit.1
}

/// The built-in presets by the sandbox level they expand to: the ranking used when the parent has
/// no `permissions` service to describe its presets.
fn builtin_rank(name: &str) -> Option<PermissionRank> {
    let level = match name {
        "read-only" => "read-only",
        "auto" => "workspace-write",
        "full-access" | "yolo" => "danger-full-access",
        _ => return None,
    };
    let level = LEVEL_RANK.iter().find(|(l, _)| *l == level).map(|(_, r)| *r)?;
    Some((level, approval_rank(name)?))
}

struct ParentPermissions {
    preset: String,
    names: Vec<String>,
    service: Table,
    describe: Function,
}

impl ParentPermissions {
    fn rank(&self, name: &str) -> Option<PermissionRank> {
        let d: Option<Table> = self.describe.call((self.service.clone(), name)).ok()?;
        let d = d?;
        let level: String = d.get("level").ok()?;
        let level = LEVEL_RANK.iter().find(|(l, _)| *l == level).map(|(_, r)| *r)?;
        let approval = match d.get::<Option<String>>("like").ok()? {
            Some(like) => approval_rank(&like)?,
            None => level,
        };
        Some((level, approval))
    }
}

/// The parent's effective preset and its sandbox/approval ranks, including custom presets.
/// `None` without a `permissions` service (the plugin is disabled).
fn parent_permissions(lua: &Lua) -> Option<ParentPermissions> {
    let host = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())?;
    let service = host.service_table("permissions")?;
    let preset = service.get::<Function>("preset").ok()?.call(service.clone()).ok()?;
    let mut names = service
        .get::<Function>("presets")
        .ok()
        .and_then(|presets| presets.call::<Vec<String>>(service.clone()).ok())
        .unwrap_or_default();
    names.sort();
    let describe = service.get("describe").ok()?;
    Some(ParentPermissions { preset, names, service, describe })
}

/// SPEC §5.9 part six: a child inherits the parent's preset as its `permission_ceiling` and may
/// only be stricter. The parent's ceiling is the stricter of its permission preset and the
/// sandbox actually in force for this call (`inherited`: the exec context / per-VM policy; a
/// "custom" preset ranks by it). A caller's own `permission_ceiling` / `permission` only narrow
/// it — never widen, never get overwritten by a looser inherited value; the child's permissions
/// plugin rejects any later switch above the ceiling.
pub(super) fn inherit_permissions(lua: &Lua, spec: &mut serde_json::Value, inherited: &str) -> mlua::Result<()> {
    let svc = parent_permissions(lua);
    let rank = |name: &str| -> Option<PermissionRank> {
        match &svc {
            Some(parent) => parent.rank(if name == "yolo" { "full-access" } else { name }),
            None => builtin_rank(name),
        }
    };
    // A narrower active sandbox limits the level, but it does not replace the parent's
    // independent approval limit. For an unrecognized/custom parent retain the previous
    // conservative builtin fallback based on the sandbox in force.
    let sandbox = builtin_rank(inherited).unwrap_or((1, 1));
    let parent = svc.as_ref().and_then(|p| rank(&p.preset).map(|r| (p.preset.clone(), r)));
    let top = parent.as_ref().map_or(sandbox, |(_, r)| (sandbox.0.min(r.0), r.1));
    let narrower = |key: &str, limit: PermissionRank| -> Option<(String, PermissionRank)> {
        let name = spec.get(key)?.as_str()?.to_string();
        let r = rank(&name)?;
        within(r, limit).then_some((name, r))
    };
    let fallback = || {
        parent.as_ref().filter(|(_, r)| within(*r, top)).cloned().or_else(|| {
            let mut candidates = vec![inherited.to_string(), "read-only".into(), "auto".into(), "full-access".into()];
            if let Some(parent) = &svc {
                candidates.extend(parent.names.iter().cloned());
            }
            candidates.into_iter().find_map(|name| rank(&name).filter(|r| within(*r, top)).map(|r| (name, r)))
        })
    };
    let (ceiling, crank) = narrower("permission_ceiling", top)
        .or_else(fallback)
        .ok_or_else(|| rt_err("no permission preset satisfies the inherited ceiling"))?;
    let permission = narrower("permission", crank).map(|(n, _)| n).unwrap_or_else(|| ceiling.clone());
    if !spec.is_object() {
        *spec = serde_json::json!({});
    }
    spec["permission_ceiling"] = ceiling.into();
    spec["permission"] = permission.into();
    Ok(())
}

/// Inherit the parent's config, carry param rules, overlay `spec.config`, and apply `model`/`effort`.
pub(super) fn merge_child_config(
    lua: &Lua,
    spec: &serde_json::Value,
) -> mlua::Result<(serde_json::Value, mare_shared::carry::Carried)> {
    let parent_config = lua.globals().get::<Table>("mare").and_then(|m| m.get::<Value>("config")).ok();
    let mut config: serde_json::Value = parent_config
        .clone()
        .and_then(|v| lua_to_json(lua, v).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let carried = carry_param_rules(lua, parent_config, &mut config)?;
    if let Some(over) = spec.get("config").cloned().filter(|v| v.is_object()) {
        mare_config::merge_json(&mut config, over);
    }
    for key in ["model", "effort"] {
        if let Some(v) = spec.get(key).and_then(|v| v.as_str()) {
            config[key] = serde_json::Value::String(v.into());
        }
    }
    Ok((config, carried))
}

/// Pin the parent's live approval-policy ceilings, review requirement, and required services onto
/// `spec` so a child's independent approval gate cannot relax its parent's live override.
pub(super) fn inherit_approval_gates(lua: &Lua, spec: &mut serde_json::Value) -> mlua::Result<()> {
    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(approvals) = host.service_table("approvals")
    {
        let policy: Function = approvals.get("inheritance")?;
        let inherited: Value = policy.call(approvals.clone())?;
        spec["approval_policy_ceilings"] = lua_to_json(lua, inherited)?;
        let required: Function = approvals.get("review_required")?;
        spec["approval_review_required"] = required.call::<bool>(approvals.clone())?.into();
        let requirements: Function = approvals.get("delegation_services")?;
        let names: Vec<String> = requirements.call(approvals)?;
        let mut inherited = lua
            .globals()
            .get::<Table>("mare")?
            .get::<Table>("args")?
            .get::<Option<Vec<String>>>("required_services")?
            .unwrap_or_default();
        inherited.extend(names);
        inherited.sort();
        inherited.dedup();
        spec["required_services"] = serde_json::json!(inherited);
    }
    Ok(())
}

/// Apply sandbox, permission, config, approval-gate, and parameter inheritance onto `spec`.
pub(super) fn apply_inheritance(
    lua: &Lua,
    spec: &mut serde_json::Value,
) -> mlua::Result<(Option<mare_binding::ossandbox::Policy>, serde_json::Value, mare_shared::carry::Carried)> {
    // the sandbox in force for this call (a tool's narrowed exec context, else this VM's own
    // policy): the child starts inside it and its ceiling never exceeds it
    let parent_policy =
        mare_binding::exec_ctx::active(lua)?.map(|a| a.policy).or_else(|| mare_binding::ossandbox::current(lua));
    let inherited_preset = match parent_policy.as_ref().map(|p| p.level) {
        Some(mare_binding::ossandbox::Level::ReadOnly) => "read-only",
        Some(mare_binding::ossandbox::Level::WorkspaceWrite) => "auto",
        _ => "full-access",
    };
    inherit_permissions(lua, spec, inherited_preset)?;
    let (config, carried) = merge_child_config(lua, spec)?;
    inherit_approval_gates(lua, spec)?;
    inherit_params(lua, spec, &config);
    Ok((parent_policy, config, carried))
}

/// Validate `spec.output_schema` if present and resolve `history_model` for forked histories.
pub(super) fn validate_and_resolve_history_model(lua: &Lua, spec: &serde_json::Value) -> mlua::Result<Option<String>> {
    // Forked history must be priced before the child switches from its source model.
    if let Some(schema) = spec.get("output_schema").filter(|v| !v.is_null()) {
        mare_shared::schema::OutputSchema::compile(schema.clone())
            .map_err(|e| rt_err(format!("invalid output_schema: {e}")))?;
    }
    // This is runtime state: the parent may have selected a session-only model.
    if spec.get("messages").and_then(serde_json::Value::as_array).is_some_and(|messages| !messages.is_empty()) {
        let host = lua
            .app_data_ref::<ParentHost>()
            .and_then(|p| p.0.upgrade())
            .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        let svc =
            host.service_table("llm").ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        if spec.get("_fork_origin").is_some() {
            if let Some(effort) = spec.get("_history_effort").filter(|value| !value.is_null())
                && effort.as_str().is_none_or(str::is_empty)
            {
                return Err(rt_err("snapshot source effort must be a non-empty string"));
            }
            let source = spec
                .get("_history_model")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| rt_err("cannot identify the snapshot's source model"))?;
            let resolve: Function = svc.get("resolve")?;
            let resolved: Option<Table> = resolve.call((svc, source))?;
            let model = resolved.ok_or_else(|| rt_err("snapshot source model is unavailable"))?;
            return Ok(Some(model.get::<String>("ref")?));
        }
        let current: Function = svc.get("current")?;
        let model: Table = current.call(svc)?;
        Ok(Some(model.get::<String>("ref")?))
    } else {
        Ok(None)
    }
}
