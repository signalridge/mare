//! Unit tests for `dispatch/policy.rs`.

use super::*;

#[tokio::test]
async fn custom_declared_policy_points_drive_fold_permissions_sandbox_grant_and_ask_join() {
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let lua = kernel.lua();
    let contracts: Table = lua
        .load(
            r#"return {
                    org = {
                        methods = {},
                        events = {
                            affirmative = { mode = "policy", affirmative = true },
                            approval = {
                                mode = "policy",
                                result = {
                                    type = "object",
                                    properties = {
                                        decision = { type = "string" },
                                        permissions = { type = "object" },
                                        permission_constraints = { type = "array" },
                                        scope = { type = "string" },
                                        source = { type = "string" },
                                    },
                                },
                            },
                            sandboxed = {
                                mode = "policy",
                                authority_service = "custom_auth",
                                result = {
                                    type = "object",
                                    properties = {
                                        decision = { type = "string" },
                                        sandbox_grant = { type = "string" },
                                    },
                                },
                            },
                            verdict = { mode = "policy", join_ask_reasons = true },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    kernel.install_service_contracts(contracts).unwrap();

    // 1. Affirmative fold: abstaining (no explicit allow) -> unavailable deny.
    let aff_meta = kernel.policy_metadata("org/affirmative");
    assert_eq!(aff_meta.fold, PolicyFold::Affirmative);
    assert!(!aff_meta.permissions);
    assert!(!aff_meta.sandbox_grant);
    let aff_empty = PolicyFoldState::new(lua.clone(), aff_meta.clone()).unwrap().finalize(false, None).unwrap();
    assert_eq!(aff_empty.get::<String>("decision").unwrap(), "deny");
    assert_eq!(aff_empty.get::<Option<bool>>("unavailable").unwrap(), Some(true));

    // 2. Approval fold: all abstain -> ask; permissions + scope allowed on approval, denied on affirmative.
    let app_meta = kernel.policy_metadata("org/approval");
    assert_eq!(app_meta.fold, PolicyFold::Approval);
    assert!(app_meta.permissions);
    let app_empty = PolicyFoldState::new(lua.clone(), app_meta.clone()).unwrap().finalize(false, None).unwrap();
    assert_eq!(app_empty.get::<String>("decision").unwrap(), "ask");

    let mut app_fold = PolicyFoldState::new(lua.clone(), app_meta).unwrap();
    let v_allow: Table = lua
        .load("return { decision = 'allow', permissions = { read = {'/a'} }, scope = 'session', source = 'custom' }")
        .eval()
        .unwrap();
    app_fold.explicitly_approved = true;
    assert!(!app_fold.apply_vote("p", parse_vote(&Value::Table(v_allow)).unwrap()).unwrap());
    let app_perm = app_fold.finalize(false, None).unwrap();
    assert_eq!(app_perm.get::<String>("decision").unwrap(), "allow");
    assert_eq!(app_perm.get::<Option<String>>("source").unwrap().as_deref(), Some("custom"));
    assert_eq!(app_perm.get::<Option<String>>("scope").unwrap().as_deref(), Some("session"));
    assert_eq!(
        app_perm.get::<Value>("authority_approved").unwrap(),
        Value::Nil,
        "policy points without authority_service omit authority_approved"
    );

    let mut aff_bad_perm = PolicyFoldState::new(lua.clone(), aff_meta.clone()).unwrap();
    let v_perm: Table = lua.load("return { decision = 'allow', permissions = { read = {'/a'} } }").eval().unwrap();
    assert!(aff_bad_perm.apply_vote("p", parse_vote(&Value::Table(v_perm)).unwrap()).unwrap());
    assert_eq!(aff_bad_perm.finalize(false, None).unwrap().get::<String>("decision").unwrap(), "deny");

    // 3. sandbox_grant allowed where result declares it (`org/sandboxed`), denied where omitted (`org/affirmative`);
    // folded verdicts never emit the removed `sandbox` compatibility alias; contract-declared
    // `authority_service` drives `authority_approved`.
    let sb_meta = kernel.policy_metadata("org/sandboxed");
    assert!(sb_meta.sandbox_grant);
    assert_eq!(sb_meta.authority_service.as_deref(), Some("custom_auth"));
    let mut sb_fold = PolicyFoldState::new(lua.clone(), sb_meta.clone()).unwrap();
    let v_sb: Table = lua.load("return { decision = 'allow', sandbox_grant = 'workspace-write' }").eval().unwrap();
    sb_fold.approved_by.push("auth_plug".into());
    assert!(!sb_fold.apply_vote("auth_plug", parse_vote(&Value::Table(v_sb)).unwrap()).unwrap());
    let sb_res = sb_fold.finalize(false, Some("auth_plug")).unwrap();
    assert_eq!(sb_res.get::<String>("decision").unwrap(), "allow");
    assert_eq!(sb_res.get::<Option<String>>("sandbox_grant").unwrap().as_deref(), Some("workspace-write"));
    assert_eq!(sb_res.get::<Value>("sandbox").unwrap(), Value::Nil, "verdict must not expose sandbox alias");
    assert_eq!(sb_res.get::<Option<bool>>("authority_approved").unwrap(), Some(true));

    let mut sb_restrict_fold = PolicyFoldState::new(lua.clone(), sb_meta).unwrap();
    let v_restr: Table = lua.load("return { decision = 'allow', sandbox = 'read-only' }").eval().unwrap();
    sb_restrict_fold.approved_by.push("other_plug".into());
    assert!(!sb_restrict_fold.apply_vote("other_plug", parse_vote(&Value::Table(v_restr)).unwrap()).unwrap());
    let sb_restr_res = sb_restrict_fold.finalize(false, Some("auth_plug")).unwrap();
    assert_eq!(sb_restr_res.get::<Value>("sandbox").unwrap(), Value::Nil);
    assert_eq!(sb_restr_res.get::<Option<bool>>("authority_approved").unwrap(), Some(false));

    let mut aff_bad_sb = PolicyFoldState::new(lua.clone(), aff_meta).unwrap();
    let v_sb2: Table = lua.load("return { decision = 'allow', sandbox_grant = 'workspace-write' }").eval().unwrap();
    assert!(aff_bad_sb.apply_vote("p", parse_vote(&Value::Table(v_sb2)).unwrap()).unwrap());
    assert_eq!(aff_bad_sb.finalize(false, None).unwrap().get::<String>("decision").unwrap(), "deny");

    // 4. join_ask_reasons joins multiple ask reasons with " · ".
    let verdict_meta = kernel.policy_metadata("org/verdict");
    assert!(verdict_meta.join_ask_reasons);
    let mut v_fold = PolicyFoldState::new(lua.clone(), verdict_meta).unwrap();
    let ask1: Table = lua.load("return { decision = 'ask', reason = 'first' }").eval().unwrap();
    let ask2: Table = lua.load("return { decision = 'ask', reason = 'second' }").eval().unwrap();
    assert!(!v_fold.apply_vote("p1", parse_vote(&Value::Table(ask1)).unwrap()).unwrap());
    assert!(!v_fold.apply_vote("p2", parse_vote(&Value::Table(ask2)).unwrap()).unwrap());
    let v_res = v_fold.finalize(false, None).unwrap();
    assert_eq!(v_res.get::<String>("decision").unwrap(), "ask");
    assert_eq!(v_res.get::<Option<String>>("reason").unwrap().as_deref(), Some("first · second"));
}

#[tokio::test]
async fn eval_voter_and_rewrite_chain_pass_single_payload_and_event_envelope() {
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    kernel.set_session_identity(Some("sess-pol".into()));
    let (_, epoch) = kernel.0.event_log.session_identity();
    let lua = kernel.lua();
    let contracts: Table = lua
        .load(
            r#"return {
                    org = {
                        methods = {},
                        events = {
                            gate = { mode = "policy", doc = "gate" },
                            rw = { mode = "rewrite", doc = "rw" },
                        },
                    },
                }"#,
        )
        .eval()
        .unwrap();
    kernel.install_service_contracts(contracts).unwrap();

    let captured: Table = lua.load("CAP = {}; return CAP").eval().unwrap();
    let voter_fn: Function =
        lua.load("return function(data, ev) CAP.voter = { data = data, ev = ev }; return 'allow' end").eval().unwrap();
    let voter = Voter { f: voter_fn, owner: "plug".into(), timeout: None };
    let arg: Table = lua.load("return { item = 'y', turn_id = 't-3' }").eval().unwrap();
    let ev = crate::dispatch::tap::EventEnvelope {
        event: "org/gate".into(),
        session_id: Some("sess-pol".into()),
        session_epoch: epoch.clone(),
        seq: None,
        turn_id: Some("t-3".into()),
    };
    let mut fold = PolicyFoldState::new(lua.clone(), kernel.policy_metadata("org/gate")).unwrap();
    let vote = kernel.eval_voter("org/gate", &voter, &[Value::Table(arg)], &ev, &mut fold).await;
    assert_eq!(vote.decision, "allow");
    let v_ev: Table = captured.get::<Table>("voter").unwrap().get("ev").unwrap();
    assert_eq!(v_ev.get::<String>("type").unwrap(), "org/gate");
    assert_eq!(v_ev.get::<Option<String>>("session_id").unwrap().as_deref(), Some("sess-pol"));
    assert_eq!(v_ev.get::<String>("session_epoch").unwrap(), epoch);
    assert_eq!(v_ev.get::<Option<String>>("turn_id").unwrap().as_deref(), Some("t-3"));
    assert_eq!(v_ev.get::<Option<u64>>("seq").unwrap(), None);

    let rw_fn: Function = lua
        .load("return function(data, ev) CAP.rw = { data = data, ev = ev }; return { extra = true } end")
        .eval()
        .unwrap();
    let rewriter = Voter { f: rw_fn, owner: "plug".into(), timeout: None };
    let call: Table = lua.load("return { name = 't', arguments = {} }").eval().unwrap();
    let rw_ev = crate::dispatch::tap::EventEnvelope {
        event: "org/rw".into(),
        session_id: Some("sess-pol".into()),
        session_epoch: epoch.clone(),
        seq: None,
        turn_id: None,
    };
    let rw_res = kernel.rewrite_chain("org/rw", vec![rewriter], call, &rw_ev).await.unwrap().unwrap();
    assert!(rw_res.as_table().unwrap().get::<bool>("extra").unwrap());
    let r_ev: Table = captured.get::<Table>("rw").unwrap().get("ev").unwrap();
    assert_eq!(r_ev.get::<String>("type").unwrap(), "org/rw");
    assert_eq!(r_ev.get::<Option<String>>("session_id").unwrap().as_deref(), Some("sess-pol"));

    let bad_rw_fn: Function = lua.load("return function() return 123 end").eval().unwrap();
    let bad_rewriter = Voter { f: bad_rw_fn, owner: "plug".into(), timeout: None };
    let call2: Table = lua.load("return { name = 't', arguments = {} }").eval().unwrap();
    let err = kernel.rewrite_chain("org/rw", vec![bad_rewriter], call2, &rw_ev).await.unwrap().unwrap_err();
    assert!(err.contains("returned a integer"), "{err}");
}

#[tokio::test]
async fn policy_with_skips_redundant_clones_and_isolates_voters() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = kernel.lua();
            let mare_tbl = lua.create_table().unwrap();
            let task_tbl = lua.create_table().unwrap();
            task_tbl
                .set(
                    "token",
                    mare_shared::lua::reg::test_sync_fn(lua, |_, ()| {
                        Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
                    })
                    .unwrap(),
                )
                .unwrap();
            task_tbl.set("clock", mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare_tbl.set("task", task_tbl).unwrap();
            mare_tbl.set("log", mare_shared::lua::reg::test_sync_fn(lua, |_, _: MultiValue| Ok(())).unwrap()).unwrap();
            lua.globals().set("mare", mare_tbl).unwrap();
            let contracts: Table = lua
                .load(
                    r#"return {
                            org = {
                                methods = {},
                                events = {
                                    gate = { mode = "policy", doc = "gate" },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            kernel.install_service_contracts(contracts).unwrap();
            kernel.start().await.unwrap();

            // 0 voters -> 0 deep_clone_value calls
            let arg: Table = lua.load("return { payload = { n = 1 } }").eval().unwrap();
            let c0 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
            let res0 = kernel
                .policy_with(
                    "org/gate",
                    MultiValue::from_vec(vec![Value::Table(arg.clone())]),
                    PolicyOptions::default(),
                )
                .await
                .unwrap();
            let clones_0 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed) - c0;
            assert_eq!(res0.get::<String>("decision").unwrap(), "allow");
            assert_eq!(clones_0, 0, "0 voters must clone 0 times, got {clones_0}");

            // Register 1 voter that mutates its input copy -> must clone once and isolate caller
            let ctx = kernel.host_ctx().unwrap();
            let host_owner = kernel.host_owner().unwrap();
            let v1_fn: Function = lua.load("return function(d) d.payload.n = 999; return 'allow' end").eval().unwrap();
            let rel1 = kernel.host_voter(&ctx, host_owner, "org/gate", v1_fn, Default::default()).unwrap();

            let c1 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
            let _ = kernel
                .policy_with(
                    "org/gate",
                    MultiValue::from_vec(vec![Value::Table(arg.clone())]),
                    PolicyOptions::default(),
                )
                .await
                .unwrap();
            let clones_1 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed) - c1;
            assert_eq!(
                arg.get::<Table>("payload").unwrap().get::<i64>("n").unwrap(),
                1,
                "caller table must stay untouched"
            );
            assert_eq!(clones_1, 1, "1 voter must clone once (not 2x), got {clones_1}");

            // Register 2 more voters (3 total) -> must clone at most N (3) times, not N+1 (4)
            let seen_from_v2: Table = lua.create_table().unwrap();
            lua.globals().set("SEEN_V2", seen_from_v2.clone()).unwrap();
            let v2_fn: Function = lua
                .load("return function(d) SEEN_V2.val = d.payload.n; d.payload.n = 777; return 'allow' end")
                .eval()
                .unwrap();
            let v3_fn: Function =
                lua.load("return function(d) SEEN_V2.val3 = d.payload.n; return 'allow' end").eval().unwrap();
            let _rel2 = kernel.host_voter(&ctx, host_owner, "org/gate", v2_fn, Default::default()).unwrap();
            let _rel3 = kernel.host_voter(&ctx, host_owner, "org/gate", v3_fn, Default::default()).unwrap();

            let c3 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
            let _ = kernel
                .policy_with(
                    "org/gate",
                    MultiValue::from_vec(vec![Value::Table(arg.clone())]),
                    PolicyOptions::default(),
                )
                .await
                .unwrap();
            let clones_3 = POLICY_CLONE_CALLS.load(std::sync::atomic::Ordering::Relaxed) - c3;
            assert_eq!(seen_from_v2.get::<i64>("val").unwrap(), 1, "voter 2 must not see voter 1 mutation");
            assert_eq!(seen_from_v2.get::<i64>("val3").unwrap(), 1, "voter 3 must not see voter 1/2 mutation");
            assert_eq!(clones_3, 3, "3 voters must clone 3 times (not 4x), got {clones_3}");
            rel1.call::<()>(()).unwrap();
        })
        .await;
}

fn test_kernel_with_mare() -> Kernel {
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let lua = kernel.lua();
    let mare_tbl = lua.create_table().unwrap();
    let task_tbl = lua.create_table().unwrap();
    task_tbl
        .set(
            "token",
            mare_shared::lua::reg::test_sync_fn(lua, |_, ()| {
                Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
            })
            .unwrap(),
        )
        .unwrap();
    task_tbl.set("clock", mare_shared::lua::reg::test_sync_fn(lua, |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
    mare_tbl.set("task", task_tbl).unwrap();
    mare_tbl.set("log", mare_shared::lua::reg::test_sync_fn(lua, |_, _: MultiValue| Ok(())).unwrap()).unwrap();
    mare_tbl
        .set(
            "error",
            mare_shared::lua::reg::test_sync_fn(lua, |lua, (code, msg): (String, String)| {
                mare_shared::lua_error::error_value(lua, &code, &msg, Value::Nil)
            })
            .unwrap(),
        )
        .unwrap();
    lua.globals().set("mare", mare_tbl).unwrap();
    kernel
}

#[tokio::test]
async fn voter_and_rewriter_run_in_registrant_owner_scope_preserving_host_order() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = test_kernel_with_mare();
            let lua = kernel.lua();

            lua.globals()
                .set(
                    "probe_owner",
                    mare_shared::lua::reg::test_sync_fn(lua, |lua, (): ()| {
                        Ok(crate::current_owner_info(lua).map(|(name, origin)| format!("{name}:{origin}")))
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals()
                .set(
                    "attach_disposer",
                    mare_shared::lua::reg::test_sync_fn(lua, |lua, cb: Function| {
                        Ok(crate::attach_owner_disposer(lua, cb)?.is_some())
                    })
                    .unwrap(),
                )
                .unwrap();

            let contracts: Table = lua
                .load(
                    r#"return {
                            org = {
                                methods = {},
                                events = {
                                    gate = { mode = "policy", doc = "gate" },
                                    rw = { mode = "rewrite", doc = "rw" },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            kernel.install_service_contracts(contracts).unwrap();

            lua.globals().set("REG_LOG", lua.create_table().unwrap()).unwrap();
            lua.globals().set("ORDER_LOG", lua.create_table().unwrap()).unwrap();
            let plugin_src: &'static [u8] = br#"
                    return {
                        name = "reg_plugin",
                        inject = { "policy" },
                        apply = function(ctx)
                            VOTER_DISPOSED = 0
                            REWRITER_DISPOSED = 0
                            ctx.policy:voter("org/gate", function()
                                ORDER_LOG[#ORDER_LOG + 1] = "plugin"
                                REG_LOG.voter_owner = probe_owner() or "none"
                                REG_LOG.voter_disposer_ok = attach_disposer(function()
                                    REG_LOG.voter_disposed = (REG_LOG.voter_disposed or 0) + 1
                                end)
                                return "allow"
                            end, { prepend = true })
                            ctx.policy:rewriter("org/rw", function(call)
                                REG_LOG.rewriter_owner = probe_owner() or "none"
                                REG_LOG.rewriter_disposer_ok = attach_disposer(function()
                                    REG_LOG.rewriter_disposed = (REG_LOG.rewriter_disposed or 0) + 1
                                end)
                                return { n = (call.arguments.n or 0) + 1 }
                            end)
                        end,
                    }
                "#;
            let def = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "reg_plugin".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(plugin_src),
                })
                .unwrap();
            kernel.set_defs(vec![def]);
            kernel.start().await.unwrap();

            // Also register a host voter with custom host owner and verify host runs before plugin (`prepend = true`).
            let host_ctx = kernel.host_ctx().unwrap();
            let custom_host_owner = kernel.open_owner("host_custom", "builtin").unwrap();
            let host_fn: Function = lua
                .load(
                    r#"return function()
                            ORDER_LOG[#ORDER_LOG + 1] = "host"
                            REG_LOG.host_owner = probe_owner() or "none"
                            return "allow"
                        end"#,
                )
                .eval()
                .unwrap();
            let _rel =
                kernel.host_voter(&host_ctx, custom_host_owner, "org/gate", host_fn, Default::default()).unwrap();

            // Register an RPC-scoped voter via rpc:connect(rpc_owner) + rpc:context(rpc_owner):get("policy").
            let rpc_owner = kernel.open_owner("rpc_peer", "user").unwrap();
            use mlua::ObjectLike;
            let has_rpc: bool =
                if let Ok(rpc_svc @ mlua::Value::Table(_)) = host_ctx.call_method::<mlua::Value>("get", "rpc") {
                    let reg_rpc: Function = lua
                        .load(
                            r#"return function(rpc, rpc_owner)
                                local cordis = require("cordis")
                                cordis.await(rpc:connect(rpc_owner))
                                local c = rpc:context(rpc_owner)
                                c:get("policy"):voter("org/gate", function()
                                    ORDER_LOG[#ORDER_LOG + 1] = "rpc"
                                    REG_LOG.rpc_owner = probe_owner() or "none"
                                    return "allow"
                                end)
                                return true
                            end"#,
                        )
                        .eval()
                        .unwrap();
                    reg_rpc.call_async::<bool>((rpc_svc, rpc_owner)).await.unwrap()
                } else {
                    false
                };

            let arg: Table = lua.load("return { n = 1 }").eval().unwrap();
            let vote_res = kernel
                .policy_with("org/gate", MultiValue::from_vec(vec![Value::Table(arg)]), PolicyOptions::default())
                .await
                .unwrap();
            assert_eq!(
                vote_res.get::<String>("decision").unwrap(),
                "allow",
                "unexpected verdict reason={:?}",
                vote_res.get::<Option<String>>("reason")
            );

            let rw_call: Table = lua.load("return { name = 't', arguments = { n = 4 } }").eval().unwrap();
            let rw_res = match kernel.rewrite("org/rw", rw_call).await.unwrap().unwrap() {
                Value::Table(t) => t,
                other => panic!("expected rewritten table, got {other:?}"),
            };
            assert_eq!(rw_res.get::<i64>("n").unwrap(), 5);

            let reg_log: Table = lua.globals().get("REG_LOG").unwrap();
            let order_log: Table = lua.globals().get("ORDER_LOG").unwrap();
            assert_eq!(order_log.get::<String>(1).unwrap(), "host");
            assert_eq!(order_log.get::<String>(2).unwrap(), "plugin");
            assert_eq!(reg_log.get::<String>("host_owner").unwrap(), "host_custom:builtin");
            assert_eq!(reg_log.get::<String>("voter_owner").unwrap(), "reg_plugin:user");
            assert_eq!(reg_log.get::<String>("rewriter_owner").unwrap(), "reg_plugin:user");
            assert!(reg_log.get::<bool>("voter_disposer_ok").unwrap());
            assert!(reg_log.get::<bool>("rewriter_disposer_ok").unwrap());
            assert!(has_rpc, "boot kernel must provide rpc service");
            assert_eq!(reg_log.get::<String>("rpc_owner").unwrap(), "rpc_peer:user");

            // Disposing the registrant plugin must close its owner and run owner disposers
            // registered inside voter/rewriter (proving they attached to reg_plugin, not policy/root).
            kernel.set_defs(vec![]);
            kernel.reload(None).await.unwrap();
            assert_eq!(reg_log.get::<i64>("voter_disposed").unwrap(), 1);
            assert_eq!(reg_log.get::<i64>("rewriter_disposed").unwrap(), 1);
            kernel.owner_close(custom_host_owner);
            kernel.owner_close(rpc_owner);
        })
        .await;
}

#[tokio::test]
async fn rewrite_chain_failure_strips_lua_traceback_and_internal_paths() {
    let kernel = test_kernel_with_mare();
    let lua = kernel.lua();
    tokio::task::LocalSet::new()
        .run_until(async {
            let contracts: Table = lua
                .load(
                    r#"return {
                            org = {
                                methods = {},
                                events = {
                                    rw = { mode = "rewrite", doc = "rw" },
                                },
                            },
                        }"#,
                )
                .eval()
                .unwrap();
            kernel.install_service_contracts(contracts).unwrap();

            let plugin_src: &'static [u8] = br#"return {
                    name = "bad_rewriter",
                    inject = { "policy" },
                    apply = function(ctx)
                        ctx.policy:rewriter("org/rw", function()
                            error("boom\nstack traceback:\n\tpreset/plugins/lua/secret.lua:42: in fn")
                        end)
                    end,
                }"#;
            let def = kernel
                .load_def(&crate::PluginSource {
                    name_hint: "bad_rewriter".into(),
                    origin: crate::Origin::User,
                    path: None,
                    code: Some(plugin_src),
                })
                .unwrap();
            kernel.set_defs(vec![def]);
            kernel.start().await.unwrap();

            let rw_call: Table = lua.load("return { name = 'read', arguments = { path = 'x' } }").eval().unwrap();
            let err = kernel.rewrite("org/rw", rw_call).await.unwrap().expect_err("failing rewriter must fail");
            assert!(err.contains("rewrite by bad_rewriter failed:"), "unexpected error: {err}");
            assert!(err.contains("boom"), "expected failure reason in error: {err}");
            assert!(!err.contains("stack traceback"), "rewriter error leaked traceback: {err}");
            assert!(!err.contains("secret.lua"), "rewriter error leaked traceback frame path: {err}");
        })
        .await;
}
