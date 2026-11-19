//! `mare.lock.file(path, {timeout_ms?, cancel?}) -> guard`: a cross-process exclusive lock on
//! `path` (created if missing), for credential stores refreshed by several mare processes at once
//! (SPEC §8.1 part one; pi `ai/src/auth/resolve.ts:102-156`: lock, then re-check inside the lock).
//! Waiting polls a non-blocking flock (`File::try_lock`, LockFileEx on Windows); `cancel` and
//! `timeout_ms` only end the *wait* — once acquired the guard is held until `guard:release()` or
//! until it is garbage-collected.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mlua::{Lua, Table, UserData, UserDataMethods};

use mare_shared::lua::rt_err;
use mare_shared::private::{LockError, LockGuard, lock_file_async};

pub(crate) type FileGuard = LockGuard;

struct Guard(std::sync::Mutex<Option<LockGuard>>);

impl UserData for Guard {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("release", |_, this, ()| {
            if let Ok(mut g) = this.0.lock()
                && let Some(mut guard) = g.take()
            {
                let _ = guard.release();
            }
            Ok(())
        });
    }
}

pub(crate) fn canonical_lock_path(p: &Path) -> PathBuf {
    if let Ok(c) = dunce::canonicalize(p) {
        return c;
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name())
        && let Ok(cp) = dunce::canonicalize(parent)
    {
        return cp.join(name);
    }
    p.to_path_buf()
}

/// Ensure parent directory exists privately and canonicalize the lock/credential key off the async executor.
pub(crate) async fn canonicalize_lock_key(path: PathBuf) -> PathBuf {
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            let _ = mare_shared::private::create_dir_all(dir);
        }
        canonical_lock_path(&path)
    })
    .await
    .unwrap_or_default()
}

#[derive(Debug)]
pub(crate) enum AcquireError {
    Timeout,
    Cancelled,
    Io(String),
}

pub(crate) async fn acquire_file(
    p: &Path,
    timeout: Option<Duration>,
    poll: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<FileGuard, AcquireError> {
    lock_file_async(p, timeout, poll, true, cancel).await.map_err(|err| match err {
        LockError::Cancelled => AcquireError::Cancelled,
        LockError::TimedOut => AcquireError::Timeout,
        LockError::Io(e) => AcquireError::Io(e.to_string()),
    })
}

async fn acquire(
    path: String,
    timeout: Option<Duration>,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> mlua::Result<Guard> {
    let p = std::path::PathBuf::from(&path);
    match lock_file_async(&p, timeout, Duration::from_millis(25), true, cancel.as_ref()).await {
        Ok(guard) => Ok(Guard(std::sync::Mutex::new(Some(guard)))),
        Err(LockError::Cancelled) => Err(rt_err("aborted")),
        Err(LockError::TimedOut) => Err(rt_err(format!("timed out waiting for the lock on {path}"))),
        Err(LockError::Io(e)) => Err(rt_err(e)),
    }
}

#[cfg(any(debug_assertions, test))]
pub mod testing {
    pub use mare_shared::private::testing::{ContendedWait, watch_contended};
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
        g.0.lock().unwrap().take().unwrap().release().unwrap();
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
