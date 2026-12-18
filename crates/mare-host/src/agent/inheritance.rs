use mlua::{Function, Lua, Table, Value};

use super::ParentHost;
use crate::child_params::{carry_param_rules, inherit_params};
use mare_binding::ossandbox::Level;
use mare_shared::lua::{lua_to_json, rt_err};

const PERMISSIONS_PLUGIN: &str = mare_shared::PERMISSIONS_SERVICE_NAME;
type PermissionRank = (u8, u8);

fn level_rank(level: Level) -> u8 {
    match level {
        Level::ReadOnly => 1,
        Level::WorkspaceWrite => 2,
        Level::FullAccess => 3,
    }
}

fn within(rank: PermissionRank, limit: PermissionRank) -> bool {
    rank.0 <= limit.0 && rank.1 <= limit.1
}

struct ParentPermissions {
    preset: String,
    names: Vec<String>,
    service: Table,
    describe: Function,
}

impl ParentPermissions {
    fn describe_rank_inner(&self, name: &str, follow_like: bool) -> Option<(String, PermissionRank)> {
        let d: Option<Table> = self.describe.call((self.service.clone(), name)).ok()?;
        let d = d?;
        let canonical = d.get::<Option<String>>("name").ok().flatten().unwrap_or_else(|| name.to_owned());
        let level_str: String = d.get("level").ok()?;
        let level = level_rank(Level::parse(&level_str).ok()?);
        let approval = match d.get::<Option<u8>>("approval_rank").ok().flatten() {
            Some(rank) => rank,
            None => match d.get::<Option<String>>("like").ok().flatten() {
                Some(like) if follow_like && like != canonical && like != name => {
                    self.describe_rank_inner(&like, false)?.1.1
                }
                _ => level,
            },
        };
        Some((canonical, (level, approval)))
    }

    fn describe_rank(&self, name: &str) -> Option<(String, PermissionRank)> {
        self.describe_rank_inner(name, true)
    }

    fn rank(&self, name: &str) -> Option<PermissionRank> {
        self.describe_rank(name).map(|(_, r)| r)
    }
}

fn best_preset_within(parent: &ParentPermissions, top: PermissionRank) -> Option<(String, PermissionRank)> {
    let mut best: Option<(String, PermissionRank)> = None;
    for name in &parent.names {
        let Some((canonical, rank)) = parent.describe_rank(name) else {
            continue;
        };
        if within(rank, top) && best.as_ref().is_none_or(|(_, best_rank)| rank > *best_rank) {
            best = Some((canonical, rank));
        }
    }
    best
}

/// The parent's effective preset and its sandbox/approval ranks, including custom presets.
/// `None` without a `permissions` service (the plugin is disabled).
fn host_permissions(host: &crate::Host) -> Option<ParentPermissions> {
    let service = host.service_table(PERMISSIONS_PLUGIN)?;
    let preset = service.get::<Function>("preset").ok()?.call(service.clone()).ok()?;
    let names = service
        .get::<Function>("presets")
        .ok()
        .and_then(|presets| presets.call::<Vec<String>>(service.clone()).ok())
        .unwrap_or_default();
    let describe = service.get("describe").ok()?;
    Some(ParentPermissions { preset, names, service, describe })
}

fn parent_permissions(lua: &Lua) -> Option<ParentPermissions> {
    let host = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())?;
    host_permissions(&host)
}

/// Compute the active permission preset and sandbox policy ceilings currently enforced on `host`
/// so a restricted peer session load or fork cannot restore a looser preset or sandbox policy.
pub(crate) fn host_permission_ceiling(host: &crate::Host) -> (Option<String>, Option<serde_json::Value>) {
    let lua = host.lua();
    let cur_policy = mare_binding::ossandbox::enforce_ceiling(lua, mare_binding::ossandbox::current(lua));
    let policy_json = cur_policy.as_ref().and_then(|p| {
        let tbl = p.to_lua(lua).ok()?;
        lua_to_json(lua, Value::Table(tbl)).ok()
    });
    let Some(parent) = host_permissions(host) else {
        return (None, policy_json);
    };
    let sandbox_l = level_rank(cur_policy.as_ref().map_or(Level::FullAccess, |p| p.level));
    let sandbox = (sandbox_l, sandbox_l);
    let parent_cur = parent.describe_rank(&parent.preset);
    let top = parent_cur.as_ref().map_or(sandbox, |(_, r)| (sandbox.0.min(r.0), r.1));
    let chosen = parent_cur
        .filter(|(_, r)| within(*r, top))
        .or_else(|| best_preset_within(&parent, top))
        .or_else(|| parent.names.iter().filter_map(|name| parent.describe_rank(name)).min_by_key(|(_, r)| (r.1, r.0)));
    let Some((preset, preset_rank)) = chosen else {
        return (None, policy_json);
    };
    let max_level = level_rank(Level::FullAccess);
    let max_approval = parent.names.iter().filter_map(|n| parent.rank(n)).map(|(_, a)| a).max().unwrap_or(max_level);
    if policy_json.is_none() && preset_rank.0 >= max_level && preset_rank.1 >= max_approval {
        return (None, None);
    }
    (Some(preset), policy_json)
}

/// a child inherits the parent's preset as its `permission_ceiling` and may
/// only be stricter. The parent's ceiling is the stricter of its permission preset and the
/// sandbox actually in force for this call (`inherited`: the exec context / per-VM policy; a
/// "custom" preset ranks by it). A caller's own `permission_ceiling` / `permission` only narrow
/// it — never widen, never get overwritten by a looser inherited value; the child's permissions
/// plugin rejects any later switch above the ceiling.
/// When the parent has no `permissions` service, the caller's values pass through unchanged for
/// the child's permissions plugin to validate.
pub(super) fn inherit_permissions(lua: &Lua, spec: &mut serde_json::Value, inherited: Level) -> mlua::Result<()> {
    for key in ["permission_ceiling", "permission"] {
        if let Some(val) = spec.get(key)
            && !val.is_null()
            && !val.is_string()
        {
            return Err(rt_err(format!("{key} must be a string")));
        }
    }
    let Some(parent) = parent_permissions(lua) else {
        return Ok(());
    };
    let sandbox_l = level_rank(inherited);
    let sandbox = (sandbox_l, sandbox_l);
    let parent_cur = parent.describe_rank(&parent.preset);
    let top = parent_cur.as_ref().map_or(sandbox, |(_, r)| (sandbox.0.min(r.0), r.1));
    let validate_known = |key: &str| -> mlua::Result<()> {
        if let Some(val) = spec.get(key)
            && !val.is_null()
        {
            let name = val.as_str().ok_or_else(|| rt_err(format!("{key} must be a string")))?;
            if parent.describe_rank(name).is_none() {
                return Err(rt_err(format!("unknown {key}: {name}")));
            }
        }
        Ok(())
    };
    validate_known("permission_ceiling")?;
    validate_known("permission")?;
    let narrower = |key: &str, limit: PermissionRank| -> Option<(String, PermissionRank)> {
        let name = spec.get(key)?.as_str()?;
        let (canonical, r) = parent.describe_rank(name)?;
        within(r, limit).then_some((canonical, r))
    };
    let fallback =
        || parent_cur.as_ref().filter(|(_, r)| within(*r, top)).cloned().or_else(|| best_preset_within(&parent, top));
    let explicit_ceiling = spec.get("permission_ceiling").is_some_and(|v| !v.is_null());
    let (mut ceiling, crank) = narrower("permission_ceiling", top)
        .or_else(fallback)
        .ok_or_else(|| rt_err("no permission preset satisfies the inherited ceiling"))?;
    let (permission, prank) = narrower("permission", crank).unwrap_or_else(|| (ceiling.clone(), crank));
    // An explicit read-only `permission` without a looser explicit `permission_ceiling` establishes
    // a hard read-only ceiling so the child cannot widen itself back to the parent's preset.
    if !explicit_ceiling && prank == (level_rank(Level::ReadOnly), 1) {
        ceiling = permission.clone();
    }
    if !spec.is_object() {
        *spec = serde_json::json!({});
    }
    spec["permission_ceiling"] = ceiling.into();
    spec["permission"] = permission.into();
    Ok(())
}

fn is_default_source(sources: &Table, path: &str) -> bool {
    sources
        .get::<Option<Table>>(path)
        .ok()
        .flatten()
        .and_then(|src| src.get::<Option<String>>("layer").ok().flatten())
        .is_some_and(|layer| layer == "default")
}

fn strip_default_plugin_leaves(val: &mut serde_json::Value, prefix: &str, sources: &Table) -> bool {
    match val {
        serde_json::Value::Object(map) if !map.is_empty() => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                let child_path = format!("{prefix}.{k}");
                if let Some(child) = map.get_mut(&k)
                    && strip_default_plugin_leaves(child, &child_path, sources)
                {
                    map.remove(&k);
                }
            }
            map.is_empty() && is_default_source(sources, prefix)
        }
        _ => is_default_source(sources, prefix),
    }
}

fn set_plugin_config_leaf(config: &mut serde_json::Value, plugin: &str, key: &str, value: serde_json::Value) {
    if !config.is_object() {
        *config = serde_json::json!({});
    }
    let Some(root) = config.as_object_mut() else { return };
    if !root.get(mare_shared::PLUGINS_KEY).is_some_and(serde_json::Value::is_object) {
        root.insert(mare_shared::PLUGINS_KEY.into(), serde_json::json!({}));
    }
    let Some(plugins) = root.get_mut(mare_shared::PLUGINS_KEY).and_then(serde_json::Value::as_object_mut) else {
        return;
    };
    if !plugins.get(plugin).is_some_and(serde_json::Value::is_object) {
        plugins.insert(plugin.into(), serde_json::json!({}));
    }
    if let Some(own) = plugins.get_mut(plugin).and_then(serde_json::Value::as_object_mut) {
        own.insert(key.into(), value);
    }
}

pub(super) fn narrow_child_approval_policy(
    requested: Option<serde_json::Value>,
    ceilings: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let mut has_never = false;
    let mut has_untrusted = false;
    if let Some(items) = ceilings.and_then(serde_json::Value::as_array) {
        for item in items {
            if item.as_str() == Some("never") {
                has_never = true;
            } else if item.as_str() == Some("untrusted") {
                has_untrusted = true;
            }
        }
    }
    if has_never {
        return Some(serde_json::Value::String("never".into()));
    }
    if has_untrusted && requested.as_ref().is_none_or(|v| v.is_null() || v.as_str() == Some("ask")) {
        return Some(serde_json::Value::String("untrusted".into()));
    }
    requested
}

fn string_list(value: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let arr = value?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_owned());
        }
    }
    Some(out)
}

/// Narrow child tool allow/deny lists against the parent's ceilings:
/// - `tools_enabled` (allowlist): a child may only narrow (intersect), never widen or clear.
/// - `tools_excluded` / `tools_disabled` (denylists): a child inherits all parent entries (union).
fn enforce_tool_config_ceilings(
    config: &mut serde_json::Value,
    parent_enabled: Option<Vec<String>>,
    parent_excluded: Vec<String>,
    parent_disabled: Vec<String>,
) {
    if let Some(parent_allow) = parent_enabled {
        let parent_set: std::collections::HashSet<&str> = parent_allow.iter().map(String::as_str).collect();
        let next = match string_list(config.get("tools_enabled")) {
            Some(child_allow) => {
                let mut seen = std::collections::HashSet::new();
                child_allow
                    .into_iter()
                    .filter(|name| parent_set.contains(name.as_str()) && seen.insert(name.clone()))
                    .collect::<Vec<_>>()
            }
            None => parent_allow,
        };
        config["tools_enabled"] = serde_json::json!(next);
    }
    for (key, parent_deny) in [("tools_excluded", parent_excluded), ("tools_disabled", parent_disabled)] {
        if parent_deny.is_empty() {
            continue;
        }
        let mut merged = string_list(config.get(key)).unwrap_or_default();
        let mut seen: std::collections::HashSet<String> = merged.iter().cloned().collect();
        for name in parent_deny {
            if seen.insert(name.clone()) {
                merged.push(name);
            }
        }
        config[key] = serde_json::json!(merged);
    }
}

fn parent_current_model(lua: &Lua) -> Option<String> {
    let host = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())?;
    let svc = host.service_table(mare_shared::LLM_SERVICE_NAME)?;
    let current: Function = svc.get("current").ok()?;
    let model: Table = current.call(svc).ok()?;
    model.get::<String>("ref").ok().filter(|r| !r.is_empty())
}

/// Inherit the parent's config, carry param rules, overlay `spec.config`, and apply `model`/`effort`
/// plus the narrowed child permission preset and approval policy into the child's CLI config layer.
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
    if let Some(obj) = config.as_object_mut() {
        // Host-local `mare.status.hook` entries are not config options and are never inherited by children.
        obj.remove("status_hooks");
        // Drop top-level state.json runtime keys that are not declared options so they do not re-enter
        // child `cli` config validation and log `unknown option ... (cli)`.
        let declared_options = lua.globals().get::<Table>("mare").and_then(|m| m.get::<Table>("options")).ok();
        let sources = lua
            .globals()
            .get::<Table>("mare")
            .and_then(|m| m.get::<Function>("config_sources"))
            .and_then(|f| f.call::<Table>(()))
            .ok();
        if let Some(sources) = &sources {
            let state_only_keys: Vec<String> = obj
                .keys()
                .filter(|key| {
                    let is_state = sources
                        .get::<Option<Table>>(key.as_str())
                        .ok()
                        .flatten()
                        .and_then(|s| s.get::<Option<String>>("layer").ok().flatten())
                        .is_some_and(|l| l == "state");
                    let is_declared =
                        declared_options.as_ref().is_some_and(|opts| opts.contains_key(key.as_str()).unwrap_or(false));
                    is_state && !is_declared
                })
                .cloned()
                .collect();
            for key in state_only_keys {
                obj.remove(&key);
            }
            // Strip schema-defaulted `plugins.*` leaves so children re-evaluate plugin defaults on
            // their own `default` layer instead of promoting inherited defaults into `cli`.
            if let Some(plugins_val) = obj.get_mut(mare_shared::PLUGINS_KEY)
                && strip_default_plugin_leaves(plugins_val, mare_shared::PLUGINS_KEY, sources)
            {
                obj.remove(mare_shared::PLUGINS_KEY);
            }
        }
    }
    let parent_enabled = string_list(config.get("tools_enabled"));
    let parent_excluded = string_list(config.get("tools_excluded")).unwrap_or_default();
    let parent_disabled = string_list(config.get("tools_disabled")).unwrap_or_default();
    let carried = carry_param_rules(lua, parent_config, &mut config)?;
    if let Some(over) = spec.get("config").cloned().filter(|v| v.is_object()) {
        mare_config::merge_json(&mut config, over);
    }
    enforce_tool_config_ceilings(&mut config, parent_enabled, parent_excluded, parent_disabled);
    let explicit_model = spec
        .get("model")
        .and_then(serde_json::Value::as_str)
        .or_else(|| spec.get("config").and_then(|c| c.get("model")).and_then(serde_json::Value::as_str))
        .is_some();
    if !explicit_model && let Some(current_model) = parent_current_model(lua) {
        config["model"] = serde_json::Value::String(current_model);
    }
    for key in ["model", "effort"] {
        if let Some(v) = spec.get(key).and_then(|v| v.as_str()) {
            config[key] = serde_json::Value::String(v.into());
        }
    }
    if let Some(preset) = spec.get("permission").filter(|v| !v.is_null()) {
        set_plugin_config_leaf(&mut config, PERMISSIONS_PLUGIN, "preset", preset.clone());
    }
    let requested_policy = spec
        .get("approval_policy")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| config.pointer("/plugins/approvals/policy").filter(|v| !v.is_null()).cloned());
    if let Some(policy) = narrow_child_approval_policy(requested_policy, spec.get("approval_policy_ceilings")) {
        set_plugin_config_leaf(&mut config, mare_shared::APPROVALS_SERVICE_NAME, "policy", policy);
    }
    Ok((config, carried))
}

/// Pin the parent's live approval-policy ceilings, review requirement, and required services onto
/// `spec` so a child's independent approval gate cannot relax its parent's live override.
pub(super) fn inherit_approval_gates(lua: &Lua, spec: &mut serde_json::Value) -> mlua::Result<()> {
    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(approvals) = host.service_table(mare_shared::APPROVALS_SERVICE_NAME)
    {
        let policy: Function = approvals.get("inheritance")?;
        let inherited: Value = policy.call(approvals.clone())?;
        let mut ceilings = match lua_to_json(lua, inherited)? {
            serde_json::Value::Array(items) => items,
            _ => Vec::new(),
        };
        if let Some(existing) = spec.get("approval_policy_ceilings").and_then(serde_json::Value::as_array) {
            for item in existing {
                if !ceilings.contains(item) {
                    ceilings.push(item.clone());
                }
            }
        }
        spec["approval_policy_ceilings"] = serde_json::Value::Array(ceilings);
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

/// Effective sandbox policy for spawning or resyncing a child: intersects any active frozen tool
/// context with the parent VM's live policy and inherited ceiling so an in-flight tool call cannot
/// smuggle a pre-tightening sandbox to a newly created descendant.
fn effective_parent_policy(
    lua: &Lua,
    active: Option<mare_binding::ossandbox::Policy>,
) -> Option<mare_binding::ossandbox::Policy> {
    let live = mare_binding::ossandbox::enforce_ceiling(lua, mare_binding::ossandbox::current(lua));
    match (active, live) {
        (Some(a), Some(b)) => Some(a.intersect(&b)),
        (a, b) => a.or(b),
    }
}

/// Whether a child spawned with raw caller `spec` inherits the parent's live preset rather than
/// pinning an explicit permission preset, ceiling, or custom permissions plugin configuration
/// (such as built-in `explore`/`plan`, `/review`, or caller-supplied `permission = "read-only"`).
pub(super) fn inherits_parent_preset(spec: &serde_json::Value) -> bool {
    spec.get("permission").is_none_or(serde_json::Value::is_null)
        && spec.get("permission_ceiling").is_none_or(serde_json::Value::is_null)
        && crate::approvals::shared_rule::shares_parent_rules(spec)
}

/// Snapshot the parent's current live preset and sandbox policy for resynchronizing an existing
/// unpinned subagent on continuation (`steer`). Captures `child_scope.tighten_seq()` first so any
/// concurrent tightening after this snapshot rejects a stale widening.
pub(super) fn parent_permission_sync(
    lua: &Lua,
    child_scope: &crate::agent_tree::Scope,
) -> mlua::Result<crate::agent_registry::PermissionSync> {
    let expected_tighten_seq = child_scope.tighten_seq();
    let active = mare_binding::exec_ctx::active(lua)?.map(|a| a.policy);
    let parent_policy = effective_parent_policy(lua, active);
    let inherited_level = parent_policy.as_ref().map_or(Level::FullAccess, |p| p.level);
    let mut tmp = serde_json::json!({});
    inherit_permissions(lua, &mut tmp, inherited_level)?;
    let preset = tmp.get("permission").and_then(serde_json::Value::as_str).map(str::to_owned);
    Ok(crate::agent_registry::PermissionSync { preset, policy: parent_policy, expected_tighten_seq })
}

/// Apply sandbox, permission, config, approval-gate, and parameter inheritance onto `spec`.
pub(super) fn apply_inheritance(
    lua: &Lua,
    spec: &mut serde_json::Value,
    pre_await_active_policy: Option<mare_binding::ossandbox::Policy>,
) -> mlua::Result<(Option<mare_binding::ossandbox::Policy>, serde_json::Value, mare_shared::carry::Carried)> {
    // the sandbox in force for this call intersected with the parent VM's live policy/ceiling:
    // the child starts inside both and its ceiling never exceeds either.
    let parent_policy = effective_parent_policy(lua, pre_await_active_policy);
    let inherited_level = parent_policy.as_ref().map_or(Level::FullAccess, |p| p.level);
    inherit_permissions(lua, spec, inherited_level)?;
    inherit_approval_gates(lua, spec)?;
    let (config, carried) = merge_child_config(lua, spec)?;
    inherit_params(lua, spec, &config);
    Ok((parent_policy, config, carried))
}

/// Validate `spec.output_schema` if present and resolve `(history_model, history_effort)` for
/// forked or pre-populated histories.
pub(super) fn validate_and_resolve_history_model(
    lua: &Lua,
    spec: &serde_json::Value,
    seed: Option<&super::ForkSeed>,
) -> mlua::Result<(Option<String>, Option<String>)> {
    // Forked history must be priced before the child switches from its source model.
    if let Some(schema) = spec.get("output_schema").filter(|v| !v.is_null()) {
        mare_shared::schema::OutputSchema::compile(schema.clone())
            .map_err(|e| rt_err(format!("invalid output_schema: {e}")))?;
    }
    if let Some(seed) = seed {
        if let Some(effort) = seed.source_effort.as_deref()
            && effort.is_empty()
        {
            return Err(rt_err("snapshot source effort must be a non-empty string"));
        }
        if seed.messages.is_empty() {
            return Ok((None, None));
        }
        let host = lua
            .app_data_ref::<ParentHost>()
            .and_then(|p| p.0.upgrade())
            .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        let svc = host
            .service_table(mare_shared::LLM_SERVICE_NAME)
            .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        let source = seed
            .source_model
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| rt_err("cannot identify the snapshot's source model"))?;
        let resolve: Function = svc.get("resolve")?;
        let resolved: Option<Table> = resolve.call((svc, source))?;
        let model = resolved.ok_or_else(|| rt_err("snapshot source model is unavailable"))?;
        return Ok((Some(model.get::<String>("ref")?), seed.source_effort.clone()));
    }
    // This is runtime state: the parent may have selected a session-only model.
    if spec.get("messages").and_then(serde_json::Value::as_array).is_some_and(|messages| !messages.is_empty()) {
        let host = lua
            .app_data_ref::<ParentHost>()
            .and_then(|p| p.0.upgrade())
            .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        let svc = host
            .service_table(mare_shared::LLM_SERVICE_NAME)
            .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
        let current: Function = svc.get("current")?;
        let model: Table = current.call(svc)?;
        Ok((Some(model.get::<String>("ref")?), None))
    } else {
        Ok((None, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inheritance_helpers_narrow_untrusted_ceiling_initialize_non_object_config_and_reject_invalid_schema() {
        let mut cfg = serde_json::json!(null);
        set_plugin_config_leaf(&mut cfg, "permissions", "preset", serde_json::json!("auto"));
        assert_eq!(cfg["plugins"]["permissions"]["preset"], "auto");

        let narrowed =
            narrow_child_approval_policy(Some(serde_json::json!("ask")), Some(&serde_json::json!(["untrusted"])));
        assert_eq!(narrowed, Some(serde_json::json!("untrusted")));

        let narrowed_never = narrow_child_approval_policy(
            Some(serde_json::json!("ask")),
            Some(&serde_json::json!(["untrusted", "never"])),
        );
        assert_eq!(narrowed_never, Some(serde_json::json!("never")));

        let granular = serde_json::json!({ "mode": "granular", "categories": { "tool": true, "sandbox": false } });
        let preserved_granular =
            narrow_child_approval_policy(Some(granular.clone()), Some(&serde_json::json!(["untrusted"])));
        assert_eq!(preserved_granular, Some(granular.clone()));
        let narrowed_granular_never =
            narrow_child_approval_policy(Some(granular), Some(&serde_json::json!(["untrusted", "never"])));
        assert_eq!(narrowed_granular_never, Some(serde_json::json!("never")));

        let lua = Lua::new();
        let bad_schema = validate_and_resolve_history_model(
            &lua,
            &serde_json::json!({ "output_schema": { "type": "not_a_json_schema_type" } }),
            None,
        );
        assert!(bad_schema.is_err());

        let no_host = validate_and_resolve_history_model(
            &lua,
            &serde_json::json!({ "messages": [{ "role": "user", "content": "hi" }] }),
            None,
        );
        assert!(no_host.is_err());

        let bad_effort = validate_and_resolve_history_model(
            &lua,
            &serde_json::json!({}),
            Some(&super::super::ForkSeed {
                source_session_id: "p".into(),
                source_leaf_entry_id: "l".into(),
                messages: vec![serde_json::json!({"role":"user","content":"hi"})],
                completed_turn_ends: vec![],
                source_model: Some("faux/echo".into()),
                source_effort: Some(String::new()),
            }),
        );
        assert!(bad_effort.is_err());
    }
}
