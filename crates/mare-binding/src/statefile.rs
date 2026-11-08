//! `mare.state`: mare's own runtime state (`<state>/state.json`: the chosen model, effort,
//! onboarding, update check, permission preset …), shared by every builtin plugin.
//!
//! - `mare.state.read() -> table | nil, err` — `{}` when the file is missing; a file that isn't a
//!   JSON object is an error (never silently `{}`);
//! - `mare.state.update(fn) -> table` — read-modify-write under a cross-process lock
//!   (`state.json.lock`, 0600), written atomically (temp file + rename, 0600). `fn(state)` edits
//!   the table in place or returns a replacement. A corrupt file is copied to `state.json.bak` and
//!   left alone: the update fails instead of replacing every saved choice with one key;
//! - `mare.state.set(key, value)` — `update` for one key (`nil` removes it).
//!
//! After pi `core/settings-manager.ts` (MIT): every settings write goes through one locked,
//! atomic read-modify-write, and a file that can't be parsed is never overwritten.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mlua::{Function, Lua, Table, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, nil_err, rt_err};

pub fn state_file() -> PathBuf {
    mare_shared::paths::state_dir().join("state.json")
}

/// Parse the state file: `Ok(None)` when it is missing or empty, `Err` when it is corrupt.
pub fn read(path: &Path) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    let s = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if s.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<serde_json::Value>(&s) {
        Ok(serde_json::Value::Object(m)) => Ok(Some(m)),
        Ok(_) => Err(format!("{} is corrupt (not a JSON object)", path.display())),
        Err(e) => Err(format!("{} is corrupt (not valid JSON: {e})", path.display())),
    }
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

fn open_private(path: &Path, create_new: bool) -> std::io::Result<std::fs::File> {
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true);
    if create_new {
        oo.create_new(true);
    } else {
        oo.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    oo.open(path)
}

fn lock(path: &Path) -> Result<std::fs::File, String> {
    let lp = path.with_file_name("state.json.lock");
    if let Some(d) = lp.parent() {
        private_dir(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let f = open_private(&lp, false).map_err(|e| format!("{}: {e}", lp.display()))?;
    let start = Instant::now();
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(f),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(format!("{}: {e}", lp.display())),
        }
        if start.elapsed() >= Duration::from_secs(5) {
            return Err(format!("timed out waiting for the lock on {}", lp.display()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Write `value` to `path` atomically (exclusive 0600 temp file, fsync, rename).
pub fn write_atomic(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    use std::io::Write;
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_file_name(format!(".state.json.tmp-{}-{}", std::process::id(), next_seq()));
    let res = (|| {
        let mut f = open_private(&tmp, true)?;
        f.write_all(text.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("{}: {e}", path.display()))
}

fn next_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Keep a copy of a corrupt file next to it (once per distinct content) and say where.
fn corrupt_error(path: &Path, err: String) -> String {
    let bak = path.with_file_name("state.json.bak");
    if let Ok(cur) = std::fs::read(path)
        && std::fs::read(&bak).ok().as_deref() != Some(cur.as_slice())
    {
        let _ = open_private(&bak, false).and_then(|mut f| {
            use std::io::Write;
            f.set_len(0)?;
            f.write_all(&cur)
        });
    }
    format!("{err}: not overwritten — a copy is in {}; fix the file or delete it", bak.display())
}

/// Synchronous on purpose (callable from any plugin code, not only coroutines): the lock is held
/// for one small read-modify-write, and `fn` must not yield.
fn update(lua: &Lua, path: PathBuf, f: Function) -> mlua::Result<Value> {
    let guard = lock(&path).map_err(rt_err)?;
    let res = (|| {
        let cur = read(&path).map_err(|e| rt_err(corrupt_error(&path, e)))?.unwrap_or_default();
        let t = json_to_lua(lua, &serde_json::Value::Object(cur))?;
        let ret: Value = f.call(t.clone())?;
        let next = match ret {
            Value::Table(_) => ret,
            _ => t,
        };
        let mut j = lua_to_json(lua, next.clone())?;
        // an emptied table comes back as `[]`
        if j.as_array().is_some_and(|a| a.is_empty()) || j.is_null() {
            j = serde_json::Value::Object(Default::default());
        }
        if !j.is_object() {
            return Err(rt_err("mare.state.update: the state must be a table with string keys"));
        }
        write_atomic(&path, &j).map_err(rt_err)?;
        Ok(next)
    })();
    let _ = guard.unlock();
    res
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "read",
        lua.create_function(|lua, ()| match read(&state_file()) {
            Ok(m) => Ok(mlua::MultiValue::from_vec(vec![json_to_lua(
                lua,
                &serde_json::Value::Object(m.unwrap_or_default()),
            )?])),
            Err(e) => nil_err(lua, e),
        })?,
    )?;
    t.set("update", lua.create_function(|lua, f: Function| update(lua, state_file(), f))?)?;
    t.set(
        "set",
        lua.create_function(|lua, (key, value): (String, Value)| {
            let f = lua.create_function(move |_, t: Table| {
                t.set(key.as_str(), value.clone())?;
                Ok(())
            })?;
            update(lua, state_file(), f)?;
            Ok(())
        })?,
    )?;
    t.set("path", state_file().to_string_lossy().into_owned())?;
    mare.set("state", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_state_is_an_error_and_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        assert!(read(&p).unwrap().is_none(), "missing = empty");
        std::fs::write(&p, "{\"model\": ").unwrap();
        let e = read(&p).unwrap_err();
        let msg = corrupt_error(&p, e);
        assert!(msg.contains("not overwritten"), "{msg}");
        assert_eq!(std::fs::read_to_string(dir.path().join("state.json.bak")).unwrap(), "{\"model\": ");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"model\": ", "the original stays");
    }

    #[test]
    fn atomic_write_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        write_atomic(&p, &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(read(&p).unwrap().unwrap()["a"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
