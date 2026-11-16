//! Defaults from a `config_schema` (SPEC 5.8.2 第 2 条): one declaration per option
//! `{ type, default, desc, fields?, … }`. The kernel builds a plugin's `cfg` from it and the config
//! layer checks values against it (`config_api.lua`), so the two never disagree.

use mlua::{Lua, LuaSerdeExt, Table, Value};

/// The defaults a schema declares: each entry's `default` (a table is copied, never shared), and
/// for an `object` entry with `fields` its fields' defaults with the entry's own `default` on top.
/// An entry without a default is absent (unset), as `nil` is in Lua.
pub fn defaults(lua: &Lua, schema: &Table) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    for pair in schema.pairs::<Value, Value>() {
        let (key, entry) = pair?;
        let Value::Table(entry) = entry else { continue };
        let fields = match (entry.raw_get::<Value>("type")?, entry.raw_get::<Value>("fields")?) {
            (Value::String(t), Value::Table(fields)) if t.to_str().is_ok_and(|t| t == "object") => Some(fields),
            _ => None,
        };
        let value = match (fields, entry.raw_get::<Value>("default")?) {
            (Some(fields), own) => {
                let nested = defaults(lua, &fields)?;
                if let Value::Table(own) = own {
                    for pair in deep_copy(lua, &own)?.pairs::<Value, Value>() {
                        let (k, v) = pair?;
                        nested.raw_set(k, v)?;
                    }
                }
                Value::Table(nested)
            }
            (None, Value::Table(t)) => {
                let copy = deep_copy(lua, &t)?;
                // a list default stays a list when empty (`{}` would encode as an object)
                if entry.raw_get::<Value>("type")?.as_string().is_some_and(|t| t.to_str().is_ok_and(|t| t == "list")) {
                    copy.set_metatable(Some(lua.array_metatable()))?;
                }
                Value::Table(copy)
            }
            (None, v) => v,
        };
        if !value.is_nil() {
            out.raw_set(key, value)?;
        }
    }
    Ok(out)
}

fn deep_copy(lua: &Lua, t: &Table) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    for pair in t.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let v = match v {
            Value::Table(inner) => Value::Table(deep_copy(lua, &inner)?),
            v => v,
        };
        out.raw_set(k, v)?;
    }
    if let Some(mt) = t.metatable() {
        out.set_metatable(Some(mt))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn defaults_follow_entries_and_nested_fields() {
        let lua = mlua::Lua::new();
        let schema: mlua::Table = lua
            .load(
                r#"return {
                    n = { type = "integer", default = 1 },
                    unset = { type = "string" },
                    group = { type = "object", default = { b = 3 }, fields = {
                        a = { type = "boolean", default = false }, b = { type = "integer", default = 2 } } },
                    list = { type = "list", default = { "x" } },
                }"#,
            )
            .eval()
            .unwrap();
        let d = super::defaults(&lua, &schema).unwrap();
        assert_eq!(d.get::<i64>("n").unwrap(), 1);
        assert!(d.get::<mlua::Value>("unset").unwrap().is_nil());
        let group: mlua::Table = d.get("group").unwrap();
        assert!(!group.get::<bool>("a").unwrap());
        assert_eq!(group.get::<i64>("b").unwrap(), 3, "the entry's own default over its fields'");
        let list: mlua::Table = d.get("list").unwrap();
        let declared: mlua::Table = schema.get::<mlua::Table>("list").unwrap().get("default").unwrap();
        assert_ne!(list.to_pointer(), declared.to_pointer(), "copied, never shared");
    }
}
