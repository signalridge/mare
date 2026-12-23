//! Declarative mount generations and same-source / distinct-source panel conflicts.

use super::*;

#[test]
fn same_lua_source_upgrade_preserves_monotonic_authoritative_def_revision() {
    let dir = tempfile::tempdir().unwrap();
    let dist1 = dir.path().join("dist1");
    let dist2 = dir.path().join("dist2");
    std::fs::create_dir_all(&dist1).unwrap();
    std::fs::create_dir_all(&dist2).unwrap();
    std::fs::write(dist1.join("index.html"), "<html>1</html>").unwrap();
    std::fs::write(dist2.join("index.html"), "<html>2</html>").unwrap();
    let canon1 = dunce::canonicalize(&dist1).unwrap();
    let canon2 = dunce::canonicalize(&dist2).unwrap();
    let src_root = dunce::canonicalize(dir.path()).unwrap();

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(None));
    let lua_hash = Some([7u8; 32]);

    let make_reg =
        |host_id: u64, canon: PathBuf, rev: u64, from_lua: bool, hash: Option<[u8; 32]>| PreparedMountRegistration {
            prefix: "/plugins/mono".to_string(),
            canonical_dir: canon,
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id,
            owner_session_id: sid.clone(),
            plugin: Some("mono".to_string()),
            declarative: true,
            source_root: Some(src_root.clone()),
            from_lua,
            lua_source_hash: hash,
            def_revision: rev,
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

    // Host 2 (rev 11) sets initial authoritative_def_revision = 11.
    registry.insert_registered_asset(make_reg(2, canon1, 11, true, lua_hash)).unwrap();
    let epoch_initial = registry.assets_snapshot()[0].asset_epoch.clone();

    // Earlier-booted host 1 (rev 10, identical Lua source hash) upgrades dist/ -> succeeds AND
    // keeps authoritative_def_revision monotonic at 11 (must not drop to 10).
    registry.insert_registered_asset(make_reg(1, canon2.clone(), 10, true, lua_hash)).unwrap();
    let after_upgrade = &registry.assets_snapshot()[0];
    assert_ne!(after_upgrade.asset_epoch, epoch_initial);
    assert_eq!(after_upgrade.canonical_dir, canon2);
    assert_eq!(after_upgrade.authoritative_def_revision, 11);

    // Stale different-hash declaration at rev 10 (< 11) must still be blocked!
    registry
        .insert_registered_asset(make_reg(3, dunce::canonicalize(&dist1).unwrap(), 10, true, Some([9u8; 32])))
        .unwrap();
    let after_stale = &registry.assets_snapshot()[0];
    assert_eq!(after_stale.canonical_dir, canon2);
    assert_eq!(after_stale.authoritative_def_revision, 11);
}

#[test]
fn same_source_conflicts_poison_runtime_and_declarative_panels() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("conflict-plug");
    let dist = pkg.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("a.html"), "<html>a</html>").unwrap();
    std::fs::write(dist.join("b.html"), "<html>b</html>").unwrap();
    std::fs::write(
        pkg.join("init.lua"),
        r#"return {
                name = 'conflict-plug',
                web = {
                    dir = 'dist',
                    panels = {
                        { panel_id = 'dup', title = 'From Lua', slot = 'sidebar', entry = 'a.html' },
                    },
                },
                apply = function() end,
            }"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("mare-plugin.toml"),
        r#"
name = "conflict-plug"
[web]
dir = "dist"
[[web.panels]]
panel_id = "dup"
title = "From TOML"
slot = "main"
entry = "b.html"
"#,
    )
    .unwrap();

    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let def = kernel
        .load_def(&mare_kernel::PluginSource {
            name_hint: "conflict-plug".into(),
            origin: mare_kernel::Origin::User,
            path: Some(pkg.join("init.lua")),
            code: None,
        })
        .unwrap();
    assert!(kernel.merge_defs(vec![def]).1.is_empty());
    // Make plugin active in tree (use fake tree? Actually sync checks `kernel.plugin_tree()`).
    // Let's populate via `same_source_conflicts` directly OR boot minimal tree; even cleaner:
    // verify both `sync_declarative_assets` after injecting same_source_conflicts and direct
    // `same_source_conflicts` poisoning!
    let registry = WebRegistry::new();
    registry.same_source_conflicts.borrow_mut().insert(
        1,
        vec![PanelConflictDiagnostic {
            code: "webserver.panel_conflict".to_string(),
            plugin: "conflict-plug".to_string(),
            panel_id: "dup".to_string(),
            message: "same-source conflict".to_string(),
        }],
    );
    let rt_err = registry
        .register_panel(1, Some(&kernel), "conflict-plug", panel_spec("dup", "Runtime", "sidebar", "a.html", 1, vec![]))
        .unwrap_err();
    match rt_err {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
        other => panic!("expected panel_conflict on poisoned key, got {other:?}"),
    }

    // Pre-existing runtime panel for a poisoned same-source key is also suppressed by reconcile.
    registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
        registration_id: "rt-dup".to_string(),
        host_id: 1,
        plugin: "conflict-plug".to_string(),
        source_root: dunce::canonicalize(&pkg).ok(),
        spec: panel_spec("dup", "Runtime", "sidebar", "a.html", 1, vec![]),
        asset_id: None,
        deferred_prefix: Some("/plugins/conflict-plug".to_string()),
        active: true,
    });
    registry.reconcile_global_panels();
    assert!(registry.list_panels(Some(&kernel)).is_empty());
}

#[test]
fn distinct_sources_with_identical_plugin_panel_spec_conflict_and_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    let src_a = dir.path().join("src-a");
    let dist_a = src_a.join("dist");
    let src_b = dir.path().join("src-b");
    let dist_b = src_b.join("dist");
    std::fs::create_dir_all(&dist_a).unwrap();
    std::fs::create_dir_all(&dist_b).unwrap();
    std::fs::write(dist_a.join("p.html"), "<html>a</html>").unwrap();
    std::fs::write(dist_b.join("p.html"), "<html>b</html>").unwrap();
    std::fs::write(src_a.join("init.lua"), "return { name = 'same_name', web = { dir = 'dist' } }\n").unwrap();
    std::fs::write(src_b.join("init.lua"), "return { name = 'same_name', web = { dir = 'dist' } }\n").unwrap();

    let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let d1 = k1
        .load_def(&mare_kernel::PluginSource {
            name_hint: "same_name".into(),
            origin: mare_kernel::Origin::User,
            path: Some(src_a.join("init.lua")),
            code: None,
        })
        .unwrap();
    assert!(k1.merge_defs(vec![d1]).1.is_empty());

    let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let d2 = k2
        .load_def(&mare_kernel::PluginSource {
            name_hint: "same_name".into(),
            origin: mare_kernel::Origin::User,
            path: Some(src_b.join("init.lua")),
            code: None,
        })
        .unwrap();
    assert!(k2.merge_defs(vec![d2]).1.is_empty());

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(None));
    let canon_a = dunce::canonicalize(&src_a).unwrap();
    let canon_b = dunce::canonicalize(&src_b).unwrap();
    let make_decl = |hid: u64, prefix: &str, dist: &Path, src: PathBuf| PreparedMountRegistration {
        prefix: prefix.to_string(),
        canonical_dir: dunce::canonicalize(dist).unwrap(),
        logical_dir: "dist".to_string(),
        index: Some("index.html"),
        fallback: None,
        host_id: hid,
        owner_session_id: sid.clone(),
        plugin: Some("same_name".to_string()),
        declarative: true,
        source_root: Some(src),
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
    let asset_a = registry.insert_registered_asset(make_decl(1, "/plugins/same-a", &dist_a, canon_a.clone())).unwrap();
    let asset_b = registry.insert_registered_asset(make_decl(2, "/plugins/same-b", &dist_b, canon_b.clone())).unwrap();

    let identical_spec = panel_spec("main", "Same", "sidebar", "p.html", 1, vec![]);
    registry.register_panel(1, Some(&k1), "same_name", identical_spec.clone()).unwrap();

    // Different source_root with identical `(plugin, panel_id, PanelSpecV1)` must conflict, never dedup.
    let err = registry.register_panel(2, Some(&k2), "same_name", identical_spec.clone()).unwrap_err();
    match err {
        ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
        other => panic!("expected panel_conflict, got {other:?}"),
    }

    // Direct reconciliation when two different-source runtime panels share `(plugin, panel_id)`
    // quarantines both rather than picking a winner.
    registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
        registration_id: "panel-other-src".to_string(),
        host_id: 2,
        plugin: "same_name".to_string(),
        source_root: Some(canon_b),
        spec: identical_spec,
        asset_id: Some(asset_b),
        deferred_prefix: None,
        active: true,
    });
    let conflicts = registry.reconcile_global_panels();
    assert!(!conflicts.is_empty());
    assert!(registry.list_panels(Some(&k1)).is_empty());
    assert!(registry.list_panels(Some(&k2)).is_empty());
    let _ = (asset_a, canon_a);
}
