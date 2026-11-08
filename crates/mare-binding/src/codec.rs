//! `mare.json`, `mare.crypto`.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use mlua::{Lua, LuaSerdeExt, MultiValue, Table, Value};
use sha2::{Digest, Sha256};

use mare_shared::lua::{json_to_lua, lua_to_json, nil_err, rt_err};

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
    json.set("null", lua.null())?;
    mare.set("json", json)?;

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
