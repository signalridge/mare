//! A sub-agent's model parameters (SPEC §3.3.2 模型参数): the parent's parameter rules travel
//! to the child VM with their Lua functions, and the selections the child starts with (the
//! agent layer) come from the parent's session and `spawn{params=}`.
//!
//! Rules are config, so the child holds the same ones (dsh creates children in the owner's
//! context, `subagent/src/manager.ts:851`; Codex rebuilds the child config from the same layers,
//! `core/src/agent/role.rs:168-200`); only selections cross as values (dsh
//! `subagent/src/child-agent.ts:98-119`).

use mare_shared::carry::Carried;
use mare_shared::lua::{json_to_lua, lua_to_json};
use mlua::{Function, Lua, Table, Value};

use crate::agent::ParentHost;

/// Replace the JSON copies of `param_rules` and `models.*.params` (functions dropped) with ones
/// whose functions are carried to the child; [`Carried::install`] rebuilds them there.
pub(crate) fn carry_param_rules(
    lua: &Lua,
    parent_config: Option<Value>,
    config: &mut serde_json::Value,
) -> mlua::Result<Carried> {
    let mut carried = Carried::default();
    let Some(Value::Table(c)) = parent_config else { return Ok(carried) };
    if let Value::Table(rules) = c.get::<Value>("param_rules")? {
        config["param_rules"] = carried.config_to_json(lua, Value::Table(rules))?;
    }
    if let Value::Table(models) = c.get::<Value>("models")? {
        for kv in models.pairs::<Value, Value>() {
            let (Value::String(name), Value::Table(m)) = kv? else { continue };
            let name = name.to_str()?.to_string();
            if let Value::Table(params) = m.get::<Value>("params")?
                && let Some(entry) = config.get_mut("models").and_then(|ms| ms.get_mut(&name))
                && entry.is_object()
            {
                entry["params"] = carried.config_to_json(lua, Value::Table(params))?;
            }
        }
    }
    for p in &carried.problems {
        tracing::warn!("sub-agent: parameter mapping not carried ({p})");
    }
    Ok(carried)
}

/// The child's agent-layer selections (`spec.params`, read by the child's llm as
/// `mare.args.params`): what the parent's `llm:spawn_params(model)` hands down (its session's
/// values when the child runs on the parent's current model), then `spawn{effort=}`, then
/// `spawn{params=}`. Without an `llm` service offering `spawn_params` only the explicit ones.
pub(crate) fn inherit_params(lua: &Lua, spec: &mut serde_json::Value, config: &serde_json::Value) {
    let mut params = parent_selection(lua, config.get("model")).unwrap_or_else(|| serde_json::json!({}));
    if let Some(e) = spec.get("effort").filter(|e| e.is_string()) {
        params["effort"] = e.clone();
    }
    if let Some(serde_json::Value::Object(own)) = spec.get("params") {
        for (k, v) in own {
            params[k] = v.clone();
        }
    }
    if params.as_object().is_some_and(|o| !o.is_empty()) {
        spec["params"] = params;
    }
}

fn parent_selection(lua: &Lua, model: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let host = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())?;
    let svc: Table = host.service_table("llm")?;
    let f: Function = svc.get("spawn_params").ok()?;
    let model = model.map(|m| json_to_lua(lua, m)).transpose().ok()?.unwrap_or(Value::Nil);
    let r: Value = f.call((svc, Value::Nil, model)).ok()?;
    lua_to_json(lua, r).ok().filter(|v| v.is_object())
}
