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
//! Every settings write goes through one locked, atomic read-modify-write, and a file that
//! can't be parsed is never overwritten.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mlua::{Function, Lua, Table, Value};

use mare_shared::lua::{json_to_lua, json_to_lua_lossless, nil_err, rt_err, strict_lua_to_json};

/// Parse the state file: `Ok(None)` when it is missing, `Err` when it is corrupt.
pub fn read(path: &Path) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    mare_config::state::read(path)
}

fn lock(path: &Path) -> Result<std::fs::File, String> {
    let lp = path.with_file_name("state.json.lock");
    if let Some(d) = lp.parent() {
        mare_shared::private::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    let f = mare_shared::private::open(&mut options, &lp).map_err(|e| format!("{}: {e}", lp.display()))?;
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
fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    text.push('\n');
    mare_shared::paths::write_atomic(path, text.as_bytes(), mare_shared::paths::WriteMode::Private)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Keep a copy of a corrupt file next to it (once per distinct content) and say where.
fn corrupt_error(path: &Path, err: String) -> String {
    let bak = path.with_file_name("state.json.bak");
    if let Ok(cur) = std::fs::read(path)
        && std::fs::read(&bak).ok().as_deref() != Some(cur.as_slice())
    {
        let _ = mare_shared::paths::write_atomic(&bak, &cur, mare_shared::paths::WriteMode::Private);
    }
    format!("{err}: not overwritten — a copy is in {}; fix the file or delete it", bak.display())
}

fn apply_lua_update(
    lua: &Lua,
    cur: Option<&serde_json::Map<String, serde_json::Value>>,
    f: &Function,
) -> mlua::Result<(Value, serde_json::Value)> {
    let t = json_to_lua_lossless(lua, &serde_json::Value::Object(cur.cloned().unwrap_or_default()))?;
    let ret: Value = f.call(t.clone())?;
    let next = match ret {
        Value::Table(_) => ret,
        _ => t,
    };
    let mut j = strict_lua_to_json(lua, next.clone())?;
    let Some(obj) = j.as_object_mut() else {
        return Err(rt_err("mare.state.update: the state must be a table with string keys"));
    };
    if obj.contains_key("version") {
        return Err(rt_err("mare.state.update: 'version' is reserved for the state file format"));
    }
    obj.insert("version".into(), mare_config::state::VERSION.into());
    Ok((next, j))
}

/// Synchronous on purpose (callable from any plugin code, not only coroutines): the lock is held
/// for one small read-modify-write, and `fn` must not yield.
fn update(lua: &Lua, path: PathBuf, f: Function) -> mlua::Result<Value> {
    // Update also touches a lock, a possible corrupt backup and a temporary file. With a deny
    // policy, refuse rather than authorizing only state.json and silently touching adjacent paths.
    crate::exec_ctx::refuse_deny_read(lua, "mare.state.update")?;
    let guard = lock(&path).map_err(rt_err)?;
    let res = (|| {
        let cur = read(&path).map_err(|e| rt_err(corrupt_error(&path, e)))?;
        let (next, j) = apply_lua_update(lua, cur.as_ref(), &f)?;
        write_json_atomic(&path, &j).map_err(rt_err)?;
        Ok(next)
    })();
    let _ = guard.unlock();
    res
}

struct LockedStateGuard(Option<std::fs::File>);

impl Drop for LockedStateGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = f.unlock();
        }
    }
}

#[cfg(test)]
type BeforeUpdateAsyncCommitHook = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

#[cfg(test)]
static BEFORE_UPDATE_ASYNC_COMMIT: std::sync::Mutex<Option<BeforeUpdateAsyncCommitHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
async fn await_before_update_async_commit() {
    let hook = BEFORE_UPDATE_ASYNC_COMMIT.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((entered_tx, resume_rx)) = hook {
        let _ = entered_tx.send(());
        let _ = resume_rx.await;
    }
}

enum CommitOutcome {
    Committed,
    Retry(Option<serde_json::Map<String, serde_json::Value>>),
}

async fn update_async(lua: &Lua, path: PathBuf, check_res: mlua::Result<()>, f: Function) -> mlua::Result<Value> {
    check_res?;
    let started = Instant::now();
    let read_path = path.clone();
    // Never hold state.json.lock across `.await`: synchronous `mare.state.set` on the same
    // single-threaded LocalSet could block waiting for the lock and starve this future from polling.
    let mut base_cur = crate::blocking::spawn(lua, move || -> mlua::Result<_> {
        let _guard = LockedStateGuard(Some(lock(&read_path).map_err(rt_err)?));
        read(&read_path).map_err(|e| rt_err(corrupt_error(&read_path, e)))
    })?
    .await
    .map_err(rt_err)??;

    loop {
        let (next, j) = apply_lua_update(lua, base_cur.as_ref(), &f)?;

        #[cfg(test)]
        await_before_update_async_commit().await;

        let commit_path = path.clone();
        let expected_cur = base_cur;
        let outcome = crate::blocking::spawn(lua, move || -> mlua::Result<CommitOutcome> {
            let _guard = LockedStateGuard(Some(lock(&commit_path).map_err(rt_err)?));
            let latest_cur = read(&commit_path).map_err(|e| rt_err(corrupt_error(&commit_path, e)))?;
            if latest_cur == expected_cur {
                write_json_atomic(&commit_path, &j).map_err(rt_err)?;
                Ok(CommitOutcome::Committed)
            } else {
                Ok(CommitOutcome::Retry(latest_cur))
            }
        })?
        .await
        .map_err(rt_err)??;

        match outcome {
            CommitOutcome::Committed => return Ok(next),
            CommitOutcome::Retry(latest_cur) => {
                if started.elapsed() >= Duration::from_secs(5) {
                    return Err(rt_err(format!("timed out updating {} due to concurrent writes", path.display())));
                }
                base_cur = latest_cur;
            }
        }
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    use mare_shared::lua::reg;
    let t = lua.create_table()?;
    reg::set_sync_fn(lua, &t, "mare.state", "read", |lua, ()| {
        let path = mare_shared::paths::state_file();
        crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
        match read(&path) {
            Ok(m) => Ok(mlua::MultiValue::from_vec(vec![json_to_lua(
                lua,
                &serde_json::Value::Object(m.unwrap_or_default()),
            )?])),
            Err(e) => nil_err(lua, e),
        }
    })?;
    reg::set_async_fn(lua, &t, "mare.state", "read_async", |lua, ()| {
        let path = mare_shared::paths::state_file();
        let check_res = crate::exec_ctx::check(&lua, "read", &path.to_string_lossy());
        async move {
            check_res?;
            let read_res = crate::blocking::spawn(&lua, move || read(&path))?.await.map_err(rt_err)?;
            match read_res {
                Ok(m) => Ok(mlua::MultiValue::from_vec(vec![json_to_lua(
                    &lua,
                    &serde_json::Value::Object(m.unwrap_or_default()),
                )?])),
                Err(e) => nil_err(&lua, e),
            }
        }
    })?;
    reg::set_sync_fn(lua, &t, "mare.state", "update", |lua, f: Function| {
        update(lua, mare_shared::paths::state_file(), f)
    })?;
    reg::set_async_fn(lua, &t, "mare.state", "update_async", |lua, f: Function| {
        let check_res = crate::exec_ctx::refuse_deny_read(&lua, "mare.state.update");
        async move { update_async(&lua, mare_shared::paths::state_file(), check_res, f).await }
    })?;
    reg::set_sync_fn(lua, &t, "mare.state", "set", |lua, (key, value): (String, Value)| {
        if key == "version" {
            return Err(rt_err("mare.state.set: 'version' is reserved for the state file format"));
        }
        let f = reg::internal_sync_fn(lua, move |_, t: Table| {
            t.set(key.as_str(), value.clone())?;
            Ok(())
        })?;
        update(lua, mare_shared::paths::state_file(), f)?;
        Ok(())
    })?;
    reg::set_async_fn(lua, &t, "mare.state", "set_async", |lua, (key, value): (String, Value)| {
        let check_res = crate::exec_ctx::refuse_deny_read(&lua, "mare.state.update");
        async move {
            check_res?;
            if key == "version" {
                return Err(rt_err("mare.state.set: 'version' is reserved for the state file format"));
            }
            let f = reg::internal_sync_fn(&lua, move |_, t: Table| {
                t.set(key.as_str(), value.clone())?;
                Ok(())
            })?;
            update_async(&lua, mare_shared::paths::state_file(), Ok(()), f).await?;
            Ok(())
        }
    })?;
    t.set("path", mare_shared::paths::state_file().to_string_lossy().into_owned())?;
    crate::state_namespace::install(lua, &t)?;
    mare.set("state", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_process_uses_nextest_private_home() {
        let home = PathBuf::from(std::env::var_os("MARE_HOME").expect("private MARE_HOME"));
        assert_eq!(std::env::var("MARE_NEXTEST_HOME_DEPTH").as_deref(), Ok("1"));
        assert!(mare_shared::paths::host_token_file().starts_with(&home));
        assert!(mare_shared::paths::auth_file().starts_with(home));
    }

    /// Reject schema-invalid state files while preserving their bytes on disk.
    #[test]
    fn state_read_rejects_invalid_versions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let cases = [
            "",
            " ",
            r#"{}"#,
            r#"{"version":null}"#,
            r#"{"version":true}"#,
            r#"{"version":"1"}"#,
            r#"{"version":1.0}"#,
            r#"{"version":-1}"#,
            r#"{"version":0}"#,
            r#"{"version":2}"#,
        ];
        let mut accepted = Vec::new();
        for raw in cases {
            std::fs::write(&p, raw).unwrap();
            if read(&p).is_ok() {
                accepted.push(raw);
            }
            assert_eq!(std::fs::read_to_string(&p).unwrap(), raw);
        }
        assert!(accepted.is_empty(), "accepted invalid state versions: {accepted:?}");
    }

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
        #[cfg(windows)]
        mare_shared::private::testing::open_to_everyone(dir.path());
        let p = dir.path().join("state.json");
        write_json_atomic(&p, &serde_json::json!({"version": 1, "a": 1})).unwrap();
        assert_eq!(read(&p).unwrap().unwrap()["a"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        assert_eq!(mare_shared::private::check(&p), Ok(()));
    }

    #[tokio::test]
    async fn state_async_methods_do_not_block_concurrent_reactor_tasks() {
        use std::sync::atomic::Ordering;

        tokio::task::LocalSet::new()
            .run_until(async {
                let path = mare_shared::paths::state_file();
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                install(&lua, &mare).unwrap();
                lua.globals().set("mare", mare).unwrap();

                // Hold the cross-process statefile lock on an OS thread for 150ms.
                let lock_guard = lock(&path).unwrap();
                let ticks = std::rc::Rc::new(std::sync::atomic::AtomicUsize::new(0));
                let ticks_bg = std::rc::Rc::clone(&ticks);
                let stopper = std::rc::Rc::new(std::sync::atomic::AtomicBool::new(false));
                let stop_bg = std::rc::Rc::clone(&stopper);
                let ticker = tokio::task::spawn_local(async move {
                    while !stop_bg.load(Ordering::Relaxed) {
                        ticks_bg.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });

                let (rel_tx, rel_rx) = std::sync::mpsc::channel::<()>();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    let _ = lock_guard.unlock();
                    let _ = rel_tx.send(());
                });

                let set_fn: Function =
                    lua.load("mare.state.set_async('async_probe', 42); return mare.state.read_async().async_probe").into_function().unwrap();
                let val: i64 = set_fn.call_async(()).await.unwrap();
                let _ = rel_rx.recv();
                stopper.store(true, Ordering::Relaxed);
                ticker.await.unwrap();

                assert_eq!(val, 42);
                let observed_ticks = ticks.load(Ordering::Relaxed);
                assert!(
                    observed_ticks >= 10,
                    "expected concurrent LocalSet ticker to advance >= 10 times while lock was contended, got {observed_ticks}"
                );
            })
            .await;
    }

    struct ResetCommitHook;
    impl Drop for ResetCommitHook {
        fn drop(&mut self) {
            *BEFORE_UPDATE_ASYNC_COMMIT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    fn install_before_commit_hook()
    -> (ResetCommitHook, tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *BEFORE_UPDATE_ASYNC_COMMIT.lock().unwrap() = Some((entered_tx, resume_rx));
        (ResetCommitHook, entered_rx, resume_tx)
    }

    #[tokio::test]
    async fn update_async_does_not_deadlock_with_sync_set_and_retries_on_concurrent_write() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                install(&lua, &mare).unwrap();
                lua.globals().set("mare", mare).unwrap();

                let (_reset, entered_rx, resume_tx) = install_before_commit_hook();

                let async_fn: Function = lua
                    .load(
                        r#"
                        _G.CALLS = 0
                        return mare.state.update_async(function(s)
                            _G.CALLS = _G.CALLS + 1
                            s.async_key = "from_async"
                        end)
                        "#,
                    )
                    .into_function()
                    .unwrap();
                let task = tokio::task::spawn_local(async move { async_fn.call_async::<Value>(()).await });

                tokio::time::timeout(Duration::from_secs(2), entered_rx)
                    .await
                    .expect("timed out waiting for update_async commit hook")
                    .unwrap();

                // Run synchronous `mare.state.set` directly on the SAME LocalSet thread while `update_async`
                // is suspended between Phase 2 and Phase 3. Must succeed immediately without deadlocking.
                lua.load(r#"mare.state.set("sync_key", "from_sync")"#).exec().unwrap();
                let _ = resume_tx.send(());

                task.await.unwrap().unwrap();

                let calls: i64 = lua.load("return _G.CALLS").eval().unwrap();
                let (sync_key, async_key): (String, String) =
                    lua.load("local s = mare.state.read(); return s.sync_key, s.async_key").eval().unwrap();
                assert_eq!(calls, 2);
                assert_eq!(sync_key, "from_sync");
                assert_eq!(async_key, "from_async");
            })
            .await;
    }

    #[tokio::test]
    async fn set_async_handles_set_delete_reserved_key_and_concurrent_sync_set() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                install(&lua, &mare).unwrap();
                lua.globals().set("mare", mare).unwrap();

                let err = lua.load(r#"mare.state.set_async("version", 1)"#).exec_async().await.unwrap_err().to_string();
                assert!(err.contains("reserved for the state file format"), "{err}");

                lua.load(r#"mare.state.set_async("k", "v")"#).exec_async().await.unwrap();
                let v: Option<String> = lua.load("return mare.state.read_async().k").eval_async().await.unwrap();
                assert_eq!(v.as_deref(), Some("v"));

                lua.load(r#"mare.state.set_async("k", nil)"#).exec_async().await.unwrap();
                let cleared: Value = lua.load("return mare.state.read_async().k").eval_async().await.unwrap();
                assert!(cleared.is_nil(), "expected nil after deletion, got {cleared:?}");

                let (_reset, entered_rx, resume_tx) = install_before_commit_hook();
                let async_set: Function = lua.load(r#"mare.state.set_async("async_k", "av")"#).into_function().unwrap();
                let task = tokio::task::spawn_local(async move { async_set.call_async::<()>(()).await });
                tokio::time::timeout(Duration::from_secs(2), entered_rx)
                    .await
                    .expect("timed out waiting for set_async commit hook")
                    .unwrap();
                lua.load(r#"mare.state.set("sync_k", "sv")"#).exec().unwrap();
                let _ = resume_tx.send(());
                task.await.unwrap().unwrap();

                let (ak, sk): (String, String) = lua
                    .load("local s = mare.state.read_async(); return s.async_k, s.sync_k")
                    .eval_async()
                    .await
                    .unwrap();
                assert_eq!(ak, "av");
                assert_eq!(sk, "sv");
            })
            .await;
    }
}
