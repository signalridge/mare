use std::cell::RefCell;
use std::rc::Rc;

use mlua::{AnyUserData, Function, Lua, MultiValue, UserData, UserDataMethods};
use tokio::task::JoinHandle;

#[derive(Default)]
struct TaskOutcome {
    result: RefCell<Option<mlua::Result<MultiValue>>>,
    done: tokio::sync::Notify,
}

struct FinishOnDrop {
    outcome: Rc<TaskOutcome>,
    completed: bool,
    fallback_ok: bool,
}

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        if !self.completed {
            let mut res = self.outcome.result.borrow_mut();
            if res.is_none() {
                *res =
                    Some(if self.fallback_ok { Ok(MultiValue::new()) } else { Err(mlua::Error::runtime("cancelled")) });
            }
            self.outcome.done.notify_waiters();
        }
    }
}

pub struct TaskHandle {
    pub(super) abort: tokio::task::AbortHandle,
    detached_cancel: Option<tokio_util::sync::CancellationToken>,
    outcome: Rc<TaskOutcome>,
}

#[cfg(any(test, feature = "test-support"))]
struct FailNextTaskWrap(std::cell::Cell<bool>);

#[cfg(any(test, feature = "test-support"))]
pub fn fail_next_task_wrap(lua: &Lua) {
    lua.set_app_data(FailNextTaskWrap(std::cell::Cell::new(true)));
}

impl TaskHandle {
    pub fn wrap(lua: &Lua, h: JoinHandle<()>) -> mlua::Result<AnyUserData> {
        let abort = h.abort_handle();
        let outcome = Rc::new(TaskOutcome::default());
        let mut guard = FinishOnDrop { outcome: Rc::clone(&outcome), completed: false, fallback_ok: true };
        let _watcher = crate::txn_scope::spawn_local(async move {
            let _ = h.await;
            *guard.outcome.result.borrow_mut() = Some(Ok(MultiValue::new()));
            guard.completed = true;
            guard.outcome.done.notify_waiters();
        });
        Self::finish(lua, Self { abort: abort.clone(), detached_cancel: None, outcome }, &abort)
    }

    // the one allocation boundary of both paths: dropping a JoinHandle detaches its task, so if
    // allocating the Lua handle fails (injected or real) a registered task must not continue
    // without an owner able to observe it
    fn finish(lua: &Lua, task: Self, abort: &tokio::task::AbortHandle) -> mlua::Result<AnyUserData> {
        #[cfg(any(test, feature = "test-support"))]
        let fail = lua.app_data_ref::<FailNextTaskWrap>().is_some_and(|fail| fail.0.replace(false));
        #[cfg(not(any(test, feature = "test-support")))]
        let fail = false;
        let result = if fail {
            drop(task);
            Err(mlua::Error::runtime("injected task handle allocation failure"))
        } else {
            lua.create_userdata(task)
        };
        if result.is_err() {
            abort.abort();
        }
        result
    }

    pub fn spawn(lua: &Lua, f: Function, args: MultiValue) -> mlua::Result<AnyUserData> {
        let ectx = crate::exec_ctx::current(lua);
        Self::spawn_in_exec_ctx(lua, ectx, f, args, None)
    }

    pub fn spawn_in_exec_ctx(
        lua: &Lua,
        ectx: Option<mlua::Table>,
        f: Function,
        args: MultiValue,
        detached_cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> mlua::Result<AnyUserData> {
        // work spawned from a tool call stays inside its execution context (unless caller opted
        // into `spawn_detached`, which keeps the frozen sandbox/owner context while replacing only
        // per-invocation cancellation tokens).
        let inherited = match ectx {
            Some(ctx) => Some(crate::exec_ctx::scoped_call(lua, Some(ctx), f.clone(), args.clone())?),
            None => None,
        };
        let outcome = Rc::new(TaskOutcome::default());
        let mut guard = FinishOnDrop { outcome: Rc::clone(&outcome), completed: false, fallback_ok: false };
        let h = crate::txn_scope::spawn_local(async move {
            let r = match inherited {
                Some(call) => call.await,
                None => f.call_async::<MultiValue>(args).await,
            };
            if let Err(e) = &r {
                tracing::debug!("task error: {e}");
            }
            *guard.outcome.result.borrow_mut() = Some(r);
            guard.completed = true;
            guard.outcome.done.notify_waiters();
        });
        let abort = h.abort_handle();
        // the cordis tree's `ctx:spawn` comes here through `mare.task.spawn`
        Self::finish(lua, Self { abort: abort.clone(), detached_cancel, outcome }, &abort)
    }
}

impl UserData for TaskHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // task:wait() -> results... (raises the task's error)
        super::reg::async_method(m, "mare.Task", "wait", |_, this, ()| async move {
            // Every waiter observes the task-owned outcome without holding any borrow across await,
            // so cancelling one waiter (even before Lua GC collects its thread) never stalls or
            // discards the outcome for remaining or future waiters.
            loop {
                let notified = this.outcome.done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(res) = this.outcome.result.borrow().as_ref() {
                    return match res {
                        Ok(v) => Ok(v.clone()),
                        Err(e) => Err(e.clone()),
                    };
                }
                notified.await;
            }
        });
        super::reg::sync_method(m, "mare.Task", "abort", |_, this, ()| {
            if let Some(tok) = &this.detached_cancel {
                tok.cancel();
            }
            this.abort.abort();
            Ok(())
        });
        super::reg::sync_method(m, "mare.Task", "done", |_, this, ()| Ok(this.abort.is_finished()));
    }
}

/// Lua-exposed wrapper around a `tokio_util::sync::CancellationToken`.
#[derive(Clone)]
pub struct Token(pub tokio_util::sync::CancellationToken);

impl UserData for Token {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        super::reg::sync_method(m, "mare.Token", "cancel", |_, this, ()| {
            this.0.cancel();
            Ok(())
        });
        super::reg::sync_method(m, "mare.Token", "is_cancelled", |_, this, ()| Ok(this.0.is_cancelled()));
        super::reg::sync_method(m, "mare.Token", "child", |_, this, ()| Ok(Self(this.0.child_token())));
        super::reg::async_method(m, "mare.Token", "wait", |_, this, ()| async move {
            this.0.cancelled().await;
            Ok(())
        });
    }
}

pub fn register_userdata(lua: &Lua) -> mlua::Result<()> {
    super::reg::register_userdata::<TaskHandle>(lua)?;
    super::reg::register_userdata::<Token>(lua)
}
