use mlua::serde::DeserializeOptions;
use mlua::{AnyUserData, Function, Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

fn de_opts() -> DeserializeOptions {
    DeserializeOptions::new().deny_unsupported_types(false).deny_recursive_tables(false)
}

/// JSON → Lua. `null` becomes nil (inside objects the key is simply absent); arrays keep
/// the array metatable so they re-encode as arrays even when empty.
pub fn json_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    json_to_lua_value(lua, v, false)
}

struct LossyJson(serde_json::Value);

struct StrictJsonKey(String);

thread_local! {
    static LOSSY_REPLACEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct LossyScope(usize);

impl LossyScope {
    fn enter() -> Self {
        let prev = LOSSY_REPLACEMENTS.with(|c| c.replace(0));
        Self(prev)
    }

    fn count(&self) -> usize {
        LOSSY_REPLACEMENTS.with(|c| c.get())
    }
}

impl Drop for LossyScope {
    fn drop(&mut self) {
        LOSSY_REPLACEMENTS.with(|c| c.set(self.0));
    }
}

fn lossy_utf8_value(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => {
            LOSSY_REPLACEMENTS.with(|c| c.set(c.get().saturating_add(1)));
            tracing::warn!(byte_len = bytes.len(), "lua_to_json: lossily replacing non-UTF-8 bytes in string value");
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

impl<'de> serde::Deserialize<'de> for StrictJsonKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> serde::de::Visitor<'de> for KeyVisitor {
            type Value = StrictJsonKey;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a valid UTF-8 string key")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonKey(v.to_owned()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictJsonKey(v))
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                std::str::from_utf8(v)
                    .map(|s| StrictJsonKey(s.to_owned()))
                    .map_err(|_| E::custom("object key must be valid UTF-8"))
            }
            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                String::from_utf8(v).map(StrictJsonKey).map_err(|_| E::custom("object key must be valid UTF-8"))
            }
        }
        deserializer.deserialize_any(KeyVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for LossyJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;
        impl<'de> serde::de::Visitor<'de> for ValueVisitor {
            type Value = LossyJson;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::Bool(v)))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::Number(v.into())))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::Number(v.into())))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                // Non-finite Lua numbers (NaN/Inf) are converted to JSON null.
                Ok(LossyJson(
                    serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, serde_json::Value::Number),
                ))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::String(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::String(v)))
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::String(lossy_utf8_value(v))))
            }
            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                let s = String::from_utf8(v).unwrap_or_else(|e| lossy_utf8_value(e.as_bytes()));
                Ok(LossyJson(serde_json::Value::String(s)))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LossyJson(serde_json::Value::Null))
            }
            fn visit_some<D2: serde::Deserializer<'de>>(self, deserializer: D2) -> Result<Self::Value, D2::Error> {
                deserializer.deserialize_any(self)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::new();
                while let Some(LossyJson(elem)) = seq.next_element()? {
                    vec.push(elem);
                }
                Ok(LossyJson(serde_json::Value::Array(vec)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut obj = serde_json::Map::new();
                while let Some((StrictJsonKey(k), LossyJson(v))) = map.next_entry()? {
                    obj.insert(k, v);
                }
                Ok(LossyJson(serde_json::Value::Object(obj)))
            }
        }
        deserializer.deserialize_any(ValueVisitor)
    }
}

/// Lua → JSON. Functions/userdata are skipped, non-UTF-8 string values are replaced lossily
/// with a warning, and non-UTF-8 object keys are rejected. Object keys come out sorted;
/// explicitly marked tool schemas apply their ordering hint without changing ordinary JSON data.
pub fn lua_to_json(lua: &Lua, v: Value) -> mlua::Result<serde_json::Value> {
    let source = v.clone();
    let mut j = match v {
        Value::Nil => return Ok(serde_json::Value::Null),
        Value::LightUserData(ud) if ud == lua.null().as_light_userdata().unwrap_or(ud) && ud.0.is_null() => {
            return Ok(serde_json::Value::Null);
        }
        v => lua.from_value_with::<LossyJson>(v, de_opts())?.0,
    };
    if sort_json(&mut j) {
        apply_marked_schemas(lua, source, &mut j, 0, &mut Vec::new())?;
    }
    Ok(j)
}

/// Like [`lua_to_json`], also returning `true` when any non-UTF-8 string value was lossily replaced.
pub fn lua_to_json_lossy(lua: &Lua, v: Value) -> mlua::Result<(serde_json::Value, bool)> {
    let scope = LossyScope::enter();
    let j = lua_to_json(lua, v)?;
    Ok((j, scope.count() > 0))
}

/// Bounded variant of [`lua_to_json_lossy`] enforcing a maximum node budget and depth limit
/// before allocating large output structures. Non-UTF-8 object keys fail, non-UTF-8 string values
/// are replaced lossily with `U+FFFD` (`lossy = true`), and non-finite numbers (`NaN`/`Inf`)
/// become JSON `null`.
pub fn lua_to_json_lossy_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<(serde_json::Value, bool)> {
    use serde_json::{Map, Number, Value as J};
    fn walk(
        lua: &Lua,
        v: Value,
        path: &str,
        depth: usize,
        budget: &mut usize,
        stack: &mut Vec<usize>,
        lossy: &mut bool,
    ) -> mlua::Result<J> {
        let err = |message: &str| rt_err(format!("{path}: {message}"));
        if depth > 64 || *budget == 0 {
            return Err(err("JSON value exceeds resource limit"));
        }
        *budget -= 1;
        Ok(match v {
            Value::Nil => J::Null,
            Value::LightUserData(ud) if ud.0.is_null() => J::Null,
            Value::Boolean(v) => J::Bool(v),
            Value::Integer(v) => J::Number(v.into()),
            // Non-finite Lua numbers (NaN/Inf) are converted to JSON null.
            Value::Number(v) => Number::from_f64(v).map_or(J::Null, J::Number),
            Value::String(s) => match s.to_str() {
                Ok(text) => J::String(text.to_string()),
                Err(_) => {
                    let bytes = s.as_bytes();
                    *lossy = true;
                    tracing::warn!(
                        byte_len = bytes.len(),
                        "lua_to_json_lossy_bounded: lossily replacing non-UTF-8 bytes in string value"
                    );
                    J::String(String::from_utf8_lossy(&bytes).into_owned())
                }
            },
            Value::Table(t) => {
                let marked_array = t.metatable().is_some_and(|mt| mt == lua.array_metatable());
                let pointer = t.to_pointer() as usize;
                if stack.contains(&pointer) {
                    return Err(err("recursive JSON table"));
                }
                stack.push(pointer);
                let mut entries = Vec::new();
                for pair in t.pairs::<Value, Value>() {
                    if entries.len() > *budget {
                        return Err(err("JSON value exceeds resource limit"));
                    }
                    entries.push(pair?);
                }
                let is_dense_array = !entries.is_empty()
                    && entries
                        .iter()
                        .all(|(k, _)| matches!(k, Value::Integer(i) if *i > 0 && (*i as usize) <= entries.len()));
                let result = if marked_array || is_dense_array {
                    let mut values = vec![None; entries.len()];
                    for (k, v) in entries {
                        let i = match k {
                            Value::Integer(i) if i > 0 && (i as usize) <= values.len() => i as usize - 1,
                            _ => return Err(err("JSON array must have dense positive integer keys")),
                        };
                        values[i] = Some(walk(lua, v, &format!("{path}/{i}"), depth + 1, budget, stack, lossy)?);
                    }
                    J::Array(values.into_iter().collect::<Option<Vec<_>>>().ok_or_else(|| err("sparse JSON array"))?)
                } else {
                    let mut values = Map::new();
                    for (k, v) in entries {
                        let key = match k {
                            Value::String(s) => {
                                s.to_str().map_err(|_| err("object key must be valid UTF-8"))?.to_string()
                            }
                            _ => return Err(err("JSON object keys must be strings")),
                        };
                        let child_path = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                        values.insert(key, walk(lua, v, &child_path, depth + 1, budget, stack, lossy)?);
                    }
                    values.sort_keys();
                    J::Object(values)
                };
                stack.pop();
                result
            }
            // Match de_opts().deny_unsupported_types(false): functions/userdata/threads serialize as null.
            _ => J::Null,
        })
    }
    let mut budget = max_nodes;
    let mut lossy = false;
    let j = walk(lua, value, "$", 0, &mut budget, &mut Vec::new(), &mut lossy)?;
    Ok((j, lossy))
}

/// Default node budget for strict Lua ↔ JSON conversions.
pub const STRICT_JSON_MAX_NODES: usize = 10_000;

/// Bounded node budget for history-bearing lossless Lua ↔ JSON conversions.
pub const HISTORY_LOSSLESS_MAX_NODES: usize = 1_000_000;

/// Lossless conversion of Lua values to JSON for tool schemas and arguments. Tables must be
/// dense arrays or string-keyed objects; opaque metatables and all non-JSON values fail.
pub fn strict_lua_to_json(lua: &Lua, value: Value) -> mlua::Result<serde_json::Value> {
    strict_lua_to_json_bounded(lua, value, STRICT_JSON_MAX_NODES)
}

/// [`strict_lua_to_json`] with an explicit node budget.
pub fn strict_lua_to_json_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<serde_json::Value> {
    use serde_json::{Map, Number, Value as J};
    fn walk(
        lua: &Lua,
        v: Value,
        path: &str,
        depth: usize,
        budget: &mut usize,
        stack: &mut Vec<usize>,
    ) -> mlua::Result<J> {
        let err = |message: &str| rt_err(format!("{path}: {message}"));
        if depth > 64 || *budget == 0 {
            return Err(err("JSON value exceeds resource limit"));
        }
        *budget -= 1;
        Ok(match v {
            Value::Nil => return Err(err("nil is not a JSON value; use mare.json.null")),
            Value::LightUserData(ud) if ud.0.is_null() => J::Null,
            Value::Boolean(v) => J::Bool(v),
            Value::Integer(v) => J::Number(v.into()),
            Value::Number(v) => J::Number(Number::from_f64(v).ok_or_else(|| err("non-finite JSON number"))?),
            Value::String(v) => J::String(v.to_str().map_err(|_| err("JSON strings must be UTF-8"))?.to_string()),
            Value::Table(t) => {
                let marked_array = match t.metatable() {
                    None => false,
                    Some(mt) if mt == lua.array_metatable() => true,
                    Some(_) => return Err(err("JSON table has an unsupported metatable")),
                };
                let pointer = t.to_pointer() as usize;
                if stack.contains(&pointer) {
                    return Err(err("recursive JSON table"));
                }
                stack.push(pointer);
                let mut entries = Vec::new();
                for pair in t.pairs::<Value, Value>() {
                    if entries.len() > *budget {
                        return Err(err("JSON value exceeds resource limit"));
                    }
                    entries.push(pair?);
                }
                let has_integer = entries.iter().any(|(k, _)| matches!(k, Value::Integer(_)));
                let result = if marked_array || has_integer {
                    let mut values = vec![None; entries.len()];
                    for (k, v) in entries {
                        let i = match k {
                            Value::Integer(i) if i > 0 && (i as usize) <= values.len() => i as usize - 1,
                            _ => return Err(err("JSON array must have dense positive integer keys")),
                        };
                        values[i] = Some(walk(lua, v, &format!("{path}/{i}"), depth + 1, budget, stack)?);
                    }
                    J::Array(values.into_iter().collect::<Option<Vec<_>>>().ok_or_else(|| err("sparse JSON array"))?)
                } else {
                    let mut values = Map::new();
                    for (k, v) in entries {
                        let key = match k {
                            Value::String(s) => {
                                s.to_str().map_err(|_| err("JSON object keys must be UTF-8"))?.to_string()
                            }
                            _ => return Err(err("JSON object keys must be strings")),
                        };
                        let child_path = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                        values.insert(key, walk(lua, v, &child_path, depth + 1, budget, stack)?);
                    }
                    values.sort_keys();
                    J::Object(values)
                };
                stack.pop();
                result
            }
            _ => return Err(err("unsupported JSON value")),
        })
    }
    let mut budget = max_nodes;
    walk(lua, value, "$", 0, &mut budget, &mut Vec::new())
}

fn json_to_lua_value(lua: &Lua, value: &serde_json::Value, preserve_null: bool) -> mlua::Result<Value> {
    Ok(match value {
        serde_json::Value::Null => {
            if preserve_null {
                Value::NULL
            } else {
                Value::Nil
            }
        }
        serde_json::Value::Bool(b) => Value::Boolean(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                // u64 above i64::MAX and decimals: nearest f64 (lossless callers re-check the roundtrip).
                Value::Number(f)
            } else {
                return Err(rt_err("JSON number cannot be represented in Lua"));
            }
        }
        serde_json::Value::String(s) => Value::String(lua.create_string(s)?),
        serde_json::Value::Array(arr) => {
            let t = lua.create_table_with_capacity(arr.len(), 0)?;
            t.set_metatable(Some(lua.array_metatable()))?;
            for (i, v) in arr.iter().enumerate() {
                t.raw_set(i + 1, json_to_lua_value(lua, v, preserve_null)?)?;
            }
            Value::Table(t)
        }
        serde_json::Value::Object(map) => {
            let t = lua.create_table_with_capacity(0, map.len())?;
            for (k, v) in map {
                if !preserve_null && v.is_null() {
                    continue;
                }
                t.raw_set(k.as_str(), json_to_lua_value(lua, v, preserve_null)?)?;
            }
            Value::Table(t)
        }
    })
}

/// Convert a `serde_json::Value` to a Lua value, preserving `null` as `Value::NULL`.
pub fn json_to_lua_with_null(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    json_to_lua_value(lua, value, true)
}

/// Convert an already parsed JSON value to Lua without further loss. This cannot recover
/// duplicate keys lost during the initial serde_json parse.
pub fn json_to_lua_lossless(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    json_to_lua_lossless_bounded(lua, value, STRICT_JSON_MAX_NODES)
}

/// [`json_to_lua_lossless`] with an explicit node budget for the lossless roundtrip check.
/// The node budget is checked on the parsed JSON before any Lua value is allocated, with the
/// same node and depth accounting as [`strict_lua_to_json_bounded`].
pub fn json_to_lua_lossless_bounded(lua: &Lua, value: &serde_json::Value, max_nodes: usize) -> mlua::Result<Value> {
    fn within_budget(v: &serde_json::Value, depth: usize, budget: &mut usize) -> bool {
        if depth > 64 || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match v {
            serde_json::Value::Array(items) => items.iter().all(|v| within_budget(v, depth + 1, budget)),
            serde_json::Value::Object(map) => map.values().all(|v| within_budget(v, depth + 1, budget)),
            _ => true,
        }
    }
    if !within_budget(value, 0, &mut { max_nodes }) {
        return Err(rt_err("$: JSON value exceeds resource limit"));
    }
    let result = json_to_lua_value(lua, value, true)?;
    let roundtrip = strict_lua_to_json_bounded(lua, result.clone(), max_nodes)?;
    if !crate::schema::try_json_equal(value, &roundtrip).map_err(rt_err)? {
        fn difference(a: &serde_json::Value, b: &serde_json::Value, path: &str) -> String {
            match (a, b) {
                (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
                    for (key, value) in a {
                        let child = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                        match b.get(key) {
                            Some(other) if !crate::schema::json_equal(value, other) => {
                                return difference(value, other, &child);
                            }
                            None => return child,
                            _ => {}
                        }
                    }
                }
                (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
                    for (index, value) in a.iter().enumerate() {
                        let child = format!("{path}/{index}");
                        match b.get(index) {
                            Some(other) if !crate::schema::json_equal(value, other) => {
                                return difference(value, other, &child);
                            }
                            None => return child,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            path.to_string()
        }
        return Err(rt_err(format!(
            "{}: JSON value cannot be represented losslessly in Lua",
            difference(value, &roundtrip, "$")
        )));
    }
    Ok(result)
}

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
fn sort_json(v: &mut serde_json::Value) -> bool {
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

fn apply_marked_schemas(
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

// ---- functions inside config ------------------------------------------------------------------
// Config travels as JSON (layering, diffing, /config), which cannot hold Lua functions. Values like
// `mare.plugin("x", { on_done = function() end })` are swapped for a sentinel string that points
// into a registry in the Lua state, and swapped back wherever config becomes Lua again.

pub(crate) const FN_SENTINEL: &str = "\u{1}mare-fn:";
const FN_REGISTRY: &str = "mare.config_fns";

pub(crate) fn fn_registry(lua: &Lua) -> mlua::Result<Table> {
    match lua.named_registry_value::<Value>(FN_REGISTRY)? {
        Value::Table(t) => Ok(t),
        _ => {
            let t = lua.create_table()?;
            lua.set_named_registry_value(FN_REGISTRY, t.clone())?;
            Ok(t)
        }
    }
}

/// Save the current function mapping so an unsuccessful configuration evaluation cannot
/// replace functions referenced by the active JSON configuration.
pub fn snapshot_config_fns(lua: &Lua) -> mlua::Result<Table> {
    let snapshot = lua.create_table()?;
    for pair in fn_registry(lua)?.pairs::<Value, Value>() {
        let (key, value) = pair?;
        snapshot.raw_set(key, value)?;
    }
    Ok(snapshot)
}

/// Restore a mapping saved by [`snapshot_config_fns`].
pub fn restore_config_fn_registry(lua: &Lua, snapshot: Table) -> mlua::Result<()> {
    lua.set_named_registry_value(FN_REGISTRY, snapshot)
}

/// Retire mappings no longer produced by the current evaluation. Old callbacks remain available
/// while some live Lua object still holds them, without keeping every past config alive forever.
pub fn retire_config_fns(lua: &Lua) -> mlua::Result<()> {
    let reg = fn_registry(lua)?;
    let retired = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.raw_set("__mode", "v")?;
    retired.set_metatable(Some(mt))?;
    if let Value::Table(previous) = reg.raw_get::<Value>("__retired")? {
        for pair in previous.pairs::<Value, Value>() {
            let (key, value) = pair?;
            retired.raw_set(key, value)?;
        }
    }
    let mut live = std::collections::HashSet::new();
    if let Value::Table(seen) = reg.raw_get::<Value>("__seen")? {
        for pair in seen.pairs::<Value, Value>() {
            let (key, value) = pair?;
            if matches!(key, Value::Function(_))
                && let Value::String(id) = value
            {
                live.insert(id.to_str()?.to_string());
            }
        }
    }
    let mut stale = Vec::new();
    for pair in reg.clone().pairs::<Value, Value>() {
        let (key, value) = pair?;
        if let (Value::String(id), Value::Function(f)) = (key, value)
            && !live.contains(id.to_str()?.as_ref())
        {
            stale.push((id, f));
        }
    }
    for (id, f) in stale {
        retired.raw_set(id.clone(), f)?;
        reg.raw_set(id, Value::Nil)?;
    }
    reg.raw_set("__retired", retired)
}

/// Start a config evaluation: sentinel ids restart, so the same definition site gets the same id
/// on every evaluation (a `/reload config` without edits then shows no spurious changes).
pub fn begin_config_eval(lua: &Lua) -> mlua::Result<()> {
    let registry = fn_registry(lua)?;
    let epoch = registry.raw_get::<Option<u64>>("__epoch")?.unwrap_or(0).wrapping_add(1);
    registry.raw_set("__epoch", epoch)?;
    registry.raw_set("__seen", lua.create_table()?)
}

/// The per-VM hash key prevents a config fingerprint from revealing low-entropy captured secrets.
struct ConfigFingerprintKey(std::collections::hash_map::RandomState);

/// Read one upvalue without exposing Lua's unsafe debug library to configuration code.
pub(crate) fn config_upvalue(lua: &Lua, f: &mlua::Function, index: usize) -> mlua::Result<(Value, String)> {
    // SAFETY: `exec_raw` supplies a locked Lua state and a protected stack. The first argument is
    // the function, the second is an integer index, and `lua_getupvalue` pushes at most one value.
    // Copy the upvalue name onto the Lua stack before removing the two arguments; mlua converts
    // both results and restores the stack on return.
    unsafe {
        lua.exec_raw((f.clone(), index as i32), |state| {
            let index = mlua::ffi::lua_tointeger(state, 2) as i32;
            let name = mlua::ffi::lua_getupvalue(state, 1, index);
            if name.is_null() {
                mlua::ffi::lua_pushnil(state);
                mlua::ffi::lua_pushliteral(state, c"");
            } else {
                mlua::ffi::lua_pushstring(state, name);
            }
            mlua::ffi::lua_remove(state, 1);
            mlua::ffi::lua_remove(state, 1);
        })
    }
}

pub const COV_TARGET_REGISTRY: &str = "mare.lua_cov_target";

pub type CovLineCallback = fn(*mut std::ffi::c_void, &str, usize);

#[repr(C)]
struct CovTarget {
    cb: CovLineCallback,
    ctx: *mut std::ffi::c_void,
}

/// Returns true if `COV_TARGET_REGISTRY` is installed in `l`'s registry.
///
/// # Safety
/// `l` must be a valid Lua state pointer.
pub unsafe fn has_cov_hook_raw(l: *mut mlua::ffi::lua_State) -> bool {
    unsafe {
        mlua::ffi::lua_getfield(l, mlua::ffi::LUA_REGISTRYINDEX, c"mare.lua_cov_target".as_ptr());
        let ptr = mlua::ffi::lua_touserdata(l, -1);
        mlua::ffi::lua_pop(l, 1);
        !ptr.is_null()
    }
}

/// Dispatch a `LUA_HOOKLINE` event to the installed `CovTarget` (if any).
///
/// # Safety
/// `l` and `ar` must be valid pointers provided by a Lua debug hook.
pub unsafe fn dispatch_cov_line_hook(l: *mut mlua::ffi::lua_State, ar: *mut mlua::ffi::lua_Debug) {
    unsafe {
        if mlua::ffi::lua_getinfo(l, c"Sl".as_ptr(), ar) == 0 {
            return;
        }
        let line = (*ar).currentline;
        if line <= 0 {
            return;
        }
        let src_ptr = (*ar).source;
        if src_ptr.is_null() {
            return;
        }
        let Ok(source) = std::ffi::CStr::from_ptr(src_ptr).to_str() else {
            return;
        };
        mlua::ffi::lua_getfield(l, mlua::ffi::LUA_REGISTRYINDEX, c"mare.lua_cov_target".as_ptr());
        let ptr = mlua::ffi::lua_touserdata(l, -1) as *const CovTarget;
        mlua::ffi::lua_pop(l, 1);
        if !ptr.is_null() {
            let target = &*ptr;
            (target.cb)(target.ctx, source, line as usize);
        }
    }
}

unsafe extern "C-unwind" fn cov_c_line_hook(l: *mut mlua::ffi::lua_State, ar: *mut mlua::ffi::lua_Debug) {
    unsafe {
        dispatch_cov_line_hook(l, ar);
    }
}

/// Install a C-level Lua line hook on the main thread and register it for child threads.
///
/// # Safety
/// `ctx` must remain valid until the `Lua` instance is dropped.
pub unsafe fn install_cov_hook(lua: &Lua, cb: CovLineCallback, ctx: *mut std::ffi::c_void) -> mlua::Result<()> {
    let target = Box::into_raw(Box::new(CovTarget { cb, ctx }));
    let ud = Value::LightUserData(mlua::LightUserData(target.cast()));
    lua.set_named_registry_value(COV_TARGET_REGISTRY, ud)?;
    // Free the boxed CovTarget when the Lua VM is dropped.
    struct TargetDrop(*mut CovTarget);
    impl Drop for TargetDrop {
        fn drop(&mut self) {
            unsafe { drop(Box::from_raw(self.0)) };
        }
    }
    lua.set_app_data(TargetDrop(target));
    let main_th = lua.current_thread();
    unsafe {
        mlua::ffi::lua_sethook(
            main_th.to_pointer() as *mut mlua::ffi::lua_State,
            Some(cov_c_line_hook),
            mlua::ffi::LUA_MASKLINE as _,
            0,
        );
    }
    Ok(())
}

/// Attach the active Lua coverage line hook (if any) to a newly created thread/coroutine.
pub fn attach_cov_hook(lua: &Lua, th: &mlua::Thread) {
    let Ok(Value::LightUserData(_)) = lua.named_registry_value::<Value>(COV_TARGET_REGISTRY) else {
        return;
    };
    unsafe {
        let state = th.to_pointer() as *mut mlua::ffi::lua_State;
        if let Some(existing) = mlua::ffi::lua_gethook(state) {
            let mask = mlua::ffi::lua_gethookmask(state);
            let count = mlua::ffi::lua_gethookcount(state);
            if (mask & mlua::ffi::LUA_MASKLINE as std::ffi::c_int) == 0 {
                mlua::ffi::lua_sethook(state, Some(existing), mask | mlua::ffi::LUA_MASKLINE as std::ffi::c_int, count);
            }
        } else {
            mlua::ffi::lua_sethook(state, Some(cov_c_line_hook), mlua::ffi::LUA_MASKLINE as _, 0);
        }
    }
}

/// Call `f(args)` asynchronously, attaching the Lua coverage hook if active.
pub async fn call_async<R: mlua::FromLuaMulti>(
    lua: &Lua,
    f: &mlua::Function,
    args: impl mlua::IntoLuaMulti,
) -> mlua::Result<R> {
    if matches!(lua.named_registry_value::<Value>(COV_TARGET_REGISTRY), Ok(Value::LightUserData(_))) {
        const KEY: &str = "mare.cov_call_wrapper";
        let wrapper = match lua.named_registry_value::<mlua::Function>(KEY) {
            Ok(wrapper) => wrapper,
            Err(_) => {
                let attach = lua.create_function(|lua, ()| {
                    attach_cov_hook(lua, &lua.current_thread());
                    Ok(())
                })?;
                let wrapper: mlua::Function = lua
                    .load("local attach = ...; return function(f, ...) attach(); return f(...) end")
                    .set_name("=mare.cov_call_wrapper")
                    .call(attach)?;
                lua.set_named_registry_value(KEY, &wrapper)?;
                wrapper
            }
        };
        wrapper.call_async::<R>((f.clone(), args)).await
    } else {
        f.call_async::<R>(args).await
    }
}

/// Deterministically encode a closure and its inspectable upvalues. `None` means the value could
/// not be compared safely (cycle, alias, opaque handle, metatable, or size limit), so callers must
/// conservatively treat it as changed on the next configuration evaluation.
fn config_fingerprint_value(
    lua: &Lua,
    value: Value,
    stack: &mut Vec<usize>,
    seen: &mut std::collections::HashSet<usize>,
    budget: &mut usize,
    environment: bool,
) -> mlua::Result<Option<Vec<u8>>> {
    if *budget == 0 || stack.len() >= 32 {
        return Ok(None);
    }
    *budget -= 1;
    let mut result = Vec::new();
    let mut append = |part: &[u8]| {
        result.extend_from_slice(&(part.len() as u64).to_le_bytes());
        result.extend_from_slice(part);
    };
    match value {
        Value::Nil => append(b"nil"),
        Value::Boolean(v) => append(if v { b"true" } else { b"false" }),
        Value::Integer(v) => {
            append(b"integer");
            append(&v.to_le_bytes());
        }
        Value::Number(v) => {
            append(b"number");
            append(&v.to_bits().to_le_bytes());
        }
        Value::String(v) => {
            append(b"string");
            append(v.as_bytes().as_ref());
        }
        Value::Table(t) => {
            let isolated_environment = if environment {
                if let Some(mt) = t.metatable() {
                    let only_global_index = mt.raw_get::<Value>("__index")? == Value::Table(lua.globals())
                        && mt.clone().pairs::<Value, Value>().count() == 1;
                    only_global_index && t.raw_get::<Value>("_G")? == Value::Table(t.clone())
                } else {
                    false
                }
            } else {
                false
            };
            if t.metatable().is_some() && !isolated_environment {
                return Ok(None);
            }
            let pointer = t.to_pointer() as usize;
            // A repeated reference can change equality even when both tables have the same
            // contents. Treat aliases as opaque instead of collapsing their identities.
            if !seen.insert(pointer) {
                return Ok(None);
            }
            stack.push(pointer);
            let mut entries = Vec::new();
            for pair in t.pairs::<Value, Value>() {
                let (key, value) = pair?;
                // Isolated environments contain a self-reference and fall back to live globals.
                if isolated_environment && matches!(&key, Value::String(s) if s.as_bytes().as_ref() == b"_G") {
                    continue;
                }
                // Config chunks can bind a forwarding mare view in their private environment.
                // It follows the live runtime after commit; its identity is not a captured value.
                if isolated_environment
                    && matches!(&key, Value::String(s) if s.as_bytes().as_ref() == b"mare")
                    && matches!(&value, Value::Table(v) if v.raw_get::<Option<bool>>("__mare_config_view").ok().flatten() == Some(true))
                {
                    continue;
                }
                let Some(key) = config_fingerprint_value(lua, key, stack, seen, budget, false)? else {
                    stack.pop();
                    return Ok(None);
                };
                let Some(value) = config_fingerprint_value(lua, value, stack, seen, budget, false)? else {
                    stack.pop();
                    return Ok(None);
                };
                entries.push((key, value));
            }
            stack.pop();
            entries.sort();
            append(b"table");
            for (key, value) in entries {
                append(&key);
                append(&value);
            }
        }
        Value::Function(f) => {
            let info = f.info();
            if info.what == "C" {
                return Ok(None);
            }
            let pointer = f.to_pointer() as usize;
            // A repeated reference can change equality even when both tables have the same
            // contents. Treat aliases as opaque instead of collapsing their identities.
            if !seen.insert(pointer) {
                return Ok(None);
            }
            stack.push(pointer);
            append(b"function");
            append(&f.dump(true));
            for index in 1..=info.num_upvalues as usize {
                let (value, name) = config_upvalue(lua, &f, index)?;
                let Some(value) = config_fingerprint_value(lua, value, stack, seen, budget, name == "_ENV")? else {
                    stack.pop();
                    return Ok(None);
                };
                append(name.as_bytes());
                append(&value);
            }
            stack.pop();
        }
        _ => return Ok(None),
    }
    Ok(Some(result))
}

fn config_function_fingerprint(lua: &Lua, reg: &Table, f: &mlua::Function) -> mlua::Result<u64> {
    use std::hash::{BuildHasher, Hash, Hasher};
    let key = match lua.app_data_ref::<ConfigFingerprintKey>() {
        Some(key) => key.0.clone(),
        None => {
            let key = std::collections::hash_map::RandomState::new();
            lua.set_app_data(ConfigFingerprintKey(key.clone()));
            key
        }
    };
    let mut hash = key.build_hasher();
    match config_fingerprint_value(
        lua,
        Value::Function(f.clone()),
        &mut Vec::new(),
        &mut Default::default(),
        &mut 4096,
        false,
    )? {
        Some(value) => value.hash(&mut hash),
        None => {
            // For state that cannot be compared, never infer equality across evaluations.
            f.dump(true).hash(&mut hash);
            reg.raw_get::<Option<u64>>("__epoch")?.unwrap_or(0).hash(&mut hash);
        }
    }
    Ok(hash.finish())
}

fn stash_fns(lua: &Lua, reg: &Table, v: Value, depth: usize) -> mlua::Result<Value> {
    Ok(match v {
        Value::Function(f) => {
            // The fingerprint covers bytecode and inspectable captured values. Unknown state
            // is treated as changed rather than retaining an obsolete callback.
            let body = config_function_fingerprint(lua, reg, &f)?;
            // id = definition site + body + occurrence index within this evaluation
            let info = f.info();
            let site = format!("{}:{}", info.source.as_deref().unwrap_or("?"), info.line_defined.unwrap_or(0));
            let seen: Table = match reg.raw_get::<Value>("__seen")? {
                Value::Table(t) => t,
                _ => {
                    let t = lua.create_table()?;
                    reg.raw_set("__seen", t.clone())?;
                    t
                }
            };
            // the same function value reused in several places keeps one id
            let id = match seen.raw_get::<Option<String>>(f.clone())? {
                Some(id) => id,
                None => {
                    let n = seen.raw_get::<Option<i64>>(site.clone())?.unwrap_or(0) + 1;
                    seen.raw_set(site.clone(), n)?;
                    let id = format!("{site}#{n}:{body:016x}");
                    seen.raw_set(f.clone(), id.clone())?;
                    id
                }
            };
            reg.raw_set(id.clone(), f)?;
            Value::String(lua.create_string(format!("{FN_SENTINEL}{id}"))?)
        }
        Value::Table(t) if depth < 32 => {
            // copy only when the table holds a function somewhere; plain data passes through
            let out = lua.create_table()?;
            let mut changed = false;
            for kv in t.pairs::<Value, Value>() {
                let (k, val) = kv?;
                let nv = stash_fns(lua, reg, val.clone(), depth + 1)?;
                changed |= nv != val;
                out.raw_set(k, nv)?;
            }
            if changed {
                if let Some(mt) = t.metatable() {
                    out.set_metatable(Some(mt))?;
                }
                Value::Table(out)
            } else {
                Value::Table(t)
            }
        }
        v => v,
    })
}

/// Lua → JSON for config: like [`lua_to_json`], but functions survive as registry sentinels
/// (restore them with [`restore_config_fns`]).
pub fn config_to_json(lua: &Lua, v: Value) -> mlua::Result<serde_json::Value> {
    let reg = fn_registry(lua)?;
    lua_to_json(lua, stash_fns(lua, &reg, v, 0)?)
}

/// Replace function sentinels (from [`config_to_json`]) inside `v` with the functions, in place.
pub fn restore_config_fns(lua: &Lua, v: Value) -> mlua::Result<Value> {
    fn walk(reg: &Table, v: Value, depth: usize) -> mlua::Result<Value> {
        Ok(match v {
            Value::String(s) => match s.to_str().ok().and_then(|x| x.strip_prefix(FN_SENTINEL).map(str::to_string)) {
                Some(id) => match reg.raw_get::<Value>(id.as_str())? {
                    Value::Nil => match reg.raw_get::<Value>("__retired")? {
                        Value::Table(retired) => match retired.raw_get::<Value>(id)? {
                            Value::Nil => Value::String(s),
                            f => f,
                        },
                        _ => Value::String(s),
                    },
                    f => f,
                },
                None => Value::String(s),
            },
            Value::Table(t) if depth < 32 => {
                for kv in t.clone().pairs::<Value, Value>() {
                    let (k, val) = kv?;
                    if matches!(val, Value::String(_) | Value::Table(_)) {
                        let nv = walk(reg, val.clone(), depth + 1)?;
                        if nv != val {
                            t.raw_set(k, nv)?;
                        }
                    }
                }
                Value::Table(t)
            }
            v => v,
        })
    }
    walk(&fn_registry(lua)?, v, 0)
}

/// JSON → Lua for config, restoring functions stashed by [`config_to_json`].
pub fn config_to_lua(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    restore_config_fns(lua, json_to_lua(lua, v)?)
}

pub fn table_or_empty(lua: &Lua, t: Option<Table>) -> mlua::Result<Table> {
    match t {
        Some(t) => Ok(t),
        None => lua.create_table(),
    }
}

pub fn rt_err(msg: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(msg.to_string())
}

/// Return `(nil, err)` pair convention helper.
pub fn nil_err(lua: &Lua, e: impl std::fmt::Display) -> mlua::Result<mlua::MultiValue> {
    let _ = lua;
    Ok(mlua::MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(e.to_string())?)]))
}

/// A fresh environment for a plugin chunk or init.lua: globals written there stay there
/// (`_G` points at the env itself); reads fall back to the shared globals. The standard library
/// tables are frozen (see `freeze_stdlib`), so plugins cannot patch them for everyone.
pub fn isolated_env(lua: &Lua) -> mlua::Result<Table> {
    let env = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))?;
    env.set("_G", env.clone())?;
    Ok(env)
}

pub struct TaskHandle {
    handle: AsyncMutex<Option<JoinHandle<()>>>,
    abort: tokio::task::AbortHandle,
    result: std::sync::Mutex<Option<mlua::Result<MultiValue>>>,
    result_rx: AsyncMutex<Option<tokio::sync::oneshot::Receiver<mlua::Result<MultiValue>>>>,
}

#[cfg(debug_assertions)]
struct FailNextTaskWrap(std::cell::Cell<bool>);

#[cfg(debug_assertions)]
pub fn fail_next_task_wrap(lua: &Lua) {
    lua.set_app_data(FailNextTaskWrap(std::cell::Cell::new(true)));
}

impl TaskHandle {
    pub fn wrap(lua: &Lua, h: JoinHandle<()>) -> mlua::Result<AnyUserData> {
        let abort = h.abort_handle();
        Self::finish(
            lua,
            Self {
                handle: AsyncMutex::new(Some(h)),
                abort: abort.clone(),
                result: std::sync::Mutex::new(None),
                result_rx: AsyncMutex::new(None),
            },
            &abort,
        )
    }

    // the one allocation boundary of both paths: dropping a JoinHandle detaches its task, so if
    // allocating the Lua handle fails (injected or real) a registered task must not continue
    // without an owner able to observe it
    fn finish(lua: &Lua, task: Self, abort: &tokio::task::AbortHandle) -> mlua::Result<AnyUserData> {
        #[cfg(debug_assertions)]
        let fail = lua.app_data_ref::<FailNextTaskWrap>().is_some_and(|fail| fail.0.replace(false));
        #[cfg(not(debug_assertions))]
        let fail = false;
        let result = if fail {
            drop(task);
            Err(mlua::Error::runtime("injected task handle allocation failure"))
        } else {
            lua.create_userdata(task)
        };
        if result.is_err() {
            abort.abort();
        }
        result
    }

    pub fn spawn(lua: &Lua, f: Function, args: MultiValue) -> mlua::Result<AnyUserData> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // work spawned from a tool call stays inside its execution context (SPEC §3.6)
        let inherited = match crate::exec_ctx::current(lua) {
            Some(ctx) => Some(crate::exec_ctx::scoped_call(lua, Some(ctx), f.clone(), args.clone())?),
            None => None,
        };
        let h = crate::authority::spawn_local(async move {
            let r = match inherited {
                Some(call) => call.await,
                None => f.call_async::<MultiValue>(args).await,
            };
            if let Err(e) = &r {
                tracing::debug!("task error: {e}");
            }
            let _ = tx.send(r);
        });
        let abort = h.abort_handle();
        // the cordis tree's `ctx:spawn` comes here through `mare.task.spawn`
        Self::finish(
            lua,
            Self {
                handle: AsyncMutex::new(Some(h)),
                abort: abort.clone(),
                result: std::sync::Mutex::new(None),
                result_rx: AsyncMutex::new(Some(rx)),
            },
            &abort,
        )
    }
}

impl UserData for TaskHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // task:wait() -> results... (raises the task's error)
        m.add_async_method("wait", |_, this, ()| async move {
            // every waiter gets the result: the first takes the receiver and stores it, the others
            // (waiting on that lock meanwhile) read what it stored
            if let Some(rx) = this.result_rx.lock().await.take() {
                let r = rx.await.unwrap_or_else(|_| Err(mlua::Error::runtime("cancelled")));
                *this.result.lock().unwrap() = Some(r);
            } else {
                let stored = this.result.lock().unwrap().is_some();
                if !stored && let Some(h) = this.handle.lock().await.take() {
                    let _ = h.await;
                    return Ok(MultiValue::new());
                }
            }
            match this.result.lock().unwrap().as_ref() {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(MultiValue::new()),
            }
        });
        m.add_method("abort", |_, this, ()| {
            this.abort.abort();
            Ok(())
        });
        m.add_method("done", |_, this, ()| Ok(this.abort.is_finished()));
    }
}

/// Lua-exposed wrapper around a `tokio_util::sync::CancellationToken`.
#[derive(Clone)]
pub struct Token(pub tokio_util::sync::CancellationToken);

impl UserData for Token {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("cancel", |_, this, ()| {
            this.0.cancel();
            Ok(())
        });
        m.add_method("is_cancelled", |_, this, ()| Ok(this.0.is_cancelled()));
        m.add_method("child", |_, this, ()| Ok(Self(this.0.child_token())));
        m.add_async_method("wait", |_, this, ()| async move {
            this.0.cancelled().await;
            Ok(())
        });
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

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Waker};

    #[test]
    fn cancelled_nested_call_closes_scopes_with_and_without_coverage() {
        for coverage in [false, true] {
            let mut ctx = 0_u8;
            let lua = mlua::Lua::new();
            if coverage {
                fn noop(_: *mut std::ffi::c_void, _: &str, _: usize) {}
                // The context outlives the Lua VM and the callback does not dereference it.
                unsafe { super::install_cov_hook(&lua, noop, (&mut ctx as *mut u8).cast()).unwrap() };
            }
            let globals = lua.globals();
            globals.set("CLOSED", false).unwrap();
            globals.set("STARTED", false).unwrap();
            globals
                .set("pending", lua.create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>()).unwrap())
                .unwrap();
            let g: mlua::Function = lua
                .load(
                    r#"return function()
                        local c <close> = setmetatable({}, {__close = function() CLOSED = true end})
                        STARTED = true
                        pending()
                    end"#,
                )
                .eval()
                .unwrap();
            globals
                .set(
                    "nested",
                    lua.create_async_function(move |lua, ()| {
                        let g = g.clone();
                        async move { super::call_async::<()>(&lua, &g, ()).await }
                    })
                    .unwrap(),
                )
                .unwrap();
            let f: mlua::Function = lua.load("return function() return nested() end").eval().unwrap();
            let mut call = Box::pin(super::call_async::<()>(&lua, &f, ()));
            assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            assert!(globals.get::<bool>("STARTED").unwrap());
            assert!(!globals.get::<bool>("CLOSED").unwrap());
            drop(call);
            assert!(globals.get::<bool>("CLOSED").unwrap(), "scope not closed with coverage={coverage}");
        }
    }

    fn nested_pending(lua: &mlua::Lua) -> mlua::Function {
        let globals = lua.globals();
        globals.set("STARTED", false).unwrap();
        globals.set("CLOSED", false).unwrap();
        globals
            .set("pending", lua.create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>()).unwrap())
            .unwrap();
        globals
            .set(
                "closed",
                lua.create_function(|lua, ()| {
                    let ctx = crate::exec_ctx::current(lua);
                    lua.globals().set("CLOSED_TOOL", ctx.and_then(|ctx| ctx.get::<String>("tool").ok()))?;
                    lua.globals().set("CLOSED", true)
                })
                .unwrap(),
            )
            .unwrap();
        let inner: mlua::Function = lua
            .load(
                r#"return function()
                    local c <close> = setmetatable({}, {__close = function() closed() end})
                    STARTED = true
                    pending()
                end"#,
            )
            .eval()
            .unwrap();
        globals
            .set(
                "nested",
                lua.create_async_function(move |lua, ()| {
                    let inner = inner.clone();
                    async move { super::call_async::<()>(&lua, &inner, ()).await }
                })
                .unwrap(),
            )
            .unwrap();
        lua.load("return function() nested() end").eval().unwrap()
    }

    fn context(lua: &mlua::Lua) -> mlua::Table {
        let ctx = lua.create_table().unwrap();
        ctx.set("tool", "captured").unwrap();
        ctx
    }

    fn assert_closed(lua: &mlua::Lua) {
        let globals = lua.globals();
        assert!(globals.get::<bool>("CLOSED").unwrap(), "nested scope was not closed on cancellation");
        assert_eq!(globals.get::<String>("CLOSED_TOOL").unwrap(), "captured");
    }

    #[test]
    fn cancelled_run_in_closes_nested_scope() {
        let lua = mlua::Lua::new();
        let f = nested_pending(&lua);
        let mut call = Box::pin(crate::exec_ctx::run_in(&lua, context(&lua), f, mlua::MultiValue::new()));
        assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(lua.globals().get::<bool>("STARTED").unwrap());
        assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
        drop(call);
        assert_closed(&lua);
    }

    #[test]
    fn cancelled_call_in_closes_nested_scope() {
        let lua = mlua::Lua::new();
        let f = nested_pending(&lua);
        let mut call = Box::pin(crate::exec_ctx::call_in::<()>(&lua, Some(context(&lua)), f, ()));
        assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(lua.globals().get::<bool>("STARTED").unwrap());
        assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
        drop(call);
        assert_closed(&lua);
    }

    #[tokio::test]
    async fn cancelled_inherited_spawn_closes_nested_scope() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = mlua::Lua::new();
                let f = nested_pending(&lua);
                let launch = lua
                    .create_function(|lua, f: mlua::Function| super::TaskHandle::spawn(lua, f, mlua::MultiValue::new()))
                    .unwrap();
                let owner = lua.create_thread(launch).unwrap();
                crate::exec_ctx::bind(&lua, &owner, Some(context(&lua))).unwrap();
                let task: mlua::AnyUserData = owner.resume(f).unwrap();
                tokio::task::yield_now().await;
                assert!(lua.globals().get::<bool>("STARTED").unwrap());
                assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
                let abort = task.borrow::<super::TaskHandle>().unwrap().abort.clone();
                abort.abort();
                while !abort.is_finished() {
                    tokio::task::yield_now().await;
                }
                assert_closed(&lua);
            })
            .await;
    }

    #[cfg(debug_assertions)]
    #[test]
    fn spawn_aborts_its_task_when_the_handle_allocation_fails() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let lua = mlua::Lua::new();
            let ran = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = ran.clone();
            let f = lua
                .create_async_function(move |_, ()| {
                    let flag = flag.clone();
                    async move {
                        flag.set(true);
                        Ok(())
                    }
                })
                .unwrap();
            super::fail_next_task_wrap(&lua);
            let err = super::TaskHandle::spawn(&lua, f, mlua::MultiValue::new()).unwrap_err();
            assert!(err.to_string().contains("injected task handle allocation failure"), "{err}");
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(!ran.get(), "the spawned task kept running without an owner");
        });
    }

    #[test]
    fn lua_tables_encode_with_sorted_keys_except_ordered_properties() {
        let lua = mlua::Lua::new();
        let v: mlua::Value = lua
            .load(r#"return { zeta = 1, alpha = { y = 2, b = 3 }, schema = { ["x-mare-order"] = { "z", "a" }, properties = { a = 1, z = 2 } } }"#)
            .eval()
            .unwrap();
        if let mlua::Value::Table(t) = &v {
            super::mark_tool_schema(&lua, &t.get::<mlua::Value>("schema").unwrap()).unwrap();
        }
        let j = super::lua_to_json(&lua, v).unwrap();
        assert_eq!(
            serde_json::to_string(&j).unwrap(),
            r#"{"alpha":{"b":3,"y":2},"schema":{"properties":{"z":2,"a":1}},"zeta":1}"#
        );
    }
    #[test]
    fn strict_json_rejects_loss_and_preserves_user_order_keys() {
        use mlua::Value;
        let lua = mlua::Lua::new();
        for source in [
            "return { value = function() end }",
            "return { [1] = 1, [3] = 3 }",
            "return { value = 0/0 }",
            "local t = {}; t.self = t; return t",
            "return setmetatable({}, {})",
            "return { [true] = 1 }",
        ] {
            let v: Value = lua.load(source).eval().unwrap();
            assert!(super::strict_lua_to_json(&lua, v).is_err(), "{source}");
        }
        let invalid: Value = lua.load("return { properties = { x = { const = 0/0 } } }").eval().unwrap();
        let error = super::strict_lua_to_json(&lua, invalid).unwrap_err().to_string();
        assert!(error.contains("$/properties/x/const"), "{error}");
        let source = serde_json::json!({"x-mare-order":["a"], "properties":{"x-mare-order": 1}, "null":null, "array":[], "object":{}});
        let value = super::json_to_lua_lossless(&lua, &source).unwrap();
        assert_eq!(super::strict_lua_to_json(&lua, value.clone()).unwrap(), source);
        assert_eq!(super::lua_to_json(&lua, value).unwrap(), source);
        let schema: Value = super::json_to_lua(
            &lua,
            &serde_json::json!({"type":"object", "x-mare-order":["z","a"],
            "properties":{"a":{"const":{"x-mare-order":["kept"],"properties":{}}},"z":{"type":"string"}}}),
        )
        .unwrap();
        super::mark_tool_schema(&lua, &schema).unwrap();
        let encoded = super::lua_to_json(&lua, schema).unwrap();
        assert_eq!(encoded["properties"]["a"]["const"]["x-mare-order"], serde_json::json!(["kept"]));
        assert!(encoded.get("x-mare-order").is_none());
        assert_eq!(encoded["properties"].as_object().unwrap().keys().next().unwrap(), "z");
        let nested = super::json_to_lua(
            &lua,
            &serde_json::json!({"type":"object", "properties":{
                "nested":{"type":"object", "x-mare-order":["z","a"], "properties":{"a":{},"z":{}}}
            }}),
        )
        .unwrap();
        super::mark_tool_schema(&lua, &nested).unwrap();
        let encoded = super::lua_to_json(&lua, nested).unwrap();
        assert_eq!(encoded["properties"]["nested"]["properties"].as_object().unwrap().keys().next().unwrap(), "z");
        assert!(encoded["properties"]["nested"].get("x-mare-order").is_none());
    }

    #[test]
    fn lossless_json_rejects_integers_that_lua_cannot_represent() {
        let lua = mlua::Lua::new();
        let error = super::json_to_lua_lossless(&lua, &serde_json::json!({"properties":{"n":{"const":u64::MAX}}}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("$/properties/n/const"), "{error}");
    }

    #[test]
    fn lossless_json_to_lua_rejects_over_budget_before_allocating() {
        let lua = mlua::Lua::new();
        let big = serde_json::Value::Array((0..200_000).map(serde_json::Value::from).collect());
        lua.gc_collect().unwrap();
        lua.gc_stop();
        let before = lua.used_memory();
        let error = super::json_to_lua_lossless_bounded(&lua, &big, 1_000).unwrap_err().to_string();
        let grown = lua.used_memory().saturating_sub(before);
        assert!(error.contains("exceeds resource limit"), "{error}");
        // A 200k-element Lua array would take megabytes; the budget check allocates nothing.
        assert!(grown < 64 * 1024, "allocated {grown} bytes before rejecting");
        let deep = (0..70).fold(serde_json::json!(1), |v, _| serde_json::json!([v]));
        assert!(super::json_to_lua_lossless_bounded(&lua, &deep, 1_000).is_err());
        let fits = serde_json::json!({"a": [1, 2, {"b": null}]});
        assert!(super::json_to_lua_lossless_bounded(&lua, &fits, 6).is_ok());
        assert!(super::json_to_lua_lossless_bounded(&lua, &fits, 5).is_err());
    }

    #[test]
    fn lua_to_json_converts_non_utf8_strings_lossily() {
        let lua = mlua::Lua::new();
        let bad = lua.create_string(b"prefix\xe4\xb8").unwrap();
        let j = super::lua_to_json(&lua, mlua::Value::String(bad.clone())).unwrap();
        assert_eq!(j, serde_json::json!("prefix\u{FFFD}"));

        let tbl = lua.create_table().unwrap();
        tbl.set("text", bad.clone()).unwrap();
        let arr = lua.create_table().unwrap();
        arr.set(1, bad.clone()).unwrap();
        tbl.set("arr", arr).unwrap();
        let nested = super::lua_to_json(&lua, mlua::Value::Table(tbl)).unwrap();
        assert_eq!(nested["text"], serde_json::json!("prefix\u{FFFD}"));
        assert_eq!(nested["arr"], serde_json::json!(["prefix\u{FFFD}"]));

        // Strict conversion continues to reject non-UTF-8 strings.
        assert!(super::strict_lua_to_json(&lua, mlua::Value::String(bad)).is_err());
    }

    #[test]
    fn lua_to_json_rejects_non_utf8_object_keys() {
        let lua = mlua::Lua::new();
        let key_a = lua.create_string(b"prefix\xe4\xb8").unwrap();
        let key_b = lua.create_string(b"prefix\xe4\xb9").unwrap();
        let tbl = lua.create_table().unwrap();
        tbl.set(key_a.clone(), "first").unwrap();
        tbl.set(key_b, "second").unwrap();
        assert!(
            super::lua_to_json(&lua, mlua::Value::Table(tbl)).is_err(),
            "distinct non-UTF-8 object keys must be rejected instead of colliding via U+FFFD"
        );

        let outer = lua.create_table().unwrap();
        let inner = lua.create_table().unwrap();
        inner.set(key_a, "val").unwrap();
        outer.set("nested", inner).unwrap();
        assert!(
            super::lua_to_json(&lua, mlua::Value::Table(outer)).is_err(),
            "nested non-UTF-8 object keys must also be rejected"
        );
    }

    #[test]
    fn lua_to_json_lossy_reports_non_utf8_replacements() {
        let lua = mlua::Lua::new();
        let clean = lua.create_string("hello").unwrap();
        let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::String(clean.clone())).unwrap();
        assert_eq!(j, serde_json::json!("hello"));
        assert!(!lossy);

        let bad = lua.create_string(b"ab\xe4\xb8").unwrap();
        let tbl = lua.create_table().unwrap();
        tbl.set("raw", bad.clone()).unwrap();
        let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::Table(tbl)).unwrap();
        assert_eq!(j["raw"], serde_json::json!("ab\u{FFFD}"));
        assert!(lossy);

        // Counter must not leak across calls, including after an error.
        let bad_key_tbl = lua.create_table().unwrap();
        bad_key_tbl.set(bad, "val").unwrap();
        assert!(super::lua_to_json_lossy(&lua, mlua::Value::Table(bad_key_tbl)).is_err());

        let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::String(clean)).unwrap();
        assert_eq!(j, serde_json::json!("hello"));
        assert!(!lossy);
    }

    #[test]
    fn lua_to_json_lossy_bounded_rejects_over_budget_before_allocating() {
        use mlua::LuaSerdeExt;
        let lua = mlua::Lua::new();
        let big = lua.create_table().unwrap();
        big.set_metatable(Some(lua.array_metatable())).unwrap();
        for i in 1..=200_000 {
            big.raw_set(i, i).unwrap();
        }
        lua.gc_collect().unwrap();
        lua.gc_stop();
        let before = lua.used_memory();
        let error = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(big), 1_000).unwrap_err().to_string();
        let grown = lua.used_memory().saturating_sub(before);
        assert!(error.contains("exceeds resource limit"), "{error}");
        assert!(grown < 64 * 1024, "allocated {grown} bytes before rejecting");

        let fits = lua.create_table().unwrap();
        let arr = lua.create_table().unwrap();
        arr.set_metatable(Some(lua.array_metatable())).unwrap();
        arr.raw_set(1, 1).unwrap();
        arr.raw_set(2, lua.create_string(b"ab\xe4\xb8").unwrap()).unwrap();
        arr.raw_set(3, f64::NAN).unwrap();
        fits.set("a", arr).unwrap();
        let (j, lossy) = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(fits.clone()), 5).unwrap();
        assert!(lossy);
        assert_eq!(j, serde_json::json!({ "a": [1, "ab\u{FFFD}", null] }));
        assert!(super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(fits), 4).is_err());

        let bad_key = lua.create_table().unwrap();
        bad_key.set(lua.create_string(b"k\xe4\xb8").unwrap(), "v").unwrap();
        let key_err = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(bad_key), 10).unwrap_err().to_string();
        assert!(key_err.contains("UTF-8"), "{key_err}");
    }
}
