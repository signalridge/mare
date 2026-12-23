//! Caller-scoped panel listing: service requirement gating and authorized method subsets.

use super::*;

#[tokio::test]
async fn list_panels_gates_lua_only_and_allows_exported_service_requirements() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let dist = dir.path().join("dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

            let plugins_dir = dir.path().join(".mare").join("plugins").join("gated_prov");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            std::fs::write(
                plugins_dir.join("init.lua"),
                r#"
                    return {
                        name = "gated_prov",
                        provide = { "gated_svc" },
                        contracts = {
                            gated_svc = {
                                methods = {
                                    lua_only = {
                                        doc = "lua only",
                                        expose = "lua",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    rpc_op = {
                                        doc = "exported rpc",
                                        expose = "both",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        },
                        apply = function(ctx)
                            local lib = require("mare_lib")
                            lib.service(ctx, "gated_svc", {
                                lua_only = function() return true end,
                                rpc_op = function() return true end,
                            })
                        end,
                    }
                    "#,
            )
            .unwrap();

            let host = crate::Host::new(crate::HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({ "plugins": { "session": { "enabled": false } } }),
                load_init: false,
                project_trusted: true,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();
            let kernel = &host.kernel;

            let registry = WebRegistry::new();
            registry
                .register_assets(RegisterAssetsArgs {
                    prefix: "/plugins/gated",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 1,
                    owner_session_id: Rc::new(RefCell::new(None)),
                    plugin: Some("gated".to_string()),
                    declarative: false,
                })
                .unwrap();
            registry
                .register_panel(
                    1,
                    Some(kernel),
                    "gated",
                    panel_spec(
                        "lua_req",
                        "Lua Req",
                        "sidebar",
                        "p.html",
                        1,
                        vec![mare_shared::web_panel::PanelServiceRequirement {
                            service: "gated_svc".into(),
                            methods: vec!["lua_only".into()],
                            optional_methods: vec![],
                            capabilities: vec![],
                        }],
                    ),
                )
                .unwrap();
            registry
                .register_panel(
                    1,
                    Some(kernel),
                    "gated",
                    panel_spec(
                        "rpc_req",
                        "RPC Req",
                        "sidebar",
                        "p.html",
                        2,
                        vec![mare_shared::web_panel::PanelServiceRequirement {
                            service: "gated_svc".into(),
                            methods: vec!["rpc_op".into()],
                            optional_methods: vec![],
                            capabilities: vec![],
                        }],
                    ),
                )
                .unwrap();

            let panels = registry.list_panels(Some(kernel));
            assert!(
                panels[0].unavailable_reason.as_deref().unwrap_or_default().contains("not exported to RPC"),
                "panels={panels:?}, problems={:?}",
                kernel.problems()
            );
            assert!(!panels[0].ready);
            assert!(panels[1].ready, "panels={panels:?}");
        })
        .await;
}

#[tokio::test]
async fn list_panels_for_caller_allows_internal_capabilities_and_gates_peer_methods() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let dist = dir.path().join("dist");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

            let plugins_dir = dir.path().join(".mare").join("plugins").join("cap_prov");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            std::fs::write(
                plugins_dir.join("init.lua"),
                r#"
                    return {
                        name = "cap_prov",
                        provide = { "cap_svc" },
                        contracts = {
                            cap_svc = {
                                capabilities = {
                                    lua_cap = { doc = "internal lua capability", method = "lua_only" },
                                },
                                methods = {
                                    lua_only = {
                                        doc = "internal capability backing method",
                                        expose = "lua",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    public_cap_op = {
                                        doc = "rpc method backed by internal lua capability",
                                        expose = "both",
                                        access = "peer_default",
                                        requires_capabilities = { "lua_cap" },
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    primary_op = {
                                        doc = "primary only rpc method",
                                        expose = "both",
                                        access = "primary",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        },
                        apply = function(ctx)
                            local lib = require("mare_lib")
                            lib.service(ctx, "cap_svc", {
                                lua_only = function() return true end,
                                public_cap_op = function() return true end,
                                primary_op = function() return true end,
                            })
                        end,
                    }
                    "#,
            )
            .unwrap();

            let host = crate::Host::new(crate::HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: mare_plugin::Mode::Print,
                config: serde_json::json!({ "plugins": { "session": { "enabled": false } } }),
                load_init: false,
                project_trusted: true,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();
            let kernel = &host.kernel;

            let registry = WebRegistry::new();
            registry
                .register_assets(RegisterAssetsArgs {
                    prefix: "/plugins/cap",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 1,
                    owner_session_id: Rc::new(RefCell::new(None)),
                    plugin: Some("cap".to_string()),
                    declarative: false,
                })
                .unwrap();
            registry
                .register_panel(
                    1,
                    Some(kernel),
                    "cap",
                    panel_spec(
                        "cap_ok",
                        "Cap OK",
                        "sidebar",
                        "p.html",
                        1,
                        vec![mare_shared::web_panel::PanelServiceRequirement {
                            service: "cap_svc".into(),
                            methods: vec!["public_cap_op".into()],
                            optional_methods: vec![],
                            capabilities: vec!["lua_cap".into()],
                        }],
                    ),
                )
                .unwrap();
            registry
                .register_panel(
                    1,
                    Some(kernel),
                    "cap",
                    panel_spec(
                        "primary_req",
                        "Primary Req",
                        "sidebar",
                        "p.html",
                        2,
                        vec![mare_shared::web_panel::PanelServiceRequirement {
                            service: "cap_svc".into(),
                            methods: vec!["primary_op".into()],
                            optional_methods: vec![],
                            capabilities: vec![],
                        }],
                    ),
                )
                .unwrap();

            // Owner sees both panels ready despite `lua_cap` being backed by an `expose = "lua"` method.
            let owner_panels = registry.list_panels_for_caller(Some(kernel), None);
            assert!(owner_panels[0].ready, "{owner_panels:?}");
            assert!(owner_panels[1].ready, "{owner_panels:?}");

            // Peer caller sees `public_cap_op` ready (`peer_default`), while `primary_op` is denied.
            let peer_ctx = kernel.open_owner("peer-panel-caller", "user").unwrap();
            kernel.set_caller_access(
                peer_ctx,
                Some(mare_kernel::CallerAccess {
                    is_peer: true,
                    allows: Rc::new(|_, _, access| access == "peer_default"),
                    allows_session_path: Rc::new(|| false),
                }),
            );
            let peer_panels = registry.list_panels_for_caller(Some(kernel), Some(peer_ctx));
            assert!(peer_panels[0].ready, "{peer_panels:?}");
            assert!(!peer_panels[1].ready, "{peer_panels:?}");
            assert!(
                peer_panels[1].unavailable_reason.as_deref().unwrap_or_default().contains("peer caller"),
                "{peer_panels:?}"
            );
        })
        .await;
}

#[tokio::test]
async fn optional_methods_expose_authorized_subset_per_caller() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let dist = dir.path().join("opt-dist");
            let plugin_dir = dir.path().join(".mare/plugins/opt-plug");
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::create_dir_all(&plugin_dir).unwrap();
            std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();
            std::fs::write(
                plugin_dir.join("init.lua"),
                r#"
return {
    name = "opt-plug",
    provide = { "ops" },
    contracts = {
        ops = {
            methods = {
                snapshot = { doc = "read", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                inspect = { doc = "inspect", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                control = { doc = "write", expose = "both", access = "primary", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                internal = { doc = "lua", expose = "lua", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
            },
        },
    },
    apply = function(ctx)
        require("mare_lib").service(ctx, "ops", {
            snapshot = function() return {} end,
            inspect = function() return {} end,
            control = function() return {} end,
            internal = function() return {} end,
        })
    end,
}
"#,
            )
            .unwrap();

            let host = crate::Host::new(crate::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: serde_json::json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                load_init: false,
                project_trusted: true,
                args: serde_json::json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();
            let kernel = &host.kernel;
            assert!(kernel.problems().is_empty(), "kernel problems: {:?}", kernel.problems());
            assert!(kernel.service("ops").is_some(), "ops service not live; problems: {:?}", kernel.problems());

            let registry = WebRegistry::new();
            registry
                .register_assets(RegisterAssetsArgs {
                    prefix: "/plugins/opt",
                    dir: &dist,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 1,
                    owner_session_id: Rc::new(RefCell::new(None)),
                    plugin: Some("opt".into()),
                    declarative: false,
                })
                .unwrap();
            registry
                .register_panel(
                    1,
                    Some(kernel),
                    "opt",
                    panel_spec(
                        "ops_panel",
                        "Ops Panel",
                        "sidebar",
                        "p.html",
                        1,
                        vec![mare_shared::web_panel::PanelServiceRequirement {
                            service: "ops".into(),
                            methods: vec!["snapshot".into()],
                            optional_methods: vec![
                                "inspect".into(),
                                "control".into(),
                                "internal".into(),
                                "unimplemented".into(),
                            ],
                            capabilities: vec![],
                        }],
                    ),
                )
                .unwrap();

            // Owner retains mandatory + all remote-exported implemented optional methods.
            let owner_panels = registry.list_panels_for_caller(Some(kernel), None);
            assert!(owner_panels[0].ready, "{owner_panels:?}");
            assert_eq!(
                owner_panels[0].methods,
                vec!["ops.control", "ops.inspect", "ops.snapshot"],
                "{owner_panels:?}"
            );

            // Peer granted only mandatory `ops.snapshot` -> ready=true, methods=["ops.snapshot"].
            let p_ro = kernel.open_owner("peer-ro", "user").unwrap();
            kernel.set_caller_access(
                p_ro,
                Some(mare_kernel::CallerAccess {
                    is_peer: true,
                    allows: Rc::new(|svc, m, _| svc == "ops" && m == "snapshot"),
                    allows_session_path: Rc::new(|| false),
                }),
            );
            let ro_panels = registry.list_panels_for_caller(Some(kernel), Some(p_ro));
            assert!(ro_panels[0].ready, "{ro_panels:?}");
            assert_eq!(ro_panels[0].methods, vec!["ops.snapshot"], "{ro_panels:?}");

            // Peer granted `snapshot` + `inspect` + primary `control`: primary is omitted cleanly!
            let p_insp = kernel.open_owner("peer-insp", "user").unwrap();
            kernel.set_caller_access(
                p_insp,
                Some(mare_kernel::CallerAccess {
                    is_peer: true,
                    allows: Rc::new(|svc, m, acc| {
                        svc == "ops" && matches!(m, "snapshot" | "inspect" | "control") && acc != "primary"
                    }),
                    allows_session_path: Rc::new(|| false),
                }),
            );
            let insp_panels = registry.list_panels_for_caller(Some(kernel), Some(p_insp));
            assert!(insp_panels[0].ready, "{insp_panels:?}");
            assert_eq!(insp_panels[0].methods, vec!["ops.inspect", "ops.snapshot"], "{insp_panels:?}");

            // Peer granted optional `inspect` WITHOUT mandatory `snapshot` -> ready=false, methods=[].
            let p_no_read = kernel.open_owner("peer-no-read", "user").unwrap();
            kernel.set_caller_access(
                p_no_read,
                Some(mare_kernel::CallerAccess {
                    is_peer: true,
                    allows: Rc::new(|svc, m, _| svc == "ops" && m == "inspect"),
                    allows_session_path: Rc::new(|| false),
                }),
            );
            let blocked_panels = registry.list_panels_for_caller(Some(kernel), Some(p_no_read));
            assert!(!blocked_panels[0].ready, "{blocked_panels:?}");
            assert!(blocked_panels[0].unavailable_reason.is_some(), "{blocked_panels:?}");
            assert!(blocked_panels[0].methods.is_empty(), "{blocked_panels:?}");
        })
        .await;
}
