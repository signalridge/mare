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
    // the VM owns the watchdog: the raw pointer stays valid as long as the hook can run
    lua.set_app_data(WatchdogHold(w.clone()));
    unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_pushlightuserdata(state, ptr);
            mlua::ffi::lua_rawsetp(state, mlua::ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
            mlua::ffi::lua_sethook(state, Some(watchdog_hook), mlua::ffi::LUA_MASKCOUNT, WATCHDOG_EVERY);
        })?;
    }
    // the tick task stores `start.elapsed()` here (it only runs while Lua is yielded)
    let stamp = w.progress.clone();
    let start = w.start;
    tokio::task::spawn_local(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            iv.tick().await;
            stamp.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    });
    Ok(w.progress.clone())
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

struct WatchdogHold(#[allow(dead_code)] std::sync::Arc<Watchdog>);

unsafe extern "C-unwind" fn watchdog_hook(state: *mut mlua::ffi::lua_State, _ar: *mut mlua::ffi::lua_Debug) {
    use mlua::ffi;
    use std::sync::atomic::Ordering;
    unsafe {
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
            if ffi::lua_gethookmask(state) != ffi::LUA_MASKCOUNT {
                ffi::lua_sethook(state, Some(watchdog_hook), ffi::LUA_MASKCOUNT, WATCHDOG_EVERY);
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
