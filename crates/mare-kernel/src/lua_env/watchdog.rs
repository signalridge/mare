//! The main VM's watchdog against runaway plugin callbacks.

use mlua::Lua;

/// Watchdog for the main VM: a runaway plugin callback (e.g. an infinite loop) would freeze
/// the single-threaded runtime. The runtime stamps `progress` from a tick task (which can only
/// run while Lua is yielded); the instruction hook aborts the running Lua code when the stamp
/// has stayed stale for `limit` while Lua kept executing.
///
/// The abort can't be swallowed: once it fires, the coroutine that ran away is latched — every
/// call and every instruction it executes raises again, so a `pcall` (or a loop of them) only
/// delays the error to its next instruction outside the protected call, up to the callback's
/// caller. The latch clears when the runtime makes progress again (Lua yielded). Implemented as
/// a raw Lua hook (mlua's hook can't change its own mask from inside), installed on the main
/// state and inherited by every coroutine.
pub fn install_watchdog(
    lua: &Lua,
    limit: std::time::Duration,
) -> mlua::Result<std::sync::Arc<std::sync::atomic::AtomicU64>> {
    use std::sync::atomic::Ordering;
    let w = std::sync::Arc::new(Watchdog {
        start: std::time::Instant::now(),
        progress: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        limit_ms: limit.as_millis() as u64,
        stall_since: std::sync::atomic::AtomicU64::new(0),
        latched: std::sync::atomic::AtomicUsize::new(0),
    });
    let ptr = std::sync::Arc::as_ptr(&w) as *mut std::ffi::c_void;
    unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_pushlightuserdata(state, ptr);
            mlua::ffi::lua_rawsetp(state, mlua::ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
            let mask = if mare_shared::lua::has_cov_hook_raw(state) {
                mlua::ffi::LUA_MASKCOUNT | mlua::ffi::LUA_MASKLINE
            } else {
                mlua::ffi::LUA_MASKCOUNT
            };
            mlua::ffi::lua_sethook(state, Some(watchdog_hook), mask, WATCHDOG_EVERY);
        })?;
    }
    // the tick task stores `start.elapsed()` here (it only runs while Lua is yielded)
    let stamp = w.progress.clone();
    let start = w.start;
    let cancel = tokio_util::sync::CancellationToken::new();
    let task_cancel = cancel.clone();
    let task = mare_shared::txn_scope::spawn_local(async move {
        #[cfg(test)]
        let _active = ActiveTaskGuard::new();
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            tokio::select! {
                _ = task_cancel.cancelled() => break,
                _ = iv.tick() => {
                    stamp.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
            }
        }
    });
    // the VM owns the watchdog: the raw pointer stays valid as long as the hook can run,
    // and dropping/replacing WatchdogHold stops the background tick task.
    lua.set_app_data(WatchdogHold { _w: w.clone(), cancel, task: Some(task) });
    Ok(w.progress.clone())
}

/// Stop the watchdog tick task and unhook Lua so nothing outlives a shut-down kernel.
pub(crate) async fn stop_watchdog(lua: &Lua) {
    let mut restore_cov = false;
    let _ = unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_sethook(state, None, 0, 0);
            mlua::ffi::lua_pushnil(state);
            mlua::ffi::lua_rawsetp(state, mlua::ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
            restore_cov = mare_shared::lua::has_cov_hook_raw(state);
        })
    };
    if restore_cov {
        mare_shared::lua::attach_cov_hook(lua, &lua.current_thread());
    }
    if let Some(mut hold) = lua.remove_app_data::<WatchdogHold>() {
        hold.cancel.cancel();
        if let Some(task) = hold.task.take() {
            let _ = task.await;
        }
    }
}

const WATCHDOG_EVERY: std::ffi::c_int = 1_000_000;
static WATCHDOG_KEY: u8 = 0;

struct Watchdog {
    start: std::time::Instant,
    progress: std::sync::Arc<std::sync::atomic::AtomicU64>,
    limit_ms: u64,
    /// ms (since start) when Lua was first seen running without progress; 0 = not stalled
    stall_since: std::sync::atomic::AtomicU64,
    /// the coroutine (lua_State address) that was aborted, until the runtime makes progress
    latched: std::sync::atomic::AtomicUsize,
}

struct WatchdogHold {
    _w: std::sync::Arc<Watchdog>,
    cancel: tokio_util::sync::CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for WatchdogHold {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
static ACTIVE_WATCHDOG_TASKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
struct ActiveTaskGuard;

#[cfg(test)]
impl ActiveTaskGuard {
    fn new() -> Self {
        ACTIVE_WATCHDOG_TASKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        ACTIVE_WATCHDOG_TASKS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

unsafe extern "C-unwind" fn watchdog_hook(state: *mut mlua::ffi::lua_State, ar: *mut mlua::ffi::lua_Debug) {
    use mlua::ffi;
    use std::sync::atomic::Ordering;
    unsafe {
        if !ar.is_null() && (*ar).event == ffi::LUA_HOOKLINE as std::ffi::c_int {
            mare_shared::lua::dispatch_cov_line_hook(state, ar);
            return;
        }
        ffi::lua_rawgetp(state, ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
        let p = ffi::lua_touserdata(state, -1) as *const Watchdog;
        ffi::lua_settop(state, -2);
        if p.is_null() {
            return;
        }
        let w = &*p;
        let now = (w.start.elapsed().as_millis() as u64).max(1);
        let last = w.progress.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 1000 {
            // the runtime got control recently: nothing ran away (or it's over)
            w.stall_since.store(0, Ordering::Relaxed);
            w.latched.store(0, Ordering::Relaxed);
            let desired_mask = if mare_shared::lua::has_cov_hook_raw(state) {
                ffi::LUA_MASKCOUNT | ffi::LUA_MASKLINE
            } else {
                ffi::LUA_MASKCOUNT
            };
            if ffi::lua_gethookmask(state) != desired_mask {
                ffi::lua_sethook(state, Some(watchdog_hook), desired_mask, WATCHDOG_EVERY);
            }
            return;
        }
        let me = state as usize;
        let tripped = if w.latched.load(Ordering::Relaxed) == me {
            true
        } else {
            let since = match w.stall_since.load(Ordering::Relaxed) {
                0 => {
                    w.stall_since.store(now, Ordering::Relaxed);
                    now
                }
                t => t,
            };
            if now - since > w.limit_ms {
                // the next stalled callback gets a full limit of its own
                w.stall_since.store(0, Ordering::Relaxed);
                w.latched.store(me, Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if !tripped {
            return;
        }
        // latched: raise on every call and instruction of this coroutine from now on
        ffi::lua_sethook(state, Some(watchdog_hook), ffi::LUA_MASKCOUNT | ffi::LUA_MASKCALL, 1);
        let msg = format!("watchdog: Lua code ran for more than {}ms without yielding (aborted)\0", w.limit_ms);
        ffi::lua_pushstring(state, msg.as_ptr() as *const std::ffi::c_char);
        drop(msg);
        ffi::lua_error(state);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[tokio::test]
    async fn watchdog_task_exits_on_stop_replace_and_vm_drop() {
        tokio::task::LocalSet::new()
            .run_until(async {
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 0);

                // 1. Installing starts one task; stop_watchdog awaits and cleans it up.
                let lua = Lua::new();
                install_watchdog(&lua, std::time::Duration::from_secs(5)).unwrap();
                tokio::task::yield_now().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 1);

                stop_watchdog(&lua).await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 0);

                // 2. Re-installing replaces the previous WatchdogHold and stops the old task.
                install_watchdog(&lua, std::time::Duration::from_secs(5)).unwrap();
                tokio::task::yield_now().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 1);

                install_watchdog(&lua, std::time::Duration::from_secs(5)).unwrap();
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 1);

                // 3. Dropping the Lua VM without stop_watchdog aborts and cleans up the task.
                drop(lua);
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 0);
            })
            .await;
    }

    #[tokio::test]
    async fn kernel_shutdown_stops_watchdog_task() {
        tokio::task::LocalSet::new()
            .run_until(async {
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 0);
                let k = crate::Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
                install_watchdog(k.lua(), std::time::Duration::from_secs(5)).unwrap();
                tokio::task::yield_now().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 1);

                k.shutdown().await;
                assert_eq!(ACTIVE_WATCHDOG_TASKS.load(Ordering::SeqCst), 0);
            })
            .await;
    }

    #[tokio::test]
    async fn watchdog_preserves_lua_cov_line_hook() {
        tokio::task::LocalSet::new()
            .run_until(async {
                use std::sync::{Arc, Mutex};

                fn record(ctx: *mut std::ffi::c_void, src: &str, line: usize) {
                    let log = unsafe { &*(ctx as *const Mutex<Vec<(String, usize)>>) };
                    log.lock().unwrap().push((src.to_string(), line));
                }

                let lua = Lua::new();
                let log: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
                let ctx = Arc::as_ptr(&log) as *mut std::ffi::c_void;
                unsafe {
                    mare_shared::lua::install_cov_hook(&lua, record, ctx).unwrap();
                }

                install_watchdog(&lua, std::time::Duration::from_secs(5)).unwrap();

                // Main thread execution after install_watchdog must still record lines.
                lua.load("local x = 1\nlocal y = 2\nreturn x + y\n")
                    .set_name("@builtin/lua/agent/loop.lua")
                    .exec()
                    .unwrap();
                assert!(
                    log.lock().unwrap().iter().any(|(s, _)| s == "@builtin/lua/agent/loop.lua"),
                    "expected coverage lines after install_watchdog, got {:?}",
                    *log.lock().unwrap()
                );

                // Stopping watchdog must restore the coverage line hook.
                log.lock().unwrap().clear();
                stop_watchdog(&lua).await;
                lua.load("local z = 3\nreturn z\n").set_name("@builtin/lua/agent/service.lua").exec().unwrap();
                assert!(
                    log.lock().unwrap().iter().any(|(s, _)| s == "@builtin/lua/agent/service.lua"),
                    "expected coverage lines after stop_watchdog, got {:?}",
                    *log.lock().unwrap()
                );
            })
            .await;
    }
}
