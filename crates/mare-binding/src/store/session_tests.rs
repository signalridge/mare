use super::*;
use mlua::ObjectLike;

fn new_lua_handle(lua: &Lua, writer: SessionFile, root: &Path, created_new: bool) -> mlua::Result<mlua::AnyUserData> {
    let file = Arc::new(SessionState::new(writer, root.to_path_buf(), crate::blocking::scope(lua)));
    lua.create_userdata(LuaSessionFile {
        file,
        journal: crate::exec_gate::JournalHold::new(lua, true, false)?,
        created_new,
    })
}

#[tokio::test]
async fn discard_and_discard_async_support_remove_if_empty_opt_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let lua = Lua::new();

    // 1. Existing 0-arg discard() and discard_async() leave empty created_new file on disk and return nil.
    let keep_sync = dir.path().join("keep-sync.jsonl");
    let h_keep_sync = new_lua_handle(&lua, SessionFile::create_new(&keep_sync).unwrap(), dir.path(), true).unwrap();
    assert!(h_keep_sync.call_method::<Option<bool>>("discard", ()).unwrap().is_none());
    assert!(keep_sync.exists(), "0-arg discard() must keep file on disk");

    let keep_async = dir.path().join("keep-async.jsonl");
    let h_keep_async = new_lua_handle(&lua, SessionFile::create_new(&keep_async).unwrap(), dir.path(), true).unwrap();
    assert!(h_keep_async.call_async_method::<Option<bool>>("discard_async", ()).await.unwrap().is_none());
    assert!(keep_async.exists(), "0-arg discard_async() must keep file on disk");

    // 2. discard({ remove_if_empty = true }) and discard_async({ remove_if_empty = true })
    //    remove unwritten empty files, lock sidecars, and empty agents run_dir, returning true.
    let child_sync = dir.path().join("agents/r_sync/001-empty.jsonl");
    let h_child_sync = new_lua_handle(&lua, SessionFile::create_new(&child_sync).unwrap(), dir.path(), true).unwrap();
    let opts_sync = lua.create_table().unwrap();
    opts_sync.set("remove_if_empty", true).unwrap();
    assert!(h_child_sync.call_method::<bool>("discard", opts_sync).unwrap());
    assert!(!child_sync.exists());
    assert!(!mare_store::lock_path(&child_sync).exists());
    assert!(!mare_store::commit_path(&child_sync).exists());
    assert!(!child_sync.parent().unwrap().exists());

    let child_async = dir.path().join("agents/r_async/001-empty.jsonl");
    let h_child_async = new_lua_handle(&lua, SessionFile::create_new(&child_async).unwrap(), dir.path(), true).unwrap();
    let opts_async = lua.create_table().unwrap();
    opts_async.set("remove_if_empty", true).unwrap();
    assert!(h_child_async.call_async_method::<bool>("discard_async", opts_async).await.unwrap());
    assert!(!child_async.exists());
    assert!(!mare_store::lock_path(&child_async).exists());
    assert!(!mare_store::commit_path(&child_async).exists());
    assert!(!child_async.parent().unwrap().exists());

    // 3. Non-empty created_new file is preserved, returns false, and closes cleanly.
    let non_empty = dir.path().join("agents/r_nonempty/001-written.jsonl");
    let mut w_non_empty = SessionFile::create_new(&non_empty).unwrap();
    w_non_empty
        .append(&serde_json::json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":"s-ne"}), true)
        .unwrap();
    let h_non_empty = new_lua_handle(&lua, w_non_empty, dir.path(), true).unwrap();
    let opts_ne = lua.create_table().unwrap();
    opts_ne.set("remove_if_empty", true).unwrap();
    assert!(!h_non_empty.call_async_method::<bool>("discard_async", opts_ne).await.unwrap());
    assert!(non_empty.exists(), "non-empty file must never be removed by remove_if_empty");
    SessionFile::open_existing(&non_empty, None).expect("lock must be released after discard_async");

    // 3b. Replaced file on disk returns false and leaves replacement + run_dir untouched.
    for (name, use_async) in [("r_rep_sync", false), ("r_rep_async", true)] {
        let replaced = dir.path().join(format!("agents/{name}/001-replaced.jsonl"));
        let handle = new_lua_handle(&lua, SessionFile::create_new(&replaced).unwrap(), dir.path(), true).unwrap();
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, "foreign-replacement").unwrap();
        let opts_rep = lua.create_table().unwrap();
        opts_rep.set("remove_if_empty", true).unwrap();
        let removed = if use_async {
            handle.call_async_method::<bool>("discard_async", opts_rep).await.unwrap()
        } else {
            handle.call_method::<bool>("discard", opts_rep).unwrap()
        };
        assert!(!removed, "replaced inode must return false");
        assert_eq!(std::fs::read_to_string(&replaced).unwrap(), "foreign-replacement");
        assert!(replaced.parent().unwrap().exists());
    }

    // 4. created_new = false refuses remove_if_empty = true in both sync and async paths.
    let existing_path = dir.path().join("existing-empty.jsonl");
    drop(SessionFile::create_new(&existing_path).unwrap());
    let h_existing =
        new_lua_handle(&lua, SessionFile::open_with(&existing_path, None).unwrap(), dir.path(), false).unwrap();
    let opts_err1 = lua.create_table().unwrap();
    opts_err1.set("remove_if_empty", true).unwrap();
    assert!(h_existing.call_method::<()>("discard", opts_err1).is_err());
    let opts_err2 = lua.create_table().unwrap();
    opts_err2.set("remove_if_empty", true).unwrap();
    assert!(h_existing.call_async_method::<()>("discard_async", opts_err2).await.is_err());
    assert!(existing_path.exists());
    h_existing.call_async_method::<()>("discard_async", ()).await.unwrap();

    crate::blocking::close_and_wait(&lua).await;
    let _ = mare_store::index::close_idle(dir.path());
}
