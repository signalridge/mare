//! `mare.task`: spawn, channel, select, sleep, cancellation tokens.

use std::time::Duration;

use futures_util::future::select_all;
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub struct TaskHandle {
    handle: AsyncMutex<Option<JoinHandle<()>>>,
    abort: tokio::task::AbortHandle,
    result: std::sync::Mutex<Option<mlua::Result<MultiValue>>>,
    result_rx: AsyncMutex<Option<tokio::sync::oneshot::Receiver<mlua::Result<MultiValue>>>>,
}

impl TaskHandle {
    pub fn wrap(lua: &Lua, h: JoinHandle<()>) -> mlua::Result<AnyUserData> {
        let abort = h.abort_handle();
        lua.create_userdata(TaskHandle {
            handle: AsyncMutex::new(Some(h)),
            abort,
            result: std::sync::Mutex::new(None),
            result_rx: AsyncMutex::new(None),
        })
    }

    fn spawn(lua: &Lua, f: Function, args: MultiValue) -> mlua::Result<AnyUserData> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h = tokio::task::spawn_local(async move {
            let r = f.call_async::<MultiValue>(args).await;
            if let Err(e) = &r {
                tracing::debug!("task error: {e}");
            }
            let _ = tx.send(r);
        });
        let abort = h.abort_handle();
        lua.create_userdata(TaskHandle {
            handle: AsyncMutex::new(Some(h)),
            abort,
            result: std::sync::Mutex::new(None),
            result_rx: AsyncMutex::new(Some(rx)),
        })
    }
}

impl UserData for TaskHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // task:wait() -> results... (raises the task's error)
        m.add_async_method("wait", |_, this, ()| async move {
            if let Some(rx) = this.result_rx.lock().await.take() {
                let r = rx.await.unwrap_or_else(|_| Err(mlua::Error::runtime("task cancelled")));
                *this.result.lock().unwrap() = Some(r);
            } else if let Some(h) = this.handle.lock().await.take() {
                let _ = h.await;
                return Ok(MultiValue::new());
            }
            match this.result.lock().unwrap().as_ref() {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(MultiValue::new()),
            }
        });
        m.add_method("abort", |_, this, ()| {
            this.abort.abort();
            Ok(())
        });
        m.add_method("done", |_, this, ()| Ok(this.abort.is_finished()));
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
        m.add_method("child", |_, this, ()| Ok(Token(this.0.child_token())));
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
        lua.create_async_function(|_, fs: mlua::Variadic<Function>| async move {
            if fs.is_empty() {
                return Ok(MultiValue::new());
            }
            let handles: Vec<JoinHandle<mlua::Result<MultiValue>>> = fs
                .into_iter()
                .map(|f| tokio::task::spawn_local(async move { f.call_async::<MultiValue>(()).await }))
                .collect();
            let (res, idx, rest) = select_all(handles).await;
            for h in rest {
                h.abort();
            }
            let vals = res.map_err(|e| mlua::Error::runtime(e.to_string()))??;
            let mut out = MultiValue::new();
            out.push_back(Value::Integer(idx as i64 + 1));
            out.extend(vals);
            Ok(out)
        })?,
    )?;
    // timeout(ms, fn, ...) -> true, results | false
    t.set(
        "timeout",
        lua.create_async_function(|_, (ms, f, args): (f64, Function, MultiValue)| async move {
            match tokio::time::timeout(Duration::from_millis(ms as u64), f.call_async::<MultiValue>(args)).await {
                Ok(r) => {
                    let mut out = MultiValue::new();
                    out.push_back(Value::Boolean(true));
                    out.extend(r?);
                    Ok(out)
                }
                Err(_) => Ok(MultiValue::from_vec(vec![Value::Boolean(false)])),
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
