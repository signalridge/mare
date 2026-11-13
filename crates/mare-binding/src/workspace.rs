//! `mare.workspace`: the session's workspace directories (default: cwd). `@` completion,
//! project trust and tool path hints use it; `/add-dir` extends it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use mlua::{Lua, Table};

fn canon(p: &Path) -> PathBuf {
    dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let dirs = Arc::new(RwLock::new(vec![canon(&cwd)]));
    let resolve = {
        let cwd = cwd.clone();
        move |p: &str| -> PathBuf {
            let p = mare_shared::paths::expand(p);
            if p.is_absolute() { p } else { cwd.join(p) }
        }
    };
    let t = lua.create_table()?;
    let d = dirs.clone();
    t.set(
        "dirs",
        lua.create_function(move |lua, ()| {
            let policy = crate::exec_ctx::active(lua)?.map(|a| a.policy);
            Ok(d.read()
                .unwrap()
                .iter()
                .filter(|p| policy.as_ref().is_none_or(|pcy| pcy.can_read(p)))
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>())
        })?,
    )?;
    let (d, r) = (dirs.clone(), resolve.clone());
    t.set(
        "add",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            if !p.is_dir() {
                return Ok(false);
            }
            let mut v = d.write().unwrap();
            if !v.contains(&p) {
                v.push(p);
            }
            Ok(true)
        })?,
    )?;
    let (d, r) = (dirs.clone(), resolve.clone());
    t.set(
        "remove",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            let mut v = d.write().unwrap();
            // the first entry (cwd) is permanent
            if v.first() != Some(&p) {
                v.retain(|x| x != &p);
            }
            Ok(())
        })?,
    )?;
    let (d, r) = (dirs, resolve);
    t.set(
        "contains",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            Ok(d.read().unwrap().iter().any(|dir| p.starts_with(dir)))
        })?,
    )?;
    mare.set("workspace", t)?;
    Ok(())
}
