//! Verified snapshot resolution and asset listing.

use super::*;

#[test]
fn verified_snapshot_reuses_shared_bytes_without_copy_and_skips_bytes_on_head_and_304() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let js_payload = format!("export const data = '{}';\n", "z".repeat(1024));
    std::fs::write(dist.join("app.js"), js_payload.as_bytes()).unwrap();
    let raw_sha: [u8; 32] = Sha256::digest(js_payload.as_bytes()).into();
    let dist_digest = crate::web_assets::compute_dist_digest([("app.js", js_payload.len() as u64, &raw_sha)]);
    std::fs::write(
        dir.path().join("web-build.json"),
        serde_json::json!({
            "schema_version": 1,
            "plugin": "zero-copy",
            "dist_digest": dist_digest,
            "files": [{
                "path": "app.js",
                "size": js_payload.len(),
                "sha256": format!("sha256:{}", hex::encode(raw_sha)),
            }]
        })
        .to_string(),
    )
    .unwrap();
    let canonical_dist = dunce::canonicalize(&dist).unwrap();
    let (_manifest, verified_index) =
        crate::web_assets::verify_build_manifest_and_index(dir.path(), &canonical_dist, "web-build.json", "zero-copy")
            .unwrap();
    let expected_ptr = verified_index.files["app.js"].bytes.as_ptr();
    let expected_etag = verified_index.files["app.js"].etag.clone();

    let registry = WebRegistry::default();
    let sid = Rc::new(RefCell::new(Some("s-zc".to_string())));
    registry
        .insert_registered_asset(PreparedMountRegistration {
            prefix: "/ui".to_string(),
            canonical_dir: canonical_dist,
            logical_dir: "dist".to_string(),
            index: Some("app.js"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid,
            plugin: Some("zero-copy".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(dir.path()).unwrap()),
            from_lua: false,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: Some(Arc::new(verified_index)),
            security_panel_entries: BTreeSet::new(),
            declared_panels: vec![],
            panels: vec![],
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

    // Uncompressed GET shares the exact same buffer pointer (zero copy).
    let prep_get = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
    match resolve_prepared_asset_with(prep_get, false, |_| false, false) {
        AssetResolve::File { bytes, content_encoding, .. } => {
            assert_eq!(bytes.as_ptr(), expected_ptr, "verified snapshot GET must share Bytes buffer without copying");
            assert!(content_encoding.is_none());
        }
        other => panic!("unexpected resolve: {other:?}"),
    }

    // Conditional GET (304) and HEAD return empty Bytes without touching or copying the snapshot buffer,
    // and keep cold `gzip_cache` unpopulated (`gzip_cached() == None`).
    let prep_304 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
    assert_eq!(prep_304.gzip_cached(), None);
    match resolve_prepared_asset_with(prep_304, true, |etag| etag == expected_etag, true) {
        AssetResolve::File { bytes, content_encoding, etag, .. } => {
            assert_eq!(etag, expected_etag);
            assert!(bytes.is_empty(), "304 must not copy or carry asset bytes");
            assert!(content_encoding.is_none(), "304 must not compress");
        }
        other => panic!("unexpected resolve: {other:?}"),
    }

    let prep_head = registry.prepare_asset_lookup("HEAD", "/ui/app.js").unwrap();
    assert_eq!(prep_head.gzip_cached(), None);
    match resolve_prepared_asset_with(prep_head, false, |_| false, true) {
        AssetResolve::File { bytes, content_encoding, head_only, .. } => {
            assert!(head_only);
            assert!(bytes.is_empty(), "HEAD must not copy asset bytes");
            assert!(content_encoding.is_none(), "HEAD must not compress");
        }
        other => panic!("unexpected resolve: {other:?}"),
    }

    // Gzip GET compresses once and caches shared compressed Bytes pointer across requests (`gzip_cached() == Some(true)`).
    let prep_gz1 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
    let gz_ptr1 = match resolve_prepared_asset_with(prep_gz1, false, |_| false, true) {
        AssetResolve::File { bytes, content_encoding, .. } => {
            assert_eq!(content_encoding, Some("gzip"));
            assert!(bytes.len() < js_payload.len());
            bytes.as_ptr()
        }
        other => panic!("unexpected resolve: {other:?}"),
    };
    let prep_gz2 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
    assert_eq!(prep_gz2.gzip_cached(), Some(true));
    match resolve_prepared_asset_with(prep_gz2, false, |_| false, true) {
        AssetResolve::File { bytes, content_encoding, .. } => {
            assert_eq!(content_encoding, Some("gzip"));
            assert_eq!(bytes.as_ptr(), gz_ptr1, "subsequent gzip GET must reuse cached Bytes without recompression");
        }
        other => panic!("unexpected resolve: {other:?}"),
    }
}

#[test]
fn list_assets_exposes_logical_relative_dir_without_leaking_physical_paths() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let in_ws = workspace.join("web/dist");
    let outside = root.path().join("secret-home/ext-assets");
    std::fs::create_dir_all(&in_ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(in_ws.join("index.html"), "<html>in</html>").unwrap();
    std::fs::write(outside.join("index.html"), "<html>out</html>").unwrap();

    let registry = WebRegistry::new();
    registry
        .register_assets_with_logical_root(
            RegisterAssetsArgs {
                prefix: "/in-ws",
                dir: &in_ws,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: Rc::new(RefCell::new(None)),
                plugin: Some("p-in".into()),
                declarative: false,
            },
            Some(&workspace),
        )
        .unwrap();
    registry
        .register_assets_with_logical_root(
            RegisterAssetsArgs {
                prefix: "/outside",
                dir: &outside,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: Rc::new(RefCell::new(None)),
                plugin: Some("p-out".into()),
                declarative: false,
            },
            Some(&workspace),
        )
        .unwrap();

    let listed = registry.list_assets();
    let in_row = listed.iter().find(|a| a["prefix"] == "/in-ws").unwrap();
    let out_row = listed.iter().find(|a| a["prefix"] == "/outside").unwrap();
    assert_eq!(in_row["dir"], "web/dist", "inside-workspace path must be relative: {in_row}");
    assert_eq!(out_row["dir"], "ext-assets", "outside absolute path must expose basename only: {out_row}");
    let raw_root = root.path().display().to_string();
    assert!(!listed.iter().any(|a| a["dir"].as_str().unwrap_or_default().contains(&raw_root)));
}
