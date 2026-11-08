//! Peer-session registry (SPEC §5.11): every interactive session that serves RPC on its local
//! socket registers itself as `<state>/peers/<pid>.json`. This module reads the registry (dropping
//! entries whose process is gone) and holds this process's own entry; the frontend (mare-cli
//! `peer.rs`) writes it. Lua: `mare.peers.list()` / `mare.peers.self()` for the `peers` plugin.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mlua::{Lua, Table};
use serde_json::Value;

/// This session's registry entry, once registered.
static SELF: Mutex<Option<Value>> = Mutex::new(None);

pub fn dir() -> PathBuf {
    mare_shared::paths::state_dir().join("peers")
}

pub fn json_path(pid: u32) -> PathBuf {
    dir().join(format!("{pid}.json"))
}

pub fn socket_path(pid: u32) -> PathBuf {
    dir().join(format!("{pid}.sock"))
}

/// Is a process with this pid still running?
pub fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // signal 0: existence check; EPERM still means "exists"
        let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn remove_entry_in(d: &Path, pid: u32) {
    let _ = std::fs::remove_file(d.join(format!("{pid}.json")));
    let _ = std::fs::remove_file(d.join(format!("{pid}.sock")));
}

/// All registered sessions (this one included), sorted by pid. Entries of dead processes are
/// removed on the way (with their socket).
pub fn list() -> Vec<Value> {
    list_in(&dir())
}

fn list_in(d: &Path) -> Vec<Value> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(d) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(pid) = p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) else { continue };
        if !alive(pid) {
            remove_entry_in(d, pid);
            continue;
        }
        if let Some(v) = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            out.push(v);
        }
    }
    out.sort_by_key(|v| v.get("pid").and_then(Value::as_u64).unwrap_or(0));
    out
}

/// Write (or rewrite) this session's entry atomically and remember it.
pub fn write_self(entry: &Value) -> std::io::Result<()> {
    let pid = std::process::id();
    let p = json_path(pid);
    std::fs::create_dir_all(dir())?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(entry)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &p)?;
    *SELF.lock().unwrap() = Some(entry.clone());
    Ok(())
}

/// Remove this session's entry and socket (on shutdown).
pub fn unregister_self() {
    if SELF.lock().unwrap().take().is_some() {
        remove_entry_in(&dir(), std::process::id());
    }
}

pub fn self_entry() -> Option<Value> {
    SELF.lock().unwrap().clone()
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // list() -> { {name, pid, cwd, socket, status, started}, ... } (dead sessions pruned)
    t.set("list", lua.create_function(|lua, ()| mare_shared::lua::json_to_lua(lua, &Value::Array(list())))?)?;
    // self() -> this session's entry, or nil when it isn't registered as a peer
    t.set(
        "self",
        lua.create_function(|lua, ()| match self_entry() {
            Some(v) => mare_shared::lua::json_to_lua(lua, &v),
            None => Ok(mlua::Value::Nil),
        })?,
    )?;
    t.set("dir", lua.create_function(|_, ()| Ok(dir().to_string_lossy().into_owned()))?)?;
    mare.set("peers", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_entries_are_pruned() {
        let d = tempfile::tempdir().unwrap();
        let me = std::process::id();
        std::fs::write(d.path().join(format!("{me}.json")), format!(r#"{{"pid":{me}}}"#)).unwrap();
        // pid near the top of the range: not running
        std::fs::write(d.path().join("4194300.json"), r#"{"pid":4194300}"#).unwrap();
        let l = list_in(d.path());
        assert_eq!(l.len(), 1);
        assert_eq!(l[0]["pid"], me);
    }
}
