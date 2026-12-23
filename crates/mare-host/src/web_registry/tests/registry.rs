//! Host tracking, change revisions and change notification payloads.

use super::*;

#[test]
fn dropped_host_without_shutdown_is_pruned_from_weak_registry() {
    let registry = WebRegistry::new();
    let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let weak = kernel.weak();
    let sid = Rc::new(RefCell::new(None));
    registry.sync_declarative_assets(42, sid, &kernel, &serde_json::json!({}), false);
    assert_eq!(registry.tracked_host_count(), 1);
    assert_eq!(weak.strong_count(), 1, "WebRegistry must not hold a strong Kernel Arc");

    drop(kernel);
    assert_eq!(weak.strong_count(), 0);
    let _ = registry.reconcile_global_panels();
    assert_eq!(registry.tracked_host_count(), 0, "dropped weak kernel entry must be pruned");
}

#[test]
fn change_revisions_persist_without_subscribers_and_multi_asset_diff_clears_ambiguous_fields() {
    let dir = tempfile::tempdir().unwrap();
    let d1 = dir.path().join("d1");
    let d2 = dir.path().join("d2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();
    std::fs::write(d1.join("index.html"), "<h1>1</h1>").unwrap();
    std::fs::write(d2.join("index.html"), "<h1>2</h1>").unwrap();

    let registry = WebRegistry::new();
    assert_eq!(registry.current_revisions(), (0, 0));

    // Zero active `subscribe_changes()` receivers: `send_replace` persists revisions & single-asset metadata.
    registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/p1",
            dir: &d1,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 1,
            owner_session_id: Rc::new(RefCell::new(None)),
            plugin: Some("p1".into()),
            declarative: false,
        })
        .unwrap();
    assert_eq!(registry.current_revisions(), (1, 0));
    let c1 = registry.last_assets_change().unwrap();
    assert_eq!(c1.revision, 1);
    assert_eq!(c1.plugin.as_deref(), Some("p1"));
    assert_eq!(c1.prefix.as_deref(), Some("/p1"));

    // Registering a second asset ONLY reports the newly added `p2` metadata (diffing before vs after).
    registry
        .register_assets(RegisterAssetsArgs {
            prefix: "/p2",
            dir: &d2,
            root_guard: None,
            index: None,
            fallback: None,
            host_id: 2,
            owner_session_id: Rc::new(RefCell::new(None)),
            plugin: Some("p2".into()),
            declarative: false,
        })
        .unwrap();
    let c2 = registry.last_assets_change().unwrap();
    assert_eq!(c2.revision, 2);
    assert_eq!(c2.plugin.as_deref(), Some("p2"));
    assert_eq!(c2.prefix.as_deref(), Some("/p2"));

    // Multi-asset change in one notification (`before` had 2 mounts, `after` has 0 via remove_host on same host):
    // move both to host 1 and call `remove_host(1)` -> both removed in one batch -> ambiguous metadata is `None`.
    {
        let mut assets = registry.assets.borrow_mut();
        for a in assets.iter_mut() {
            a.owners = BTreeSet::from([9]);
        }
    }
    registry.remove_host(9);
    assert_eq!(registry.current_revisions(), (3, 0));
    let c3 = registry.last_assets_change().unwrap();
    assert_eq!(c3.revision, 3);
    assert_eq!(c3.plugin, None);
    assert_eq!(c3.prefix, None);
    assert_eq!(c3.asset_epoch, None);
}

#[test]
fn panel_change_notification_does_not_inherit_unrelated_asset_epoch_on_none_or_mixed() {
    let dir = tempfile::tempdir().unwrap();
    let d_unrel = dir.path().join("unrel");
    let d_decl = dir.path().join("decl");
    let d_def = dir.path().join("def_plug");
    let d_def_dist = d_def.join("dist");
    std::fs::create_dir_all(&d_unrel).unwrap();
    std::fs::create_dir_all(&d_decl).unwrap();
    std::fs::create_dir_all(&d_def_dist).unwrap();
    std::fs::write(d_unrel.join("index.html"), "<html>u</html>").unwrap();
    std::fs::write(d_decl.join("d.html"), "<html>d</html>").unwrap();
    std::fs::write(d_def_dist.join("p.html"), "<html>p</html>").unwrap();

    let registry = WebRegistry::new();
    let sid = Rc::new(RefCell::new(None));

    // 1. Panel change whose `asset_epoch` is `None` (deferred panel) in the SAME notification as an
    //    unrelated single asset change must NOT inherit the unrelated asset's `asset_epoch`.
    let before_assets = registry.assets_signature();
    let before_panels = registry.panels_signature();
    registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/unrel".to_string(),
            canonical_dir: dunce::canonicalize(&d_unrel).unwrap(),
            logical_dir: "unrel".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("unrel".to_string()),
            declarative: false,
            source_root: None,
            from_lua: false,
            lua_source_hash: None,
            def_revision: 0,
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
    registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
        registration_id: "panel-def-none".to_string(),
        host_id: 1,
        plugin: "def_none".to_string(),
        source_root: dunce::canonicalize(&d_def).ok(),
        spec: panel_spec("n1", "None Epoch", "sidebar", "p.html", 1, vec![]),
        asset_id: None,
        deferred_prefix: Some("/plugins/def_none".to_string()),
        active: true,
    });
    registry.reconcile_global_panels();
    registry.notify_changes_if_needed(&before_assets, &before_panels, "mixed_batch");
    assert_eq!(registry.last_panels_change().unwrap().asset_epoch, None);
    assert!(registry.last_assets_change().unwrap().asset_epoch.is_some());

    // 2. Batch changing BOTH a panel with `Some(epoch)` and a panel with `None` must emit `asset_epoch: None`.
    let before_assets_2 = registry.assets_signature();
    let before_panels_2 = registry.panels_signature();
    let decl_spec = panel_spec("d1", "Decl Epoch", "main", "d.html", 2, vec![]);
    registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/plugins/decl_p".to_string(),
            canonical_dir: dunce::canonicalize(&d_decl).unwrap(),
            logical_dir: "decl".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid,
            plugin: Some("decl_p".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(&d_decl).unwrap()),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::from(["d.html".to_string()]),
            declared_panels: vec![decl_spec.clone()],
            panels: vec![decl_spec],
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
    registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
        registration_id: "panel-def-none-2".to_string(),
        host_id: 1,
        plugin: "def_none".to_string(),
        source_root: dunce::canonicalize(&d_def).ok(),
        spec: panel_spec("n2", "None Epoch 2", "sidebar", "p.html", 3, vec![]),
        asset_id: None,
        deferred_prefix: Some("/plugins/def_none".to_string()),
        active: true,
    });
    registry.reconcile_global_panels();
    registry.notify_changes_if_needed(&before_assets_2, &before_panels_2, "mixed_some_and_none");
    assert_eq!(registry.last_panels_change().unwrap().asset_epoch, None);
}
