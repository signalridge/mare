use super::*;
use mlua::ObjectLike;

struct Probe(u32);
impl mlua::UserData for Probe {
    fn register(methods: &mut mlua::UserDataRegistry<Self>) {
        sync_method(methods, "mare.Probe", "check", |_, _, s: String| Ok(s));
        sync_method(methods, "mare.Probe", "fail", |_, _, ()| -> mlua::Result<()> {
            Err(mlua::Error::runtime("mare.Probe:fail: nope"))
        });
        sync_method(methods, "mare.Probe", "coded", |_, _, ()| -> mlua::Result<()> {
            Err(mlua::Error::external(crate::errors::Coded { code: "cancelled", message: "cancelled".into() }))
        });
        sync_method(methods, "mare.Probe", "invoke", |_, _, f: Function| f.call::<MultiValue>(()));
        sync_method_mut(methods, "mare.Probe", "bump", |_, this, n: u32| {
            this.0 += n;
            Ok(this.0)
        });
        sync_method_mut(methods, "mare.Probe", "fail_mut", |_, _, ()| -> mlua::Result<()> {
            Err(mlua::Error::runtime("mare.Probe:fail_mut: nope"))
        });
        sync_method_mut(methods, "mare.Probe", "invoke_mut", |_, _, f: Function| f.call::<MultiValue>(()));
        async_method(methods, "mare.Probe", "later", |_, _, s: String| async move { Ok(s) });
        async_method(methods, "mare.Probe", "later_fail", |_, _, ()| async move {
            Err::<(), _>(mlua::Error::runtime("mare.Probe:later_fail: nope"))
        });
        async_method(methods, "mare.Probe", "later_coded", |_, _, ()| async move {
            Err::<(), _>(mlua::Error::external(crate::errors::Coded { code: "cancelled", message: "cancelled".into() }))
        });
        async_method_mut(methods, "mare.Probe", "later_bump", |_, mut this, n: u32| async move {
            this.0 += n;
            Ok(this.0)
        });
        async_method_mut(methods, "mare.Probe", "later_fail_mut", |_, _, ()| async move {
            Err::<(), _>(mlua::Error::runtime("mare.Probe:later_fail_mut: nope"))
        });
    }
}

/// #855: errors from `UserData` methods read like the ones from functions: plain errors arrive
/// as exact single-line Lua strings (no trailing newlines, no stack traceback), while `Coded`,
/// `mare.Error`, and borrow errors pass through intact.
#[tokio::test]
async fn userdata_method_errors_carry_no_stack_traceback() {
    let lua = Lua::new();
    let ud = lua.create_userdata(Probe(0)).unwrap();
    lua.globals().set("P", ud.clone()).unwrap();
    let mare_err = crate::lua_error::error_value(&lua, "invalid_arguments", "bad widget", Value::Nil).unwrap();
    lua.globals().set("MARE_ERR", mare_err).unwrap();

    let (types, errs): (Vec<String>, Vec<String>) = lua
        .load(
            r#"
                local types, out = {}, {}
                for _, f in ipairs({
                    function() return P:check() end,
                    function() return P:fail() end,
                    function() return P.check(nil, "x") end,
                    function() return P:bump("bad") end,
                    function() return P:fail_mut() end,
                    function() return P.bump(nil, 1) end,
                    function() return P:later({}) end,
                    function() return P:later_fail() end,
                    function() return P.later(nil, "x") end,
                    function() return P:later_bump("bad") end,
                    function() return P:later_fail_mut() end,
                    function() return P.later_bump(nil, 1) end,
                }) do
                    local ok, e = pcall(f)
                    assert(not ok)
                    types[#types + 1] = type(e)
                    out[#out + 1] = tostring(e)
                end
                return types, out
                "#,
        )
        .call_async(())
        .await
        .unwrap();
    for (i, ty) in types.iter().enumerate() {
        assert_eq!(ty, "string", "case {i} expected Lua string error, got {ty}: {:?}", errs[i]);
    }
    for e in &errs {
        assert!(!e.contains('\n') && !e.contains("stack traceback") && !e.contains("runtime error"), "{e:?}");
    }
    assert_eq!(errs[0], "mare.Probe:check: bad argument (expected string, got nil)");
    assert_eq!(errs[1], "mare.Probe:fail: nope");
    assert_eq!(errs[2], "mare.Probe:check: bad self (expected mare.Probe, got nil; call it with `:`)");
    assert_eq!(
        errs[3],
        "mare.Probe:bump: bad argument (expected integer, got string (expected number or string coercible to number))"
    );
    assert_eq!(errs[4], "mare.Probe:fail_mut: nope");
    assert_eq!(errs[5], "mare.Probe:bump: bad self (expected mare.Probe, got nil; call it with `:`)");
    assert_eq!(errs[6], "mare.Probe:later: bad argument (expected string, got table)");
    assert_eq!(errs[7], "mare.Probe:later_fail: nope");
    assert_eq!(errs[8], "mare.Probe:later: bad self (expected mare.Probe, got nil; call it with `:`)");
    assert_eq!(
        errs[9],
        "mare.Probe:later_bump: bad argument (expected integer, got string (expected number or string coercible to number))"
    );
    assert_eq!(errs[10], "mare.Probe:later_fail_mut: nope");
    assert_eq!(errs[11], "mare.Probe:later_bump: bad self (expected mare.Probe, got nil; call it with `:`)");

    // Direct Rust `ud.call_method(...)` matches `sync_fn`'s `RuntimeError` (no `\n>\n` corruption).
    let direct_err = ud.call_method::<()>("fail", ()).unwrap_err();
    let direct_text = direct_err.to_string();
    assert!(matches!(direct_err, mlua::Error::RuntimeError(_)), "expected RuntimeError, got {direct_err:?}");
    assert!(!direct_text.contains("\n>\n"), "corrupted direct call_method error: {direct_text:?}");
    assert_eq!(direct_text.lines().next(), Some("runtime error: mare.Probe:fail: nope"));

    // `Coded` external errors remain downcastable (matching `mare-host` subagent wait callers).
    let sync_coded = lua.load("return P:coded()").eval::<Value>().unwrap_err();
    assert!(
        sync_coded.chain().any(|c| c.downcast_ref::<crate::errors::Coded>().is_some_and(|e| e.code == "cancelled")),
        "sync Coded metadata lost: {sync_coded:?}"
    );
    let async_coded = lua.load("return P:later_coded()").eval_async::<Value>().await.unwrap_err();
    assert!(
        async_coded.chain().any(|c| c.downcast_ref::<crate::errors::Coded>().is_some_and(|e| e.code == "cancelled")),
        "async Coded metadata lost: {async_coded:?}"
    );

    // Structured `mare.Error` tables survive across method boundaries intact.
    let (err_type, err_code, err_msg): (String, String, String) = lua
        .load(
            r#"
                local ok, e = pcall(function()
                    return P:invoke(function() error(MARE_ERR, 0) end)
                end)
                assert(not ok)
                return type(e), e.code, e.message
                "#,
        )
        .eval()
        .unwrap();
    assert_eq!(err_type, "table");
    assert_eq!(err_code, "invalid_arguments");
    assert_eq!(err_msg, "bad widget");

    // Reentrant borrow conflicts report UserDataBorrowError / UserDataBorrowMutError cleanly
    // rather than misreporting `bad self`.
    let (mut_borrow_ty, mut_borrow_err, imm_borrow_ty, imm_borrow_err): (String, String, String, String) = lua
        .load(
            r#"
                local m_ty, m_err = P:invoke(function()
                    local ok, e = pcall(function() return P:bump(1) end)
                    assert(not ok)
                    return type(e), tostring(e)
                end)
                local i_ty, i_err = P:invoke_mut(function()
                    local ok, e = pcall(function() return P:check("x") end)
                    assert(not ok)
                    return type(e), tostring(e)
                end)
                return m_ty, m_err, i_ty, i_err
                "#,
        )
        .eval()
        .unwrap();
    assert_eq!(mut_borrow_ty, "string");
    assert_eq!(mut_borrow_err, "error mutably borrowing userdata");
    assert_eq!(imm_borrow_ty, "string");
    assert_eq!(imm_borrow_err, "error borrowing userdata");

    // Happy paths (including repeated calls hitting the VM cache and mutable methods).
    let (a, b, c): (u32, u32, String) =
        lua.load(r#"return P:bump(2), P:later_bump(3), P:later("ok")"#).eval_async().await.unwrap();
    assert_eq!((a, b, c), (2, 5, "ok".into()));

    // Two distinct Rust UserData types sharing the same Lua class/method name must not collide
    // in the per-VM method cache (mirrors `mare.Receiver` / `mare.LuaSandbox`).
    struct SharedA(&'static str);
    impl mlua::UserData for SharedA {
        fn register(m: &mut mlua::UserDataRegistry<Self>) {
            sync_method(m, "mare.SharedTest", "tag", |_, this, ()| Ok(this.0));
        }
    }
    struct SharedB(&'static str);
    impl mlua::UserData for SharedB {
        fn register(m: &mut mlua::UserDataRegistry<Self>) {
            sync_method(m, "mare.SharedTest", "tag", |_, this, ()| Ok(this.0));
        }
    }
    lua.globals().set("SA", SharedA("alpha")).unwrap();
    lua.globals().set("SB", SharedB("beta")).unwrap();
    let (ta, tb): (String, String) = lua.load("return SA:tag(), SB:tag()").eval().unwrap();
    assert_eq!((ta, tb), ("alpha".into(), "beta".into()));

    // Probing unknown keys on UserData with clean methods yields `nil` rather than throwing
    // mlua's "attempt to get an unknown field" error.
    let (missing_str, missing_int, call_err): (Value, Value, String) = lua
        .load(
            r#"
                local ok, err = pcall(function() return P:nonexistent() end)
                assert(not ok)
                return P.release, P[123], tostring(err)
                "#,
        )
        .eval()
        .unwrap();
    assert!(matches!(missing_str, Value::Nil), "expected nil for unknown string key, got {missing_str:?}");
    assert!(matches!(missing_int, Value::Nil), "expected nil for unknown int key, got {missing_int:?}");
    assert!(
        call_err.contains("attempt to call a nil value"),
        "missing method call should report standard nil call error, got {call_err:?}"
    );
}

#[test]
fn public_and_scoped_registrations_populate_manifest_without_leaking_internals() {
    let lua = Lua::new();
    let tbl = lua.create_table().unwrap();
    set_sync_fn(&lua, &tbl, "mare.reg_test", "sync_op", |_, ()| Ok(true)).unwrap();
    set_async_fn(&lua, &tbl, "mare.reg_test", "async_op", |_, ()| async { Ok(true) }).unwrap();
    let _priv = internal_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
    let _worker = worker_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
    let _tst = test_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
    let _svc = service_async_fn(&lua, "reg_svc", "get", |_, ()| async { Ok(()) }).unwrap();

    let vm = vm_manifest_kinds(&lua);
    assert_eq!(vm.get("mare.reg_test.sync_op"), Some(&CallableKind::Sync));
    assert_eq!(vm.get("mare.reg_test.async_op"), Some(&CallableKind::Async));
    assert_eq!(vm.len(), 2);

    let proc_snap = snapshot();
    assert_eq!(proc_snap.get("mare.reg_test.sync_op"), Some(&CallableKind::Sync));
    assert_eq!(proc_snap.get("mare.reg_test.async_op"), Some(&CallableKind::Async));
    assert_eq!(service_snapshot().get(&("reg_svc".to_string(), "get".to_string())), Some(&CallableKind::Async));

    // Same-VM conflicting sync + async registration on the same public name marks Conflict.
    let _ = sync_fn(&lua, "mare.reg_test.conflict", |_, ()| Ok(())).unwrap();
    let _ = async_fn(&lua, "mare.reg_test.conflict", |_, ()| async { Ok(()) }).unwrap();
    assert_eq!(vm_manifest_kinds(&lua).get("mare.reg_test.conflict"), Some(&CallableKind::Conflict));
    assert_eq!(snapshot().get("mare.reg_test.conflict"), Some(&CallableKind::Conflict));

    // Across distinct frontends, any async implementation upgrades the merged surface to Async.
    let vm_a = BTreeMap::from([("ui.shared".to_string(), CallableKind::Sync)]);
    let vm_b = BTreeMap::from([("ui.shared".to_string(), CallableKind::Async)]);
    let merged = merge_frontend_manifests([&vm_a, &vm_b], &BTreeMap::new());
    assert_eq!(merged.get("ui.shared"), Some(&CallableKind::Async));

    // wrapped_async_fn rejects wrappers that discard the registered async core.
    let rejected = wrapped_async_fn(
        &lua,
        "mare.reg_test.bad_wrap",
        |_, ()| async { Ok(()) },
        |lua, _core| lua.load("return function() end").eval(),
    );
    assert!(rejected.is_err(), "uncoupled wrapper must be refused");
    assert!(!vm_manifest_kinds(&lua).contains_key("mare.reg_test.bad_wrap"));
}
