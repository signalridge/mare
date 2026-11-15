use super::{CONSUMER, Kernel, Origin, PluginSource, REGISTRY, SHADOW, kernel, src, src_at};

#[tokio::test]
async fn dispose_reclaims_everything() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(dispose_reclaims_everything_inner()).await
}

async fn dispose_reclaims_everything_inner() {
    let k = kernel();
    let defs = vec![k.load_def(&src("registry", REGISTRY)).unwrap(), k.load_def(&src("consumer", CONSUMER)).unwrap()];
    k.set_defs(defs);
    k.start().await.unwrap();
    assert!(k.is_active("consumer"));
    let lua = k.lua().clone();
    let count = || -> i64 { lua.load("return _G.__reg:count(nil)").eval().unwrap() };
    lua.globals().set("__reg", k.service("registry").unwrap()).unwrap();
    assert_eq!(count(), 2);

    // events: emit / bail / waterfall
    k.emit("ping", mlua::MultiValue::from_vec(vec![mlua::Value::Integer(3)])).await;
    let m: mlua::Table = lua.globals().get("mare").unwrap();
    assert_eq!(m.get::<i64>("_pings").unwrap(), 3);
    assert!(lua.globals().get::<Option<bool>>("leak").unwrap().is_none(), "plugin globals are isolated");
    assert!(!m.get::<bool>("_std_patch").unwrap(), "standard library is read-only");
    let v = k.bail("ask", mlua::MultiValue::new()).await;
    assert_eq!(v.as_string().unwrap().to_str().unwrap(), "consumer");
    let v = k.waterfall("rewrite", mlua::Value::String(lua.create_string("x").unwrap()), mlua::MultiValue::new()).await;
    assert_eq!(v.as_string().unwrap().to_str().unwrap(), "x+c");

    let listeners_before = k.total_listeners();
    assert!(k.resource_count("consumer") >= 6);
    k.dispose_plugin("consumer").await;
    assert!(!k.is_active("consumer"));
    assert_eq!(count(), 0, "items registered through ctx are removed");
    assert_eq!(k.total_listeners(), listeners_before - 3, "listeners removed");
    assert_eq!(m.get::<i64>("_disposed").unwrap(), 1);
    assert_eq!(k.bail("ask", mlua::MultiValue::new()).await, mlua::Value::Nil);

    // reload the provider: the dependent consumer is re-applied too
    let applied = k.reload(Some("registry")).await.unwrap();
    assert!(applied.contains(&"consumer".to_string()) && applied.contains(&"registry".to_string()));
    lua.globals().set("__reg", k.service("registry").unwrap()).unwrap();
    assert_eq!(count(), 2);
    k.shutdown().await;
    assert_eq!(k.total_listeners(), 0);
}

#[tokio::test]
async fn shadowing_and_cycles() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(shadowing_and_cycles_inner()).await
}

async fn shadowing_and_cycles_inner() {
    let k = kernel();
    let defs = vec![k.load_def(&src("registry", REGISTRY)).unwrap(), k.load_def(&src("shadow", SHADOW)).unwrap()];
    k.set_defs(defs);
    k.start().await.unwrap();
    let svc = k.service("registry").unwrap();
    assert!(svc.as_table().unwrap().get::<bool>("shadowed").unwrap());
    k.dispose_plugin("shadow").await;
    let svc = k.service("registry").unwrap();
    assert!(svc.as_table().unwrap().get::<Option<bool>>("shadowed").unwrap().is_none());

    let a = k.load_def(&src("a", r#"return { name = "a", provide = {"x"}, inject = {"y"} }"#)).unwrap();
    let b = k.load_def(&src("b", r#"return { name = "b", provide = {"y"}, inject = {"x"} }"#)).unwrap();
    assert!(Kernel::resolve(&[a, b]).is_err());
}

#[tokio::test]
async fn user_override_beats_builtin_regardless_of_apply_order() {
    tokio::task::LocalSet::new().run_until(override_inner()).await
}

async fn override_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src_at("base", Origin::Builtin, r#"return { name = "base", provide = {"base"}, apply = function(ctx) ctx:provide("base", {}) end }"#)).unwrap(),
        // builtin with a dependency → applied after the user override in topological order
        k.load_def(&src_at("svc-builtin", Origin::Builtin, r#"return { name = "svc-builtin", inject = {"base"}, provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = "builtin" }) end }"#)).unwrap(),
        k.load_def(&src_at("svc-user", Origin::User, r#"return { name = "svc-user", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = "user" }) end }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    let who = |k: &Kernel| k.service("svc").unwrap().as_table().unwrap().get::<String>("who").unwrap();
    assert_eq!(who(&k), "user");
    k.reload(Some("svc-builtin")).await.unwrap();
    assert_eq!(who(&k), "user", "reloading the builtin must not shadow the user override");
    k.dispose_plugin("svc-user").await;
    assert_eq!(who(&k), "builtin");
}

#[tokio::test]
async fn cycles_only_fail_their_members() {
    tokio::task::LocalSet::new().run_until(cycles_inner()).await
}

async fn cycles_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src("a", r#"return { name = "a", provide = {"x"}, inject = {"y"} }"#)).unwrap(),
        k.load_def(&src("b", r#"return { name = "b", provide = {"y"}, inject = {"x"} }"#)).unwrap(),
        k.load_def(&src("c", r#"return { name = "c", optional = {"x"} }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    assert!(k.is_active("c"), "independent plugins still start");
    assert!(!k.is_active("a") && !k.is_active("b"));
    assert!(k.problems().iter().any(|p| p.contains("circular")));
}

#[tokio::test]
async fn held_service_reference_falls_back_after_provider_dispose() {
    tokio::task::LocalSet::new().run_until(fallback_inner()).await
}

async fn fallback_inner() {
    let k = kernel();
    let defs = vec![
        k.load_def(&src_at("svc-a", Origin::Builtin, r#"return { name = "svc-a", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = function() return "a" end }) end }"#)).unwrap(),
        k.load_def(&src_at("svc-b", Origin::User, r#"return { name = "svc-b", provide = {"svc"}, apply = function(ctx) ctx:provide("svc", { who = function() return "b" end }) end }"#)).unwrap(),
        // the consumer keeps its reference (and a bare method reference) from apply time
        k.load_def(&src_at("holder", Origin::User, r#"return { name = "holder", inject = {"svc"}, apply = function(ctx)
            mare._held = ctx.svc
            mare._who = ctx.svc.who
          end }"#)).unwrap(),
    ];
    k.set_defs(defs);
    k.start().await.unwrap();
    let lua = k.lua().clone();
    let call = || -> (String, String) { lua.load("return mare._held:who(), mare._who(mare._held)").eval().unwrap() };
    assert_eq!(call(), ("b".into(), "b".into()));
    // the provider the holder was given goes away: the same references now reach the next one
    k.dispose_plugin("svc-b").await;
    assert_eq!(call(), ("a".into(), "a".into()));
    k.dispose_plugin("svc-a").await;
    let err = lua.load("return mare._held:who()").eval::<String>().unwrap_err().to_string();
    assert!(err.contains("no longer available"), "{err}");
}

fn file_src(dir: &std::path::Path, name: &str, code: &str) -> PluginSource {
    let p = dir.join(format!("{name}.lua"));
    std::fs::write(&p, code).unwrap();
    PluginSource { name_hint: name.into(), origin: Origin::User, path: Some(p), code: None }
}

#[tokio::test]
async fn a_full_reload_keeps_a_plugin_whose_new_definition_cannot_start() {
    tokio::task::LocalSet::new().run_until(reload_keeps_old_inner()).await
}

async fn reload_keeps_old_inner() {
    let k = kernel();
    let d = tempfile::tempdir().unwrap();
    let a = file_src(
        d.path(),
        "a",
        r#"return { name = "a", provide = {"x"}, apply = function(ctx) mare._a = "v1"; ctx:provide("x", {}) end }"#,
    );
    let b = file_src(
        d.path(),
        "b",
        r#"return { name = "b", provide = {"y"}, inject = {"x"}, apply = function(ctx) ctx:provide("y", {}) end }"#,
    );
    k.set_defs(vec![k.load_def(&a).unwrap(), k.load_def(&b).unwrap()]);
    k.start().await.unwrap();
    // a's new definition closes a cycle with b (SPEC §3.6 part five item 4: the old one stays)
    std::fs::write(
        a.path.as_ref().unwrap(),
        r#"return { name = "a", provide = {"x"}, inject = {"y"}, apply = function(ctx) mare._a = "v2"; ctx:provide("x", {}) end }"#,
    )
    .unwrap();
    k.reload(None).await.unwrap();
    assert!(k.is_active("a") && k.is_active("b"), "neither is dropped: {:?}", k.problems());
    let v: String = k.lua().load("return mare._a").eval().unwrap();
    assert_eq!(v, "v1", "a runs its previous definition");
    assert!(k.problems().iter().any(|p| p.contains("keeping the running one")), "{:?}", k.problems());
}

/// SPEC §3.2.1 stage 2: a plugin file's top level may only `return { ... }`. Reading `mare` /
/// `require` / io there, or setting a global, is refused when the definition loads; pure
/// standard-library helpers for constant tables are fine, and `apply` sees the normal env.
#[tokio::test]
async fn plugin_top_level_may_only_return_its_table() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            for (name, code, what) in [
                ("reads-mare", "local fs = mare.fs\nreturn { name = 'reads-mare' }", "reads `mare`"),
                ("requires", "local x = require('reqs.x')\nreturn {}", "reads `require`"),
                ("prints", "print('hi')\nreturn {}", "reads `print`"),
                ("sets-global", "helper = 1\nreturn {}", "sets `helper`"),
                ("via-g", "_G.helper = 1\nreturn {}", "sets `helper`"),
            ] {
                let err = k.load_def(&src(name, code)).err().unwrap_or_else(|| panic!("{name} loaded")).to_string();
                assert!(err.contains("top level of a plugin file may only") && err.contains(what), "{name}: {err}");
                assert!(err.contains(name), "the error names the plugin: {err}");
                assert!(err.contains(&format!("builtin/{name}.lua")), "the error names the file: {err}");
            }
            for (name, code, what) in [
                ("returns-nothing", "local t = {}", "returned nil"),
                ("returns-string", "return 'x'", "returned string"),
            ] {
                let err = k.load_def(&src(name, code)).err().unwrap_or_else(|| panic!("{name} loaded")).to_string();
                assert!(err.contains("must end in `return { ... }`") && err.contains(what), "{name}: {err}");
                assert!(err.contains(&format!("builtin/{name}.lua")), "the error names the file: {err}");
            }
            let def = k
                .load_def(&src(
                    "pure",
                    r#"local LEVELS = {}
                    for i, n in ipairs({ "low", "high" }) do LEVELS[n] = i end
                    local FMT = string.format("%s-%d", "x", math.max(1, 2))
                    return { name = "pure", levels = LEVELS, fmt = FMT, apply = function() return mare ~= nil end }"#,
                ))
                .unwrap();
            assert_eq!(def.table.get::<String>("fmt").unwrap(), "x-2");
            assert!(def.env.get::<mlua::Value>("mare").unwrap().is_table(), "the normal env is back after loading");
            let apply: mlua::Function = def.table.get("apply").unwrap();
            assert!(apply.call::<bool>(()).unwrap(), "apply reads mare");
            def.env.set("later", 1).unwrap();
            assert_eq!(def.env.get::<i64>("later").unwrap(), 1, "globals can be set after loading");
        })
        .await
}

#[tokio::test]
async fn shutdown_drains_spawned_coroutine_close_before_releasing_its_scope() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    tokio::task::LocalSet::new()
        .run_until(async {
          for inherited in [false, true] {
            let owner = tempfile::tempdir().unwrap();
            let directory = owner.path().join("fixture");
            std::fs::create_dir(&directory).unwrap();
            let marker = directory.join("closed-scope");
            let closed = Arc::new(AtomicBool::new(false));
            let k = kernel();
            let mare: mlua::Table = k.lua().globals().get("mare").unwrap();
            let (entered, entry) = tokio::sync::oneshot::channel();
            let entered = std::cell::RefCell::new(Some(entered));
            mare.set(
                "_entered",
                k.lua()
                    .create_function(move |_, ()| {
                        entered.borrow_mut().take().unwrap().send(()).unwrap();
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
            let observed = closed.clone();
            let restored = marker.clone();
            mare.set(
                "_closed",
                k.lua()
                    .create_function(move |lua, ()| {
                        let current = mare_shared::exec_ctx::current(lua);
                        assert_eq!(current.is_some(), inherited, "close must retain its execution context");
                        if let Some(current) = current {
                            assert_eq!(current.get::<String>("scope_marker")?, "owned-close-scope");
                        }
                        std::fs::create_dir_all(&restored).map_err(mlua::Error::external)?;
                        observed.store(true, Ordering::Release);
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
            mare.set(
                "_park",
                k.lua()
                    .create_async_function(|_, ()| async { std::future::pending::<mlua::Result<()>>().await })
                    .unwrap(),
            )
            .unwrap();
            let def = k
                .load_def(&src(
                    "close-scope",
                    r#"return {
            name = "close-scope", apply = function(ctx)
                mare._launch = function()
                    ctx:spawn(function()
                        local scope <close> = setmetatable({}, {__close = function() mare._closed() end})
                        mare._entered()
                        mare._park()
                    end)
                end
            end,
        }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let launch: mlua::Function = mare.get("_launch").unwrap();
            if inherited {
                let context = k.lua().create_table().unwrap();
                context.set("scope_marker", "owned-close-scope").unwrap();
                mare_shared::exec_ctx::run_in(k.lua(), context, launch, mlua::MultiValue::new()).await.unwrap();
            } else {
                launch.call::<()>(()).unwrap();
            }
            entry.await.unwrap();
            k.shutdown().await;
            let closed_at_shutdown = closed.load(Ordering::Acquire);
            std::fs::remove_dir_all(&directory).unwrap();
            tokio::task::yield_now().await;
            let recreated_after_shutdown = marker.exists();
            if directory.exists() {
                std::fs::remove_dir_all(&directory).unwrap();
            }
            assert!(
                closed_at_shutdown,
                "shutdown returned before coroutine __close (inherited={inherited}); recreated scope after removal: {recreated_after_shutdown}"
            );
            assert!(!recreated_after_shutdown, "cancelled coroutine recreated its released scope");
            owner.close().unwrap();
          }
        })
        .await;
}
