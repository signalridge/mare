//! `mare.task`: spawn, channel, select, sleep, cancellation tokens.

use std::time::Duration;

use futures_util::future::select_all;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, Thread, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

pub use mare_shared::lua::TaskHandle;

/// A dropped select must not detach any of the tasks it created.
struct AbortBranches(Vec<AbortHandle>);

impl Drop for AbortBranches {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// Context-bound threads are not recyclable mlua AsyncThreads. Explicitly close them before
/// unbinding the execution context, including when the branch future is dropped.
struct ContextThreadCleanup {
    lua: Lua,
    thread: Thread,
    noop: Function,
}

impl Drop for ContextThreadCleanup {
    fn drop(&mut self) {
        if let Err(e) = self.thread.reset(self.noop.clone()) {
            tracing::warn!("select branch cleanup failed: {e}");
        }
        let _ = mare_shared::exec_ctx::bind(&self.lua, &self.thread, None);
    }
}

async fn run_select_branch(lua: &Lua, context: Option<Table>, f: Function) -> mlua::Result<MultiValue> {
    match context {
        None => f.call_async::<MultiValue>(()).await,
        Some(context) => {
            let thread = lua.create_thread(f)?;
            mare_shared::exec_ctx::bind(lua, &thread, Some(context))?;
            let cleanup = ContextThreadCleanup {
                lua: lua.clone(),
                thread: thread.clone(),
                noop: lua.create_function(|_, ()| Ok(()))?,
            };
            let result = thread.into_async::<MultiValue>(())?.await;
            drop(cleanup);
            result
        }
    }
}

#[derive(Clone)]
pub struct Token(pub CancellationToken);

impl UserData for Token {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("cancel", |_, this, ()| {
            this.0.cancel();
            Ok(())
        });
        m.add_method("is_cancelled", |_, this, ()| Ok(this.0.is_cancelled()));
        m.add_method("child", |_, this, ()| Ok(Self(this.0.child_token())));
        m.add_async_method("wait", |_, this, ()| async move {
            this.0.cancelled().await;
            Ok(())
        });
    }
}

/// Extract an optional cancellation token from an options table field `cancel`.
pub fn opt_token(opts: &Option<Table>) -> Option<CancellationToken> {
    let t = opts.as_ref()?;
    let ud: AnyUserData = t.get::<Option<AnyUserData>>("cancel").ok().flatten()?;
    let tok = ud.borrow::<Token>().ok()?;
    Some(tok.0.clone())
}

pub struct Sender(mpsc::UnboundedSender<Value>);
pub struct Receiver(AsyncMutex<mpsc::UnboundedReceiver<Value>>);

impl UserData for Sender {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("send", |_, this, v: Value| Ok(this.0.send(v).is_ok()));
        m.add_method("is_closed", |_, this, ()| Ok(this.0.is_closed()));
    }
}

impl UserData for Receiver {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_async_method("recv", |_, this, ()| async move { Ok(this.0.lock().await.recv().await) });
        m.add_method("try_recv", |_, this, ()| match this.0.try_lock() {
            Ok(mut rx) => Ok(rx.try_recv().ok()),
            Err(_) => Ok(None),
        });
        m.add_method("close", |_, this, ()| {
            if let Ok(mut rx) = this.0.try_lock() {
                rx.close();
            }
            Ok(())
        });
    }
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(|lua, (f, args): (Function, MultiValue)| TaskHandle::spawn(lua, f, args))?)?;
    // Internal publication boundary: a synchronous Lua call cannot suspend across this Rust
    // frame. Used where yielding would expose half-published state.
    t.set("_call_sync", lua.create_function(|_, (f, args): (Function, MultiValue)| f.call::<MultiValue>(args))?)?;
    // sleep(ms [, token]) -> true if the full time elapsed, false if cancelled
    t.set(
        "sleep",
        lua.create_async_function(|_, (ms, tok): (f64, Option<mlua::UserDataRef<Token>>)| {
            let tok = tok.map(|t| t.0.clone());
            async move {
                let d = Duration::from_millis(ms.max(0.0) as u64);
                match tok {
                    Some(t) => Ok(tokio::select! {
                        _ = tokio::time::sleep(d) => true,
                        _ = t.cancelled() => false,
                    }),
                    None => {
                        tokio::time::sleep(d).await;
                        Ok(true)
                    }
                }
            }
        })?,
    )?;
    t.set(
        "channel",
        lua.create_function(|_, ()| {
            let (tx, rx) = mpsc::unbounded_channel();
            Ok((Sender(tx), Receiver(AsyncMutex::new(rx))))
        })?,
    )?;
    t.set("token", lua.create_function(|_, ()| Ok(Token(CancellationToken::new())))?)?;
    // select(f1, f2, ...) -> index, results of the first function to finish; others are aborted
    t.set(
        "select",
        lua.create_async_function(|lua, fs: mlua::Variadic<Function>| {
            let ectx = mare_shared::exec_ctx::current(&lua);
            async move {
                if fs.is_empty() {
                    return Ok(MultiValue::new());
                }
                let handles: Vec<JoinHandle<mlua::Result<MultiValue>>> = fs
                    .into_iter()
                    .map(|f| {
                        let (lua, ectx) = (lua.clone(), ectx.clone());
                        tokio::task::spawn_local(async move { run_select_branch(&lua, ectx, f).await })
                    })
                    .collect();
                let abort = AbortBranches(handles.iter().map(JoinHandle::abort_handle).collect());
                let (res, idx, rest) = select_all(handles).await;
                for h in &rest {
                    h.abort();
                }
                // Completion of a losing Lua task precedes the result, though separately spawned
                // tasks, blocking work, remote requests and OS side effects may outlive it.
                for h in rest {
                    let _ = h.await;
                }
                drop(abort);
                let vals = res.map_err(|e| mlua::Error::runtime(e.to_string()))??;
                let mut out = MultiValue::new();
                out.push_back(Value::Integer(idx as i64 + 1));
                out.extend(vals);
                Ok(out)
            }
        })?,
    )?;
    // timeout(ms, fn, ...) -> true, results | false
    t.set(
        "timeout",
        lua.create_async_function(|lua, (ms, f, args): (f64, Function, MultiValue)| {
            let ectx = mare_shared::exec_ctx::current(&lua);
            async move {
                let call = mare_shared::exec_ctx::call_in::<MultiValue>(&lua, ectx, f, args);
                match tokio::time::timeout(Duration::from_millis(ms as u64), call).await {
                    Ok(r) => {
                        let mut out = MultiValue::new();
                        out.push_back(Value::Boolean(true));
                        out.extend(r?);
                        Ok(out)
                    }
                    Err(_) => Ok(MultiValue::from_vec(vec![Value::Boolean(false)])),
                }
            }
        })?,
    )?;
    t.set("now", lua.create_function(|_, ()| Ok(now_ms()))?)?;
    // monotonic clock in ms (for durations)
    let start = std::time::Instant::now();
    t.set("clock", lua.create_function(move |_, ()| Ok(start.elapsed().as_secs_f64() * 1000.0))?)?;
    t.set(
        "yield",
        lua.create_async_function(|_, ()| async move {
            tokio::task::yield_now().await;
            Ok(())
        })?,
    )?;
    mare.set("task", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn call_sync_returns_values_and_refuses_a_yield() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        super::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        assert_eq!(lua.load("return mare.task._call_sync(function(a) return a + 1 end, 3)").eval::<i64>().unwrap(), 4);
        let err = lua.load("return mare.task._call_sync(function() coroutine.yield() end)").exec().unwrap_err();
        assert!(err.to_string().contains("yield"), "{err}");
    }
}
