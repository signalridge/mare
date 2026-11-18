//! Tool execution context (SPEC §3.6 part 2): every model-initiated tool call runs in a Lua
//! thread tagged with a context; threads spawned from it (`mare.task.spawn`, `ctx:spawn`,
//! `coroutine.create/wrap`) inherit the tag. Core primitives (`mare.fs`, `mare.proc`,
//! `mare.http`, `mare.net`, …) look the tag up for the *calling* thread and enforce the sandbox
//! policy, so no tool implementation can bypass it. Code outside tool calls has no tag and is
//! unrestricted (plugins are trusted; the model is not).
//!
//! The tag is a Lua table `{ tool, call_id, sandbox?, unconfined? }` stored in a weak-keyed
//! registry table (thread → ctx), so finished coroutines drop out with the GC.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use mlua::{Function, Lua, MultiValue, Table, Thread, Value};

const REGISTRY_KEY: &str = "mare.exec_ctx";

fn registry(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(t) = lua.named_registry_value::<Table>(REGISTRY_KEY) {
        return Ok(t);
    }
    let t = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.set("__mode", "k")?;
    t.set_metatable(Some(mt))?;
    lua.set_named_registry_value(REGISTRY_KEY, t.clone())?;
    Ok(t)
}

/// The context of the thread calling into Rust right now (call this synchronously at the
/// start of a callback, before any `.await`).
pub fn current(lua: &Lua) -> Option<Table> {
    let reg = registry(lua).ok()?;
    reg.get::<Option<Table>>(lua.current_thread()).ok().flatten()
}

/// Tag `thread` with `ctx` (`None` removes the tag).
pub fn bind(lua: &Lua, thread: &Thread, ctx: Option<Table>) -> mlua::Result<()> {
    registry(lua)?.set(thread.clone(), ctx)
}

/// Drop the recyclable call before removing its execution context.
struct ScopedFuture {
    future: Option<mlua::function::AsyncCallFuture<MultiValue>>,
    lua: Lua,
    owner: Thread,
}

impl Future for ScopedFuture {
    type Output = mlua::Result<MultiValue>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(self.future.as_mut().expect("scoped future present")).poll(cx)
    }
}

impl Drop for ScopedFuture {
    fn drop(&mut self) {
        drop(self.future.take());
        let _ = bind(&self.lua, &self.owner, None);
    }
}

/// Run `f(args)` as mlua's recyclable `call_async`, inside the tool context `context`. An implicit
/// `call_async` thread reports its root owner from `Lua::current_thread`, so the call gets a
/// distinct, explicitly tagged owner thread and is constructed while that owner runs: the tag then
/// survives cancellation and every closing hook. Dropping the future (a cancellation) lets mlua
/// close the call's `<close>` scopes at once, before the owner's tag is removed; a thread owned
/// with `into_async` is never resumed with mlua's terminate signal, so its scopes stayed open.
/// A `None` context intentionally gives the owner no tool context, even inside another call.
pub fn scoped_call(
    lua: &Lua,
    context: Option<Table>,
    f: Function,
    args: MultiValue,
) -> mlua::Result<impl Future<Output = mlua::Result<MultiValue>> + use<>> {
    type Pending = mlua::function::AsyncCallFuture<MultiValue>;
    let slot: Rc<RefCell<Option<Pending>>> = Rc::new(RefCell::new(None));
    let out = slot.clone();
    let mut call = Some((f, args));
    let starter = lua.create_function_mut(move |_, ()| {
        let (f, args) = call.take().expect("scoped_call starter runs once");
        *out.borrow_mut() = Some(f.call_async::<MultiValue>(args));
        Ok(())
    })?;
    let owner = lua.create_thread(starter)?;
    crate::lua::attach_cov_hook(lua, &owner);
    bind(lua, &owner, context)?;
    let mut scoped = ScopedFuture { future: None, lua: lua.clone(), owner: owner.clone() };
    owner.resume::<()>(())?;
    scoped.future = Some(slot.borrow_mut().take().expect("starter installed the call"));
    Ok(scoped)
}

/// Run `f(args…)` in a fresh thread tagged with `ctx`. A caller that already runs inside a
/// context keeps it: nested calls can never drop the tag (only tools-service code enters one).
pub async fn run_in(lua: &Lua, ctx: Table, f: Function, args: MultiValue) -> mlua::Result<MultiValue> {
    let ctx = current(lua).unwrap_or(ctx);
    scoped_call(lua, Some(ctx), f, args)?.await
}

/// `coroutine.create` / `coroutine.wrap` that propagate the caller's context to the new
/// coroutine, and a `coroutine.resume` that lets async primitives work inside them (installed
/// over the stdlib versions).
///
/// An async primitive (`mare.ui.confirm`, `mare.task.sleep`, …) waits by yielding mlua's
/// "pending" marker to the poller of the async thread it runs in. Inside a coroutine the code
/// made itself (a key binding written as `coroutine.wrap(function() … end)()`), that yield
/// stopped at the nearest `resume` instead: the primitive "returned" the marker at once and its
/// coroutine was never resumed — a dialog that opened but whose answer went nowhere. `resume`
/// now passes the marker on up (while the caller can yield) and resumes the inner coroutine
/// with whatever the poller sends back, so the wait goes through every level. If that wait is
/// cancelled, close the pending inner coroutine while its execution context is still bound.
/// Explicit user yields return normally and leave the coroutine resumable.
pub fn install_coroutine_inheritance(lua: &Lua) -> mlua::Result<()> {
    let co: Table = lua.globals().get("coroutine")?;
    let create: Function = co.get("create")?;
    let raw_resume: Function = co.get("resume")?;
    let transparent: Function = lua
        .load(
            r#"local resume, yield, isyieldable, status, close, PENDING = ...
            local pack, unpack = table.pack, table.unpack
            return function(co, ...)
              local pending = false
              local guard <close> = setmetatable({}, {__close = function()
                if pending then pcall(close, co) end
              end})
              local r = pack(resume(co, ...))
              while r[1] and r.n == 2 and r[2] == PENDING and isyieldable() and status(co) == "suspended" do
                pending = true
                local args = pack(yield(PENDING))
                pending = false
                r = pack(resume(co, unpack(args, 1, args.n)))
              end
              return unpack(r, 1, r.n)
            end"#,
        )
        .set_name("=coroutine.resume")
        .call((
            raw_resume,
            co.get::<Function>("yield")?,
            co.get::<Function>("isyieldable")?,
            co.get::<Function>("status")?,
            co.get::<Function>("close")?,
            Value::LightUserData(Lua::poll_pending()),
        ))?;
    co.set("resume", transparent.clone())?;
    let wrap_resume = transparent;
    co.set(
        "create",
        lua.create_function(move |lua, f: Function| {
            let th: Thread = create.call(f)?;
            crate::lua::attach_cov_hook(lua, &th);
            if let Some(c) = current(lua) {
                bind(lua, &th, Some(c))?;
            }
            Ok(th)
        })?,
    )?;
    // wrap(f) = a function resuming a (context-inheriting) coroutine, re-raising its errors
    let wrap = lua
        .load(
            r#"local create, resume, close, status = ...
            return function(f)
              local co = create(f)
              return function(...)
                local r = table.pack(resume(co, ...))
                if not r[1] then
                  if status(co) == "dead" then
                    local ok, err = close(co)
                    if not ok then r[2] = err end
                  end
                  error(r[2], 2)
                end
                return table.unpack(r, 2, r.n)
              end
            end"#,
        )
        .set_name("=coroutine.wrap")
        .call::<Function>((
            co.get::<Function>("create")?,
            wrap_resume,
            co.get::<Function>("close")?,
            co.get::<Function>("status")?,
        ))?;
    co.set("wrap", wrap)?;
    Ok(())
}

/// Field accessor used by bindings: `ctx.<k>` as a Lua value.
pub fn field(ctx: &Table, k: &str) -> Value {
    ctx.get::<Value>(k).unwrap_or(Value::Nil)
}

/// Call `f` from Rust on behalf of Lua code that ran in `ctx` (captured synchronously when
/// that code called into Rust): the callback stays inside the same tool execution context.
/// Use for callbacks a primitive invokes later (`mare.task.timeout/select`, output handlers…).
pub async fn call_in<R: mlua::FromLuaMulti>(
    lua: &Lua,
    ctx: Option<Table>,
    f: Function,
    args: impl mlua::IntoLuaMulti,
) -> mlua::Result<R> {
    match ctx {
        None => f.call_async::<R>(args).await,
        Some(c) => {
            let values = scoped_call(lua, Some(c), f, args.into_lua_multi(lua)?)?.await?;
            R::from_lua_multi(values, lua)
        }
    }
}

/// A transient execution may inspect values but cannot mutate host-owned capabilities.
pub fn is_ephemeral(lua: &Lua) -> bool {
    current(lua).is_some_and(
        |ctx| matches!(field(&ctx, "lifetime"), Value::String(s) if s.as_bytes().as_ref() == b"ephemeral-read-only"),
    )
}

pub fn check_mutation(lua: &Lua, operation: &str) -> mlua::Result<()> {
    if is_ephemeral(lua) {
        return Err(mlua::Error::external(crate::errors::Coded {
            code: "denied",
            message: format!("ephemeral-read-only: {operation} cannot change host state"),
        }));
    }
    Ok(())
}

/// Policy-enforcement hook registered by higher-level bindings (`mare-binding::exec_ctx::install`).
pub trait Enforcer: 'static {
    fn is_active(&self, lua: &Lua) -> mlua::Result<bool>;
    fn check_process_path(&self, lua: &Lua, op: &str, target: &str) -> mlua::Result<()>;
    fn refuse_deny_read(&self, lua: &Lua, what: &str) -> mlua::Result<()>;
}

/// Register the VM-local execution-context policy enforcer.
pub fn install_enforcer(lua: &Lua, enforcer: std::rc::Rc<dyn Enforcer>) {
    lua.set_app_data(enforcer);
}

fn enforcer(lua: &Lua) -> mlua::Result<std::rc::Rc<dyn Enforcer>> {
    lua.app_data_ref::<std::rc::Rc<dyn Enforcer>>()
        .map(|e| e.clone())
        .ok_or_else(|| crate::lua::rt_err("exec_ctx enforcer not installed"))
}

/// Whether the calling thread has an active sandbox policy.
pub fn is_active(lua: &Lua) -> mlua::Result<bool> {
    if current(lua).is_none() {
        return Ok(false);
    }
    enforcer(lua)?.is_active(lua)
}

/// Check a path opened by a native Lua file API, which uses the process cwd.
pub fn check_process_path(lua: &Lua, op: &str, target: &str) -> mlua::Result<()> {
    if target.contains('\0') {
        return Err(crate::lua::rt_err("file path contains NUL"));
    }
    if current(lua).is_none() {
        return Ok(());
    }
    enforcer(lua)?.check_process_path(lua, op, target)
}

/// Refuse a tool operation whose implicit file accesses cannot be checked per path yet.
pub fn refuse_deny_read(lua: &Lua, what: &str) -> mlua::Result<()> {
    if current(lua).is_none() {
        return Ok(());
    }
    enforcer(lua)?.refuse_deny_read(lua, what)
}
