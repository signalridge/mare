use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua_lossless_bounded, strict_lua_to_json_bounded};
use mlua::{Lua, MultiValue, Table, Value};
use tokio_util::sync::CancellationToken;

/// Projected runtime-only fields and table identities captured before converting an event's
/// table argument to strict JSON, so a hook's JSON return value can restore runtime fields
/// and preserve Lua table identity for unchanged `model` / `tools` declarations.
pub struct ProjectedTable {
    fields: Vec<(&'static str, Value)>,
    model: Option<(Value, serde_json::Value)>,
    tools: Vec<(Value, serde_json::Value)>,
}

/// Event arguments projected to strict JSON alongside any extracted cancellation token and
/// runtime-only table metadata needed to restore a hook's return value.
pub struct ProjectedEventArgs {
    pub json_args: Vec<serde_json::Value>,
    pub cancel_token: Option<CancellationToken>,
    first_table: Option<ProjectedTable>,
}

fn is_task_token(value: &Value) -> bool {
    matches!(value, Value::UserData(ud) if ud.borrow::<mare_shared::lua::Token>().is_ok())
}

fn is_runtime_field(key: &str, value: &Value) -> bool {
    match key {
        "cancel" => is_task_token(value),
        "_rebuild_tool_declarations" | "on_attempt" => matches!(value, Value::Function(_)),
        _ => false,
    }
}

fn collect_runtime_fields(table: &Table) -> mlua::Result<Vec<(&'static str, Value)>> {
    let mut fields = Vec::new();
    for key in ["cancel", "_rebuild_tool_declarations", "on_attempt"] {
        let value: Value = table.raw_get(key)?;
        if is_runtime_field(key, &value) {
            fields.push((key, value));
        }
    }
    Ok(fields)
}

/// Project runtime-only fields (`cancel` token, `_rebuild_tool_declarations` function) out of a
/// Lua value before strict bounded JSON conversion. Any other function, userdata, or unsupported
/// metatable is rejected by `strict_lua_to_json_bounded`.
pub(crate) fn project_value_for_strict_json(
    lua: &Lua,
    value: Value,
    max_nodes: usize,
) -> mlua::Result<(serde_json::Value, Option<ProjectedTable>)> {
    match value {
        Value::Nil => Ok((serde_json::Value::Null, None)),
        Value::Table(table) if table.metatable().is_none() => {
            let fields = collect_runtime_fields(&table)?;
            let orig_model = table.raw_get::<Value>("model")?;
            let orig_tools = table.raw_get::<Value>("tools")?;
            let json = if fields.is_empty() {
                strict_lua_to_json_bounded(lua, Value::Table(table), max_nodes)?
            } else {
                let copy = lua.create_table()?;
                for pair in table.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    if let Value::String(ref s) = k
                        && let Ok(key) = s.to_str()
                        && fields.iter().any(|(name, _)| *name == &*key)
                    {
                        continue;
                    }
                    copy.raw_set(k, v)?;
                }
                strict_lua_to_json_bounded(lua, Value::Table(copy), max_nodes)?
            };
            let model = match (orig_model, json.get("model")) {
                (orig @ Value::Table(_), Some(model_json)) => Some((orig, model_json.clone())),
                _ => None,
            };
            let mut tools = Vec::new();
            if let (Value::Table(tools_table), Some(serde_json::Value::Array(tools_json))) =
                (orig_tools, json.get("tools"))
            {
                for (idx, tool_json) in tools_json.iter().enumerate() {
                    if let Ok(orig_tool @ Value::Table(_)) = tools_table.raw_get::<Value>(idx + 1) {
                        tools.push((orig_tool, tool_json.clone()));
                    }
                }
            }
            let projected = if fields.is_empty() && model.is_none() && tools.is_empty() {
                None
            } else {
                Some(ProjectedTable { fields, model, tools })
            };
            Ok((json, projected))
        }
        other => Ok((strict_lua_to_json_bounded(lua, other, max_nodes)?, None)),
    }
}

/// Project the first argument of a tapped event to strict bounded JSON using the unified
/// runtime-only field rules and full history node budget.
pub(crate) fn project_tap_arg(lua: &Lua, args: &MultiValue) -> mlua::Result<serde_json::Value> {
    match args.iter().next() {
        None | Some(Value::Nil) => Ok(serde_json::Value::Null),
        Some(value) => project_value_for_strict_json(lua, value.clone(), HISTORY_LOSSLESS_MAX_NODES).map(|(j, _)| j),
    }
}

/// Project event arguments to strict bounded JSON for RPC hooks and subagent bridges.
/// Handles `tool/approval`'s optional 4th cancellation token argument as well as runtime-only
/// fields on event tables.
pub fn project_event_args(lua: &Lua, event: &str, args: MultiValue) -> mlua::Result<ProjectedEventArgs> {
    let mut values: Vec<Value> = args.into_iter().collect();
    let mut cancel_token = None;
    if event == "tool/approval" {
        if values.len() > 4 {
            return Err(mlua::Error::runtime("tool/approval accepts at most 4 arguments"));
        }
        if values.len() == 4 {
            let cancel = values.pop().unwrap();
            match cancel {
                Value::Nil => {}
                Value::UserData(ud) => match ud.borrow::<mare_shared::lua::Token>() {
                    Ok(token) => cancel_token = Some(token.0.clone()),
                    Err(_) => return Err(mlua::Error::runtime("tool/approval 4th argument must be nil or task token")),
                },
                _ => return Err(mlua::Error::runtime("tool/approval 4th argument must be nil or task token")),
            }
        }
    }
    let mut json_args = Vec::with_capacity(values.len());
    let mut first_table = None;
    for (idx, value) in values.into_iter().enumerate() {
        let (json, projected) = project_value_for_strict_json(lua, value, HISTORY_LOSSLESS_MAX_NODES)?;
        if idx == 0 {
            first_table = projected;
        }
        json_args.push(json);
    }
    Ok(ProjectedEventArgs { json_args, cancel_token, first_table })
}

/// Restore a hook's JSON return value back to Lua using lossless bounded conversion, reattaching
/// projected runtime-only fields and preserving the original `model` table identity when the
/// returned `model` JSON is unchanged.
pub fn restore_event_result(
    lua: &Lua,
    projected: &ProjectedEventArgs,
    returned: &serde_json::Value,
) -> mlua::Result<Value> {
    if returned.is_null() {
        return Ok(Value::Nil);
    }
    let value = json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)?;
    if let Some(pt) = &projected.first_table
        && let Value::Table(ref ret_table) = value
    {
        if !pt.fields.is_empty() && ret_table.metatable().is_some() {
            return Err(mlua::Error::runtime("hook return value cannot replace runtime-field object with an array"));
        }
        for (key, orig_val) in &pt.fields {
            if !matches!(ret_table.raw_get::<Value>(*key)?, Value::Nil) {
                return Err(mlua::Error::runtime(format!(
                    "hook return value cannot overwrite runtime-only field `{key}`"
                )));
            }
            ret_table.raw_set(*key, orig_val.clone())?;
        }
        if let Some((orig_model_val, orig_model_json)) = &pt.model
            && returned.get("model") == Some(orig_model_json)
        {
            ret_table.raw_set("model", orig_model_val.clone())?;
        }
        if !pt.tools.is_empty()
            && let Some(serde_json::Value::Array(ret_tools_json)) = returned.get("tools")
            && let Value::Table(ret_tools_table) = ret_table.raw_get::<Value>("tools")?
        {
            for (idx, ret_tool_json) in ret_tools_json.iter().enumerate() {
                if let Some((orig_tool_val, _)) =
                    pt.tools.iter().find(|(_, orig_tool_json)| orig_tool_json == ret_tool_json)
                {
                    ret_tools_table.raw_set(idx + 1, orig_tool_val.clone())?;
                }
            }
        }
    }
    Ok(value)
}
