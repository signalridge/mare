#[tokio::test]
async fn dir_listing_matrix_strict_nofollow_filter_denied_cross_platform() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let sub = ws.join("sub");
    let denied_dir = ws.join("denied_dir");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&denied_dir).unwrap();
    std::fs::write(sub.join("allowed.txt"), "ok").unwrap();
    std::fs::write(sub.join("secret.txt"), "secret").unwrap();
    std::fs::write(denied_dir.join("inside.txt"), "hidden").unwrap();
    let not_a_dir = ws.join("plain_file.txt");
    std::fs::write(&not_a_dir, "hello").unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let res: mlua::Table = lua
        .load(
            r#"
            local out = {}
            local pol = { { level = "workspace-write", deny_read = { "sub/secret.txt", "denied_dir" } } }
            for _, no_follow in ipairs({ false, true }) do
                local tag = no_follow and "nofollow" or "follow"
                local v_s, err_s, kind_s = mare.fs.list("sub", { strict = true, no_follow = no_follow, filter_denied = false, policies = pol })
                out[tag .. "_strict_unfiltered"] = { ok = v_s ~= nil, err = err_s, kind = kind_s }

                local v_sf, err_sf, kind_sf = mare.fs.list("sub", { strict = true, no_follow = no_follow, filter_denied = true, policies = pol })
                assert(v_sf and #v_sf == 1 and v_sf[1].name == "allowed.txt", tostring(err_sf))

                local v_ns, err_ns = mare.fs.list("sub", { strict = false, no_follow = no_follow, filter_denied = false, policies = pol })
                assert(v_ns and #v_ns == 1 and v_ns[1].name == "allowed.txt", tostring(err_ns))

                local v_d_s, err_ds, kind_ds = mare.fs.list("denied_dir", { strict = true, no_follow = no_follow, policies = pol })
                out[tag .. "_denied_dir_strict"] = { ok = v_d_s ~= nil, err = err_ds, kind = kind_ds }
                local v_d_ns = mare.fs.list("denied_dir", { strict = false, no_follow = no_follow, policies = pol })
                assert(type(v_d_ns) == "table" and #v_d_ns == 0)

                local v_m_s, err_ms, kind_ms = mare.fs.list("missing_dir", { strict = true, no_follow = no_follow, policies = pol })
                out[tag .. "_missing_strict"] = { ok = v_m_s ~= nil, err = err_ms, kind = kind_ms }
                local v_m_ns = mare.fs.list("missing_dir", { strict = false, no_follow = no_follow, policies = pol })
                assert(type(v_m_ns) == "table" and #v_m_ns == 0)

                local v_f_s, err_fs, kind_fs = mare.fs.list("plain_file.txt", { strict = true, no_follow = no_follow, policies = pol })
                out[tag .. "_notdir_strict"] = { ok = v_f_s ~= nil, err = err_fs, kind = kind_fs }
                local v_f_ns = mare.fs.list("plain_file.txt", { strict = false, no_follow = no_follow, policies = pol })
                assert(type(v_f_ns) == "table" and #v_f_ns == 0)
            end
            return out
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    for tag in ["follow", "nofollow"] {
        let uf: mlua::Table = res.get(format!("{tag}_strict_unfiltered")).unwrap();
        assert!(!uf.get::<bool>("ok").unwrap());
        assert_eq!(uf.get::<String>("kind").unwrap(), "denied");

        let dd: mlua::Table = res.get(format!("{tag}_denied_dir_strict")).unwrap();
        assert!(!dd.get::<bool>("ok").unwrap());
        assert_eq!(dd.get::<String>("kind").unwrap(), "denied");

        let ms: mlua::Table = res.get(format!("{tag}_missing_strict")).unwrap();
        assert!(!ms.get::<bool>("ok").unwrap());
        assert_eq!(ms.get::<String>("kind").unwrap(), "not_found");

        let nd: mlua::Table = res.get(format!("{tag}_notdir_strict")).unwrap();
        assert!(!nd.get::<bool>("ok").unwrap());
        assert_eq!(nd.get::<String>("kind").unwrap(), "io_failed");
    }

    // Verify direct Rust `list_dir_entries_checked` keeps `!strict` empty for unreadable/missing `no_follow`.
    let (missing_ns, trunc) = super::dir::list_dir_entries_checked(
        &ws.join("missing_dir"),
        None,
        &[],
        ws,
        super::dir::ListDirOpts { strict: false, no_follow: true, filter_denied: false, max_entries: None },
    )
    .unwrap();
    assert!(missing_ns.is_empty() && !trunc);
    let (file_ns, trunc) = super::dir::list_dir_entries_checked(
        &not_a_dir,
        None,
        &[],
        ws,
        super::dir::ListDirOpts { strict: false, no_follow: true, filter_denied: false, max_entries: None },
    )
    .unwrap();
    assert!(file_ns.is_empty() && !trunc);
}

#[test]
fn secondary_read_policy_checks_preserve_not_found_vs_denied() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let ws_canon = dunce::canonicalize(&ws).unwrap();

    let lua = mlua::Lua::new();
    let pol_val = lua
        .load(format!(
            r#"{{ level = "read-only", restrict_read = true, readable = {{ {:?} }} }}"#,
            ws_canon.to_string_lossy()
        ))
        .eval::<mlua::Value>()
        .unwrap();
    let policy = crate::ossandbox::Policy::from_lua(&lua, &pol_val, &ws_canon).unwrap().unwrap();
    let policies = [policy];

    // Missing ancestor followed by `..` inside an allowed read root must preserve `IoFailed`
    // (`InvalidInput`), not collapse to `Denied` in secondary policy checks.
    let missing_traversal = ws_canon.join("missing_dir").join("..").join("file.txt");
    let err = super::read::check_policies_read(&policies, &missing_traversal, &ws_canon).unwrap_err();
    assert_eq!(err.kind, super::FsErrorKind::IoFailed, "got {err:?}");
    let err_resolved =
        super::read::check_read_resolved(&policies, &missing_traversal, &missing_traversal, &ws_canon).unwrap_err();
    assert_eq!(err_resolved.kind, super::FsErrorKind::IoFailed, "got {err_resolved:?}");

    // Path outside allowed read roots must still return `Denied`.
    let outside_missing = outside.join("missing_dir").join("secret.txt");
    let err_out = super::read::check_policies_read(&policies, &outside_missing, &ws_canon).unwrap_err();
    assert_eq!(err_out.kind, super::FsErrorKind::Denied, "got {err_out:?}");

    // Existing plain file used as an ancestor dir fails with `IoFailed` (`ENOTDIR`), not `Denied`.
    let plain = ws_canon.join("plain.txt");
    std::fs::write(&plain, "hi").unwrap();
    let err_notdir_direct = super::read::check_policies_read(&policies, &plain.join("child"), &ws_canon).unwrap_err();
    assert_eq!(err_notdir_direct.kind, super::FsErrorKind::IoFailed, "got {err_notdir_direct:?}");
    let err_notdir =
        super::read::check_read_resolved(&policies, &plain.join("child"), &plain.join("child"), &ws_canon).unwrap_err();
    assert_eq!(err_notdir.kind, super::FsErrorKind::IoFailed, "got {err_notdir:?}");
}

fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
    let mut raw = if little_endian { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
    for unit in text.encode_utf16() {
        raw.extend_from_slice(&if little_endian { unit.to_le_bytes() } else { unit.to_be_bytes() });
    }
    raw
}

/// A UTF-16 file with a BOM reads as its decoded lines, while `size` and `hash` stay those of
/// the raw bytes (the read-before-edit record compares them with the file on disk).
#[test]
fn read_window_decodes_utf16_with_bom_and_hashes_the_raw_bytes() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    for little_endian in [true, false] {
        let f = dir.path().join("u16.txt");
        let raw = utf16("alpha\r\n中文\nlast", little_endian);
        std::fs::write(&f, &raw).unwrap();
        let (lines, total, size, hash) = super::read::read_window(&f, 1, 10, None, "u16.txt").unwrap();
        assert_eq!(lines, vec!["alpha", "中文", "last"]);
        assert_eq!(total, 3);
        assert_eq!(size, raw.len() as u64);
        assert_eq!(hash, hex::encode(Sha256::digest(&raw)));
        // `max_bytes` bounds the raw size, not the decoded one (here 3 bytes per CJK char)
        let cjk = utf16(&"中".repeat(100), little_endian);
        std::fs::write(&f, &cjk).unwrap();
        assert!(super::read::read_window(&f, 1, 10, Some(cjk.len() as u64), "u16.txt").is_ok());
        let err = super::read::read_window(&f, 1, 10, Some(cjk.len() as u64 - 1), "u16.txt").unwrap_err();
        assert_eq!(err.kind, super::FsErrorKind::TooLarge, "{err}");
    }
    // odd trailing byte, unpaired surrogate: not text, no replacement characters
    let f = dir.path().join("bad.txt");
    for bad in [vec![0xff, 0xfe, b'a', 0, b'b'], vec![0xff, 0xfe, 0x00, 0xd8, b'a', 0]] {
        std::fs::write(&f, &bad).unwrap();
        let err = super::read::read_window(&f, 1, 10, None, "bad.txt").unwrap_err();
        assert_eq!(err.kind, super::FsErrorKind::NotText, "{err}");
    }
}

/// A write or remove whose coroutine was cancelled still belongs to the host: closing the blocking
/// scope waits for it, so nothing reaches the disk after shutdown has returned.
#[test]
fn closing_the_host_scope_drains_cancelled_fs_mutations() {
    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).enable_all().build().unwrap();
    for (call, changed) in [("mare.fs.write('new', 'x')", "new"), ("mare.fs.remove('old')", "old")] {
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("old"), "x").unwrap();
            let changed = dir.path().join(changed);
            let existed = changed.exists();
            let lua = mlua::Lua::new();
            let mare = lua.create_table().unwrap();
            crate::exec_ctx::install(&lua, &mare).unwrap();
            super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
            lua.globals().set("mare", mare).unwrap();

            // Occupy the only blocking worker: the operation is still queued when its caller goes away.
            let (release, released) = std::sync::mpsc::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || released.recv().unwrap());
            let mut op = Box::pin(lua.load(call).exec_async());
            assert!(futures_util::poll!(op.as_mut()).is_pending(), "{call}: expected to be queued");
            drop(op);

            let mut drain = Box::pin(crate::blocking::close_and_wait(&lua));
            assert!(futures_util::poll!(drain.as_mut()).is_pending(), "{call}: close must wait for the operation");
            release.send(()).unwrap();
            worker.await.unwrap();
            drain.await;
            assert_ne!(changed.exists(), existed, "{call}: finished before close returned");
        });
    }
}
