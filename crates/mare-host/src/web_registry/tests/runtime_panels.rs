//! Runtime panel registration, bounds, rebinding across reloads and source isolation.

use super::*;

#[test]
fn runtime_register_panel_unifies_with_declarative_sorts_gates_and_detects_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let alpha_dist = dir.path().join("alpha-dist");
    let beta_dist = dir.path().join("beta-dist");
    std::fs::create_dir_all(&alpha_dist).unwrap();
    std::fs::create_dir_all(&beta_dist).unwrap();
    let decl_bytes = b"<html>decl</html>";
    let rt_bytes = b"<html>rt</html>";
    std::fs::write(alpha_dist.join("decl.html"), decl_bytes).unwrap();
    std::fs::write(beta_dist.join("rt.html"), rt_bytes).unwrap();

    let alpha_index = index_dist_dir_unmanifested(&alpha_dist).unwrap();
    let dist_digest = alpha_index.dist_digest.clone();
    let dist_hex = alpha_index.dist_hex.clone();
    let verified_index = Some(Arc::new(alpha_index));

    let registry = WebRegistry::new();
    let mut rx = registry.subscribe_changes();
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let sid = Rc::new(RefCell::new(Some("sess-1".to_string())));

    let decl_spec = panel_spec("z_decl", "Declarative", "main", "decl.html", 20, vec![]);
    registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/alpha".to_string(),
            canonical_dir: dunce::canonicalize(&alpha_dist).unwrap(),
            logical_dir: "alpha-dist".to_string(),
            index: Some("decl.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("alpha".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(dir.path()).unwrap()),
            from_lua: false,
            lua_source_hash: None,
            def_revision: 1,
            verified_index,
            security_panel_entries: BTreeSet::from(["decl.html".to_string()]),
            declared_panels: vec![decl_spec.clone()],
            panels: vec![decl_spec],
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: Some("deadbeef".to_string()),
            locked_commit: Some("deadbeef".to_string()),
            branch: Some("main".to_string()),
            local: Some(false),
            dirty: Some(false),
            source_commit: Some("cafebabe".to_string()),
            release_tag: Some("v1.0.0".to_string()),
            provenance_status: ProvenanceStatus::ReleaseVerified,
            integrity_error: None,
        })
        .unwrap();

    registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/beta",
            dir: &beta_dist,
            root_guard: None,
            index: Some("rt.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("beta".to_string()),
            declarative: false,
        })
        .unwrap();

    let rt_spec = panel_spec(
        "a_rt",
        "Runtime",
        "sidebar",
        "rt.html",
        5,
        vec![mare_shared::web_panel::PanelServiceRequirement {
            service: "svc_a".to_string(),
            methods: vec!["ping".to_string()],
            optional_methods: vec![],
            capabilities: vec!["cap_x".to_string()],
        }],
    );
    let reg_id = registry.register_panel(1, Some(&kernel), "beta", rt_spec).unwrap();
    assert!(rx.has_changed().unwrap());
    let revs = *rx.borrow_and_update();
    assert!(revs.0 > 0 && revs.1 > 0);

    // Unified listing sorts by (order, plugin, panel_id) and evaluates readiness.
    let panels_admin = registry.list_panels(Some(&kernel));
    assert_eq!(panels_admin.len(), 2);
    assert_eq!(panels_admin[0].plugin, "beta");
    assert_eq!(panels_admin[0].panel_id, "a_rt");
    assert_eq!(panels_admin[0].entry_url, "/plugins/beta/rt.html");
    assert!(!panels_admin[0].ready);
    assert!(
        panels_admin[0].unavailable_reason.as_deref().unwrap_or_default().contains("svc_a"),
        "{:?}",
        panels_admin[0]
    );

    assert_eq!(panels_admin[1].plugin, "alpha");
    assert_eq!(panels_admin[1].panel_id, "z_decl");
    assert_eq!(panels_admin[1].entry_url, format!("/_mare/assets/v1/{dist_hex}/decl.html"));
    assert_eq!(panels_admin[1].dist_digest.as_deref(), Some(dist_digest.as_str()));
    assert_eq!(panels_admin[1].provenance.as_ref().unwrap().status, ProvenanceStatus::ReleaseVerified);
    assert_eq!(panels_admin[1].provenance.as_ref().unwrap().release_tag.as_deref(), Some("v1.0.0"));
    assert!(panels_admin[1].ready);

    // Runtime panel entry gets security `is_panel_entry = true` during HTTP resolve.
    match registry.resolve_asset("GET", "/plugins/beta/rt.html") {
        AssetResolve::File { is_panel_entry, cache_control, .. } => {
            assert!(is_panel_entry, "runtime panel entry must be flagged as panel entrypoint");
            assert_eq!(cache_control, "no-store");
        }
        other => panic!("unexpected resolve result: {other:?}"),
    }

    // Conflict with declarative panel key returns webserver.panel_conflict + records kernel problem.
    let conflict_err = registry
        .register_panel(1, Some(&kernel), "alpha", panel_spec("z_decl", "Dup", "main", "decl.html", 1, vec![]))
        .unwrap_err();
    match conflict_err {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
        other => panic!("expected panel_conflict, got {other:?}"),
    }
    assert!(kernel.problems().iter().any(|p| p.starts_with("webserver.panel_conflict:")));

    // Disposer unregister removes runtime panel and leaves declarative panel intact.
    assert!(registry.unregister_panel(&reg_id));
    let after_unreg = registry.list_panels(Some(&kernel));
    assert_eq!(after_unreg.len(), 1);
    assert_eq!(after_unreg[0].panel_id, "z_decl");
}

#[test]
fn runtime_register_panel_enforces_bounds_and_multi_host_co_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(None));
    let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

    let shared_canon = dunce::canonicalize(&dist).unwrap();
    let make_shared_decl = |hid: u64| PreparedMountRegistration {
        prefix: "/plugins/shared".to_string(),
        canonical_dir: shared_canon.clone(),
        logical_dir: "dist".to_string(),
        index: Some("index.html"),
        fallback: None,
        host_id: hid,
        owner_session_id: sid.clone(),
        plugin: Some("shared".to_string()),
        declarative: true,
        source_root: Some(shared_canon.clone()),
        from_lua: true,
        lua_source_hash: None,
        def_revision: 1,
        verified_index: None,
        security_panel_entries: BTreeSet::new(),
        declared_panels: Vec::new(),
        panels: Vec::new(),
        content_hash: None,
        content_hash_status: ContentHashStatus::Absent,
        commit: None,
        locked_commit: None,
        branch: None,
        local: Some(true),
        dirty: None,
        source_commit: None,
        release_tag: None,
        provenance_status: ProvenanceStatus::LocalDev,
        integrity_error: None,
    };
    registry.insert_registered_asset(make_shared_decl(1)).unwrap();
    registry.insert_registered_asset(make_shared_decl(2)).unwrap();

    // Co-ownership across host 1 and host 2 with identical spec deduplicates in list_panels.
    let spec = panel_spec("co", "Co-Owned", "sidebar", "p.html", 1, vec![]);
    registry.register_panel(1, Some(&k1), "shared", spec.clone()).unwrap();
    registry.register_panel(2, Some(&k2), "shared", spec.clone()).unwrap();
    assert_eq!(registry.list_panels(Some(&k1)).len(), 1);

    // Host 3 registering same key with different title conflicts and poisons both hosts.
    let mut diff_spec = spec.clone();
    diff_spec.title = "Different".to_string();
    let conflict = registry.register_panel(3, Some(&k2), "shared", diff_spec).unwrap_err();
    match conflict {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
        other => panic!("expected panel_conflict, got {other:?}"),
    }

    // Removing host 1 keeps co-owned panel live for host 2; removing host 2 drops it.
    registry.remove_host(1);
    assert_eq!(registry.list_panels(Some(&k2)).len(), 1);
    registry.remove_host(2);
    assert_eq!(registry.list_panels(Some(&k2)).len(), 0);

    // Enforce MAX_PANELS_PER_PLUGIN = 64.
    let lim_dir = dir.path().join("lim");
    std::fs::create_dir_all(&lim_dir).unwrap();
    std::fs::write(lim_dir.join("p.html"), "<html>lim</html>").unwrap();
    registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/lim",
            dir: &lim_dir,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 10,
            owner_session_id: sid.clone(),
            plugin: Some("lim".to_string()),
            declarative: false,
        })
        .unwrap();
    for i in 0..MAX_PANELS_PER_PLUGIN {
        registry
            .register_panel(10, Some(&k1), "lim", panel_spec(&format!("p{i}"), "P", "sidebar", "p.html", 0, vec![]))
            .unwrap();
    }
    let over_plugin = registry
        .register_panel(10, Some(&k1), "lim", panel_spec("p_overflow", "P", "sidebar", "p.html", 0, vec![]))
        .unwrap_err();
    match over_plugin {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_limit_reached"),
        other => panic!("expected panel_limit_reached, got {other:?}"),
    }

    // Enforce MAX_RUNTIME_PANELS = 256 globally across plugins.
    for b in 0..4 {
        let pname = format!("bulk-{b}");
        let bdir = dir.path().join(&pname);
        std::fs::create_dir_all(&bdir).unwrap();
        std::fs::write(bdir.join("p.html"), "<html>b</html>").unwrap();
        registry
            .register_assets(RegisterAssetsArgs {
                prefix: &format!("/plugins/{pname}"),
                dir: &bdir,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 10,
                owner_session_id: sid.clone(),
                plugin: Some(pname.clone()),
                declarative: false,
            })
            .unwrap();
        let take = if b < 3 { 64 } else { 0 };
        for i in 0..take {
            registry
                .register_panel(
                    10,
                    Some(&k1),
                    pname.clone(),
                    panel_spec(&format!("bp{i}"), "B", "sidebar", "p.html", 0, vec![]),
                )
                .unwrap();
        }
    }
    // Now at 64 + 3*64 = 256 runtime panels globally -> next registration fails.
    let over_global = registry
        .register_panel(10, Some(&k1), "bulk-3", panel_spec("overflow", "Overflow", "sidebar", "p.html", 0, vec![]))
        .unwrap_err();
    match over_global {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_limit_reached"),
        other => panic!("expected global panel_limit_reached, got {other:?}"),
    }
}

#[test]
fn runtime_panel_rebinds_across_sync_reload_handles_multi_mount_and_suppresses_unbacked_or_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let m1 = dir.path().join("m1");
    let m2 = dir.path().join("m2");
    std::fs::create_dir_all(&m1).unwrap();
    std::fs::create_dir_all(&m2).unwrap();
    std::fs::write(m1.join("first.html"), "<html>first</html>").unwrap();
    std::fs::write(m2.join("second.html"), "<html>second</html>").unwrap();

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(Some("sess-rebind".to_string())));
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

    // Mount two non-declarative assets under the same plugin (`multi`); `second.html` exists ONLY in `m2`.
    let id1 = registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/multi-1",
            dir: &m1,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("multi".to_string()),
            declarative: false,
        })
        .unwrap();
    let id2 = registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/multi-2",
            dir: &m2,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("multi".to_string()),
            declarative: false,
        })
        .unwrap();

    let spec = panel_spec("second", "Second Mount Panel", "sidebar", "second.html", 1, vec![]);
    let _reg = registry.register_panel(1, Some(&kernel), "multi", spec).unwrap();
    let listed = registry.list_panels(Some(&kernel));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].entry_url, "/plugins/multi-2/second.html");

    // Unregistering `m2` leaves the runtime panel unbacked (`m1` does not contain `second.html`):
    // it must NOT stay active/ready with `entry_url = "/second.html"`.
    assert!(registry.unregister_asset(&id2));
    assert!(registry.list_panels(Some(&kernel)).is_empty());
    assert!(registry.unregister_asset(&id1));

    // Simulate declarative mount replacement (`/reload config` / `sync_declarative_assets`):
    // Create a real plugin directory with declarative `web = { dir = "dist" }`, sync, register a
    // runtime panel, re-sync with updated files (rotating `asset_id`), then tamper integrity.
    let plug_root = dir.path().join("plug");
    let dist = plug_root.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("index.html"), "<html>idx</html>").unwrap();
    std::fs::write(dist.join("dyn.html"), "<html>dyn-v1</html>").unwrap();
    std::fs::write(
        plug_root.join("init.lua"),
        "return { name = 'plug', web = { dir = 'dist', prefix = '/plugins/plug' }, apply = function() end }\n",
    )
    .unwrap();

    // Register declarative asset directly on host 1, sync host 1, and register runtime panel.
    let make_decl = |integrity_err: Option<String>| PreparedMountRegistration {
        prefix: "/plugins/plug".to_string(),
        canonical_dir: dunce::canonicalize(&dist).unwrap(),
        logical_dir: "dist".to_string(),
        index: Some("index.html"),
        fallback: None,
        host_id: 1,
        owner_session_id: sid.clone(),
        plugin: Some("plug".to_string()),
        declarative: true,
        source_root: Some(dunce::canonicalize(&plug_root).unwrap()),
        from_lua: true,
        lua_source_hash: None,
        def_revision: 1,
        verified_index: Some(Arc::new(index_dist_dir_unmanifested(&dist).unwrap())),
        security_panel_entries: BTreeSet::new(),
        declared_panels: Vec::new(),
        panels: Vec::new(),
        content_hash: None,
        content_hash_status: ContentHashStatus::Absent,
        commit: None,
        locked_commit: None,
        branch: None,
        local: Some(true),
        dirty: None,
        source_commit: None,
        release_tag: None,
        provenance_status: ProvenanceStatus::LocalDev,
        integrity_error: integrity_err,
    };
    let decl_id_1 = registry.insert_registered_asset(make_decl(None)).unwrap();
    registry.synced_hosts.borrow_mut().insert(1);
    let _rt_plug = registry
        .register_panel(1, Some(&kernel), "plug", panel_spec("dyn", "Dyn", "sidebar", "dyn.html", 2, vec![]))
        .unwrap();
    assert_eq!(registry.list_panels(Some(&kernel)).len(), 1);

    // Simulate reload replacing the declarative mount with a brand-new `asset_id` (`decl_id_2`).
    registry.assets.borrow_mut().retain(|a| a.asset_id != decl_id_1);
    std::fs::write(dist.join("dyn.html"), "<html>dyn-v2</html>").unwrap();
    let decl_id_2 = registry.insert_registered_asset(make_decl(None)).unwrap();
    assert_ne!(decl_id_1, decl_id_2);
    registry.reconcile_global_panels();

    // Runtime panel must rebind to `decl_id_2` cleanly and retain `is_panel_entry = true`.
    let after_reload = registry.list_panels(Some(&kernel));
    assert_eq!(after_reload.len(), 1);
    assert!(after_reload[0].entry_url.starts_with("/_mare/assets/v1/"));
    match registry.resolve_asset("GET", "/plugins/plug/dyn.html") {
        AssetResolve::File { is_panel_entry, bytes, .. } => {
            assert!(is_panel_entry);
            assert_eq!(&bytes[..], b"<html>dyn-v2</html>");
        }
        other => panic!("unexpected resolve result: {other:?}"),
    }

    // If the plugin's mount subsequently fails integrity, the runtime panel is suppressed (`active = false`).
    registry.assets.borrow_mut().retain(|a| a.asset_id != decl_id_2);
    let _decl_id_bad = registry.insert_registered_asset(make_decl(Some("tampered".to_string()))).unwrap();
    registry.reconcile_global_panels();
    assert!(registry.list_panels(Some(&kernel)).is_empty());

    // Also test deferred `register_panel` before `sync_declarative_assets` when `sync_declarative_assets`
    // finds NO active declarative mount for the plugin -> `rp.active` becomes false once synced.
    let k_unsynced = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let def_dir = dir.path().join("def_plug");
    let def_dist = def_dir.join("dist");
    std::fs::create_dir_all(&def_dist).unwrap();
    std::fs::write(def_dist.join("panel.html"), "<html>deferred</html>").unwrap();
    std::fs::write(def_dir.join("init.lua"), "return { name = 'def_plug' }\n").unwrap();
    registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
        registration_id: "panel-deferred-test".to_string(),
        host_id: 99,
        plugin: "def_plug".to_string(),
        source_root: dunce::canonicalize(&def_dir).ok(),
        spec: panel_spec("def", "Def", "sidebar", "panel.html", 1, vec![]),
        asset_id: None,
        deferred_prefix: Some("/plugins/def_plug".to_string()),
        active: true,
    });
    assert!(registry.list_panels(Some(&k_unsynced)).iter().any(|p| p.plugin == "def_plug"));
    // Once host 99 syncs with no backing mount present, deferred unbacked panel is suppressed.
    registry.sync_declarative_assets(99, Rc::new(RefCell::new(None)), &k_unsynced, &serde_json::json!({}), false);
    assert!(
        !registry.list_panels(Some(&k_unsynced)).iter().any(|p| p.plugin == "def_plug"),
        "rejected/missing deferred mount after sync must suppress runtime panel"
    );
}

#[test]
fn suppressed_runtime_panel_retains_is_panel_entry_classification() {
    let dir = tempfile::tempdir().unwrap();
    let dist_a = dir.path().join("dist-a");
    let dist_b = dir.path().join("dist-b");
    std::fs::create_dir_all(&dist_a).unwrap();
    std::fs::create_dir_all(&dist_b).unwrap();
    std::fs::write(dist_a.join("panel.html"), "<html>panel-a</html>").unwrap();
    std::fs::write(dist_b.join("index.html"), "<html>bad-b</html>").unwrap();

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(Some("sess-q".to_string())));
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

    let mount_a = registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/quar-a",
            dir: &dist_a,
            root_guard: None,
            index: Some("panel.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("quar".to_string()),
            declarative: false,
        })
        .unwrap();
    let _reg = registry
        .register_panel(1, Some(&kernel), "quar", panel_spec("q", "Quarantined", "sidebar", "panel.html", 1, vec![]))
        .unwrap();
    assert_eq!(registry.list_panels(Some(&kernel)).len(), 1);

    // Second mount for `quar` on the same host has `integrity_error` -> `reconcile_global_panels` suppresses `rp.active`.
    let bad_b = registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/quar-b".to_string(),
            canonical_dir: dunce::canonicalize(&dist_b).unwrap(),
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("quar".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(&dist_b).unwrap()),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: Some("bad manifest".to_string()),
        })
        .unwrap();
    registry.reconcile_global_panels();
    assert!(
        registry.list_panels(Some(&kernel)).is_empty(),
        "suppressed runtime panel must not be listed while integrity_error exists"
    );

    // Healthy mount A still serves `panel.html` and MUST retain `is_panel_entry = true`.
    match registry.resolve_asset("GET", "/plugins/quar-a/panel.html") {
        AssetResolve::File { is_panel_entry, cache_control, .. } => {
            assert!(is_panel_entry, "suppressed runtime panel must stay classified as panel entrypoint");
            assert_eq!(cache_control, "no-store");
        }
        other => panic!("unexpected resolve result: {other:?}"),
    }

    // Replace mount B with a conflicting declarative panel declaration for `(quar, q)` (`mixed_conflict`)
    // -> runtime panel remains suppressed (`rp.active == false`) AND mount A still classifies as panel entry.
    registry.unregister_asset(&bad_b);
    let conflict_spec = panel_spec("q", "Declarative Conflict", "main", "panel.html", 2, vec![]);
    let _decl_c = registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/quar-c".to_string(),
            canonical_dir: dunce::canonicalize(&dist_b).unwrap(),
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 2,
            owner_session_id: sid,
            plugin: Some("quar".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(&dist_b).unwrap()),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: vec![conflict_spec.clone()],
            panels: vec![conflict_spec],
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: None,
        })
        .unwrap();
    registry.reconcile_global_panels();
    assert!(registry.list_panels(Some(&kernel)).is_empty());
    assert!(!registry.panel_conflicts().is_empty());
    match registry.resolve_asset("GET", "/plugins/quar-a/panel.html") {
        AssetResolve::File { is_panel_entry, cache_control, .. } => {
            assert!(is_panel_entry, "mixed_conflict runtime panel must retain panel classification");
            assert_eq!(cache_control, "no-store");
        }
        other => panic!("unexpected resolve result: {other:?}"),
    }
    assert!(registry.assets_snapshot().iter().any(|a| a.asset_id == mount_a));
}

#[cfg(unix)]
#[test]
fn runtime_panel_rejects_symlink_alias_entry_mismatch() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    let panels_dir = dist.join("panels");
    std::fs::create_dir_all(&panels_dir).unwrap();
    std::fs::write(panels_dir.join("target.html"), "<html>target</html>").unwrap();
    std::fs::write(panels_dir.join("direct.html"), "<html>direct</html>").unwrap();
    symlink(panels_dir.join("target.html"), panels_dir.join("alias.html")).unwrap();

    let registry = WebRegistry::new();
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/plugins/sym",
            dir: &dist,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 1,
            owner_session_id: Rc::new(RefCell::new(None)),
            plugin: Some("sym".to_string()),
            declarative: false,
        })
        .unwrap();

    // Symlink whose canonical relative path differs (`panels/target.html` != `panels/alias.html`) is rejected.
    let alias_err = registry
        .register_panel(1, Some(&kernel), "sym", panel_spec("a", "Alias", "sidebar", "panels/alias.html", 1, vec![]))
        .unwrap_err();
    match alias_err {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.invalid_asset_dir"),
        other => panic!("expected invalid_asset_dir, got {other:?}"),
    }

    // Exact canonical relative path succeeds and classifies identically during HTTP lookup.
    registry
        .register_panel(1, Some(&kernel), "sym", panel_spec("d", "Direct", "sidebar", "panels/direct.html", 1, vec![]))
        .unwrap();
    match registry.resolve_asset("GET", "/plugins/sym/panels/direct.html") {
        AssetResolve::File { is_panel_entry, .. } => assert!(is_panel_entry),
        other => panic!("unexpected resolve result: {other:?}"),
    }
}

#[test]
fn runtime_panel_isolates_distinct_sources_and_rebinds_when_reload_drops_entry() {
    let dir = tempfile::tempdir().unwrap();
    let src_a = dir.path().join("src-a");
    let dist_a = src_a.join("dist");
    let src_b = dir.path().join("src-b");
    let dist_b = src_b.join("dist");
    std::fs::create_dir_all(&dist_a).unwrap();
    std::fs::create_dir_all(&dist_b).unwrap();
    std::fs::write(dist_a.join("only_a.html"), "<html>a</html>").unwrap();
    std::fs::write(dist_b.join("only_b.html"), "<html>b</html>").unwrap();
    std::fs::write(src_a.join("init.lua"), "return { name = 'shared_name', web = { dir = 'dist' } }\n").unwrap();
    std::fs::write(src_b.join("init.lua"), "return { name = 'shared_name', web = { dir = 'dist' } }\n").unwrap();

    let registry = WebRegistry::new();
    let sid_1 = Rc::new(RefCell::new(Some("s1".to_string())));
    let sid_2 = Rc::new(RefCell::new(Some("s2".to_string())));

    let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let def1 = k1
        .load_def(&mare_kernel::PluginSource {
            name_hint: "shared_name".into(),
            origin: mare_kernel::Origin::User,
            path: Some(src_a.join("init.lua")),
            code: None,
        })
        .unwrap();
    assert!(k1.merge_defs(vec![def1]).1.is_empty());

    let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let def2 = k2
        .load_def(&mare_kernel::PluginSource {
            name_hint: "shared_name".into(),
            origin: mare_kernel::Origin::User,
            path: Some(src_b.join("init.lua")),
            code: None,
        })
        .unwrap();
    assert!(k2.merge_defs(vec![def2]).1.is_empty());

    let canon_a = dunce::canonicalize(&src_a).unwrap();
    let canon_dist_a = dunce::canonicalize(&dist_a).unwrap();
    registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/shared-a".to_string(),
            canonical_dir: canon_dist_a,
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid_1,
            plugin: Some("shared_name".to_string()),
            declarative: true,
            source_root: Some(canon_a),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: None,
        })
        .unwrap();

    // Host 2 has a DIFFERENT `source_root` (`src_b`) and must NOT cross-bind to Host 1's `src_a` mount.
    let cross_err = registry
        .register_panel(2, Some(&k2), "shared_name", panel_spec("p2", "Cross", "sidebar", "only_a.html", 1, vec![]))
        .unwrap_err();
    match cross_err {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.invalid_asset_dir"),
        other => panic!("expected invalid_asset_dir for different source, got {other:?}"),
    }

    // Host 1 registers against its own `src_a` mount (`only_a.html`).
    registry
        .register_panel(1, Some(&k1), "shared_name", panel_spec("p1", "Own A", "sidebar", "only_a.html", 1, vec![]))
        .unwrap();
    assert_eq!(registry.list_panels(Some(&k1)).len(), 1);

    // Reload updates `mount`'s directory so `only_a.html` is no longer present -> `rp.asset_id` clears
    // and `rp.active` flips to false cleanly.
    let dist_a2 = src_a.join("dist2");
    std::fs::create_dir_all(&dist_a2).unwrap();
    std::fs::write(dist_a2.join("other.html"), "<html>other</html>").unwrap();
    {
        let mut assets = registry.assets.borrow_mut();
        assets[0].canonical_dir = dunce::canonicalize(&dist_a2).unwrap();
        assets[0].asset_epoch = registry.alloc_id("epoch");
    }
    registry.reconcile_global_panels();
    assert!(registry.list_panels(Some(&k1)).is_empty());
    assert!(registry.runtime_panels.borrow().iter().all(|rp| rp.asset_id.is_none() && !rp.active));
    let _ = sid_2;
}
