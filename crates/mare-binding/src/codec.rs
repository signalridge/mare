//! `mare.json`, `mare.crypto`.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use mlua::{Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods, Value};
use sha2::{Digest, Sha256};

use mare_shared::lua::{json_to_lua, json_to_lua_lossless, lua_to_json, nil_err, rt_err, strict_lua_to_json};

// Unlike serde_json::Value's object visitor, retain the fact that a key occurred twice.
// Keys are compared after JSON unescaping, including at every nested object depth.
struct UniqueJson(serde_json::Value);

impl<'de> serde::Deserialize<'de> for UniqueJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueJson;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object members")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueJson(serde_json::Value::Null))
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|n| UniqueJson(n.into()))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(values.into()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    // serde_json/arbitrary_precision encodes numbers through a single-entry map.
                    if key == "$serde_json::private::Number" && values.is_empty() {
                        let raw = map.next_value::<String>()?;
                        if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                            return Err(serde::de::Error::custom("unexpected extra key in number"));
                        }
                        let num: serde_json::Number =
                            raw.parse().map_err(|e| serde::de::Error::custom(format!("invalid JSON number: {e}")))?;
                        return Ok(UniqueJson(serde_json::Value::Number(num)));
                    }
                    let UniqueJson(value) = map.next_value()?;
                    if values.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate JSON member: {key}")));
                    }
                    values.insert(key, value);
                }
                Ok(UniqueJson(values.into()))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

struct OutputSchema {
    schema: mare_shared::schema::OutputSchema,
    wire: serde_json::Value,
}

impl UserData for OutputSchema {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("value", |lua, this, ()| {
            let value = json_to_lua_lossless(lua, &this.wire)?;
            mare_shared::lua::mark_tool_schema(lua, &value)?;
            Ok(value)
        });
        m.add_method("validate", |lua, this, value: Value| {
            let value = strict_lua_to_json(lua, value)?;
            this.schema.validate(&value).map_err(rt_err)
        });
        m.add_method("validate_text", |lua, this, text: String| {
            let parsed = this.schema.validate_json_text(&text).map_err(rt_err)?;
            json_to_lua_lossless(lua, &parsed)
        });
    }
}

struct ToolSchema {
    schema: mare_shared::schema::Schema,
    wire: serde_json::Value,
}

impl UserData for ToolSchema {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("value", |lua, this, ()| {
            let value = json_to_lua_lossless(lua, &this.wire)?;
            mare_shared::lua::mark_tool_schema(lua, &value)?;
            Ok(value)
        });
        m.add_method("validate", |lua, this, value: Value| {
            let value = strict_lua_to_json(lua, value)?;
            this.schema.validate(&value).map_err(rt_err)
        });
        m.add_method("fingerprint", |_, this, ()| {
            fn sort(v: &mut serde_json::Value) {
                match v {
                    serde_json::Value::Object(m) => {
                        m.sort_keys();
                        for value in m.values_mut() {
                            sort(value);
                        }
                    }
                    serde_json::Value::Array(a) => {
                        for value in a {
                            sort(value);
                        }
                    }
                    _ => {}
                }
            }
            let mut value = this.wire.clone();
            sort(&mut value);
            serde_json::to_string(&value).map_err(rt_err)
        });
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let json = lua.create_table()?;
    json.set(
        "encode",
        lua.create_function(|lua, (v, opts): (Value, Option<Table>)| {
            let j = lua_to_json(lua, v)?;
            let pretty = opts.and_then(|o| o.get::<Option<bool>>("pretty").ok().flatten()).unwrap_or(false);
            if pretty { serde_json::to_string_pretty(&j) } else { serde_json::to_string(&j) }.map_err(rt_err)
        })?,
    )?;
    // decode(s) -> value | nil, err
    json.set(
        "decode",
        lua.create_function(|lua, s: mlua::LuaString| {
            match serde_json::from_slice::<serde_json::Value>(&s.as_bytes()) {
                Ok(v) => Ok(MultiValue::from_vec(vec![json_to_lua(lua, &v)?])),
                Err(e) => nil_err(lua, e),
            }
        })?,
    )?;
    json.set(
        "decode_unique",
        lua.create_function(|lua, s: mlua::LuaString| match serde_json::from_slice::<UniqueJson>(&s.as_bytes()) {
            Ok(UniqueJson(v)) => Ok(MultiValue::from_vec(vec![json_to_lua(lua, &v)?])),
            Err(e) => nil_err(lua, e),
        })?,
    )?;
    json.set(
        "decode_lossless",
        lua.create_function(|lua, s: mlua::LuaString| {
            match serde_json::from_slice::<serde_json::Value>(&s.as_bytes()) {
                Ok(v) => Ok(MultiValue::from_vec(vec![json_to_lua_lossless(lua, &v)?])),
                Err(e) => nil_err(lua, e),
            }
        })?,
    )?;
    json.set(
        "encode_strict",
        lua.create_function(|lua, v: Value| serde_json::to_string(&strict_lua_to_json(lua, v)?).map_err(rt_err))?,
    )?;
    // mark a table to encode as a JSON array (even when empty)
    json.set(
        "array",
        lua.create_function(|lua, t: Option<Table>| {
            let t = match t {
                Some(t) => t,
                None => lua.create_table()?,
            };
            t.set_metatable(Some(lua.array_metatable()))?;
            Ok(t)
        })?,
    )?;
    json.set(
        "is_array",
        lua.create_function(|lua, t: Table| Ok(t.metatable().is_some_and(|mt| mt == lua.array_metatable())))?,
    )?;
    json.set("null", lua.null())?;
    mare.set("json", json)?;

    let schemas = lua.create_table()?;
    schemas.set(
        "compile",
        lua.create_function(|lua, value: Value| {
            let wire = strict_lua_to_json(lua, value)?;
            let schema = mare_shared::schema::Schema::compile(wire.clone()).map_err(rt_err)?;
            lua.create_userdata(ToolSchema { schema, wire })
        })?,
    )?;
    schemas.set(
        "compile_output",
        lua.create_function(|lua, value: Value| {
            if let Value::UserData(ud) = &value
                && let Ok(existing) = ud.borrow::<OutputSchema>()
            {
                return lua
                    .create_userdata(OutputSchema { schema: existing.schema.clone(), wire: existing.wire.clone() });
            }
            let wire = strict_lua_to_json(lua, value)?;
            let schema = mare_shared::schema::OutputSchema::compile(wire.clone()).map_err(rt_err)?;
            lua.create_userdata(OutputSchema { schema, wire })
        })?,
    )?;
    schemas.set(
        "compile_value",
        lua.create_function(|lua, value: Value| {
            let wire = strict_lua_to_json(lua, value)?;
            let schema = mare_shared::schema::Schema::compile_value(wire.clone()).map_err(rt_err)?;
            lua.create_userdata(ToolSchema { schema, wire })
        })?,
    )?;
    mare.set("schema", schemas)?;

    let c = lua.create_table()?;
    c.set(
        "sha256",
        lua.create_function(|_, s: mlua::LuaString| {
            let d = Sha256::digest(&*s.as_bytes());
            Ok(d.iter().map(|b| format!("{b:02x}")).collect::<String>())
        })?,
    )?;
    c.set(
        "random_bytes",
        lua.create_function(|lua, n: usize| {
            let mut v = vec![0u8; n];
            rand::fill(&mut v[..]);
            lua.create_string(&v)
        })?,
    )?;
    c.set(
        "random_hex",
        lua.create_function(|_, n: usize| {
            let mut v = vec![0u8; n];
            rand::fill(&mut v[..]);
            Ok(v.iter().map(|b| format!("{b:02x}")).collect::<String>())
        })?,
    )?;
    c.set("uuid", lua.create_function(|_, ()| Ok(uuid::Uuid::now_v7().to_string()))?)?;
    c.set("base64_encode", lua.create_function(|_, s: mlua::LuaString| Ok(STANDARD.encode(&*s.as_bytes())))?)?;
    c.set(
        "base64_decode",
        lua.create_function(|lua, s: String| match STANDARD.decode(s.trim()) {
            Ok(b) => Ok(Some(lua.create_string(&b)?)),
            Err(_) => Ok(None),
        })?,
    )?;
    c.set(
        "base64url_encode",
        lua.create_function(|_, s: mlua::LuaString| Ok(URL_SAFE_NO_PAD.encode(&*s.as_bytes())))?,
    )?;
    c.set(
        "base64url_decode",
        lua.create_function(|lua, s: String| match URL_SAFE_NO_PAD.decode(s.trim().trim_end_matches('=')) {
            Ok(b) => Ok(Some(lua.create_string(&b)?)),
            Err(_) => Ok(None),
        })?,
    )?;
    // pkce() -> {verifier, challenge}
    c.set(
        "pkce",
        lua.create_function(|lua, ()| {
            let mut v = [0u8; 32];
            rand::fill(&mut v[..]);
            let verifier = URL_SAFE_NO_PAD.encode(v);
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            let t = lua.create_table()?;
            t.set("verifier", verifier)?;
            t.set("challenge", challenge)?;
            Ok(t)
        })?,
    )?;
    mare.set("crypto", c)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::UniqueJson;

    #[test]
    fn unique_json_rejects_literal_escaped_and_nested_duplicates() {
        for source in [
            r#"{"decision":"deny","decision":"allow"}"#,
            r#"{"decision":"deny","\u0064ecision":"allow"}"#,
            r#"{"nested":[{"reason":"one","reason":"two"}]}"#,
            r#"{"a":1,"a":1}"#,
        ] {
            assert!(serde_json::from_str::<UniqueJson>(source).is_err(), "accepted {source}");
        }
        let source = r#"{"decision":"deny","nested":[null,true,-1,1.5,"string",{}]}"#;
        assert_eq!(
            serde_json::from_str::<UniqueJson>(source).unwrap().0,
            serde_json::from_str::<serde_json::Value>(source).unwrap()
        );
        for num in ["0.5", "-123.456", "9007199254740993", "200000000000000000000000000000000000004"] {
            assert_eq!(
                serde_json::from_str::<UniqueJson>(num).unwrap().0,
                serde_json::from_str::<serde_json::Value>(num).unwrap(),
                "number mismatch for {num}"
            );
        }
    }

    #[test]
    fn lua_decode_unique_handles_decimals_large_ints_nested_and_duplicates() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        super::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();

        let ok: bool = lua
            .load(
                r#"
                local dec = mare.json.decode_unique("0.5")
                assert(type(dec) == "number" and dec == 0.5, "expected 0.5 number, got " .. type(dec))
                local big = mare.json.decode_unique("9007199254740993")
                assert(type(big) == "number" and big == 9007199254740993, "expected exact i64")
                local nested = mare.json.decode_unique('{"a":0.5,"b":[1.25,9007199254740993]}')
                assert(type(nested) == "table" and nested.a == 0.5 and nested.b[1] == 1.25 and nested.b[2] == 9007199254740993)
                local dup, err = mare.json.decode_unique('{"a":1,"a":2}')
                assert(dup == nil and tostring(err):find("duplicate JSON member", 1, true))
                return true
            "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
    }
}
