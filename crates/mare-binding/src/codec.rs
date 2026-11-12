//! `mare.json`, `mare.crypto`.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use mlua::{Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods, Value};
use sha2::{Digest, Sha256};

use mare_shared::lua::{json_to_lua, json_to_lua_lossless, lua_to_json, nil_err, rt_err, strict_lua_to_json};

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
