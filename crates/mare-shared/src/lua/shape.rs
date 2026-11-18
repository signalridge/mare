use mlua::{Lua, LuaSerdeExt, Table, Value};

use super::rt_err;

const SCHEMAS_REGISTRY: &str = "mare.tool_schema_markers";

fn schema_markers(lua: &Lua) -> mlua::Result<Table> {
    match lua.named_registry_value::<Value>(SCHEMAS_REGISTRY)? {
        Value::Table(t) => Ok(t),
        _ => {
            let t = lua.create_table()?;
            let mt = lua.create_table()?;
            mt.raw_set("__mode", "k")?;
            t.set_metatable(Some(mt))?;
            lua.set_named_registry_value(SCHEMAS_REGISTRY, t.clone())?;
            Ok(t)
        }
    }
}

/// Mark a schema value without exposing mutable metadata on the Lua table.
pub fn mark_tool_schema(lua: &Lua, value: &Value) -> mlua::Result<()> {
    let Value::Table(t) = value else {
        return Err(rt_err("schema must be a table"));
    };
    schema_markers(lua)?.raw_set(t.clone(), true)
}

// Most messages contain no schema ordering hint. Detect it while sorting so ordinary
// JSON avoids a second traversal of Lua tables and registry lookups.
pub(super) fn sort_json(v: &mut serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            m.sort_keys();
            let mut has_order = m.contains_key("x-mare-order");
            for value in m.values_mut() {
                has_order |= sort_json(value);
            }
            has_order
        }
        serde_json::Value::Array(a) => {
            let mut has_order = false;
            for value in a {
                has_order |= sort_json(value);
            }
            has_order
        }
        _ => false,
    }
}

/// Preserve schema identity metadata when a public value transform clones a Lua table.
/// Ordering annotations must remain schema-only; re-marking arbitrary tables changes user data.
pub fn copy_tool_schema_marker(lua: &Lua, source: &Table, target: &Table) -> mlua::Result<()> {
    let markers = schema_markers(lua)?;
    if markers.raw_get::<Option<bool>>(source.clone())? == Some(true) {
        markers.raw_set(target.clone(), true)?;
    }
    Ok(())
}

/// Deep-clone a Lua value so policy listeners cannot mutate shared tables across listeners.
pub fn deep_clone_value(lua: &Lua, value: Value) -> mlua::Result<Value> {
    fn walk(
        lua: &Lua,
        value: Value,
        seen: &mut std::collections::HashMap<usize, Table>,
        depth: usize,
    ) -> mlua::Result<Value> {
        if depth > 128 {
            return Err(mlua::Error::runtime("value nesting limit exceeded"));
        }
        match value {
            Value::Table(t) => {
                let ptr = t.to_pointer() as usize;
                if let Some(existing) = seen.get(&ptr) {
                    return Ok(Value::Table(existing.clone()));
                }
                let copy = lua.create_table()?;
                seen.insert(ptr, copy.clone());
                for pair in t.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    let ck = walk(lua, k, seen, depth + 1)?;
                    let cv = walk(lua, v, seen, depth + 1)?;
                    copy.raw_set(ck, cv)?;
                }
                copy.set_metatable(t.metatable())?;
                copy_tool_schema_marker(lua, &t, &copy)?;
                Ok(Value::Table(copy))
            }
            other => Ok(other),
        }
    }
    walk(lua, value, &mut std::collections::HashMap::new(), 0)
}

pub(super) fn apply_marked_schemas(
    lua: &Lua,
    source: Value,
    json: &mut serde_json::Value,
    depth: usize,
    stack: &mut Vec<usize>,
) -> mlua::Result<()> {
    if depth > 64 {
        return Ok(());
    }
    let Value::Table(t) = source else {
        return Ok(());
    };
    if schema_markers(lua)?.raw_get::<Option<bool>>(t.clone())? == Some(true) {
        order_schema(json);
        return Ok(());
    }
    let ptr = t.to_pointer() as usize;
    if stack.contains(&ptr) {
        return Ok(());
    }
    stack.push(ptr);
    for pair in t.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let child = match (&key, &mut *json) {
            (Value::String(k), serde_json::Value::Object(m)) => k.to_str().ok().and_then(|k| m.get_mut(k.as_ref())),
            (Value::Integer(i), serde_json::Value::Array(a)) if *i > 0 => a.get_mut(*i as usize - 1),
            _ => None,
        };
        if let Some(child) = child {
            apply_marked_schemas(lua, value, child, depth + 1, stack)?;
        }
    }
    stack.pop();
    Ok(())
}

/// Strip/order annotations only in schema positions, never in const/enum/default data or
/// property names. Called on a fresh JSON copy, immediately before sending to a provider.
pub fn order_schema(v: &mut serde_json::Value) {
    let Some(m) = v.as_object_mut() else {
        return;
    };
    let order = m.remove("x-mare-order");
    if let Some(serde_json::Value::Object(props)) = m.get_mut("properties") {
        for schema in props.values_mut() {
            order_schema(schema);
        }
        if let Some(serde_json::Value::Array(order)) = order {
            let mut sorted = serde_json::Map::new();
            for k in order.iter().filter_map(|k| k.as_str()) {
                if let Some(value) = props.remove(k) {
                    sorted.insert(k.to_string(), value);
                }
            }
            sorted.append(props);
            *props = sorted;
        }
    }
    for key in ["items", "additionalProperties", "not", "if", "then", "else", "propertyNames", "contains"] {
        if let Some(value) = m.get_mut(key) {
            order_schema(value);
        }
    }
    for key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(serde_json::Value::Array(branches)) = m.get_mut(key) {
            for branch in branches {
                order_schema(branch);
            }
        }
    }
    for key in ["$defs", "definitions", "patternProperties"] {
        if let Some(serde_json::Value::Object(defs)) = m.get_mut(key) {
            for schema in defs.values_mut() {
                order_schema(schema);
            }
        }
    }
}

pub fn copy_json_metadata(lua: &Lua, source: &Value, target: &Value) -> mlua::Result<()> {
    fn walk(lua: &Lua, source: &Value, target: &Value) -> mlua::Result<()> {
        let (Value::Table(source), Value::Table(target)) = (source, target) else { return Ok(()) };
        if schema_markers(lua)?.raw_get::<Option<bool>>(source.clone())? == Some(true) {
            mark_tool_schema(lua, &Value::Table(target.clone()))?;
        }
        for pair in source.clone().pairs::<Value, Value>() {
            let (key, value) = pair?;
            let cloned = target.raw_get::<Value>(key)?;
            walk(lua, &value, &cloned)?;
        }
        Ok(())
    }
    walk(lua, source, target)
}

/// Give the Lua value the empty-container shapes of `shaped` (its JSON after
/// schema::shape_empty): an empty table where `shaped` has `[]` gets the array mark, one where it
/// has `{}` loses it. The tables themselves are kept (identity, callbacks), only marked. A table
/// reached again in a place that needs different shapes below it (one table shared by two
/// places) is replaced there, inside its parent, by a copy marked for that place; `ShapeMarks`
/// carries what each table was given across the calls of one delivery. A top-level value has no
/// parent to replace it in: an error.
pub fn apply_shape(lua: &Lua, value: &Value, shaped: &serde_json::Value) -> mlua::Result<()> {
    apply_shape_with(lua, value, shaped, &mut ShapeMarks::default())
}

/// What each table was shaped as during one delivery (see [`apply_shape`]).
#[derive(Default)]
pub struct ShapeMarks(std::collections::HashMap<usize, serde_json::Value>, bool);

impl ShapeMarks {
    /// Marks that only check: the same conflicts are found, no table is changed (a delivery that
    /// may still be refused checks first, so a refused call leaves the caller's tables alone).
    pub fn dry() -> Self {
        Self(Default::default(), true)
    }
}

pub fn apply_shape_with(
    lua: &Lua,
    value: &Value,
    shaped: &serde_json::Value,
    marks: &mut ShapeMarks,
) -> mlua::Result<()> {
    if !mark(lua, value, shaped, marks)? {
        return Err(rt_err("one table is passed in two places that need different shapes"));
    }
    Ok(())
}

/// A copy of `table` (nested tables copied, other values shared) to mark for another place.
fn copy_table(lua: &Lua, table: &Table) -> mlua::Result<Table> {
    let copy = lua.create_table()?;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let value = match value {
            Value::Table(inner) => Value::Table(copy_table(lua, &inner)?),
            other => other,
        };
        copy.raw_set(key, value)?;
    }
    copy.set_metatable(table.metatable())?;
    Ok(copy)
}

/// Marks `value` for `shaped`; false when this very table was already marked for different
/// shapes (the caller replaces it with a copy).
fn mark(lua: &Lua, value: &Value, shaped: &serde_json::Value, marks: &mut ShapeMarks) -> mlua::Result<bool> {
    let Value::Table(table) = value else { return Ok(true) };
    let pointer = table.to_pointer() as usize;
    if let Some(given) = marks.0.get(&pointer) {
        return Ok(crate::schema::json_equal(given, shaped));
    }
    marks.0.insert(pointer, shaped.clone());
    match shaped {
        serde_json::Value::Array(items) if items.is_empty() => {
            if table.is_empty() && !marks.1 {
                table.set_metatable(Some(lua.array_metatable()))?;
            }
            return Ok(true);
        }
        serde_json::Value::Object(map) if map.is_empty() => {
            if !marks.1 && table.is_empty() && table.metatable().is_some_and(|meta| meta == lua.array_metatable()) {
                table.set_metatable(None)?;
            }
            return Ok(true);
        }
        _ => {}
    }
    let children: Vec<(Value, &serde_json::Value)> = match shaped {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, child)| Ok((Value::String(lua.create_string(key)?), child)))
            .collect::<mlua::Result<_>>()?,
        serde_json::Value::Array(items) => {
            items.iter().enumerate().map(|(i, child)| (Value::Integer(i as i64 + 1), child)).collect()
        }
        _ => return Ok(true),
    };
    for (key, child) in children {
        let field = table.raw_get::<Value>(key.clone())?;
        if !mark(lua, &field, child, marks)? {
            // shared with a place that needs other shapes: this place gets its own copy
            let Value::Table(shared) = field else { continue };
            if marks.1 {
                continue;
            }
            let copy = Value::Table(copy_table(lua, &shared)?);
            mark(lua, &copy, child, marks)?;
            table.raw_set(key, copy)?;
        }
    }
    Ok(true)
}
