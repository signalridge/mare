use super::{Origin, REGISTRY, kernel, lua, src, src_at};

const FOLLOWER: &str = r#"
return {
  name = "follower",
  apply = function(ctx)
    ctx:with_service("registry", function(reg, scope)
      mare._runs = (mare._runs or 0) + 1
      reg:add(scope.name)
    end)
  end,
}
"#;

fn items(svc: &mlua::Value) -> Vec<String> {
    let t: mlua::Table = svc.as_table().unwrap().get("items").unwrap();
    t.pairs::<String, bool>().map(|p| p.unwrap().0).collect()
}

/// Let the spawned local tasks (a shadowed provider's run being withdrawn) finish.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn with_service_follows_the_provider() {
    tokio::task::LocalSet::new().run_until(with_service_inner()).await
}

async fn with_service_inner() {
    let k = kernel();
    // the follower applies first and doesn't depend on the registry
    let registry = k.load_def(&src("registry", REGISTRY)).unwrap();
    k.set_defs(vec![k.load_def(&src("follower", FOLLOWER)).unwrap(), registry.clone()]);
    k.start().await.unwrap();
    let lua = k.lua().clone();
    let runs = || -> i64 { lua.load("return mare._runs or 0").eval().unwrap() };
    // a provider that starts later: fn runs during its `provide`, as the caller (scope.name)
    assert_eq!(runs(), 1);
    let first = k.service("registry").unwrap();
    assert_eq!(items(&first), ["follower"]);

    // the provider restarts: its registration goes with it, fn runs again for the new one,
    // and the follower itself is not reloaded
    let applied = k.reload(Some("registry")).await.unwrap();
    assert_eq!(applied, ["registry"]);
    assert_eq!(runs(), 2);
    assert!(items(&first).is_empty(), "disposed with the old provider");
    let second = k.service("registry").unwrap();
    assert_eq!(items(&second), ["follower"]);

    // provider gone: withdrawn, nothing runs; back: runs again
    k.dispose_plugin("registry").await;
    assert!(items(&second).is_empty());
    assert_eq!(runs(), 2);
    k.apply(&registry).await.unwrap();
    assert_eq!(runs(), 3);
    let third = k.service("registry").unwrap();
    assert_eq!(items(&third), ["follower"]);

    // service already up: fn runs immediately (the old run is withdrawn with the old caller)
    k.reload(Some("follower")).await.unwrap();
    assert_eq!(runs(), 4);
    assert_eq!(items(&third), ["follower"]);

    // the caller goes away: withdrawn, and a provider restart no longer runs fn
    k.dispose_plugin("follower").await;
    assert!(items(&third).is_empty(), "disposed with the caller");
    k.reload(Some("registry")).await.unwrap();
    assert_eq!(runs(), 4);
    assert!(items(&k.service("registry").unwrap()).is_empty());
    k.shutdown().await;
}

#[tokio::test]
async fn with_service_moves_to_a_shadowing_provider_and_back() {
    tokio::task::LocalSet::new().run_until(with_service_shadow_inner()).await
}

async fn with_service_shadow_inner() {
    let k = kernel();
    let user: &'static str = REGISTRY.replace("name = \"registry\"", "name = \"registry-user\"").leak();
    let user = k.load_def(&src_at("registry-user", Origin::User, user)).unwrap();
    k.set_defs(vec![
        k.load_def(&src_at("registry", Origin::Builtin, REGISTRY)).unwrap(),
        k.load_def(&src("follower", FOLLOWER)).unwrap(),
        user.clone(),
    ]);
    k.start().await.unwrap();
    settle().await;
    let shadow = k.service("registry").unwrap();
    assert_eq!(items(&shadow), ["follower"]);
    // the shadowing provider goes away: fn reruns on the builtin it falls back to
    k.dispose_plugin("registry-user").await;
    let builtin = k.service("registry").unwrap();
    assert_eq!((items(&shadow).len(), items(&builtin)), (0, vec!["follower".to_string()]));
    // a higher-ranked provider shadows it again: the old run is withdrawn first (asynchronously,
    // as Cordis unloads before it reloads), then fn reruns
    k.apply(&user).await.unwrap();
    settle().await;
    let shadow = k.service("registry").unwrap();
    assert_eq!((items(&builtin).len(), items(&shadow)), (0, vec!["follower".to_string()]));
    k.shutdown().await;
}

#[tokio::test]
async fn with_service_serializes_rapid_replacements() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("root", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            root:provide("rapid", { name = "A" })
            root:with_service("rapid", function(service, scope)
                local name = service.name
                table.insert(events, "start " .. name)
                scope:on_dispose(function()
                    table.insert(events, "cleanup begin " .. name)
                    wait_for_cleanup()
                    table.insert(events, "cleanup end " .. name)
                end)
            end)
            root:provide("rapid", { name = "B" })
            root:provide("rapid", { name = "C" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start A,cleanup begin A");
            lua.load(r#"root:provide("rapid", { name = "D" })"#).exec().unwrap();
            assert_eq!(events(), "start A,cleanup begin A");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start A,cleanup begin A,cleanup end A,start D");
        })
        .await;
}

#[tokio::test]
async fn with_service_disposal_joins_in_flight_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for mode in 0..3 {
                let dispose_owner = mode != 0;
                let k = kernel();
                let lua = k.lua();
                let gate = std::rc::Rc::new(tokio::sync::Notify::new());
                let wait = gate.clone();
                lua.globals()
                    .set(
                        "wait_for_cleanup",
                        lua.create_async_function(move |_, ()| {
                            let wait = wait.clone();
                            async move {
                                wait.notified().await;
                                Ok(())
                            }
                        })
                        .unwrap(),
                    )
                    .unwrap();
                let a = mare_kernel::root_ctx(&k).unwrap();
                let owner = mare_kernel::root_ctx(&k).unwrap();
                let id = if dispose_owner {
                    owner.borrow::<mare_kernel::Ctx>().unwrap().id
                } else {
                    a.borrow::<mare_kernel::Ctx>().unwrap().id
                };
                lua.globals().set("a", a).unwrap();
                lua.globals().set("owner", owner).unwrap();
                lua.globals().set("b", mare_kernel::root_ctx(&k).unwrap()).unwrap();
                lua.load(
                    r#"
                events = {}
                a:provide("rapid", { name = "A" })
                a:on_dispose(function() table.insert(events, "provider disposed") end)
                stop = owner:with_service("rapid", function(service, scope)
                    local name = service.name
                    table.insert(events, "start " .. name)
                    scope:on_dispose(function()
                        table.insert(events, "cleanup begin " .. name)
                        wait_for_cleanup()
                        table.insert(events, "cleanup end " .. name)
                    end)
                end)
                b:provide("rapid", { name = "B" })
            "#,
                )
                .exec()
                .unwrap();
                settle().await;
                if mode == 2 {
                    lua.load("stop()").exec().unwrap();
                }
                let kernel = k.clone();
                let task = tokio::task::spawn_local(async move { kernel.dispose_ctx(id).await });
                settle().await;
                let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
                assert!(!task.is_finished(), "disposal must wait for cleanup: {}", events());
                assert_eq!(events(), "start A,cleanup begin A");
                gate.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(2), task).await.unwrap().unwrap();
                settle().await;
                if dispose_owner {
                    assert_eq!(events(), "start A,cleanup begin A,cleanup end A");
                } else {
                    assert!(
                        events().find("cleanup end A").unwrap() < events().find("provider disposed").unwrap(),
                        "{}",
                        events()
                    );
                    assert!(events().contains("start B"), "{}", events());
                }
            }
        })
        .await;
}

#[tokio::test]
async fn with_service_failed_callback_cleans_before_next_provider() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("root", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            root:with_service("rapid", function(service, scope)
                local name = service.name
                table.insert(events, "start " .. name)
                if name == "B" then
                    scope:on_dispose(function()
                        table.insert(events, "cleanup begin B")
                        wait_for_cleanup()
                        table.insert(events, "cleanup end B")
                    end)
                    error("failed registration")
                end
            end)
            root:provide("rapid", { name = "B" })
            root:provide("rapid", { name = "C" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start B,cleanup begin B");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start B,cleanup begin B,cleanup end B,start C");
        })
        .await;
}

#[tokio::test]
async fn with_service_returns_to_original_provider_after_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let lua = k.lua();
            let gate = std::rc::Rc::new(tokio::sync::Notify::new());
            let wait = gate.clone();
            lua.globals()
                .set(
                    "wait_for_cleanup",
                    lua.create_async_function(move |_, ()| {
                        let wait = wait.clone();
                        async move {
                            wait.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            let b = mare_kernel::root_ctx(&k).unwrap();
            let b_id = b.borrow::<mare_kernel::Ctx>().unwrap().id;
            lua.globals().set("b", b).unwrap();
            lua.globals().set("a", mare_kernel::root_ctx(&k).unwrap()).unwrap();
            lua.load(
                r#"
            events = {}
            a:provide("rapid", { name = "A" })
            a:with_service("rapid", function(service, scope)
                table.insert(events, "start " .. service.name)
                scope:on_dispose(function()
                    table.insert(events, "cleanup begin")
                    wait_for_cleanup()
                    table.insert(events, "cleanup end")
                end)
            end)
            b:provide("rapid", { name = "B" })
        "#,
            )
            .exec()
            .unwrap();
            settle().await;
            k.dispose_ctx(b_id).await;
            let events = || lua.load("return table.concat(events, ',')").eval::<String>().unwrap();
            assert_eq!(events(), "start A,cleanup begin");
            gate.notify_one();
            settle().await;
            assert_eq!(events(), "start A,cleanup begin,cleanup end,start A");
        })
        .await;
}

#[tokio::test]
async fn service_contract_rejects_invalid_replacements_before_notifying_watchers() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let schema = src(
                "schema",
                r#"return { name = "schema", contracts = {
          example = { required = { "run" }, optional = { "extra" } }
        } }"#,
            );
            let old = src_at(
                "old",
                Origin::Builtin,
                r#"return { name = "old", provide = { "example" }, apply = function(ctx)
          ctx:provide("example", { run = function() return "old" end })
        end }"#,
            );
            let candidate = src(
                "candidate",
                r#"return { name = "candidate", provide = { "example" }, apply = function(ctx)
          mare._contract_ctx = ctx
          ctx:with_service("example", function() mare._contract_watch = (mare._contract_watch or 0) + 1 end)
        end }"#,
            );
            k.set_defs(vec![k.load_def(&schema).unwrap(), k.load_def(&old).unwrap(), k.load_def(&candidate).unwrap()]);
            k.start().await.unwrap();
            let (missing, missing_error, bad_optional, optional_error, old_value, watched): (bool, String, bool, String, String, i64) = k
                .lua()
                .load(
                    r#"
          local a, ae = pcall(function() mare._contract_ctx:provide("example", {}) end)
          local b, be = pcall(function() mare._contract_ctx:provide("example", { run = function() end, extra = false }) end)
          return a, tostring(ae), b, tostring(be), mare._contract_ctx:service("example").run(), mare._contract_watch
        "#,
                )
                .eval()
                .unwrap();
            assert!(!missing && !bad_optional);
            assert!(missing_error.contains("requires method `run`") && optional_error.contains("optional method `extra`"));
            assert_eq!(old_value, "old");
            assert_eq!(watched, 1, "rejected registrations must not notify watchers");
            let problems = k.problems().join("\n");
            assert!(problems.contains("optional method `extra`"), "latest rejection remains visible: {problems}");
            let result: (bool, String) = k
                .lua()
                .load(
                    r#"
          local ok = pcall(function() mare._contract_ctx:provide("example", setmetatable({}, {
            __index = function(_, name)
              assert(mare._contract_ctx:service("example")) -- re-enter the kernel while indexing
              if name == "run" then return function() return "new" end end
            end
          })) end)
          return ok, mare._contract_ctx:service("example").run()
        "#,
                )
                .eval()
                .unwrap();
            assert_eq!(result, (true, "new".into()), "__index methods satisfy the contract");
            assert!(!k.problems().iter().any(|p| p.contains("service contract `example`")), "success clears the stale diagnostic");
        })
        .await
}

#[test]
fn service_contract_declarations_are_strict() {
    let k = kernel();
    for code in [
        r#"return { name = "bad", contracts = { x = { required = "run" } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { [2] = "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { required = { "run" }, optional = { "run" } } } }"#,
        r#"return { name = "bad", contracts = { x = { requred = { "run" } } } }"#,
    ] {
        let err = k.load_def(&src("bad", code)).err();
        assert!(err.is_some(), "must reject invalid contract: {code}");
    }
}

#[test]
fn builtin_llm_contract_covers_session_resume_fallbacks() {
    let lua = mlua::Lua::new();
    let contracts = lua.load(lua::service_contracts_lua().as_ref()).eval::<mlua::Table>().unwrap();
    let llm: mlua::Table = contracts.get("llm").unwrap();
    let methods: mlua::Table = llm.get("methods").unwrap();
    for method in ["restore_snapshot", "reset_session_model", "reset_session_effort"] {
        let spec: Option<mlua::Table> = methods.get(method).unwrap();
        let spec = spec.unwrap_or_else(|| panic!("llm service contract must require {method}"));
        assert!(!spec.get::<Option<bool>>("optional").unwrap().unwrap_or(false), "{method} must be required");
    }
}

/// M7-4 (R7 item 3 / SPEC §3.6 part 5 item 7): A `with_service` follower rebinds its child scope
/// (cleaning up the old scope before binding the new provider) across provider reload, validation
/// failure (no rebind), and `apply` failure with old-definition fallback — without restarting the
/// follower plugin itself.
#[tokio::test]
async fn with_service_follower_rebinds_without_restarting_across_provider_reload() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let dir = tempfile::tempdir().unwrap();
            let prov_path = dir.path().join("prov.lua");
            let write_prov = |code: &str, secs: u64| {
                std::fs::write(&prov_path, code).unwrap();
                let t = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
                std::fs::File::options().write(true).open(&prov_path).unwrap().set_modified(t).unwrap();
            };
            write_prov(
                r#"return {
                    name = "prov",
                    provide = { "svc" },
                    apply = function(ctx)
                        ctx:provide("svc", { version = function() return "v1" end })
                    end,
                }"#,
                0,
            );
            let prov = super::PluginSource {
                name_hint: "prov".into(),
                origin: Origin::User,
                path: Some(prov_path.clone()),
                code: None,
            };
            let follower = src(
                "follower",
                r#"return {
                    name = "follower",
                    apply = function(ctx)
                        mare._follower_applies = (mare._follower_applies or 0) + 1
                        mare._watch_events = mare._watch_events or {}
                        ctx:on_dispose(function()
                            mare._follower_disposes = (mare._follower_disposes or 0) + 1
                        end)
                        ctx:with_service("svc", function(svc, scope)
                            local v = svc.version()
                            mare._bound_svc = svc
                            table.insert(mare._watch_events, "bind:" .. v)
                            scope:on_dispose(function()
                                table.insert(mare._watch_events, "scope_dispose:" .. v)
                            end)
                        end)
                    end,
                }"#,
            );
            k.set_defs(vec![k.load_def(&follower).unwrap(), k.load_def(&prov).unwrap()]);
            k.start().await.unwrap();
            settle().await;

            let lua = k.lua().clone();
            let events = || lua.load("return table.concat(mare._watch_events, ',')").eval::<String>().unwrap();
            let counts = || {
                lua.load("return mare._follower_applies, mare._follower_disposes or 0").eval::<(i64, i64)>().unwrap()
            };
            assert_eq!(counts(), (1, 0));
            assert_eq!(events(), "bind:v1");

            // 1. Provider reload succeeds -> child scope disposes before rebinding to v2; follower does not restart.
            write_prov(
                r#"return {
                    name = "prov",
                    provide = { "svc" },
                    apply = function(ctx)
                        ctx:provide("svc", { version = function() return "v2" end })
                    end,
                }"#,
                2,
            );
            let report = k.reload_report(Some("prov")).await.unwrap();
            settle().await;
            assert_eq!(report.applied, vec!["prov".to_string()]);
            assert_eq!(counts(), (1, 0), "follower must not restart on provider reload");
            assert_eq!(events(), "bind:v1,scope_dispose:v1,bind:v2");
            assert_eq!(lua.load("return mare._bound_svc.version()").eval::<String>().unwrap(), "v2");

            // 2. Provider reload fails pre-apply validation -> neither follower nor child scope is touched.
            write_prov("return { name = 'prov', apply = function( end }", 4);
            assert!(k.reload_report(Some("prov")).await.is_err());
            settle().await;
            assert_eq!(counts(), (1, 0));
            assert_eq!(events(), "bind:v1,scope_dispose:v1,bind:v2");

            // 3. Provider reload fails in `apply` and re-enables v2 -> child scope cleans up and rebinds,
            //    follower still does not restart.
            write_prov(
                r#"return {
                    name = "prov",
                    provide = { "svc" },
                    apply = function() error("v3 apply boom") end,
                }"#,
                6,
            );
            let report = k.reload_report(Some("prov")).await.unwrap();
            settle().await;
            assert_eq!(report.applied, vec!["prov".to_string()]);
            assert!(report.failures.iter().any(|f| f.contains("v3 apply boom")), "{:?}", report.failures);
            assert_eq!(counts(), (1, 0), "follower must not restart on provider apply failure");
            assert_eq!(events(), "bind:v1,scope_dispose:v1,bind:v2,scope_dispose:v2,bind:v2");

            k.shutdown().await;
        })
        .await;
}
