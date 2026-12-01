use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua_lossless_bounded, strict_lua_to_json_bounded};
use mlua::{Lua, MultiValue, Table, Value};
use tokio_util::sync::CancellationToken;

use super::contract_events::EventProjection;
use crate::{Kernel, KernelInner};

/// Generic kernel codec interface implemented by contract/domain adapters (outside `mare-kernel`)
/// that need typed projection and restoration beyond contract-declared token and cancel positions.
pub trait EventCodec: Send + Sync {
    /// Project event arguments to strict bounded JSON while saving codec-specific state for restore.
    fn project_args(
        self: Arc<Self>,
        lua: &Lua,
        projection: &EventProjection,
        args: MultiValue,
        max_nodes: usize,
    ) -> mlua::Result<ProjectedEventArgs>;

    /// Project the first argument of a tapped event to strict bounded JSON.
    fn project_tap_arg(
        &self,
        lua: &Lua,
        projection: &EventProjection,
        args: &MultiValue,
        max_nodes: usize,
    ) -> mlua::Result<serde_json::Value>;

    /// Restore a hook's JSON return value back to Lua using state saved by [`Self::project_args`].
    fn restore(&self, lua: &Lua, saved: &ProjectedEventArgs, returned: &serde_json::Value) -> mlua::Result<Value>;
}

/// Path-keyed `(path_segments, [(leaf_key, token)])` entries extracted from nested tables.
pub type NestedProjectedTokens = Vec<(Vec<String>, Vec<(String, Value)>)>;

/// Stripped contract-declared `Token` userdata fields captured before strict JSON conversion.
#[derive(Default)]
pub struct ProjectedTokens {
    /// Top-level `(key, token)` entries on the first table argument.
    pub root: Vec<(String, Value)>,
    /// Nested `(path_segments, [(leaf_key, token)])` entries on subtables of the first argument.
    pub nested: NestedProjectedTokens,
}

impl ProjectedTokens {
    pub fn is_empty(&self) -> bool {
        self.root.is_empty() && self.nested.is_empty()
    }
}

/// Event arguments projected to strict JSON alongside any extracted cancellation token and
/// contract-projected restoration metadata.
pub struct ProjectedEventArgs {
    pub json_args: Vec<serde_json::Value>,
    pub cancel_token: Option<CancellationToken>,
    tokens: Option<ProjectedTokens>,
    codec: Option<Arc<dyn EventCodec>>,
    codec_state: Option<Box<dyn Any>>,
}

impl ProjectedEventArgs {
    /// Construct projected args backed by kernel generic token restoration.
    pub fn with_tokens(
        json_args: Vec<serde_json::Value>,
        cancel_token: Option<CancellationToken>,
        tokens: Option<ProjectedTokens>,
    ) -> Self {
        Self { json_args, cancel_token, tokens, codec: None, codec_state: None }
    }

    /// Construct projected args backed by a domain [`EventCodec`].
    pub fn with_codec<S: 'static>(
        json_args: Vec<serde_json::Value>,
        cancel_token: Option<CancellationToken>,
        codec: Arc<dyn EventCodec>,
        state: S,
    ) -> Self {
        Self { json_args, cancel_token, tokens: None, codec: Some(codec), codec_state: Some(Box::new(state)) }
    }

    /// Access the saved state attached by [`Self::with_codec`].
    pub fn codec_state<S: 'static>(&self) -> Option<&S> {
        self.codec_state.as_deref().and_then(|s| s.downcast_ref::<S>())
    }
}

/// Whether `value` is a `mare.Token` userdata.
pub fn is_task_token(value: &Value) -> bool {
    matches!(value, Value::UserData(ud) if ud.borrow::<mare_shared::lua::Token>().is_ok())
}

/// Shallow-copy a Lua table while optionally omitting or overriding entries by key.
pub fn copy_table_with_overrides(
    lua: &Lua,
    table: &Table,
    metatable: Option<Table>,
    mut override_entry: impl FnMut(&Value, Value) -> mlua::Result<Option<Value>>,
) -> mlua::Result<Table> {
    let copy = lua.create_table()?;
    for pair in table.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if let Some(new_v) = override_entry(&k, v)? {
            copy.raw_set(k, new_v)?;
        }
    }
    if let Some(mt) = metatable {
        copy.set_metatable(Some(mt))?;
    }
    Ok(copy)
}

#[derive(Default)]
struct TokenNode {
    leaves: Vec<String>,
    children: BTreeMap<String, Self>,
}

impl TokenNode {
    fn insert(&mut self, segments: &[&str]) {
        match segments {
            [] => {}
            [leaf] => {
                if !self.leaves.iter().any(|existing| existing == leaf) {
                    self.leaves.push((*leaf).to_owned());
                }
            }
            [head, tail @ ..] => {
                self.children.entry((*head).to_owned()).or_default().insert(tail);
            }
        }
    }
}

fn strip_tokens_at_node(
    lua: &Lua,
    table: &Table,
    node: &TokenNode,
    prefix: &[String],
    out: &mut ProjectedTokens,
) -> mlua::Result<Option<Table>> {
    if table.metatable().is_some() {
        return Ok(None);
    }
    let mut stripped_here: Vec<(String, Value)> = Vec::new();
    for leaf in &node.leaves {
        let val = table.raw_get::<Value>(leaf.as_str())?;
        if is_task_token(&val) {
            stripped_here.push((leaf.clone(), val));
        }
    }
    let mut updated_children: Vec<(String, Table)> = Vec::new();
    for (child_key, child_node) in &node.children {
        if let Value::Table(sub) = table.raw_get::<Value>(child_key.as_str())? {
            let mut next_prefix = prefix.to_vec();
            next_prefix.push(child_key.clone());
            if let Some(sub_copy) = strip_tokens_at_node(lua, &sub, child_node, &next_prefix, out)? {
                updated_children.push((child_key.clone(), sub_copy));
            }
        }
    }
    if stripped_here.is_empty() && updated_children.is_empty() {
        return Ok(None);
    }
    if prefix.is_empty() {
        out.root.extend(stripped_here.iter().cloned());
    } else {
        out.nested.push((prefix.to_vec(), stripped_here.clone()));
    }
    let copy = copy_table_with_overrides(lua, table, None, |k, v| {
        if let Value::String(s) = k
            && let Ok(name) = s.to_str()
        {
            if stripped_here.iter().any(|(leaf, _)| leaf == &*name) {
                return Ok(None);
            }
            if let Some((_, sub_copy)) = updated_children.iter().find(|(child, _)| child == &*name) {
                return Ok(Some(Value::Table(sub_copy.clone())));
            }
        }
        Ok(Some(v))
    })?;
    Ok(Some(copy))
}

/// Strip ONLY contract-declared `token_fields` (dot-paths like `"cancel"` or
/// `"operation.run_cancel"`) holding `mare.Token` userdata from `table`. Undeclared `Token` fields
/// remain untouched so strict bounded JSON conversion rejects them.
pub fn strip_declared_token_fields(
    lua: &Lua,
    table: &Table,
    token_fields: &[String],
) -> mlua::Result<(Option<Table>, ProjectedTokens)> {
    let mut saved = ProjectedTokens::default();
    if token_fields.is_empty() {
        return Ok((None, saved));
    }
    let mut tree = TokenNode::default();
    for path in token_fields {
        let segs: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
        tree.insert(&segs);
    }
    let copy = strip_tokens_at_node(lua, table, &tree, &[], &mut saved)?;
    Ok((copy, saved))
}

/// Reattach previously stripped `Token` userdata fields onto `ret_table`, rejecting any return
/// value that overwrites a declared runtime token field or replaces a runtime-field table with an array.
pub fn restore_declared_token_fields(ret_table: &Table, saved: &ProjectedTokens) -> mlua::Result<()> {
    if !saved.root.is_empty() && ret_table.metatable().is_some() {
        return Err(mlua::Error::runtime("hook return value cannot replace runtime-field object with an array"));
    }
    for (key, orig_val) in &saved.root {
        if !matches!(ret_table.raw_get::<Value>(key.as_str())?, Value::Nil) {
            return Err(mlua::Error::runtime(format!("hook return value cannot overwrite runtime-only field `{key}`")));
        }
        ret_table.raw_set(key.as_str(), orig_val.clone())?;
    }
    for (path, fields) in &saved.nested {
        let mut cursor = ret_table.clone();
        let mut resolved = true;
        for seg in path {
            match cursor.raw_get::<Value>(seg.as_str())? {
                Value::Table(next) => cursor = next,
                _ => {
                    resolved = false;
                    break;
                }
            }
        }
        if !resolved || fields.is_empty() {
            continue;
        }
        if cursor.metatable().is_some() {
            let joined = path.join(".");
            return Err(mlua::Error::runtime(format!(
                "hook return value cannot replace runtime-field object `{joined}` with an array"
            )));
        }
        let joined = path.join(".");
        for (key, orig_val) in fields {
            if !matches!(cursor.raw_get::<Value>(key.as_str())?, Value::Nil) {
                return Err(mlua::Error::runtime(format!(
                    "hook return value cannot overwrite runtime-only field `{joined}.{key}`"
                )));
            }
            cursor.raw_set(key.as_str(), orig_val.clone())?;
        }
    }
    Ok(())
}

/// Extract and validate an optional trailing positional cancellation token argument at `cancel_arg`.
pub fn extract_cancel_arg(
    values: &mut Vec<Value>,
    cancel_arg: Option<usize>,
) -> mlua::Result<Option<CancellationToken>> {
    let Some(cancel_idx) = cancel_arg else {
        return Ok(None);
    };
    if values.len() > cancel_idx {
        return Err(mlua::Error::runtime(format!("event accepts at most {cancel_idx} arguments")));
    }
    if values.len() == cancel_idx {
        let cancel = values.pop().unwrap();
        match cancel {
            Value::Nil => {}
            Value::UserData(ud) => match ud.borrow::<mare_shared::lua::Token>() {
                Ok(token) => return Ok(Some(token.0.clone())),
                Err(_) => {
                    return Err(mlua::Error::runtime(format!("argument {cancel_idx} must be nil or task token")));
                }
            },
            _ => {
                return Err(mlua::Error::runtime(format!("argument {cancel_idx} must be nil or task token")));
            }
        }
    }
    Ok(None)
}

fn default_project_value(
    lua: &Lua,
    value: Value,
    projection: &EventProjection,
    max_nodes: usize,
) -> mlua::Result<(serde_json::Value, Option<ProjectedTokens>)> {
    match value {
        Value::Nil => Ok((serde_json::Value::Null, None)),
        Value::Table(table) if table.metatable().is_none() => {
            let (stripped, tokens) = strip_declared_token_fields(lua, &table, &projection.token_fields)?;
            let target = stripped.unwrap_or(table);
            let json = strict_lua_to_json_bounded(lua, Value::Table(target), max_nodes)?;
            Ok((json, (!tokens.is_empty()).then_some(tokens)))
        }
        other => Ok((strict_lua_to_json_bounded(lua, other, max_nodes)?, None)),
    }
}

/// Project the first argument of a tapped event to strict bounded JSON using the event's
/// contract-declared projection or registered [`EventCodec`].
pub(crate) fn project_tap_arg(kernel: &Kernel, event: &str, args: &MultiValue) -> mlua::Result<serde_json::Value> {
    let projection = kernel.event_projection(event);
    if let Some(codec_name) = &projection.codec
        && let Some(codec) = kernel.event_codec(codec_name)
    {
        return codec.project_tap_arg(kernel.lua(), &projection, args, HISTORY_LOSSLESS_MAX_NODES);
    }
    match args.iter().next() {
        None | Some(Value::Nil) => Ok(serde_json::Value::Null),
        Some(value) => {
            default_project_value(kernel.lua(), value.clone(), &projection, HISTORY_LOSSLESS_MAX_NODES).map(|(j, _)| j)
        }
    }
}

/// Project event arguments to strict bounded JSON for RPC hooks and subagent bridges using the
/// contract-declared projection codec resolved directly from `kernel`.
pub fn project_event_args_on(kernel: &Kernel, event: &str, args: MultiValue) -> mlua::Result<ProjectedEventArgs> {
    let lua = kernel.lua();
    let projection = kernel.event_projection(event);
    if let Some(codec_name) = &projection.codec
        && let Some(codec) = kernel.event_codec(codec_name)
    {
        return codec.project_args(lua, &projection, args, HISTORY_LOSSLESS_MAX_NODES);
    }
    project_event_args_with(lua, &projection, args)
}

/// Project event arguments to strict bounded JSON for RPC hooks and subagent bridges using the
/// contract-declared projection codec resolved from `lua`'s active [`Kernel`].
pub fn project_event_args(lua: &Lua, event: &str, args: MultiValue) -> mlua::Result<ProjectedEventArgs> {
    if let Some(kernel) = lua.app_data_ref::<std::sync::Weak<KernelInner>>().and_then(|weak| Kernel::from_weak(&weak)) {
        return project_event_args_on(&kernel, event, args);
    }
    project_event_args_with(lua, &EventProjection::default(), args)
}

/// Project event arguments using an explicit generic [`EventProjection`] (token paths + cancel arg).
pub fn project_event_args_with(
    lua: &Lua,
    projection: &EventProjection,
    args: MultiValue,
) -> mlua::Result<ProjectedEventArgs> {
    let mut values: Vec<Value> = args.into_iter().collect();
    let cancel_token = extract_cancel_arg(&mut values, projection.cancel_arg)?;
    let mut json_args = Vec::with_capacity(values.len());
    let mut first_tokens = None;
    for (idx, value) in values.into_iter().enumerate() {
        let (json, tokens) = default_project_value(lua, value, projection, HISTORY_LOSSLESS_MAX_NODES)?;
        if idx == 0 {
            first_tokens = tokens;
        }
        json_args.push(json);
    }
    Ok(ProjectedEventArgs::with_tokens(json_args, cancel_token, first_tokens))
}

/// A hook's answer that is not a replacement of its argument (a policy vote, a bail result):
/// converted on its own, never measured against the projected argument.
pub fn answer_to_lua(lua: &Lua, returned: &serde_json::Value) -> mlua::Result<Value> {
    if returned.is_null() {
        return Ok(Value::Nil);
    }
    json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)
}

/// Restore a hook's JSON return value back to Lua using lossless bounded conversion, reattaching
/// contract-projected runtime fields or delegating to the active [`EventCodec`].
pub fn restore_event_result(
    lua: &Lua,
    projected: &ProjectedEventArgs,
    returned: &serde_json::Value,
) -> mlua::Result<Value> {
    if let Some(codec) = &projected.codec {
        return codec.restore(lua, projected, returned);
    }
    if returned.is_null() {
        return Ok(Value::Nil);
    }
    let value = json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)?;
    if let Some(tokens) = &projected.tokens
        && let Value::Table(ref ret_table) = value
    {
        restore_declared_token_fields(ret_table, tokens)?;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel_with_event_contract(src: &'static [u8]) -> Kernel {
        let lua = Lua::new();
        let k = Kernel::new(lua, serde_json::json!({})).unwrap();
        let source = crate::PluginSource {
            name_hint: "probe".into(),
            origin: crate::Origin::Builtin,
            path: None,
            code: Some(src),
        };
        let def = k.load_def(&source).unwrap();
        k.set_defs(vec![def]);
        k
    }

    #[test]
    fn declared_top_and_nested_token_fields_project_and_restore_while_undeclared_fail() {
        #[derive(Clone)]
        struct OpaqueUd;
        impl mlua::UserData for OpaqueUd {}

        let lua = Lua::new();
        let proj = EventProjection {
            token_fields: vec!["run_cancel".into(), "ctx_obj.op_cancel".into(), "ctx_obj.deep.leaf".into()],
            ..Default::default()
        };
        let tok_a = mare_shared::lua::Token(CancellationToken::new());
        let tok_b = mare_shared::lua::Token(CancellationToken::new());
        lua.globals().set("tok_a", tok_a).unwrap();
        lua.globals().set("tok_b", tok_b).unwrap();
        lua.globals().set("opaque_ud", OpaqueUd).unwrap();

        let payload: Table = lua
            .load("return { tag = 'ok', run_cancel = tok_a, ctx_obj = { step = 1, op_cancel = tok_b, deep = { leaf = tok_a } } }")
            .eval()
            .unwrap();
        let projected =
            project_event_args_with(&lua, &proj, MultiValue::from_vec(vec![Value::Table(payload)])).unwrap();
        assert_eq!(projected.json_args[0], serde_json::json!({ "tag": "ok", "ctx_obj": { "step": 1, "deep": {} } }));

        let mut returned = projected.json_args[0].clone();
        returned["tag"] = serde_json::json!("updated");
        let Value::Table(restored) = restore_event_result(&lua, &projected, &returned).unwrap() else {
            panic!("expected table");
        };
        assert_eq!(restored.get::<String>("tag").unwrap(), "updated");
        assert!(is_task_token(&restored.get::<Value>("run_cancel").unwrap()));
        let restored_ctx: Table = restored.get("ctx_obj").unwrap();
        assert!(is_task_token(&restored_ctx.get::<Value>("op_cancel").unwrap()));
        let restored_deep: Table = restored_ctx.get("deep").unwrap();
        assert!(is_task_token(&restored_deep.get::<Value>("leaf").unwrap()));

        // Spoofing declared runtime token fields must be rejected on return.
        let mut spoofed_root = returned.clone();
        spoofed_root["run_cancel"] = serde_json::json!("forged");
        let err = restore_event_result(&lua, &projected, &spoofed_root).unwrap_err().to_string();
        assert!(err.contains("run_cancel"), "{err}");

        let mut spoofed_nested = returned.clone();
        spoofed_nested["ctx_obj"]["op_cancel"] = serde_json::json!("forged");
        let err = restore_event_result(&lua, &projected, &spoofed_nested).unwrap_err().to_string();
        assert!(err.contains("ctx_obj.op_cancel"), "{err}");

        // Undeclared Token, nested undeclared Token, arbitrary Function, and non-Token UserData fail strict JSON.
        for bad_script in [
            "return { undeclared_tok = tok_a }",
            "return { ctx_obj = { extra_tok = tok_a } }",
            "return { custom_cb = function() end }",
            "return { nested = { cb = function() end } }",
            "return { opaque = opaque_ud }",
        ] {
            let tbl: Table = lua.load(bad_script).eval().unwrap();
            let err = project_event_args_with(&lua, &proj, MultiValue::from_vec(vec![Value::Table(tbl)]))
                .err()
                .expect("expected strict rejection");
            assert!(err.to_string().contains("unsupported JSON value"), "{bad_script}: {err}");
        }
    }

    #[test]
    fn registered_custom_event_codec_dispatches_via_contract_without_kernel_field_knowledge() {
        struct ProbeCodec;
        struct ProbeState {
            orig_cb: Value,
        }
        impl EventCodec for ProbeCodec {
            fn project_args(
                self: Arc<Self>,
                lua: &Lua,
                projection: &EventProjection,
                args: MultiValue,
                max_nodes: usize,
            ) -> mlua::Result<ProjectedEventArgs> {
                let mut values: Vec<Value> = args.into_iter().collect();
                let cancel_token = extract_cancel_arg(&mut values, projection.cancel_arg)?;
                let Value::Table(tbl) = values.remove(0) else {
                    return Err(mlua::Error::runtime("expected table"));
                };
                let orig_cb: Value = tbl.raw_get("probe_fn")?;
                let (stripped, _) = strip_declared_token_fields(lua, &tbl, &projection.token_fields)?;
                let base = stripped.unwrap_or(tbl);
                let copy = copy_table_with_overrides(lua, &base, None, |k, v| {
                    if let Value::String(s) = k
                        && s.to_str().is_ok_and(|name| name == "probe_fn")
                    {
                        return Ok(None);
                    }
                    Ok(Some(v))
                })?;
                let json = strict_lua_to_json_bounded(lua, Value::Table(copy), max_nodes)?;
                Ok(ProjectedEventArgs::with_codec(vec![json], cancel_token, self, ProbeState { orig_cb }))
            }

            fn project_tap_arg(
                &self,
                lua: &Lua,
                projection: &EventProjection,
                args: &MultiValue,
                max_nodes: usize,
            ) -> mlua::Result<serde_json::Value> {
                let mut mv = MultiValue::new();
                if let Some(first) = args.iter().next() {
                    mv.push_back(first.clone());
                }
                Ok(Arc::new(Self).project_args(lua, projection, mv, max_nodes)?.json_args[0].clone())
            }

            fn restore(
                &self,
                lua: &Lua,
                saved: &ProjectedEventArgs,
                returned: &serde_json::Value,
            ) -> mlua::Result<Value> {
                let state = saved.codec_state::<ProbeState>().expect("probe state");
                let val = json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)?;
                if let Value::Table(ref t) = val {
                    t.raw_set("probe_fn", state.orig_cb.clone())?;
                }
                Ok(val)
            }
        }

        let k = kernel_with_event_contract(
            br#"return {
                name = "acme-probe",
                contracts = {
                    acme = {
                        methods = {},
                        events = {
                            step = {
                                doc = "custom codec event",
                                mode = "waterfall",
                                expose = "lua",
                                projection = {
                                    codec = "acme/probe",
                                    token_fields = { "step_tok" },
                                    cancel_arg = 2,
                                },
                                data = { type = "object", additionalProperties = true },
                                result = { type = "object", additionalProperties = true },
                            },
                        },
                    },
                },
                apply = function() end,
            }"#,
        );
        k.register_event_codec("acme/probe", Arc::new(ProbeCodec));
        let lua = k.lua();
        let tok = mare_shared::lua::Token(CancellationToken::new());
        let arg_tok = mare_shared::lua::Token(CancellationToken::new());
        lua.globals().set("tok", tok).unwrap();
        let payload: Table =
            lua.load("return { tag = 'v1', step_tok = tok, probe_fn = function() return 42 end }").eval().unwrap();

        let projected = project_event_args(
            lua,
            "acme/step",
            MultiValue::from_vec(vec![
                Value::Table(payload.clone()),
                Value::UserData(lua.create_userdata(arg_tok).unwrap()),
            ]),
        )
        .unwrap();
        assert!(projected.cancel_token.is_some());
        assert_eq!(projected.json_args, vec![serde_json::json!({ "tag": "v1" })]);

        let tap_json = project_tap_arg(&k, "acme/step", &MultiValue::from_vec(vec![Value::Table(payload)])).unwrap();
        assert_eq!(tap_json, serde_json::json!({ "tag": "v1" }));

        let Value::Table(restored) =
            restore_event_result(lua, &projected, &serde_json::json!({ "tag": "v2" })).unwrap()
        else {
            panic!("expected table");
        };
        assert_eq!(restored.get::<String>("tag").unwrap(), "v2");
        let cb: mlua::Function = restored.get("probe_fn").unwrap();
        assert_eq!(cb.call::<i64>(()).unwrap(), 42);
    }

    #[test]
    fn project_event_args_on_uses_isolated_kernel_codec_on_shared_vm() {
        struct OverrideCodec;
        impl EventCodec for OverrideCodec {
            fn project_args(
                self: Arc<Self>,
                _lua: &Lua,
                _projection: &EventProjection,
                _args: MultiValue,
                _max_nodes: usize,
            ) -> mlua::Result<ProjectedEventArgs> {
                Ok(ProjectedEventArgs::with_tokens(vec![serde_json::json!({ "from": "isolated" })], None, None))
            }

            fn project_tap_arg(
                &self,
                _lua: &Lua,
                _projection: &EventProjection,
                _args: &MultiValue,
                _max_nodes: usize,
            ) -> mlua::Result<serde_json::Value> {
                Ok(serde_json::json!({ "from": "isolated" }))
            }

            fn restore(
                &self,
                lua: &Lua,
                _saved: &ProjectedEventArgs,
                returned: &serde_json::Value,
            ) -> mlua::Result<Value> {
                json_to_lua_lossless_bounded(lua, returned, HISTORY_LOSSLESS_MAX_NODES)
            }
        }

        let contract_src: &'static [u8] = br#"return {
            name = "acme-iso",
            contracts = {
                acme = {
                    methods = {},
                    events = {
                        probe = {
                            doc = "isolated codec lookup",
                            mode = "waterfall",
                            expose = "lua",
                            projection = { codec = "acme/iso" },
                            data = { type = "object", additionalProperties = true },
                            result = { type = "object", additionalProperties = true },
                        },
                    },
                },
            },
            apply = function() end,
        }"#;
        let primary = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let isolated = primary.new_isolated_from().unwrap();
        let def = isolated
            .load_def(&crate::PluginSource {
                name_hint: "iso-probe".into(),
                origin: crate::Origin::Builtin,
                path: None,
                code: Some(contract_src),
            })
            .unwrap();
        isolated.set_defs(vec![def]);
        isolated.register_event_codec("acme/iso", Arc::new(OverrideCodec));

        let lua = isolated.lua();
        let payload: Table = lua.load("return { raw = 1 }").eval().unwrap();
        let iso_projected =
            project_event_args_on(&isolated, "acme/probe", MultiValue::from_vec(vec![Value::Table(payload.clone())]))
                .unwrap();
        assert_eq!(iso_projected.json_args, vec![serde_json::json!({ "from": "isolated" })]);

        // Primary kernel on the same Lua VM never had "acme/iso" registered and uses default projection.
        let prim_projected =
            project_event_args(lua, "acme/probe", MultiValue::from_vec(vec![Value::Table(payload)])).unwrap();
        assert_eq!(prim_projected.json_args, vec![serde_json::json!({ "raw": 1 })]);
    }

    #[test]
    fn positional_cancel_arg_validation_and_answer_to_lua() {
        let lua = Lua::new();
        let proj = EventProjection { cancel_arg: Some(4), ..Default::default() };
        assert!(answer_to_lua(&lua, &serde_json::Value::Null).unwrap().is_nil());
        let ok_val = answer_to_lua(&lua, &serde_json::json!({ "decision": "allow" })).unwrap();
        assert_eq!(ok_val.as_table().unwrap().get::<String>("decision").unwrap(), "allow");

        let projected_nil = project_event_args_with(
            &lua,
            &proj,
            MultiValue::from_vec(vec![Value::Integer(1), Value::Integer(2), Value::Integer(3), Value::Nil]),
        )
        .unwrap();
        assert!(projected_nil.cancel_token.is_none());
        assert_eq!(projected_nil.json_args.len(), 3);

        #[derive(Clone)]
        struct OtherUd;
        impl mlua::UserData for OtherUd {}
        let err_ud = project_event_args_with(
            &lua,
            &proj,
            MultiValue::from_vec(vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
                Value::UserData(lua.create_userdata(OtherUd).unwrap()),
            ]),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err_ud.contains("argument 4 must be nil or task token"), "{err_ud}");

        // Without codec registered, an arbitrary function strictly fails conversion.
        let tbl: Table = lua.load("return { fn = function() end }").eval().unwrap();
        let err =
            project_event_args_with(&lua, &EventProjection::default(), MultiValue::from_vec(vec![Value::Table(tbl)]))
                .err()
                .unwrap()
                .to_string();
        assert!(err.contains("unsupported JSON value"), "{err}");
    }
}
