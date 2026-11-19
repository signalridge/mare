use std::future::Future;
use std::task::{Context, Waker};

#[test]
fn cancelled_nested_call_closes_scopes_with_and_without_coverage() {
    for coverage in [false, true] {
        let mut ctx = 0_u8;
        let lua = mlua::Lua::new();
        if coverage {
            fn noop(_: *mut std::ffi::c_void, _: &str, _: usize) {}
            // The context outlives the Lua VM and the callback does not dereference it.
            unsafe { super::install_cov_hook(&lua, noop, (&mut ctx as *mut u8).cast()).unwrap() };
        }
        let globals = lua.globals();
        globals.set("CLOSED", false).unwrap();
        globals.set("STARTED", false).unwrap();
        globals
            .set("pending", lua.create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>()).unwrap())
            .unwrap();
        let g: mlua::Function = lua
            .load(
                r#"return function()
                    local c <close> = setmetatable({}, {__close = function() CLOSED = true end})
                    STARTED = true
                    pending()
                end"#,
            )
            .eval()
            .unwrap();
        globals
            .set(
                "nested",
                lua.create_async_function(move |lua, ()| {
                    let g = g.clone();
                    async move { super::call_async::<()>(&lua, &g, ()).await }
                })
                .unwrap(),
            )
            .unwrap();
        let f: mlua::Function = lua.load("return function() return nested() end").eval().unwrap();
        let mut call = Box::pin(super::call_async::<()>(&lua, &f, ()));
        assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(globals.get::<bool>("STARTED").unwrap());
        assert!(!globals.get::<bool>("CLOSED").unwrap());
        drop(call);
        assert!(globals.get::<bool>("CLOSED").unwrap(), "scope not closed with coverage={coverage}");
    }
}

fn nested_pending(lua: &mlua::Lua) -> mlua::Function {
    let globals = lua.globals();
    globals.set("STARTED", false).unwrap();
    globals.set("CLOSED", false).unwrap();
    globals
        .set("pending", lua.create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>()).unwrap())
        .unwrap();
    globals
        .set(
            "closed",
            lua.create_function(|lua, ()| {
                let ctx = crate::exec_ctx::current(lua);
                lua.globals().set("CLOSED_TOOL", ctx.and_then(|ctx| ctx.get::<String>("tool").ok()))?;
                lua.globals().set("CLOSED", true)
            })
            .unwrap(),
        )
        .unwrap();
    let inner: mlua::Function = lua
        .load(
            r#"return function()
                local c <close> = setmetatable({}, {__close = function() closed() end})
                STARTED = true
                pending()
            end"#,
        )
        .eval()
        .unwrap();
    globals
        .set(
            "nested",
            lua.create_async_function(move |lua, ()| {
                let inner = inner.clone();
                async move { super::call_async::<()>(&lua, &inner, ()).await }
            })
            .unwrap(),
        )
        .unwrap();
    lua.load("return function() nested() end").eval().unwrap()
}

fn context(lua: &mlua::Lua) -> mlua::Table {
    let ctx = lua.create_table().unwrap();
    ctx.set("tool", "captured").unwrap();
    ctx
}

fn assert_closed(lua: &mlua::Lua) {
    let globals = lua.globals();
    assert!(globals.get::<bool>("CLOSED").unwrap(), "nested scope was not closed on cancellation");
    assert_eq!(globals.get::<String>("CLOSED_TOOL").unwrap(), "captured");
}

#[test]
fn cancelled_run_in_closes_nested_scope() {
    let lua = mlua::Lua::new();
    let f = nested_pending(&lua);
    let mut call = Box::pin(crate::exec_ctx::run_in(&lua, context(&lua), f, mlua::MultiValue::new()));
    assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert!(lua.globals().get::<bool>("STARTED").unwrap());
    assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
    drop(call);
    assert_closed(&lua);
}

#[test]
fn cancelled_call_in_closes_nested_scope() {
    let lua = mlua::Lua::new();
    let f = nested_pending(&lua);
    let mut call = Box::pin(crate::exec_ctx::call_in::<()>(&lua, Some(context(&lua)), f, ()));
    assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert!(lua.globals().get::<bool>("STARTED").unwrap());
    assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
    drop(call);
    assert_closed(&lua);
}

#[test]
fn cancelled_user_coroutine_wrap_closes_nested_scope() {
    let lua = mlua::Lua::new();
    crate::exec_ctx::install_coroutine_inheritance(&lua).unwrap();
    let inner = nested_pending(&lua);
    let dropped = std::rc::Rc::new(std::cell::Cell::new(false));
    let dropped_flag = dropped.clone();
    struct DropMark(std::rc::Rc<std::cell::Cell<bool>>);
    impl Drop for DropMark {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    lua.globals()
        .set(
            "pending",
            lua.create_async_function(move |_, ()| {
                let mark = DropMark(dropped_flag.clone());
                async move {
                    let _mark = mark;
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .unwrap(),
        )
        .unwrap();
    lua.globals().set("INNER", inner).unwrap();
    let f: mlua::Function =
        lua.load("return function() return coroutine.wrap(function() return INNER() end)() end").eval().unwrap();
    let mut call = Box::pin(crate::exec_ctx::run_in(&lua, context(&lua), f, mlua::MultiValue::new()));
    assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert!(lua.globals().get::<bool>("STARTED").unwrap());
    assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
    assert!(!dropped.get());
    drop(call);
    assert!(dropped.get(), "rust future inside coroutine.wrap was not dropped on cancellation");
    assert_closed(&lua);
}

#[test]
fn cancelled_user_coroutine_resume_closes_nested_scope() {
    let lua = mlua::Lua::new();
    crate::exec_ctx::install_coroutine_inheritance(&lua).unwrap();
    let inner = nested_pending(&lua);
    lua.globals().set("INNER", inner).unwrap();
    let f: mlua::Function = lua
        .load("return function() local co = coroutine.create(function() return INNER() end); return coroutine.resume(co) end")
        .eval()
        .unwrap();
    let mut call = Box::pin(crate::exec_ctx::run_in(&lua, context(&lua), f, mlua::MultiValue::new()));
    assert!(call.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert!(lua.globals().get::<bool>("STARTED").unwrap());
    assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
    drop(call);
    assert_closed(&lua);
}

#[test]
fn user_coroutine_closer_error_replaces_body_error() {
    let lua = mlua::Lua::new();
    crate::exec_ctx::install_coroutine_inheritance(&lua).unwrap();
    let err: String = lua
        .load(
            r#"
            local ok, err = pcall(function()
              coroutine.wrap(function()
                local guard <close> = setmetatable({}, {__close = function() error('closer-error') end})
                error('before-close-error')
              end)()
            end)
            assert(not ok)
            return tostring(err)
            "#,
        )
        .eval()
        .unwrap();
    assert!(err.contains("closer-error"), "unexpected error: {err}");
}

#[tokio::test]
async fn user_coroutine_async_then_error_inside_run_in_preserves_error() {
    let lua = mlua::Lua::new();
    crate::exec_ctx::install_coroutine_inheritance(&lua).unwrap();
    lua.globals()
        .set(
            "yield_once",
            lua.create_async_function(|_, ()| async {
                tokio::task::yield_now().await;
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();
    let f: mlua::Function = lua
        .load(
            r#"return function()
              coroutine.wrap(function()
                local guard <close> = setmetatable({}, {__close = function() end})
                yield_once()
                error('nested-error')
              end)()
            end"#,
        )
        .eval()
        .unwrap();
    let err = crate::exec_ctx::run_in(&lua, context(&lua), f, mlua::MultiValue::new()).await.unwrap_err().to_string();
    assert!(err.contains("nested-error"), "unexpected nested error: {err}");

    let f2: mlua::Function = lua
        .load(
            r#"return function()
              coroutine.wrap(function()
                local guard <close> = setmetatable({}, {__close = function() error('closer-error') end})
                error('before-close-error')
              end)()
            end"#,
        )
        .eval()
        .unwrap();
    let err2 = crate::exec_ctx::run_in(&lua, context(&lua), f2, mlua::MultiValue::new()).await.unwrap_err().to_string();
    assert!(err2.contains("closer-error"), "unexpected closer error: {err2}");
}

#[tokio::test]
async fn user_coroutine_yield_and_nested_wrap_cancel() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = mlua::Lua::new();
            crate::exec_ctx::install_coroutine_inheritance(&lua).unwrap();
            lua.globals()
                .set(
                    "yield_once",
                    lua.create_async_function(|_, ()| async {
                        tokio::task::yield_now().await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            let manual: bool = lua
                .load(
                    r#"
                    local co = coroutine.create(function()
                      local value = coroutine.yield('pause')
                      yield_once()
                      return value
                    end)
                    local a, first = coroutine.resume(co)
                    local status = coroutine.status(co)
                    local b, last = coroutine.resume(co, 'resumed')
                    return a and first == 'pause' and status == 'suspended' and b and last == 'resumed' and coroutine.status(co) == 'dead'
                    "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(manual, "manual coroutine yield/resume failed");

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
            let rx = std::rc::Rc::new(tokio::sync::Mutex::new(rx));
            lua.globals()
                .set("send_ready", lua.create_function(move |_, v: bool| Ok(tx.send(v).is_ok())).unwrap())
                .unwrap();
            lua.globals()
                .set(
                    "recv_ready",
                    lua.create_async_function(move |_, ()| {
                        let rx = rx.clone();
                        async move { Ok(rx.lock().await.recv().await) }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "spawn_fn",
                    lua.create_function(|lua, f: mlua::Function| super::TaskHandle::spawn(lua, f, mlua::MultiValue::new()))
                        .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "run_ctx",
                    lua.create_async_function(|lua, f: mlua::Function| async move {
                        let ctx = context(&lua);
                        crate::exec_ctx::run_in(&lua, ctx, f, mlua::MultiValue::new()).await
                    })
                    .unwrap(),
                )
                .unwrap();
            let got: Option<bool> = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                lua.load(
                    r#"
                    local task = spawn_fn(function()
                      run_ctx(function()
                        local co = coroutine.create(function()
                          coroutine.wrap(function()
                            send_ready(true)
                            yield_once()
                          end)()
                        end)
                        assert(coroutine.resume(co))
                      end)
                    end)
                    return recv_ready()
                    "#,
                )
                .eval_async(),
            )
            .await
            .expect("timed out waiting for recv_ready")
            .unwrap();
            assert_eq!(got, Some(true));
        })
        .await;
}

#[tokio::test]
async fn cancelled_inherited_spawn_closes_nested_scope() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = mlua::Lua::new();
            let f = nested_pending(&lua);
            let launch = lua
                .create_function(|lua, f: mlua::Function| super::TaskHandle::spawn(lua, f, mlua::MultiValue::new()))
                .unwrap();
            let owner = lua.create_thread(launch).unwrap();
            crate::exec_ctx::bind(&lua, &owner, Some(context(&lua))).unwrap();
            let task: mlua::AnyUserData = owner.resume(f).unwrap();
            tokio::task::yield_now().await;
            assert!(lua.globals().get::<bool>("STARTED").unwrap());
            assert!(!lua.globals().get::<bool>("CLOSED").unwrap());
            let abort = task.borrow::<super::TaskHandle>().unwrap().abort.clone();
            abort.abort();
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
            assert_closed(&lua);
        })
        .await;
}

#[cfg(debug_assertions)]
#[test]
fn spawn_aborts_its_task_when_the_handle_allocation_fails() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, async {
        let lua = mlua::Lua::new();
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = ran.clone();
        let f = lua
            .create_async_function(move |_, ()| {
                let flag = flag.clone();
                async move {
                    flag.set(true);
                    Ok(())
                }
            })
            .unwrap();
        super::fail_next_task_wrap(&lua);
        let err = super::TaskHandle::spawn(&lua, f, mlua::MultiValue::new()).unwrap_err();
        assert!(err.to_string().contains("injected task handle allocation failure"), "{err}");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!ran.get(), "the spawned task kept running without an owner");
    });
}

#[test]
fn lua_tables_encode_with_sorted_keys_except_ordered_properties() {
    let lua = mlua::Lua::new();
    let v: mlua::Value = lua
        .load(r#"return { zeta = 1, alpha = { y = 2, b = 3 }, schema = { ["x-mare-order"] = { "z", "a" }, properties = { a = 1, z = 2 } } }"#)
        .eval()
        .unwrap();
    if let mlua::Value::Table(t) = &v {
        super::mark_tool_schema(&lua, &t.get::<mlua::Value>("schema").unwrap()).unwrap();
    }
    let j = super::lua_to_json(&lua, v).unwrap();
    assert_eq!(
        serde_json::to_string(&j).unwrap(),
        r#"{"alpha":{"b":3,"y":2},"schema":{"properties":{"z":2,"a":1}},"zeta":1}"#
    );
}
#[test]
fn strict_json_rejects_loss_and_preserves_user_order_keys() {
    use mlua::Value;
    let lua = mlua::Lua::new();
    for source in [
        "return { value = function() end }",
        "return { [1] = 1, [3] = 3 }",
        "return { value = 0/0 }",
        "local t = {}; t.self = t; return t",
        "return setmetatable({}, {})",
        "return { [true] = 1 }",
    ] {
        let v: Value = lua.load(source).eval().unwrap();
        assert!(super::strict_lua_to_json(&lua, v).is_err(), "{source}");
    }
    let invalid: Value = lua.load("return { properties = { x = { const = 0/0 } } }").eval().unwrap();
    let error = super::strict_lua_to_json(&lua, invalid).unwrap_err().to_string();
    assert!(error.contains("$/properties/x/const"), "{error}");
    let source = serde_json::json!({"x-mare-order":["a"], "properties":{"x-mare-order": 1}, "null":null, "array":[], "object":{}});
    let value = super::json_to_lua_lossless(&lua, &source).unwrap();
    assert_eq!(super::strict_lua_to_json(&lua, value.clone()).unwrap(), source);
    assert_eq!(super::lua_to_json(&lua, value).unwrap(), source);
    let schema: Value = super::json_to_lua(
        &lua,
        &serde_json::json!({"type":"object", "x-mare-order":["z","a"],
        "properties":{"a":{"const":{"x-mare-order":["kept"],"properties":{}}},"z":{"type":"string"}}}),
    )
    .unwrap();
    super::mark_tool_schema(&lua, &schema).unwrap();
    let encoded = super::lua_to_json(&lua, schema).unwrap();
    assert_eq!(encoded["properties"]["a"]["const"]["x-mare-order"], serde_json::json!(["kept"]));
    assert!(encoded.get("x-mare-order").is_none());
    assert_eq!(encoded["properties"].as_object().unwrap().keys().next().unwrap(), "z");
    let nested = super::json_to_lua(
        &lua,
        &serde_json::json!({"type":"object", "properties":{
            "nested":{"type":"object", "x-mare-order":["z","a"], "properties":{"a":{},"z":{}}}
        }}),
    )
    .unwrap();
    super::mark_tool_schema(&lua, &nested).unwrap();
    let encoded = super::lua_to_json(&lua, nested).unwrap();
    assert_eq!(encoded["properties"]["nested"]["properties"].as_object().unwrap().keys().next().unwrap(), "z");
    assert!(encoded["properties"]["nested"].get("x-mare-order").is_none());
}

#[test]
fn lossless_json_rejects_integers_that_lua_cannot_represent() {
    let lua = mlua::Lua::new();
    let error = super::json_to_lua_lossless(&lua, &serde_json::json!({"properties":{"n":{"const":u64::MAX}}}))
        .unwrap_err()
        .to_string();
    assert!(error.contains("$/properties/n/const"), "{error}");
}

#[test]
fn lossless_json_to_lua_rejects_over_budget_before_allocating() {
    let lua = mlua::Lua::new();
    let big = serde_json::Value::Array((0..200_000).map(serde_json::Value::from).collect());
    lua.gc_collect().unwrap();
    lua.gc_stop();
    let before = lua.used_memory();
    let error = super::json_to_lua_lossless_bounded(&lua, &big, 1_000).unwrap_err().to_string();
    let grown = lua.used_memory().saturating_sub(before);
    assert!(error.contains("exceeds resource limit"), "{error}");
    // A 200k-element Lua array would take megabytes; the budget check allocates nothing.
    assert!(grown < 64 * 1024, "allocated {grown} bytes before rejecting");
    let deep = (0..70).fold(serde_json::json!(1), |v, _| serde_json::json!([v]));
    assert!(super::json_to_lua_lossless_bounded(&lua, &deep, 1_000).is_err());
    let fits = serde_json::json!({"a": [1, 2, {"b": null}]});
    assert!(super::json_to_lua_lossless_bounded(&lua, &fits, 6).is_ok());
    assert!(super::json_to_lua_lossless_bounded(&lua, &fits, 5).is_err());
}

#[test]
fn lua_to_json_converts_non_utf8_strings_lossily() {
    let lua = mlua::Lua::new();
    let bad = lua.create_string(b"prefix\xe4\xb8").unwrap();
    let j = super::lua_to_json(&lua, mlua::Value::String(bad.clone())).unwrap();
    assert_eq!(j, serde_json::json!("prefix\u{FFFD}"));

    let tbl = lua.create_table().unwrap();
    tbl.set("text", bad.clone()).unwrap();
    let arr = lua.create_table().unwrap();
    arr.set(1, bad.clone()).unwrap();
    tbl.set("arr", arr).unwrap();
    let nested = super::lua_to_json(&lua, mlua::Value::Table(tbl)).unwrap();
    assert_eq!(nested["text"], serde_json::json!("prefix\u{FFFD}"));
    assert_eq!(nested["arr"], serde_json::json!(["prefix\u{FFFD}"]));

    // Strict conversion continues to reject non-UTF-8 strings.
    assert!(super::strict_lua_to_json(&lua, mlua::Value::String(bad)).is_err());
}

#[test]
fn lua_to_json_rejects_non_utf8_object_keys() {
    let lua = mlua::Lua::new();
    let key_a = lua.create_string(b"prefix\xe4\xb8").unwrap();
    let key_b = lua.create_string(b"prefix\xe4\xb9").unwrap();
    let tbl = lua.create_table().unwrap();
    tbl.set(key_a.clone(), "first").unwrap();
    tbl.set(key_b, "second").unwrap();
    assert!(
        super::lua_to_json(&lua, mlua::Value::Table(tbl)).is_err(),
        "distinct non-UTF-8 object keys must be rejected instead of colliding via U+FFFD"
    );

    let outer = lua.create_table().unwrap();
    let inner = lua.create_table().unwrap();
    inner.set(key_a, "val").unwrap();
    outer.set("nested", inner).unwrap();
    assert!(
        super::lua_to_json(&lua, mlua::Value::Table(outer)).is_err(),
        "nested non-UTF-8 object keys must also be rejected"
    );
}

#[test]
fn lua_to_json_lossy_reports_non_utf8_replacements() {
    let lua = mlua::Lua::new();
    let clean = lua.create_string("hello").unwrap();
    let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::String(clean.clone())).unwrap();
    assert_eq!(j, serde_json::json!("hello"));
    assert!(!lossy);

    let bad = lua.create_string(b"ab\xe4\xb8").unwrap();
    let tbl = lua.create_table().unwrap();
    tbl.set("raw", bad.clone()).unwrap();
    let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::Table(tbl)).unwrap();
    assert_eq!(j["raw"], serde_json::json!("ab\u{FFFD}"));
    assert!(lossy);

    // Counter must not leak across calls, including after an error.
    let bad_key_tbl = lua.create_table().unwrap();
    bad_key_tbl.set(bad, "val").unwrap();
    assert!(super::lua_to_json_lossy(&lua, mlua::Value::Table(bad_key_tbl)).is_err());

    let (j, lossy) = super::lua_to_json_lossy(&lua, mlua::Value::String(clean)).unwrap();
    assert_eq!(j, serde_json::json!("hello"));
    assert!(!lossy);
}

#[test]
fn lua_to_json_lossy_bounded_rejects_over_budget_before_allocating() {
    use mlua::LuaSerdeExt;
    let lua = mlua::Lua::new();
    let big = lua.create_table().unwrap();
    big.set_metatable(Some(lua.array_metatable())).unwrap();
    for i in 1..=200_000 {
        big.raw_set(i, i).unwrap();
    }
    lua.gc_collect().unwrap();
    lua.gc_stop();
    let before = lua.used_memory();
    let error = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(big), 1_000).unwrap_err().to_string();
    let grown = lua.used_memory().saturating_sub(before);
    assert!(error.contains("exceeds resource limit"), "{error}");
    assert!(grown < 64 * 1024, "allocated {grown} bytes before rejecting");

    let fits = lua.create_table().unwrap();
    let arr = lua.create_table().unwrap();
    arr.set_metatable(Some(lua.array_metatable())).unwrap();
    arr.raw_set(1, 1).unwrap();
    arr.raw_set(2, lua.create_string(b"ab\xe4\xb8").unwrap()).unwrap();
    arr.raw_set(3, f64::NAN).unwrap();
    fits.set("a", arr).unwrap();
    let (j, lossy) = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(fits.clone()), 5).unwrap();
    assert!(lossy);
    assert_eq!(j, serde_json::json!({ "a": [1, "ab\u{FFFD}", null] }));
    assert!(super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(fits), 4).is_err());

    let bad_key = lua.create_table().unwrap();
    bad_key.set(lua.create_string(b"k\xe4\xb8").unwrap(), "v").unwrap();
    let key_err = super::lua_to_json_lossy_bounded(&lua, mlua::Value::Table(bad_key), 10).unwrap_err().to_string();
    assert!(key_err.contains("UTF-8"), "{key_err}");
}
