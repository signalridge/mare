//! Contract-selected event codecs for LLM request and model descriptor payloads.
//!
//! Keeps LLM model parameter-rule projection, boolean wire map projection, unchanged model/tool
//! descriptor identity restoration, and lossy model rejection inside `mare-plugin` while
//! `mare-kernel` stays generic.

use std::sync::Arc;

use mare_kernel::contracts::EventProjection;
use mare_kernel::{
    EventCodec, Kernel, ProjectedEventArgs, ProjectedTokens, copy_table_with_overrides, extract_cancel_arg,
    restore_declared_token_fields, strip_declared_token_fields,
};
use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua_lossless_bounded, strict_lua_to_json_bounded};
use mare_shared::schema::json_equal;
use mlua::{Lua, LuaSerdeExt, MultiValue, Table, Value};

const LOSSY_MODEL: &str = "hook return value changed a model whose parameter rules hold functions: \
                           the functions cannot be sent to the hook, so its change cannot be merged; \
                           return the model unchanged";

struct LlmSavedTable {
    tokens: ProjectedTokens,
    model: Option<(Value, serde_json::Value, bool)>,
    whole_model: Option<(Value, serde_json::Value, bool)>,
    tools: Vec<(Value, serde_json::Value)>,
}

/// Event codec registered by the LLM/request domain for typed model, tool descriptor, and token
/// projection across tap, RPC hooks, ACP, and child bridges.
#[derive(Clone, Copy)]
struct LlmEventCodec {
    model_field: bool,
    tools_field: bool,
    whole_model: bool,
}

/// Register built-in LLM event codecs (`"llm/request"`, `"llm/model_field"`, `"llm/model"`) on
/// `kernel`.
pub fn install_event_codecs(kernel: &Kernel) {
    kernel.register_event_codec(
        "llm/request",
        Arc::new(LlmEventCodec { model_field: true, tools_field: true, whole_model: false }),
    );
    kernel.register_event_codec(
        "llm/model_field",
        Arc::new(LlmEventCodec { model_field: true, tools_field: false, whole_model: false }),
    );
    kernel.register_event_codec(
        "llm/model",
        Arc::new(LlmEventCodec { model_field: false, tools_field: false, whole_model: true }),
    );
}

fn is_bool_wire_key(key: &Value) -> bool {
    match key {
        Value::Boolean(_) => true,
        Value::String(s) => s.to_str().is_ok_and(|k| k == "true" || k == "false"),
        _ => false,
    }
}

fn project_bool_wire_map(lua: &Lua, map: &Table) -> mlua::Result<Option<Table>> {
    if map.metatable().is_some() {
        return Ok(None);
    }
    let mut changed = false;
    let mut bool_keys = [false; 2];
    for pair in map.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if let Value::Boolean(b) = k {
            bool_keys[usize::from(b)] = true;
            changed = true;
        } else if is_bool_wire_key(&k) && matches!(v, Value::Function(_)) {
            changed = true;
        }
    }
    if !changed {
        return Ok(None);
    }
    let copy = lua.create_table()?;
    for pair in map.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if is_bool_wire_key(&k) && matches!(v, Value::Function(_)) {
            continue;
        }
        match k {
            Value::Boolean(b) => copy.raw_set(if b { "true" } else { "false" }, v)?,
            Value::String(ref s)
                if s.to_str().is_ok_and(|k| bool_keys[usize::from(k == "true")] && (k == "true" || k == "false")) => {}
            k => copy.raw_set(k, v)?,
        }
    }
    Ok(Some(copy))
}

fn project_wire_table(lua: &Lua, wire: &Table, allow_bool_map: bool) -> mlua::Result<Option<Table>> {
    if wire.metatable().is_some() {
        return Ok(None);
    }
    let mut overrides: Vec<(String, Option<Value>)> = Vec::new();
    for pair in wire.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let Value::String(ref s) = k else {
            continue;
        };
        let Ok(route) = s.to_str() else {
            continue;
        };
        if matches!(v, Value::Function(_)) {
            overrides.push((route.to_string(), None));
        } else if allow_bool_map
            && let Value::Table(ref bool_map) = v
            && let Some(projected) = project_bool_wire_map(lua, bool_map)?
        {
            overrides.push((route.to_string(), Some(Value::Table(projected))));
        }
    }
    if overrides.is_empty() {
        return Ok(None);
    }
    copy_table_with_overrides(lua, wire, None, |k, v| {
        if let Value::String(s) = k
            && let Ok(route) = s.to_str()
            && let Some((_, replacement)) = overrides.iter().find(|(name, _)| name == &*route)
        {
            return Ok(replacement.clone());
        }
        Ok(Some(v))
    })
    .map(Some)
}

fn project_options_table(lua: &Lua, options: &Table) -> mlua::Result<Option<Table>> {
    let mt = match options.metatable() {
        None => None,
        Some(mt) if mt == lua.array_metatable() => Some(mt),
        Some(_) => return Ok(None),
    };
    let mut updates: Vec<(usize, Table)> = Vec::new();
    for pair in options.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let (Value::Integer(idx), Value::Table(opt_table)) = (k, v) else {
            continue;
        };
        if opt_table.metatable().is_some() {
            continue;
        }
        if let Value::Table(opt_wire) = opt_table.raw_get::<Value>("wire")?
            && let Some(projected_wire) = project_wire_table(lua, &opt_wire, false)?
        {
            let projected_opt = copy_table_with_overrides(lua, &opt_table, None, |ok, ov| {
                if let Value::String(s) = ok
                    && s.to_str().is_ok_and(|name| name == "wire")
                {
                    return Ok(Some(Value::Table(projected_wire.clone())));
                }
                Ok(Some(ov))
            })?;
            updates.push((idx as usize, projected_opt));
        }
    }
    if updates.is_empty() {
        return Ok(None);
    }
    copy_table_with_overrides(lua, options, mt, |k, v| {
        if let Value::Integer(idx) = k
            && let Some((_, updated)) = updates.iter().find(|(i, _)| *i == *idx as usize)
        {
            return Ok(Some(Value::Table(updated.clone())));
        }
        Ok(Some(v))
    })
    .map(Some)
}

fn project_param_def_table(lua: &Lua, def: &Table) -> mlua::Result<Option<Table>> {
    if def.metatable().is_some() {
        return Ok(None);
    }
    let projected_wire = match def.raw_get::<Value>("wire")? {
        Value::Table(wire) => project_wire_table(lua, &wire, true)?,
        _ => None,
    };
    let projected_options = match def.raw_get::<Value>(mare_shared::OPTIONS_KEY)? {
        Value::Table(options) => project_options_table(lua, &options)?,
        _ => None,
    };
    if projected_wire.is_none() && projected_options.is_none() {
        return Ok(None);
    }
    copy_table_with_overrides(lua, def, None, |k, v| {
        if let Value::String(s) = k
            && let Ok(name) = s.to_str()
        {
            if name == "wire"
                && let Some(ref w) = projected_wire
            {
                return Ok(Some(Value::Table(w.clone())));
            }
            if name == mare_shared::OPTIONS_KEY
                && let Some(ref o) = projected_options
            {
                return Ok(Some(Value::Table(o.clone())));
            }
        }
        Ok(Some(v))
    })
    .map(Some)
}

fn param_rules_hold_functions(model: &Table) -> mlua::Result<bool> {
    fn wire_holds(wire: &Table) -> mlua::Result<bool> {
        for pair in wire.pairs::<Value, Value>() {
            match pair?.1 {
                Value::Function(_) => return Ok(true),
                Value::Table(map) => {
                    for entry in map.pairs::<Value, Value>() {
                        if matches!(entry?.1, Value::Function(_)) {
                            return Ok(true);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    }
    let Value::Table(params) = model.raw_get::<Value>("params")? else { return Ok(false) };
    for pair in params.pairs::<Value, Value>() {
        let Value::Table(def) = pair?.1 else { continue };
        if let Value::Table(wire) = def.raw_get::<Value>("wire")?
            && wire_holds(&wire)?
        {
            return Ok(true);
        }
        if let Value::Table(options) = def.raw_get::<Value>(mare_shared::OPTIONS_KEY)? {
            for opt in options.pairs::<Value, Value>() {
                if let Value::Table(opt) = opt?.1
                    && let Value::Table(wire) = opt.raw_get::<Value>("wire")?
                    && wire_holds(&wire)?
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn project_model_table(lua: &Lua, model: &Table) -> mlua::Result<Option<Table>> {
    if model.metatable().is_some() {
        return Ok(None);
    }
    let Value::Table(params) = model.raw_get::<Value>("params")? else {
        return Ok(None);
    };
    if params.metatable().is_some() {
        return Ok(None);
    }
    let mut updated_params: Vec<(String, Table)> = Vec::new();
    for pair in params.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let (Value::String(s), Value::Table(def)) = (k, v) else {
            continue;
        };
        let Ok(name) = s.to_str() else {
            continue;
        };
        if let Some(projected_def) = project_param_def_table(lua, &def)? {
            updated_params.push((name.to_string(), projected_def));
        }
    }
    if updated_params.is_empty() {
        return Ok(None);
    }
    let projected_params = copy_table_with_overrides(lua, &params, None, |k, v| {
        if let Value::String(s) = k
            && let Ok(name) = s.to_str()
            && let Some((_, updated)) = updated_params.iter().find(|(n, _)| n == &*name)
        {
            return Ok(Some(Value::Table(updated.clone())));
        }
        Ok(Some(v))
    })?;
    copy_table_with_overrides(lua, model, None, |k, v| {
        if let Value::String(s) = k
            && s.to_str().is_ok_and(|name| name == "params")
        {
            return Ok(Some(Value::Table(projected_params.clone())));
        }
        Ok(Some(v))
    })
    .map(Some)
}

impl LlmEventCodec {
    fn project_value(
        &self,
        lua: &Lua,
        value: Value,
        projection: &EventProjection,
        max_nodes: usize,
    ) -> mlua::Result<(serde_json::Value, Option<LlmSavedTable>)> {
        match value {
            Value::Nil => Ok((serde_json::Value::Null, None)),
            Value::Table(table) if table.metatable().is_none() => {
                if self.whole_model {
                    let projected = project_model_table(lua, &table)?;
                    let lossy = param_rules_hold_functions(&table)?;
                    let json =
                        strict_lua_to_json_bounded(lua, Value::Table(projected.unwrap_or(table.clone())), max_nodes)?;
                    let saved = Some(LlmSavedTable {
                        tokens: ProjectedTokens::default(),
                        model: None,
                        whole_model: Some((Value::Table(table), json.clone(), lossy)),
                        tools: Vec::new(),
                    });
                    return Ok((json, saved));
                }

                let (token_copy, tokens) = strip_declared_token_fields(lua, &table, &projection.token_fields)?;
                let base_table = token_copy.as_ref().unwrap_or(&table);

                let mut orig_model: Option<(Value, bool)> = None;
                let mut projected_model: Option<Table> = None;
                if self.model_field
                    && let Value::Table(model_table) = base_table.raw_get::<Value>("model")?
                {
                    let proj = project_model_table(lua, &model_table)?;
                    let lossy = if proj.is_some() { param_rules_hold_functions(&model_table)? } else { false };
                    projected_model = proj;
                    orig_model = Some((Value::Table(model_table), lossy));
                }

                let orig_tools: Option<Table> = if self.tools_field {
                    match base_table.raw_get::<Value>(mare_shared::TOOLS_KEY)? {
                        Value::Table(tools_table) => Some(tools_table),
                        _ => None,
                    }
                } else {
                    None
                };

                let target_table = if let Some(proj_model) = projected_model {
                    copy_table_with_overrides(lua, base_table, None, |k, v| {
                        if let Value::String(s) = k
                            && s.to_str().is_ok_and(|name| name == "model")
                        {
                            return Ok(Some(Value::Table(proj_model.clone())));
                        }
                        Ok(Some(v))
                    })?
                } else {
                    base_table.clone()
                };

                let json = strict_lua_to_json_bounded(lua, Value::Table(target_table), max_nodes)?;

                let model = orig_model
                    .and_then(|(orig, lossy)| json.get("model").map(|model_json| (orig, model_json.clone(), lossy)));
                let mut tools = Vec::new();
                if let Some(tools_table) = orig_tools
                    && let Some(serde_json::Value::Array(tools_json)) = json.get(mare_shared::TOOLS_KEY)
                {
                    for (idx, tool_json) in tools_json.iter().enumerate() {
                        if let Ok(orig_tool @ Value::Table(_)) = tools_table.raw_get::<Value>(idx + 1) {
                            tools.push((orig_tool, tool_json.clone()));
                        }
                    }
                }

                let saved = if tokens.is_empty() && model.is_none() && tools.is_empty() {
                    None
                } else {
                    Some(LlmSavedTable { tokens, model, whole_model: None, tools })
                };
                Ok((json, saved))
            }
            other => Ok((strict_lua_to_json_bounded(lua, other, max_nodes)?, None)),
        }
    }
}

impl EventCodec for LlmEventCodec {
    fn project_args(
        self: Arc<Self>,
        lua: &Lua,
        projection: &EventProjection,
        args: MultiValue,
        max_nodes: usize,
    ) -> mlua::Result<ProjectedEventArgs> {
        let mut values: Vec<Value> = args.into_iter().collect();
        let cancel_token = extract_cancel_arg(&mut values, projection.cancel_arg)?;
        let mut json_args = Vec::with_capacity(values.len());
        let mut first_saved = None;
        for (idx, value) in values.into_iter().enumerate() {
            let (json, saved) = self.project_value(lua, value, projection, max_nodes)?;
            if idx == 0 {
                first_saved = saved;
            }
            json_args.push(json);
        }
        Ok(ProjectedEventArgs::with_codec(json_args, cancel_token, self, first_saved))
    }

    fn project_tap_arg(
        &self,
        lua: &Lua,
        projection: &EventProjection,
        args: &MultiValue,
        max_nodes: usize,
    ) -> mlua::Result<serde_json::Value> {
        match args.iter().next() {
            None | Some(Value::Nil) => Ok(serde_json::Value::Null),
            Some(value) => self.project_value(lua, value.clone(), projection, max_nodes).map(|(j, _)| j),
        }
    }

    fn restore(&self, lua: &Lua, saved: &ProjectedEventArgs, returned: &serde_json::Value) -> mlua::Result<Value> {
        if returned.is_null() {
            return Ok(Value::Nil);
        }
        let saved_state = saved.codec_state::<Option<LlmSavedTable>>().and_then(|s| s.as_ref());
        if let Some(st) = saved_state {
            if let Some((original, sent, lossy)) = &st.whole_model {
                if json_equal(returned, sent) {
                    return Ok(original.clone());
                }
                if *lossy {
                    return Err(mlua::Error::runtime(LOSSY_MODEL));
                }
            }
            if st.model.as_ref().is_some_and(|(_, _, lossy)| *lossy) && !returned.is_object() {
                return Err(mlua::Error::runtime(LOSSY_MODEL));
            }
        }
        let value = json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)?;
        if let Some(st) = saved_state
            && let Value::Table(ref ret_table) = value
        {
            restore_declared_token_fields(ret_table, &st.tokens)?;
            if let Some((orig_model_val, orig_model_json, model_lossy)) = &st.model {
                if returned.get("model").is_some_and(|model| json_equal(model, orig_model_json)) {
                    ret_table.raw_set("model", orig_model_val.clone())?;
                } else if *model_lossy {
                    return Err(mlua::Error::runtime(LOSSY_MODEL));
                }
            }
            if !st.tools.is_empty()
                && let Some(serde_json::Value::Array(ret_tools_json)) = returned.get(mare_shared::TOOLS_KEY)
                && let Value::Table(ret_tools_table) = ret_table.raw_get::<Value>(mare_shared::TOOLS_KEY)?
            {
                for (idx, ret_tool_json) in ret_tools_json.iter().enumerate() {
                    if let Some((orig_tool_val, _)) =
                        st.tools.iter().find(|(_, orig_tool_json)| json_equal(orig_tool_json, ret_tool_json))
                    {
                        ret_tools_table.raw_set(idx + 1, orig_tool_val.clone())?;
                    }
                }
            }
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mare_kernel::{project_event_args, restore_event_result};

    fn setup_kernel(contracts_lua: &'static str) -> Kernel {
        let lua = Lua::new();
        let k = Kernel::new(lua, serde_json::json!({})).unwrap();
        let source = mare_kernel::PluginSource {
            name_hint: "llm-probe".into(),
            origin: mare_kernel::Origin::Builtin,
            path: None,
            code: Some(contracts_lua.as_bytes()),
        };
        let def = k.load_def(&source).unwrap();
        k.set_defs(vec![def]);
        install_event_codecs(&k);
        k
    }

    #[test]
    fn projects_supported_model_param_functions_and_restores_identity() {
        let k = setup_kernel(
            r#"return {
                name = "llm-probe",
                contracts = {
                    request = {
                        methods = {},
                        events = {
                            build = {
                                doc = "build",
                                mode = "waterfall",
                                expose = "lua",
                                projection = { codec = "llm/request", token_fields = { "cancel" } },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                        },
                    },
                },
                apply = function() end,
            }"#,
        );
        let lua = k.lua();
        let tok = mare_shared::lua::Token(tokio_util::sync::CancellationToken::new());
        lua.globals().set("tok", tok).unwrap();
        let req: Table = lua
            .load(
                r#"return {
                    cancel = tok,
                    model = {
                        id = "m",
                        provider = "p",
                        params = {
                            custom = { wire = { responses = function(r) r.x = 1 end } },
                            mode = { options = { { name = "fast", wire = { chat = function(r) r.y = 2 end } } } },
                            flag = { wire = { responses = { [true] = function(r) r.z = 3 end, ["false"] = "off" } } },
                        },
                    },
                    tools = { { name = "echo" } },
                }"#,
            )
            .eval()
            .unwrap();
        let orig_model_ptr = req.get::<Table>("model").unwrap().to_pointer();
        let orig_tool_ptr = req.get::<Table>("tools").unwrap().get::<Table>(1).unwrap().to_pointer();

        let projected =
            project_event_args(lua, "request/build", MultiValue::from_vec(vec![Value::Table(req)])).unwrap();
        assert!(projected.json_args[0].get("cancel").is_none());
        assert_eq!(
            projected.json_args[0]["model"]["params"]["flag"]["wire"]["responses"],
            serde_json::json!({ "false": "off" })
        );

        let Value::Table(restored) = restore_event_result(lua, &projected, &projected.json_args[0]).unwrap() else {
            panic!("expected table");
        };
        assert_eq!(restored.get::<Table>("model").unwrap().to_pointer(), orig_model_ptr);
        assert_eq!(restored.get::<Table>("tools").unwrap().get::<Table>(1).unwrap().to_pointer(), orig_tool_ptr);
        assert!(mare_kernel::is_task_token(&restored.get::<Value>("cancel").unwrap()));

        // Editing a lossy model fails closed instead of silently losing functions.
        let mut mutated = projected.json_args[0].clone();
        mutated["model"]["id"] = serde_json::json!("other");
        let err = restore_event_result(lua, &projected, &mutated).unwrap_err().to_string();
        assert!(err.contains("functions"), "{err}");

        // Scalar replacement of a request holding a lossy model is also refused.
        let err = restore_event_result(lua, &projected, &serde_json::json!("scalar")).unwrap_err().to_string();
        assert!(err.contains("functions"), "{err}");
    }

    #[test]
    fn explicit_whole_model_codec_has_no_shape_sniffing_on_request_build() {
        let k = setup_kernel(
            r#"return {
                name = "llm-probe",
                contracts = {
                    request = {
                        methods = {},
                        events = {
                            build = {
                                doc = "build",
                                mode = "waterfall",
                                expose = "lua",
                                projection = { codec = "llm/request", token_fields = { "cancel" } },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                            ["model-step"] = {
                                doc = "whole model waterfall",
                                mode = "waterfall",
                                expose = "lua",
                                projection = { codec = "llm/model" },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                        },
                    },
                },
                apply = function() end,
            }"#,
        );
        let lua = k.lua();
        let model: Table = lua
            .load(
                r#"return {
                    id = "m",
                    provider = "p",
                    params = { custom = { wire = { responses = function() end } } },
                }"#,
            )
            .eval()
            .unwrap();
        let orig_ptr = model.to_pointer();

        // Explicit whole-model contract round-trips the model table cleanly and refuses edits.
        let projected =
            project_event_args(lua, "request/model-step", MultiValue::from_vec(vec![Value::Table(model.clone())]))
                .unwrap();
        let Value::Table(back) = restore_event_result(lua, &projected, &projected.json_args[0]).unwrap() else {
            panic!("table");
        };
        assert_eq!(back.to_pointer(), orig_ptr);
        let mut renamed = projected.json_args[0].clone();
        renamed["id"] = serde_json::json!("changed");
        assert!(restore_event_result(lua, &projected, &renamed).unwrap_err().to_string().contains("functions"));

        // `request/build` (`llm/request`) must NOT infer `model` shape when given a bare model table!
        let err = project_event_args(lua, "request/build", MultiValue::from_vec(vec![Value::Table(model)]))
            .err()
            .expect("bare model with functions must fail request/build strict JSON")
            .to_string();
        assert!(err.contains("unsupported JSON value"), "{err}");
    }

    #[test]
    fn rejects_unsupported_functions_and_allows_non_lossy_model_edits() {
        let k = setup_kernel(
            r#"return {
                name = "llm-probe",
                contracts = {
                    request = {
                        methods = {},
                        events = {
                            build = {
                                doc = "build",
                                mode = "waterfall",
                                expose = "lua",
                                projection = { codec = "llm/request" },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                        },
                    },
                },
                apply = function() end,
            }"#,
        );
        let lua = k.lua();

        for bad in [
            "return { model = { id = 'm', provider = 'p', transform = function() end } }",
            "return { model = { id = 'm', provider = 'p', params = { x = { validator = function() end } } } }",
            "return { custom_fn = function() end }",
        ] {
            let req: Table = lua.load(bad).eval().unwrap();
            let err = project_event_args(lua, "request/build", MultiValue::from_vec(vec![Value::Table(req)]))
                .err()
                .expect("expected strict failure")
                .to_string();
            assert!(err.contains("unsupported JSON value"), "{bad}: {err}");
        }

        // Bool wire map without functions: projected bool keys allow non-lossy edits.
        let req: Table = lua
            .load("return { model = { id = 'm', provider = 'p', params = { f = { wire = { r = { [true] = 'on' } } } } } }")
            .eval()
            .unwrap();
        let projected =
            project_event_args(lua, "request/build", MultiValue::from_vec(vec![Value::Table(req)])).unwrap();
        let mut renamed = projected.json_args[0].clone();
        renamed["model"]["id"] = serde_json::json!("renamed");
        let Value::Table(back) = restore_event_result(lua, &projected, &renamed).unwrap() else {
            panic!("table");
        };
        assert_eq!(back.get::<Table>("model").unwrap().get::<String>("id").unwrap(), "renamed");
    }

    #[test]
    fn whole_model_codec_preserves_identity_for_non_lossy_and_bool_wire_map_models() {
        let k = setup_kernel(
            r#"return {
                name = "llm-probe",
                contracts = {
                    request = {
                        methods = {},
                        events = {
                            ["model-step"] = {
                                doc = "whole model",
                                mode = "waterfall",
                                expose = "lua",
                                projection = { codec = "llm/model" },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                        },
                    },
                },
                apply = function() end,
            }"#,
        );
        let lua = k.lua();

        for script in [
            "return { id = 'plain', provider = 'p', max_output = 4096 }",
            "return { id = 'bool-map', provider = 'p', params = { r = { wire = { route = { [true] = 'on', [false] = 'off' } } } } }",
        ] {
            let model: Table = lua.load(script).eval().unwrap();
            let orig_ptr = model.to_pointer();
            let projected =
                project_event_args(lua, "request/model-step", MultiValue::from_vec(vec![Value::Table(model)])).unwrap();
            let Value::Table(back) = restore_event_result(lua, &projected, &projected.json_args[0]).unwrap() else {
                panic!("table");
            };
            assert_eq!(back.to_pointer(), orig_ptr, "unchanged whole_model must preserve table identity: {script}");
        }

        // Non-lossy whole-model edits are still allowed cleanly.
        let model: Table = lua.load("return { id = 'editable', provider = 'p', max_output = 1024 }").eval().unwrap();
        let projected =
            project_event_args(lua, "request/model-step", MultiValue::from_vec(vec![Value::Table(model)])).unwrap();
        let mut edited = projected.json_args[0].clone();
        edited["max_output"] = serde_json::json!(2048);
        let Value::Table(back) = restore_event_result(lua, &projected, &edited).unwrap() else {
            panic!("table");
        };
        assert_eq!(back.get::<i64>("max_output").unwrap(), 2048);
    }
}
