//! `mare.lock.file(path, {timeout_ms?, cancel?}) -> guard`: a cross-process exclusive lock on
//! `path` (created if missing), for credential stores refreshed by several mare processes at once
//! (SPEC §8.1 part one; pi `ai/src/auth/resolve.ts:102-156`: lock, then re-check inside the lock).
//! Waiting polls a non-blocking flock (`File::try_lock`, LockFileEx on Windows); `cancel` and
//! `timeout_ms` only end the *wait* — once acquired the guard is held until `guard:release()` or
//! until it is garbage-collected.

use std::time::{Duration, Instant};

use mlua::{Lua, Table, UserData, UserDataMethods};

use mare_shared::lua::rt_err;

struct Guard(std::sync::Mutex<Option<std::fs::File>>);

impl UserData for Guard {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("release", |_, this, ()| {
            if let Ok(mut g) = this.0.lock()
                && let Some(f) = g.take()
            {
                let _ = f.unlock();
            }
            Ok(())
        });
    }
}

async fn acquire(
    path: String,
    timeout: Option<Duration>,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> mlua::Result<Guard> {
    let p = std::path::PathBuf::from(&path);
    if let Some(dir) = p.parent()
        && !dir.exists()
    {
        // lock files sit next to credentials and state: a directory mare creates is private
        // (0700) and the lock file itself 0600, whatever the umask (pi auth-storage.ts:71,
        // Codex login/src/auth/storage.rs:213; Windows: private DACLs, `mare_shared::private`)
        mare_shared::private::create_dir_all(dir).map_err(rt_err)?;
    }
    let f = mare_shared::private::open(std::fs::OpenOptions::new().create(true).truncate(false).write(true), &p)
        .map_err(rt_err)?;
    let start = Instant::now();
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Guard(std::sync::Mutex::new(Some(f)))),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(rt_err(e)),
        }
        if cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(rt_err("aborted"));
        }
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            return Err(rt_err(format!("timed out waiting for the lock on {path}")));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "file",
        lua.create_async_function(|lua, (path, opts): (String, Option<Table>)| async move {
            let path = crate::exec_ctx::checked_process_path(&lua, "write", &path)?.to_string_lossy().into_owned();
            let timeout = opts
                .as_ref()
                .and_then(|o| o.get::<Option<f64>>("timeout_ms").ok().flatten())
                .map(|ms| Duration::from_millis(ms as u64));
            let cancel = crate::task::opt_token(&opts);
            acquire(path, timeout, cancel).await
        })?,
    )?;
    mare.set("lock", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_holder_waits_until_the_first_releases() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("auth.json.lock").to_string_lossy().to_string();
        let g = acquire(p.clone(), None, None).await.unwrap();
        let busy = acquire(p.clone(), Some(Duration::from_millis(80)), None).await;
        assert!(busy.is_err(), "held elsewhere: the wait times out");
        g.0.lock().unwrap().take().unwrap().unlock().unwrap();
        assert!(acquire(p, Some(Duration::from_millis(500)), None).await.is_ok());
    }

    /// Windows: private DACLs (`mare_shared::private`), below a directory open to everyone.
    #[tokio::test]
    async fn lock_files_and_new_parent_dirs_are_private() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        mare_shared::private::testing::open_to_everyone(dir.path());
        let sub = dir.path().join("state");
        let p = sub.join("x.lock");
        let g = acquire(p.to_string_lossy().to_string(), None, None).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&p), 0o600);
            assert_eq!(mode(&sub), 0o700);
        }
        #[cfg(windows)]
        for p in [&p, &sub] {
            assert_eq!(mare_shared::private::check(p), Ok(()));
        }
        drop(g);
    }
}
