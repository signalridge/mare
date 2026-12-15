use super::dir::list_dir_entries;
use super::read::read_capped;
use super::write::{WriteOptions, capture_directory_sync_plan, sync_parent_dirs, write_file};

#[test]
fn path_globs_respect_components_and_recursive_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
        local one = assert(mare.fs.compile_path_glob('docs/*.txt', mare.fs.cwd))
        assert(one:matches(mare.fs.cwd .. '/docs/a.txt'))
        assert(not one:matches(mare.fs.cwd .. '/docs/nested/a.txt'))
        assert(not one:matches(mare.fs.cwd .. '/docs2/a.txt'))
        assert(one:overlaps(mare.fs.cwd .. '/docs'))
        assert(not one:overlaps(mare.fs.cwd .. '/src'))
        assert(not one:covers_recursive(mare.fs.cwd .. '/docs'))
        local tree = assert(mare.fs.compile_path_glob('docs/**', mare.fs.cwd))
        assert(tree:matches(mare.fs.cwd .. '/docs/nested/a.txt'))
        assert(tree:covers_recursive(mare.fs.cwd .. '/docs'))
        assert(tree:covers_recursive(mare.fs.cwd .. '/docs/sub'))
        assert(not tree:covers_recursive(mare.fs.cwd .. '/docs2'))
        assert(not mare.fs.compile_path_glob('', mare.fs.cwd))
        assert(not mare.fs.compile_path_glob('docs/[broken', mare.fs.cwd))
        assert(not mare.fs.compile_path_glob('docs/*/../secret', mare.fs.cwd))
        assert(mare.fs.path_within('/ws/docs', '/ws/docs/'))
        assert(mare.fs.path_within('/ws/docs/', '/ws/docs'))
        assert(mare.fs.path_within('/', '/'))
        assert(not mare.fs.path_within('/ws/docs2', '/ws/docs/'))
        "#,
    )
    .exec()
    .unwrap();
}

#[cfg(unix)]
#[test]
fn realpath_rejects_dangling_loops_and_unresolvable_ancestors() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir(ws.join("real")).unwrap();
    std::fs::write(ws.join("file"), "data").unwrap();
    std::os::unix::fs::symlink("missing-target", ws.join("dangling")).unwrap();
    std::os::unix::fs::symlink("loop", ws.join("loop")).unwrap();
    std::os::unix::fs::symlink("real", ws.join("alias")).unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, ws.to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let (valid, missing_leaf, dangling, cycle, not_dir, missing_parent): (String, String, bool, bool, bool, bool) = lua
        .load(
            r#"
            local function rejected(path)
                local ok, result = pcall(mare.fs.realpath, path)
                return not ok or result == nil
            end
            return mare.fs.realpath('alias'), mare.fs.realpath('real/new-file'),
                rejected('dangling/file'), rejected('loop/file'), rejected('file/child'),
                rejected('missing/../real/file')
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(std::path::Path::new(&valid), dunce::canonicalize(ws.join("real")).unwrap());
    assert_eq!(std::path::Path::new(&missing_leaf), dunce::canonicalize(ws.join("real")).unwrap().join("new-file"));
    assert!(dangling && cycle && not_dir && missing_parent, "unresolvable paths must not become allow identities");
}

#[tokio::test]
async fn trust_git_dir_checks_read_policy_for_gitfile_target() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("gitdata/objects")).unwrap();
    std::fs::create_dir_all(ws.join("gitdata/refs")).unwrap();
    std::fs::write(ws.join("gitdata/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(ws.join(".git"), "gitdir: gitdata\n").unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let (found, denied, error): (bool, bool, String) = lua
        .load(
            r#"
            local found = mare.fs.git_dir('.') ~= nil
            mare.proc.sandbox.set_current({ level = 'workspace-write', deny_read = { 'gitdata/HEAD' },
                accept_partial = { 'fs_deny_read' } })
            return found, mare.exec.run({ tool = 'read' }, function()
                local ok, err = pcall(mare.fs.git_dir, '.')
                return not ok, tostring(err)
            end)
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(found && denied && error.contains("denied"), "{found} {denied} {error}");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let gitdir = ws.join(std::ffi::OsString::from_vec(b"git\xffdata".to_vec()));
        match std::fs::create_dir_all(gitdir.join("objects")) {
            Ok(()) => {
                std::fs::create_dir_all(gitdir.join("refs")).unwrap();
                std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            }
            // macOS APFS rejects non-UTF-8 filenames at creation time (EILSEQ); the gitfile
            // target path is still checked and rejected as non-UTF-8 before accessing disk.
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {}
            Err(e) => panic!("failed to create non-UTF-8 gitdir: {e}"),
        }
        std::fs::write(ws.join(".git"), b"gitdir: git\xffdata\n").unwrap();
        let (ok, error): (bool, String) =
            lua.load("local ok, err = pcall(mare.fs.git_dir, '.'); return ok, tostring(err)").eval().unwrap();
        assert!(!ok && error.contains("UTF-8"), "{ok} {error}");
    }
}

#[tokio::test]
async fn git_branch_reads_head_and_enforces_read_policy() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("nested/dir");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(ws.join("gitdata/objects")).unwrap();
    std::fs::create_dir_all(ws.join("gitdata/refs")).unwrap();
    std::fs::write(ws.join("gitdata/HEAD"), "ref: refs/heads/trunk\n").unwrap();
    std::fs::write(ws.join(".git"), "gitdir: gitdata\n").unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (default_branch, nested_branch, denied, error): (Option<String>, Option<String>, bool, String) = lua
        .load(
            r#"
            local default_branch = mare.fs.git_branch()
            local nested_branch = mare.fs.git_branch('nested/dir')
            mare.proc.sandbox.set_current({ level = 'workspace-write', deny_read = { 'gitdata/HEAD' },
                accept_partial = { 'fs_deny_read' } })
            return default_branch, nested_branch, mare.exec.run({ tool = 'read' }, function()
                local ok, err = pcall(mare.fs.git_branch, 'nested/dir')
                return not ok, tostring(err)
            end)
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_eq!(default_branch.as_deref(), Some("trunk"));
    assert_eq!(nested_branch.as_deref(), Some("trunk"));
    assert!(denied && error.contains("denied"), "{denied} {error}");
}

#[tokio::test]
async fn git_branch_resolves_reftable_and_enforces_read_policy() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("rt");
    let init = std::process::Command::new("git")
        .args(["init", "-q", "--ref-format=reftable", "-b", "feat/reftable"])
        .arg(&ws)
        .output();
    let Ok(init) = init else { return };
    if !init.status.success() {
        return;
    }

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (branch, denied, error): (Option<String>, bool, String) = lua
        .load(
            r#"
            local branch = mare.fs.git_branch()
            mare.proc.sandbox.set_current({ level = 'workspace-write', deny_read = { '.git/reftable' },
                accept_partial = { 'fs_deny_read' } })
            return branch, mare.exec.run({ tool = 'read' }, function()
                local ok, err = pcall(mare.fs.git_branch)
                return not ok, tostring(err)
            end)
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_eq!(branch.as_deref(), Some("feat/reftable"));
    assert!(denied && error.contains("denied"), "{denied} {error}");
}

#[tokio::test]
async fn git_branch_reftable_enforces_fine_grained_table_and_restrict_read() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("rt-fine");
    let init = std::process::Command::new("git")
        .args(["init", "-q", "--ref-format=reftable", "-b", "feat/fine"])
        .arg(&ws)
        .output();
    let Ok(init) = init else { return };
    if !init.status.success() {
        let stderr = String::from_utf8_lossy(&init.stderr).to_ascii_lowercase();
        if stderr.contains("unknown option")
            || stderr.contains("invalid reference format")
            || stderr.contains("reftable")
        {
            return;
        }
        panic!("git init --ref-format=reftable failed unexpectedly: {stderr}");
    }

    let table_file = std::fs::read_dir(ws.join(".git/reftable"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(".ref"))
        .expect("reftable repo should contain a .ref table file");
    let deny_target = format!(".git/reftable/{table_file}");

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    mare.set("cwd", ws.to_string_lossy().as_ref()).unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    // Also verify `restrict_read = true` works when the tool cwd is outside `readable` as long as `ws` is readable.
    let script = format!(
        r#"
        mare.proc.sandbox.set_current({{ level = 'read-only', restrict_read = true, readable = {{ {ws:?} }} }})
        local allowed_branch = mare.exec.run({{ tool = 'read', cwd = {other_cwd:?} }}, function()
            return mare.fs.git_branch({ws:?})
        end)
        mare.proc.sandbox.set_current({{
            level = 'workspace-write',
            deny_read = {{ {deny_target:?} }},
            accept_partial = {{ 'fs_deny_read' }},
        }})
        local ok, err = mare.exec.run({{ tool = 'read' }}, function()
            return pcall(mare.fs.git_branch)
        end)
        return allowed_branch, not ok, tostring(err)
        "#,
        ws = ws.to_string_lossy(),
        other_cwd = dir.path().to_string_lossy(),
        deny_target = deny_target,
    );
    let (allowed_branch, denied, error): (Option<String>, bool, String) = lua.load(script).eval_async().await.unwrap();
    assert_eq!(allowed_branch.as_deref(), Some("feat/fine"));
    assert!(denied && error.contains("denied"), "{denied} {error}");
}

#[test]
fn atomic_write_validates_boundary_and_propagates_directory_sync_failure() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let boundary = root.path().join("boundary");
    let objects = boundary.join("objects");
    std::fs::create_dir_all(&objects).unwrap();
    let path = objects.join("image.bin");
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(
        write_file(
            &path,
            b"bytes",
            WriteOptions { atomic: true, sync_boundary: Some(&other), ..Default::default() },
            &None
        )
        .is_err()
    );
    assert!(!path.exists(), "invalid boundary is rejected before writing");
    assert!(
        write_file(
            &path,
            b"bytes",
            WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
            &Some(vec![objects.clone()])
        )
        .is_err()
    );
    // The object directory already exists, possibly created by a concurrent first saver.
    // A write can succeed with execute/write permission while directory fsync cannot open
    // the vouched boundary. Publication must report that real OS error.
    std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o300)).unwrap();
    let result = write_file(
        &path,
        b"complete",
        WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
        &None,
    );
    std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(result.is_err(), "directory sync failure must prevent acknowledgement");
    assert_eq!(std::fs::read(&path).unwrap(), b"complete");
    write_file(
        &path,
        b"retry",
        WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
        &None,
    )
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"retry");
}

#[test]
fn directory_sync_refuses_a_symlink_replaced_after_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(root.join("objects")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let physical = root.join("objects/image.bin");
    std::fs::remove_dir(root.join("objects")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("objects")).unwrap();
    assert!(
        sync_parent_dirs(&physical, &root, &Some(vec![root.clone()])).is_err(),
        "sync must open relative to the controlled root without following a swapped symlink"
    );
}

#[test]
fn captured_directory_sync_plan_never_reopens_a_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let objects = dir.path().join("objects");
    let saved = dir.path().join("saved");
    std::fs::create_dir(&objects).unwrap();
    let plan = capture_directory_sync_plan(&objects.join("image.bin"), dir.path(), &None).unwrap();
    let held = plan.directories[0].1.metadata().unwrap();
    std::fs::rename(&objects, &saved).unwrap();
    std::fs::create_dir(&objects).unwrap();
    assert!(plan.sync().is_err(), "a new directory at the old name cannot stand in for the held publication directory");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(plan.directories[0].1.metadata().unwrap().ino(), held.ino());
}

/// the cap holds at the size check and again while reading: exactly at the cap is fine, a
/// file that is bigger than its stat said (here a FIFO: size 0, then 100 bytes) is refused
#[test]
fn read_capped_checks_the_size_and_the_bytes_read() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f");
    std::fs::write(&f, [b'x'; 64]).unwrap();
    assert_eq!(read_capped(&f, Some(64), "f").unwrap().len(), 64);
    assert!(read_capped(&f, Some(63), "f").unwrap_err().to_string().contains("(too_large)"));
    let fifo = dir.path().join("p");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let e = read_capped(&fifo, Some(64), "p").unwrap_err().to_string();
    assert!(e.contains("not a regular file"), "{e}");
}

#[test]
fn read_window_rejects_fifo_and_enforces_max_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f.txt");
    std::fs::write(&f, b"alpha\nbeta\ngamma\n").unwrap();
    let (lines, total, size, _) = super::read::read_window(&f, 2, 1, Some(32), "f.txt").unwrap();
    assert_eq!(lines, vec!["beta"]);
    assert_eq!(total, 3);
    assert_eq!(size, 17);
    let too_big = super::read::read_window(&f, 1, 10, Some(10), "f.txt").unwrap_err().to_string();
    assert!(too_big.contains("(too_large)"), "{too_big}");
    let fifo = dir.path().join("pipe");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let fifo_err = super::read::read_window(&fifo, 1, 10, None, "pipe").unwrap_err().to_string();
    assert!(fifo_err.contains("not a regular file"), "{fifo_err}");
}

#[test]
fn read_file_capped_rejects_post_stat_growth() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("grow.txt");
    std::fs::write(&f, [b'a'; 10]).unwrap();
    let f_hook = f.clone();
    super::testing::set_read_capped_after_stat_hook(move || {
        use std::io::Write;
        let mut w = std::fs::OpenOptions::new().append(true).open(&f_hook).unwrap();
        w.write_all(&[b'b'; 20]).unwrap();
    });
    let err = read_capped(&f, Some(16), "grow.txt").unwrap_err().to_string();
    assert!(err.contains("the content exceeds") && err.contains("(too_large)"), "{err}");
}

#[test]
fn list_dir_entries_strict_surfaces_missing_and_unreadable_dirs() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(list_dir_entries(&empty, None, true).unwrap(), vec![]);

    let missing = dir.path().join("missing");
    assert!(list_dir_entries(&missing, None, false).unwrap().is_empty());
    assert_eq!(list_dir_entries(&missing, None, true).unwrap_err().kind(), std::io::ErrorKind::NotFound);

    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("a.txt"), "hi").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let non_strict = list_dir_entries(&locked, None, false);
    let strict = list_dir_entries(&locked, None, true);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(non_strict.unwrap().is_empty());
    assert_eq!(strict.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn anchored_root_rejects_symlinks_under_symlinked_ancestor_and_allows_normal_beneath_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let real_home = dir.path().join("real_home");
    let alias_home = dir.path().join("alias_home");
    let state_dir = real_home.join("state");
    let inside_target = state_dir.join("inside_target");
    std::fs::create_dir_all(&inside_target).unwrap();
    std::os::unix::fs::symlink(&real_home, &alias_home).unwrap();

    let alias_state = alias_home.join("state");
    let q_link = state_dir.join("quarantine");
    std::os::unix::fs::symlink(&inside_target, &q_link).unwrap();

    let err = write_file(
        &alias_state.join("quarantine/entry.jsonl"),
        b"data\n",
        WriteOptions { append: true, mode: Some(0o600), anchored_root: Some(&alias_state), ..Default::default() },
        &None,
    )
    .unwrap_err();
    assert!(
        matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::EXDEV))
            || err.kind() == std::io::ErrorKind::PermissionDenied,
        "unexpected error for symlinked quarantine under symlinked MARE_HOME: {err:?}"
    );
    assert_eq!(std::fs::read_dir(&inside_target).unwrap().count(), 0);

    // Outside root via `..` must also be rejected.
    let escape_err = write_file(
        &alias_state.join("../escaped.jsonl"),
        b"data\n",
        WriteOptions { append: true, mode: Some(0o600), anchored_root: Some(&alias_state), ..Default::default() },
        &None,
    )
    .unwrap_err();
    assert_eq!(escape_err.kind(), std::io::ErrorKind::PermissionDenied);

    // Explicit root itself being a symlink (e.g. MARE_HOME/state -> outside) must be rejected (O_NOFOLLOW).
    let symlink_root = dir.path().join("symlink_state_home/state");
    let outside_root = dir.path().join("outside_root");
    std::fs::create_dir_all(symlink_root.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&outside_root).unwrap();
    std::os::unix::fs::symlink(&outside_root, &symlink_root).unwrap();
    let root_link_err = write_file(
        &symlink_root.join("quarantine/entry.jsonl"),
        b"data\n",
        WriteOptions { append: true, mode: Some(0o600), anchored_root: Some(&symlink_root), ..Default::default() },
        &None,
    )
    .unwrap_err();
    assert!(
        matches!(root_link_err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR))
            || root_link_err.kind() == std::io::ErrorKind::PermissionDenied,
        "expected symlinked explicit root to be rejected, got: {root_link_err:?}"
    );
    assert_eq!(std::fs::read_dir(&outside_root).unwrap().count(), 0);

    // Normal workspace write through a workspace-internal directory symlink (like file_guard new-file
    // create with atomic + create_new) and through a file symlink must still succeed (0908 #11).
    let ws = dir.path().join("ws");
    let ws_real = ws.join("real_sub");
    std::fs::create_dir_all(&ws_real).unwrap();
    std::os::unix::fs::symlink(&ws_real, ws.join("link_sub")).unwrap();
    let ws_canonical = dunce::canonicalize(&ws).unwrap();
    write_file(
        &ws.join("link_sub/new.txt"),
        b"hello",
        WriteOptions { atomic: true, create_new: true, ..Default::default() },
        &Some(vec![ws_canonical.clone()]),
    )
    .unwrap();
    assert_eq!(std::fs::read(ws_real.join("new.txt")).unwrap(), b"hello");

    let file_link = ws.join("link_file.txt");
    std::os::unix::fs::symlink(ws_real.join("new.txt"), &file_link).unwrap();
    write_file(&file_link, b"updated", WriteOptions { atomic: true, ..Default::default() }, &Some(vec![ws_canonical]))
        .unwrap();
    assert_eq!(std::fs::read(ws_real.join("new.txt")).unwrap(), b"updated");
}

#[tokio::test]
async fn controlled_write_symlink_swap_to_git_after_policy_check_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let ws_real = ws.join("real_sub");
    let ws_git = ws.join(".git");
    std::fs::create_dir_all(&ws_real).unwrap();
    std::fs::create_dir_all(&ws_git).unwrap();
    let git_config = ws_git.join("config");
    std::fs::write(&git_config, b"original-git-config").unwrap();

    let sub_link = ws.join("sub");
    std::os::unix::fs::symlink(&ws_real, &sub_link).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let swapped_link = sub_link.clone();
    let swapped_git = ws_git.clone();
    super::lua_api::before_controlled_write(&lua, move |_| {
        std::fs::remove_file(&swapped_link)?;
        std::os::unix::fs::symlink(&swapped_git, &swapped_link)?;
        Ok(())
    });

    let (ok, err): (mlua::Value, Option<String>) = lua
        .load(
            r#"
            mare.proc.sandbox.set_current({ level = 'workspace-write' })
            return mare.exec.run({ tool = 'write' }, function()
                return mare.fs.write('sub/config', 'pwned')
            end)
        "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert!(matches!(ok, mlua::Value::Nil), "expected write to be denied, got: {ok:?}");
    let err = err.expect("expected denial error message");
    assert!(
        err.contains("denied") || err.contains("Permission denied") || err.contains("sandbox"),
        "expected policy denial error, got: {err}"
    );
    assert_eq!(std::fs::read(&git_config).unwrap(), b"original-git-config");
}

#[tokio::test]
async fn controlled_write_symlink_swap_to_missing_mare_does_not_create_dir() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let ws_real = ws.join("real_sub");
    let ws_mare = ws.join(".mare");
    std::fs::create_dir_all(&ws_real).unwrap();

    let sub_link = ws.join("sub");
    std::os::unix::fs::symlink(&ws_real, &sub_link).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let swapped_link = sub_link.clone();
    let swapped_mare = ws_mare.clone();
    super::lua_api::before_controlled_write(&lua, move |_| {
        std::fs::remove_file(&swapped_link)?;
        std::os::unix::fs::symlink(&swapped_mare, &swapped_link)?;
        Ok(())
    });

    let (ok, err): (mlua::Value, Option<String>) = lua
        .load(
            r#"
            mare.proc.sandbox.set_current({ level = 'workspace-write' })
            return mare.exec.run({ tool = 'write' }, function()
                return mare.fs.write('sub/init.lua', 'pwned')
            end)
        "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert!(matches!(ok, mlua::Value::Nil), "expected write to be denied, got: {ok:?}");
    assert!(err.is_some(), "expected denial error message");
    assert!(!ws_mare.exists(), ".mare directory must not be created");
}

fn workspace_write_policy(ws: &std::path::Path) -> crate::ossandbox::Policy {
    let lua = mlua::Lua::new();
    let spec = lua.create_table().unwrap();
    spec.set("level", "workspace-write").unwrap();
    crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(spec), ws).unwrap().unwrap()
}

#[test]
fn symlink_swap_between_resolve_and_anchor_does_not_mkdir_mare() {
    use super::write::{WriteSeamPoint, set_write_seam};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    let ws_mare = ws.join(".mare");
    std::fs::create_dir_all(&sub).unwrap();
    let mut policy = workspace_write_policy(&ws);
    policy.writable = vec![crate::ossandbox::resolve(&ws).unwrap()];

    let swap_sub = sub.clone();
    let swap_mare = ws_mare.clone();
    set_write_seam(WriteSeamPoint::BeforeAnchor, move || {
        std::fs::remove_dir(&swap_sub)?;
        std::os::unix::fs::symlink(&swap_mare, &swap_sub)?;
        Ok(())
    });

    let err = write_file(
        &sub.join("deep/init.lua"),
        b"pwned",
        WriteOptions { policy: Some(&policy), ..Default::default() },
        &None,
    )
    .unwrap_err();
    assert!(!ws_mare.exists(), ".mare directory must not be created on mid-write swap (err: {err:?})");
}

#[test]
fn post_open_policy_recheck_blocks_directory_renamed_to_git() {
    use super::write::{WriteSeamPoint, set_write_seam};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    let ws_git = ws.join(".git");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("config"), b"original").unwrap();
    let mut policy = workspace_write_policy(&ws);
    policy.writable = vec![crate::ossandbox::resolve(&ws).unwrap()];

    let from = sub.clone();
    let to = ws_git.clone();
    set_write_seam(WriteSeamPoint::AfterOpenDirBeforeResolve, move || std::fs::rename(&from, &to));

    let err =
        write_file(&sub.join("config"), b"pwned", WriteOptions { policy: Some(&policy), ..Default::default() }, &None)
            .unwrap_err();
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/proc/self/fd").is_dir() {
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "expected PermissionDenied, got: {err:?}");
    } else {
        assert!(
            matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied),
            "expected NotFound or PermissionDenied without /proc/self/fd, got: {err:?}"
        );
    }
    #[cfg(not(target_os = "linux"))]
    assert!(
        matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied),
        "expected NotFound or PermissionDenied on non-Linux, got: {err:?}"
    );
    assert_eq!(std::fs::read(ws_git.join("config")).unwrap(), b"original");
}

#[test]
fn post_check_write_uses_opened_dir_fd_without_following_swapped_symlink() {
    use super::write::{WriteSeamPoint, set_write_seam};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    let sub_old = ws.join("sub_old");
    let ws_git = ws.join(".git");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&ws_git).unwrap();
    std::fs::write(ws_git.join("config"), b"original-git").unwrap();
    let mut policy = workspace_write_policy(&ws);
    policy.writable = vec![crate::ossandbox::resolve(&ws).unwrap()];

    // 1. Swap parent dir `sub` to a symlink pointing to `.git` after the post-open policy check:
    //    the write must still go to the already-opened directory fd (`sub_old`), never `.git`.
    let swap_sub = sub.clone();
    let move_to = sub_old.clone();
    let target_git = ws_git.clone();
    set_write_seam(WriteSeamPoint::AfterPostOpenCheckBeforeWrite, move || {
        std::fs::rename(&swap_sub, &move_to)?;
        std::os::unix::fs::symlink(&target_git, &swap_sub)?;
        Ok(())
    });
    write_file(&sub.join("config"), b"safe-write", WriteOptions { policy: Some(&policy), ..Default::default() }, &None)
        .unwrap();
    assert_eq!(std::fs::read(ws_git.join("config")).unwrap(), b"original-git");
    assert_eq!(std::fs::read(sub_old.join("config")).unwrap(), b"safe-write");

    // 2. Swap the leaf file itself to a symlink pointing to `.git/config` after the post-open
    //    policy check: O_NOFOLLOW / RESOLVE_NO_SYMLINKS must refuse with ELOOP.
    let sub2 = ws.join("sub2");
    std::fs::create_dir_all(&sub2).unwrap();
    let leaf = sub2.join("config");
    let leaf_clone = leaf.clone();
    let git_cfg = ws_git.join("config");
    set_write_seam(WriteSeamPoint::AfterPostOpenCheckBeforeWrite, move || {
        std::os::unix::fs::symlink(&git_cfg, &leaf_clone)
    });
    let err =
        write_file(&leaf, b"pwned", WriteOptions { policy: Some(&policy), ..Default::default() }, &None).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "expected ELOOP on leaf symlink swap, got: {err:?}");
    assert_eq!(std::fs::read(ws_git.join("config")).unwrap(), b"original-git");
}

#[test]
fn anchored_mkdir_remove_and_rename_refuse_protected_and_symlink_escapes() {
    use super::write::{anchored_mkdir_all, anchored_remove, anchored_rename};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    let ws_git = ws.join(".git");
    std::fs::create_dir_all(&ws_git).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws_git.join("config"), b"keep").unwrap();
    std::fs::write(outside.join("secret"), b"secret").unwrap();
    let mut policy = workspace_write_policy(&ws);
    policy.writable = vec![crate::ossandbox::resolve(&ws).unwrap()];

    // Valid mkdir/rename/remove inside workspace succeeds.
    anchored_mkdir_all(&ws.join("a/b"), Some(&policy)).unwrap();
    std::fs::write(ws.join("a/b/f.txt"), b"hello").unwrap();
    anchored_rename(&ws.join("a/b/f.txt"), &ws.join("a/g.txt"), Some(&policy)).unwrap();
    assert_eq!(std::fs::read(ws.join("a/g.txt")).unwrap(), b"hello");
    anchored_remove(&ws.join("a"), true, Some(&policy)).unwrap();
    assert!(!ws.join("a").exists());

    // Symlink intermediate directory to outside or .git is refused.
    std::os::unix::fs::symlink(&outside, ws.join("out_link")).unwrap();
    let err = anchored_mkdir_all(&ws.join("out_link/nested"), Some(&policy)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");
    let err = anchored_remove(&ws.join("out_link/secret"), false, Some(&policy)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");
    assert!(outside.join("secret").exists());
    let err = anchored_rename(&ws.join("out_link/secret"), &ws.join("stolen"), Some(&policy)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");

    // Protected `.git` cannot be modified or removed.
    let err = anchored_remove(&ws_git.join("config"), false, Some(&policy)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");
    assert_eq!(std::fs::read(ws_git.join("config")).unwrap(), b"keep");

    // open_regular_nonblocking rejects FIFOs cleanly without blocking.
    let fifo = ws.join("fifo");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let err = super::read::open_regular_nonblocking(&fifo, "fifo").unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
}

#[test]
fn strict_list_preserves_path_resolution_errors_instead_of_masking_as_denied() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("ok.txt"), "ok").unwrap();
    // Symlink loop triggers realpath resolution failure (InvalidInput: too many symbolic links).
    std::os::unix::fs::symlink(ws.join("loop_b"), ws.join("loop_a")).unwrap();
    std::os::unix::fs::symlink(ws.join("loop_a"), ws.join("loop_b")).unwrap();

    // Non-strict omits the broken entry and succeeds.
    let non_strict = list_dir_entries(&ws, None, false).unwrap();
    assert_eq!(non_strict, vec![("ok.txt".to_string(), super::dir::EntryKind::File)]);

    // Strict must surface the genuine path-resolution error, NOT PermissionDenied ("read_dir blocked by policy").
    let strict_err = list_dir_entries(&ws, None, true).unwrap_err();
    assert_ne!(
        strict_err.kind(),
        std::io::ErrorKind::PermissionDenied,
        "symlink-loop resolution error must not be rewritten as PermissionDenied: {strict_err:?}"
    );
    assert!(
        !strict_err.to_string().contains("read_dir blocked by policy"),
        "symlink-loop error must not claim policy denial: {strict_err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn typed_fs_failures_distinguish_filenames_os_eacces_policy_growth_and_utf8() {
    use std::os::unix::fs::PermissionsExt;

    let non_root = unsafe { libc::geteuid() } != 0;
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "outside-secret").unwrap();
    std::fs::write(ws.join("existing.txt"), "keep").unwrap();
    std::fs::write(ws.join("big.txt"), vec![b'x'; 32]).unwrap();
    std::fs::write(ws.join("bad_utf8.bin"), b"ok\n\xff\xfe\n").unwrap();
    std::fs::write(ws.join("grow.txt"), [b'a'; 8]).unwrap();

    struct RestoreMode(std::path::PathBuf, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    // Native EACCES inside workspace (including a filename literally containing "sandbox:").
    let eacces_file = ws.join("sandbox:locked.txt");
    std::fs::write(&eacces_file, "secret-perms").unwrap();
    std::fs::set_permissions(&eacces_file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _g1 = RestoreMode(eacces_file.clone(), 0o644);
    let locked_dir = ws.join("locked_dir");
    std::fs::create_dir_all(&locked_dir).unwrap();
    std::fs::write(locked_dir.join("sandbox:stat.txt"), "secret-stat").unwrap();
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _g2 = RestoreMode(locked_dir.clone(), 0o755);

    // Path that is BOTH chmod 0o000 AND explicitly in deny_read: policy must win over EACCES.
    let deny_locked = ws.join("deny_locked");
    std::fs::create_dir_all(&deny_locked).unwrap();
    std::fs::write(deny_locked.join("secret.txt"), "deny-and-eacces").unwrap();
    std::fs::set_permissions(&deny_locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _g3 = RestoreMode(deny_locked.clone(), 0o755);

    // Directories for strict/non-strict x no_follow x filter_denied matrix (separate dirs so
    // filesystem entry iteration order is deterministic).
    let matrix_deny_dir = ws.join("matrix_deny_dir");
    std::fs::create_dir_all(&matrix_deny_dir).unwrap();
    std::fs::write(matrix_deny_dir.join("visible.txt"), "ok").unwrap();
    std::fs::write(matrix_deny_dir.join("denied.txt"), "secret").unwrap();

    let matrix_loop_dir = ws.join("matrix_loop_dir");
    std::fs::create_dir_all(&matrix_loop_dir).unwrap();
    std::fs::write(matrix_loop_dir.join("visible.txt"), "ok").unwrap();
    std::os::unix::fs::symlink(matrix_loop_dir.join("b_loop"), matrix_loop_dir.join("a_loop")).unwrap();
    std::os::unix::fs::symlink(matrix_loop_dir.join("a_loop"), matrix_loop_dir.join("b_loop")).unwrap();

    // FIFO whose filename literally contains "(too_large)" and one containing "sandbox:".
    let fifo_too_large = ws.join("pipe(too_large).fifo");
    let c1 = std::ffi::CString::new(fifo_too_large.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c1.as_ptr(), 0o600) }, 0);
    let fifo_sandbox = ws.join("sandbox:pipe.fifo");
    let c2 = std::ffi::CString::new(fifo_sandbox.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c2.as_ptr(), 0o600) }, 0);

    // Symlink loop in a subdir for strict list.
    let loop_dir = ws.join("loop_dir");
    std::fs::create_dir_all(&loop_dir).unwrap();
    std::fs::write(loop_dir.join("good.txt"), "hi").unwrap();
    std::os::unix::fs::symlink(loop_dir.join("b"), loop_dir.join("a")).unwrap();
    std::os::unix::fs::symlink(loop_dir.join("a"), loop_dir.join("b")).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("OUTSIDE", outside.join("secret.txt").to_string_lossy().into_owned()).unwrap();

    // Growth-during-read triggers TooLarge (scoped to this Lua VM, safe across threads).
    let grow_path = ws.join("grow.txt");
    super::testing::set_read_capped_after_stat_hook_for_lua(&lua, move || {
        use std::io::Write;
        let mut w = std::fs::OpenOptions::new().append(true).open(&grow_path).unwrap();
        w.write_all(&[b'b'; 32]).unwrap();
    });

    let res: mlua::Table = lua
        .load(
            r#"
            local out = {}
            local function rec(tag, ok_v, err, kind)
                out[tag] = { v = ok_v, err = err, kind = kind }
            end
            rec("missing_too_large", mare.fs.read("missing(too_large).txt"))
            rec("fifo_too_large", mare.fs.read("pipe(too_large).fifo"))
            rec("fifo_sandbox", mare.fs.read("sandbox:pipe.fifo"))
            rec("eacces_sandbox", mare.fs.read("sandbox:locked.txt"))
            rec("read_too_large", mare.fs.read("big.txt", { max_bytes = 8 }))
            rec("grow_too_large", mare.fs.read("grow.txt", { max_bytes = 16 }))
            rec("win_too_large", mare.fs.read_window("big.txt", { max_bytes = 8 }))
            rec("win_not_text", mare.fs.read_window("bad_utf8.bin"))
            rec("win_eacces", mare.fs.read_window("sandbox:locked.txt"))
            rec("create_new_plain", mare.fs.write("existing.txt", "x", { create_new = true }))
            rec("create_new_atomic", mare.fs.write("existing.txt", "x", { create_new = true, atomic = true }))
            rec("write_ro_policy", mare.fs.write("new.txt", "x", { policies = { { level = "read-only" } } }))
            rec("stat_missing_strict", mare.fs.stat("missing(too_large).txt", { strict = true }))
            rec("stat_eacces_strict", mare.fs.stat("locked_dir/sandbox:stat.txt", { strict = true }))
            rec("stat_policy_strict", mare.fs.stat("big.txt", { strict = true, policies = { { level = "read-only", restrict_read = true, deny_read = { "big.txt" } } } }))
            rec("list_loop_strict", mare.fs.list("loop_dir", { strict = true }))
            rec("list_missing_strict", mare.fs.list("missing_dir", { strict = true }))
            rec("list_loop_nonstrict", mare.fs.list("loop_dir"))

            -- Directory listing matrix (strict/non-strict x no_follow x filter_denied)
            local deny_pol = { { level = "workspace-write", deny_read = { "matrix_deny_dir/denied.txt" } } }
            rec("matrix_strict_follow", mare.fs.list("matrix_deny_dir", { strict = true, no_follow = false, filter_denied = false, policies = deny_pol }))
            rec("matrix_strict_nofollow", mare.fs.list("matrix_deny_dir", { strict = true, no_follow = true, filter_denied = false, policies = deny_pol }))
            rec("matrix_strict_filter_nofollow", mare.fs.list("matrix_loop_dir", { strict = true, no_follow = true, filter_denied = true, policies = deny_pol }))
            local filtered_deny_list = mare.fs.list("matrix_deny_dir", { strict = true, no_follow = true, filter_denied = true, policies = deny_pol })
            out.matrix_filtered_deny_len = #filtered_deny_list
            local ns_loop = mare.fs.list("matrix_loop_dir", { strict = false, no_follow = true, filter_denied = true, policies = deny_pol })
            out.matrix_nonstrict_len = #ns_loop

            mare.proc.sandbox.set_current({ level = "workspace-write", exclude_slash_tmp = true, exclude_tmpdir_env_var = true, restrict_read = true, deny_read = { "deny_locked" }, accept_partial = { "fs_deny_read" } })
            mare.exec.run({ tool = "read" }, function()
                rec("exec_stat_strict", mare.fs.stat(OUTSIDE, { strict = true }))
                local ok_pcall, err_pcall = pcall(mare.fs.read, OUTSIDE)
                out.exec_read_pcall = { ok = ok_pcall, err = tostring(err_pcall) }
                -- Active exec_ctx: genuine EACCES / ELOOP / ENOTDIR in workspace must return io_failed,
                -- NOT policy denial; deny_read + 0o000 must still raise denied without leaking EACCES.
                rec("exec_eacces_read", mare.fs.read("locked_dir/sandbox:stat.txt"))
                rec("exec_eacces_win", mare.fs.read_window("locked_dir/sandbox:stat.txt"))
                rec("exec_eacces_stat", mare.fs.stat("locked_dir/sandbox:stat.txt", { strict = true }))
                rec("exec_eloop_read", mare.fs.read("loop_dir/a"))
                rec("exec_eloop_stat", mare.fs.stat("loop_dir/a", { strict = true }))
                rec("exec_enotdir_read", mare.fs.read("existing.txt/child"))
                local ok_dl, err_dl = pcall(mare.fs.read, "deny_locked/secret.txt")
                out.exec_deny_locked_pcall = { ok = ok_dl, err = tostring(err_dl) }
                rec("exec_deny_locked_stat", mare.fs.stat("deny_locked/secret.txt", { strict = true }))
            end)
            return out
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    let _ = std::fs::set_permissions(&eacces_file, std::fs::Permissions::from_mode(0o644));
    let _ = std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755));
    let _ = std::fs::set_permissions(&deny_locked, std::fs::Permissions::from_mode(0o755));

    let kind_of = |tag: &str| -> String {
        let entry: mlua::Table = res.get(tag).unwrap();
        entry.get::<Option<String>>("kind").unwrap().unwrap_or_else(|| {
            let err: Option<String> = entry.get("err").unwrap();
            panic!("{tag} missing kind (err={err:?})")
        })
    };

    assert_eq!(kind_of("missing_too_large"), "not_found");
    assert_eq!(kind_of("fifo_too_large"), "io_failed");
    assert_eq!(kind_of("fifo_sandbox"), "io_failed");
    if non_root {
        assert_eq!(kind_of("eacces_sandbox"), "io_failed");
        assert_eq!(kind_of("win_eacces"), "io_failed");
        assert_eq!(kind_of("stat_eacces_strict"), "io_failed");
        assert_eq!(kind_of("exec_eacces_read"), "io_failed");
        assert_eq!(kind_of("exec_eacces_win"), "io_failed");
        assert_eq!(kind_of("exec_eacces_stat"), "io_failed");
    }
    assert_eq!(kind_of("read_too_large"), "too_large");
    assert_eq!(kind_of("grow_too_large"), "too_large");
    assert_eq!(kind_of("win_too_large"), "too_large");
    assert_eq!(kind_of("win_not_text"), "not_text");
    assert_eq!(kind_of("create_new_plain"), "already_exists");
    assert_eq!(kind_of("create_new_atomic"), "already_exists");
    assert_eq!(kind_of("write_ro_policy"), "denied");
    assert_eq!(kind_of("stat_missing_strict"), "not_found");
    assert_eq!(kind_of("stat_policy_strict"), "denied");
    assert_eq!(kind_of("list_loop_strict"), "io_failed");
    assert_eq!(kind_of("list_missing_strict"), "not_found");
    assert_eq!(kind_of("matrix_strict_follow"), "denied");
    assert_eq!(kind_of("matrix_strict_nofollow"), "denied");
    assert_eq!(kind_of("matrix_strict_filter_nofollow"), "io_failed");
    assert_eq!(res.get::<usize>("matrix_filtered_deny_len").unwrap(), 1);
    assert_eq!(res.get::<usize>("matrix_nonstrict_len").unwrap(), 1);
    assert_eq!(kind_of("exec_stat_strict"), "denied");
    assert_eq!(kind_of("exec_eloop_read"), "io_failed");
    assert_eq!(kind_of("exec_eloop_stat"), "io_failed");
    assert_eq!(kind_of("exec_enotdir_read"), "io_failed");
    assert_eq!(kind_of("exec_deny_locked_stat"), "denied");

    let non_strict: mlua::Table = res.get("list_loop_nonstrict").unwrap();
    let list_v: mlua::Table = non_strict.get("v").unwrap();
    assert_eq!(list_v.len().unwrap(), 1);
    let exec_pcall: mlua::Table = res.get("exec_read_pcall").unwrap();
    assert!(!exec_pcall.get::<bool>("ok").unwrap());
    let exec_dl: mlua::Table = res.get("exec_deny_locked_pcall").unwrap();
    assert!(!exec_dl.get::<bool>("ok").unwrap());
    assert!(
        exec_dl.get::<String>("err").unwrap().contains("denied"),
        "deny_read + 0o000 must raise denied: {:?}",
        exec_dl.get::<String>("err")
    );

    // Identical messages with different FsErrorKind, and same FsErrorKind with different messages.
    let same_msg_denied = super::FsFailure::denied("ambiguous detail (too_large) sandbox:");
    let same_msg_io = super::FsFailure::io_failed("ambiguous detail (too_large) sandbox:");
    let diff_msg_io = super::FsFailure::io_failed("totally different message");
    let to_tuple = |f: &super::FsFailure| -> (Option<String>, String, String) {
        use mlua::FromLua;
        let mut it = super::lua_api::fs_failure_tuple(&lua, f).unwrap().into_iter();
        let v = it.next().unwrap();
        let msg = it.next().unwrap();
        let kind = it.next().unwrap();
        let v_opt = if v.is_nil() { None } else { Some(String::from_lua(v, &lua).unwrap()) };
        (v_opt, String::from_lua(msg, &lua).unwrap(), String::from_lua(kind, &lua).unwrap())
    };
    assert_eq!(
        to_tuple(&same_msg_denied),
        (None, "ambiguous detail (too_large) sandbox:".to_string(), "denied".to_string())
    );
    assert_eq!(
        to_tuple(&same_msg_io),
        (None, "ambiguous detail (too_large) sandbox:".to_string(), "io_failed".to_string())
    );
    assert_eq!(to_tuple(&diff_msg_io), (None, "totally different message".to_string(), "io_failed".to_string()));
}

#[cfg(unix)]
#[tokio::test]
async fn combined_exec_ctx_and_explicit_policies_preserve_denial_vs_eacces() {
    use std::os::unix::fs::PermissionsExt;

    let non_root = unsafe { libc::geteuid() } != 0;
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();

    let explicit_denied_dir = ws.join("explicit_denied_locked");
    let exec_denied_dir = ws.join("exec_denied_locked");
    let open_locked_dir = ws.join("open_locked");
    for d in [&explicit_denied_dir, &exec_denied_dir, &open_locked_dir] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("secret.txt"), "top-secret").unwrap();
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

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
            local function rec(tag, ok, err, kind)
                out[tag] = { ok = ok ~= nil, err = err, kind = kind }
            end
            mare.proc.sandbox.set_current({
                level = "workspace-write",
                exclude_slash_tmp = true,
                exclude_tmpdir_env_var = true,
                restrict_read = true,
                deny_read = { "exec_denied_locked" },
                accept_partial = { "fs_deny_read" },
            })
            mare.exec.run({ tool = "read" }, function()
                local explicit_pol = { { level = "workspace-write", deny_read = { "explicit_denied_locked" } } }
                local permissive_pol = { { level = "workspace-write" } }

                -- Permissive exec_ctx + restrictive explicit opts.policies on chmod 0o000 -> "denied", NOT "io_failed".
                rec("exp_read", mare.fs.read("explicit_denied_locked/secret.txt", { policies = explicit_pol }))
                rec("exp_win", mare.fs.read_window("explicit_denied_locked/secret.txt", { policies = explicit_pol }))
                rec("exp_stat", mare.fs.stat("explicit_denied_locked/secret.txt", { strict = true, policies = explicit_pol }))
                rec("exp_list", mare.fs.list("explicit_denied_locked", { strict = true, policies = explicit_pol }))

                -- Restrictive exec_ctx + permissive explicit opts.policies on chmod 0o000 -> raises "denied".
                local ok_r, err_r = pcall(mare.fs.read, "exec_denied_locked/secret.txt", { policies = permissive_pol })
                out.exec_read = { ok = ok_r, err = tostring(err_r) }
                local ok_w, err_w = pcall(mare.fs.read_window, "exec_denied_locked/secret.txt", { policies = permissive_pol })
                out.exec_win = { ok = ok_w, err = tostring(err_w) }
                local ok_l, err_l = pcall(mare.fs.list, "exec_denied_locked", { strict = true, policies = permissive_pol })
                out.exec_list = { ok = ok_l, err = tostring(err_l) }
                rec("exec_stat", mare.fs.stat("exec_denied_locked/secret.txt", { strict = true, policies = permissive_pol }))

                -- Both permissive on chmod 0o000 -> genuine EACCES -> "io_failed".
                rec("open_read", mare.fs.read("open_locked/secret.txt", { policies = permissive_pol }))
                rec("open_win", mare.fs.read_window("open_locked/secret.txt", { policies = permissive_pol }))
                rec("open_stat", mare.fs.stat("open_locked/secret.txt", { strict = true, policies = permissive_pol }))
                rec("open_list", mare.fs.list("open_locked", { strict = true, policies = permissive_pol }))
            end)
            return out
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    for d in [&explicit_denied_dir, &exec_denied_dir, &open_locked_dir] {
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755));
    }

    for tag in ["exp_read", "exp_win", "exp_stat", "exp_list", "exec_stat"] {
        let row: mlua::Table = res.get(tag).unwrap();
        assert!(!row.get::<bool>("ok").unwrap(), "{tag}");
        assert_eq!(row.get::<String>("kind").unwrap(), "denied", "{tag}");
    }
    for tag in ["exec_read", "exec_win", "exec_list"] {
        let row: mlua::Table = res.get(tag).unwrap();
        assert!(!row.get::<bool>("ok").unwrap(), "{tag}");
        assert!(row.get::<String>("err").unwrap().contains("denied"), "{tag}: {:?}", row.get::<String>("err"));
    }
    if non_root {
        for tag in ["open_read", "open_win", "open_stat", "open_list"] {
            let row: mlua::Table = res.get(tag).unwrap();
            assert!(!row.get::<bool>("ok").unwrap(), "{tag}");
            assert_eq!(row.get::<String>("kind").unwrap(), "io_failed", "{tag}");
        }
    }
}

#[tokio::test]
async fn dangling_symlink_listing_preserves_allowed_and_rejects_denied_under_policies() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();
    let sub = ws.join("sub");
    let denied_dir = ws.join("denied_dir");
    let outside = ws.join("outside_missing");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&denied_dir).unwrap();
    std::fs::write(sub.join("ok.txt"), "ok").unwrap();

    // Allowed dangling symlinks pointing within `sub` (direct & chained `a -> b -> missing` &
    // intermediate dangling dir `c -> missing_dir/leaf`), plus denied dangling symlinks pointing
    // into `denied_dir` or outside allowed `readable` roots.
    std::os::unix::fs::symlink("missing_in_sub.txt", sub.join("dangling_ok")).unwrap();
    std::os::unix::fs::symlink("dangling_ok", sub.join("dangling_chain_ok")).unwrap();
    std::os::unix::fs::symlink("missing_sub_dir", sub.join("dangling_dir")).unwrap();
    std::os::unix::fs::symlink("dangling_dir/leaf.txt", sub.join("dangling_via_dir_ok")).unwrap();
    std::os::unix::fs::symlink(denied_dir.join("missing_secret.txt"), sub.join("dangling_denied")).unwrap();
    std::os::unix::fs::symlink("dangling_denied", sub.join("dangling_chain_denied")).unwrap();
    std::os::unix::fs::symlink(&outside, sub.join("dangling_outside")).unwrap();
    std::os::unix::fs::symlink("dangling_outside", sub.join("dangling_chain_outside")).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let sub_str = sub.to_string_lossy().into_owned();
    let denied_str = denied_dir.to_string_lossy().into_owned();
    let res: mlua::Table = lua
        .load(format!(
            r#"
            local out = {{}}
            local function collect(list)
                local m = {{}}
                if list then
                    for _, e in ipairs(list) do m[e.name] = e.kind end
                end
                return m
            end

            -- 1. `deny_read` alone (restrict_read = false): `dangling_outside` remains allowed,
            --    while `dangling_denied` and `dangling_chain_denied` are denied.
            local pol_deny_only = {{ {{ level = "read-only", restrict_read = false, deny_read = {{ {denied_str:?} }} }} }}
            local d_flt, d_err, d_kind = mare.fs.list("sub", {{ strict = true, filter_denied = true, policies = pol_deny_only }})
            out.deny_only_ok = d_flt ~= nil
            out.deny_only_err = d_err
            out.deny_only_kind = d_kind
            out.deny_only_names = collect(d_flt)
            local d_uf, _, d_uf_kind = mare.fs.list("sub", {{ strict = true, filter_denied = false, policies = pol_deny_only }})
            out.deny_only_uf_ok = d_uf ~= nil
            out.deny_only_uf_kind = d_uf_kind

            -- 2. `restrict_read` alone (no `deny_read`): both `denied_dir` and `outside` targets
            --    are rejected because neither falls inside `readable = {{ sub }}`.
            local pol_restrict_only = {{ {{ level = "read-only", restrict_read = true, readable = {{ {sub_str:?} }} }} }}
            local r_flt, r_err, r_kind = mare.fs.list("sub", {{ strict = true, filter_denied = true, policies = pol_restrict_only }})
            out.restrict_only_ok = r_flt ~= nil
            out.restrict_only_err = r_err
            out.restrict_only_kind = r_kind
            out.restrict_only_names = collect(r_flt)
            local r_uf, _, r_uf_kind = mare.fs.list("sub", {{ strict = true, filter_denied = false, policies = pol_restrict_only }})
            out.restrict_only_uf_ok = r_uf ~= nil
            out.restrict_only_uf_kind = r_uf_kind

            -- 3. Combined `restrict_read` + `deny_read`.
            local pol_allow_sub = {{ {{ level = "read-only", restrict_read = true, readable = {{ {sub_str:?} }}, deny_read = {{ {denied_str:?} }} }} }}
            local filtered, f_err, f_kind = mare.fs.list("sub", {{ strict = true, filter_denied = true, policies = pol_allow_sub }})
            out.filtered_ok = filtered ~= nil
            out.filtered_err = f_err
            out.filtered_kind = f_kind
            out.filtered_names = collect(filtered)

            local ns, ns_err = mare.fs.list("sub", {{ strict = false, policies = pol_allow_sub }})
            out.ns_ok = ns ~= nil
            out.ns_names = collect(ns)

            local strict_uf, suf_err, suf_kind = mare.fs.list("sub", {{ strict = true, filter_denied = false, policies = pol_allow_sub }})
            out.strict_uf_ok = strict_uf ~= nil
            out.strict_uf_kind = suf_kind
            out.strict_uf_err = suf_err
            return out
            "#
        ))
        .eval_async()
        .await
        .unwrap();

    // 1. `deny_read` alone
    assert!(
        res.get::<bool>("deny_only_ok").unwrap(),
        "deny_read-only must allow non-denied dangling symlinks: err={:?} kind={:?}",
        res.get::<Option<String>>("deny_only_err").unwrap(),
        res.get::<Option<String>>("deny_only_kind").unwrap()
    );
    let deny_only_names: mlua::Table = res.get("deny_only_names").unwrap();
    assert_eq!(deny_only_names.get::<Option<String>>("ok.txt").unwrap(), Some("file".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_ok").unwrap(), Some("other".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_chain_ok").unwrap(), Some("other".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_via_dir_ok").unwrap(), Some("other".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_outside").unwrap(), Some("other".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_chain_outside").unwrap(), Some("other".to_string()));
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_denied").unwrap(), None);
    assert_eq!(deny_only_names.get::<Option<String>>("dangling_chain_denied").unwrap(), None);
    assert!(!res.get::<bool>("deny_only_uf_ok").unwrap());
    assert_eq!(res.get::<Option<String>>("deny_only_uf_kind").unwrap(), Some("denied".to_string()));

    // 2. `restrict_read` alone
    assert!(
        res.get::<bool>("restrict_only_ok").unwrap(),
        "restrict_read-only must allow readable dangling symlinks: err={:?} kind={:?}",
        res.get::<Option<String>>("restrict_only_err").unwrap(),
        res.get::<Option<String>>("restrict_only_kind").unwrap()
    );
    let restrict_only_names: mlua::Table = res.get("restrict_only_names").unwrap();
    assert_eq!(restrict_only_names.get::<Option<String>>("ok.txt").unwrap(), Some("file".to_string()));
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_ok").unwrap(), Some("other".to_string()));
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_chain_ok").unwrap(), Some("other".to_string()));
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_via_dir_ok").unwrap(), Some("other".to_string()));
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_denied").unwrap(), None);
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_chain_denied").unwrap(), None);
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_outside").unwrap(), None);
    assert_eq!(restrict_only_names.get::<Option<String>>("dangling_chain_outside").unwrap(), None);
    assert!(!res.get::<bool>("restrict_only_uf_ok").unwrap());
    assert_eq!(res.get::<Option<String>>("restrict_only_uf_kind").unwrap(), Some("denied".to_string()));

    // 3. Combined policy checks
    assert!(
        res.get::<bool>("filtered_ok").unwrap(),
        "strict+filter_denied must allow valid dangling symlink instead of failing not_found: err={:?} kind={:?}",
        res.get::<Option<String>>("filtered_err").unwrap(),
        res.get::<Option<String>>("filtered_kind").unwrap()
    );
    let filtered_names: mlua::Table = res.get("filtered_names").unwrap();
    assert_eq!(filtered_names.get::<Option<String>>("ok.txt").unwrap(), Some("file".to_string()));
    assert_eq!(filtered_names.get::<Option<String>>("dangling_ok").unwrap(), Some("other".to_string()));
    assert_eq!(filtered_names.get::<Option<String>>("dangling_chain_ok").unwrap(), Some("other".to_string()));
    assert_eq!(filtered_names.get::<Option<String>>("dangling_via_dir_ok").unwrap(), Some("other".to_string()));
    assert_eq!(filtered_names.get::<Option<String>>("dangling_denied").unwrap(), None);
    assert_eq!(filtered_names.get::<Option<String>>("dangling_chain_denied").unwrap(), None);
    assert_eq!(filtered_names.get::<Option<String>>("dangling_outside").unwrap(), None);
    assert_eq!(filtered_names.get::<Option<String>>("dangling_chain_outside").unwrap(), None);

    assert!(res.get::<bool>("ns_ok").unwrap());
    let ns_names: mlua::Table = res.get("ns_names").unwrap();
    assert_eq!(ns_names.get::<Option<String>>("ok.txt").unwrap(), Some("file".to_string()));
    assert_eq!(ns_names.get::<Option<String>>("dangling_ok").unwrap(), Some("other".to_string()));
    assert_eq!(ns_names.get::<Option<String>>("dangling_chain_ok").unwrap(), Some("other".to_string()));
    assert_eq!(ns_names.get::<Option<String>>("dangling_via_dir_ok").unwrap(), Some("other".to_string()));
    assert_eq!(ns_names.get::<Option<String>>("dangling_denied").unwrap(), None);
    assert_eq!(ns_names.get::<Option<String>>("dangling_chain_denied").unwrap(), None);
    assert_eq!(ns_names.get::<Option<String>>("dangling_outside").unwrap(), None);
    assert_eq!(ns_names.get::<Option<String>>("dangling_chain_outside").unwrap(), None);

    assert!(!res.get::<bool>("strict_uf_ok").unwrap());
    assert_eq!(res.get::<Option<String>>("strict_uf_kind").unwrap(), Some("denied".to_string()));
}

#[tokio::test]
async fn dangling_symlink_chain_respects_exact_40_hop_limit() {
    use crate::ossandbox::access::{ReadPoliciesError, check_dangling_read_policies};

    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();
    let sub_40 = ws.join("sub_40");
    let sub_41 = ws.join("sub_41");
    let denied_dir = ws.join("denied_dir");
    let sub_40_denied = ws.join("sub_40_denied");
    std::fs::create_dir_all(&sub_40).unwrap();
    std::fs::create_dir_all(&sub_41).unwrap();
    std::fs::create_dir_all(&denied_dir).unwrap();
    std::fs::create_dir_all(&sub_40_denied).unwrap();

    // 40-hop allowed chain: `hop_40 -> hop_39 -> ... -> hop_1 -> missing_leaf.txt`
    std::os::unix::fs::symlink("missing_leaf.txt", sub_40.join("hop_1")).unwrap();
    for i in 2..=40 {
        std::os::unix::fs::symlink(format!("hop_{}", i - 1), sub_40.join(format!("hop_{i}"))).unwrap();
    }
    // 41-hop chain: `hop_41 -> ../sub_40/hop_40` (41 total symlinks)
    std::os::unix::fs::symlink(sub_40.join("hop_40"), sub_41.join("hop_41")).unwrap();

    // 40-hop denied chain: `dhop_40 -> ... -> dhop_1 -> denied_dir/secret.txt`
    std::os::unix::fs::symlink(denied_dir.join("secret.txt"), sub_40_denied.join("dhop_1")).unwrap();
    for i in 2..=40 {
        std::os::unix::fs::symlink(format!("dhop_{}", i - 1), sub_40_denied.join(format!("dhop_{i}"))).unwrap();
    }

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let ws_str = ws.to_string_lossy().into_owned();
    let denied_str = denied_dir.to_string_lossy().into_owned();
    let res: mlua::Table = lua
        .load(format!(
            r#"
            local out = {{}}
            local pol = {{ {{ level = "read-only", restrict_read = true, readable = {{ {ws_str:?} }}, deny_read = {{ {denied_str:?} }} }} }}
            -- Use `no_follow = true` so cross-platform listing uses `lstat` instead of kernel `stat`
            -- (macOS kernel `MAXSYMLINKS` is 32, below the resolver's 40-hop policy budget).
            local ok40, err40, kind40 = mare.fs.list("sub_40", {{ strict = true, no_follow = true, filter_denied = false, policies = pol }})
            out.ok40 = ok40 ~= nil
            out.err40 = err40
            out.kind40 = kind40
            out.has_hop40 = false
            if ok40 then
                for _, e in ipairs(ok40) do
                    if e.name == "hop_40" and e.kind == "other" then
                        out.has_hop40 = true
                    end
                end
            end

            local d40, derr40, dkind40 = mare.fs.list("sub_40_denied", {{ strict = true, no_follow = true, filter_denied = false, policies = pol }})
            out.d40_ok = d40 ~= nil
            out.dkind40 = dkind40

            local list41, err41, kind41 = mare.fs.list("sub_41", {{ strict = true, no_follow = true, filter_denied = true, policies = pol }})
            out.list41_ok = list41 ~= nil
            out.err41 = err41
            out.kind41 = kind41
            return out
            "#
        ))
        .eval_async()
        .await
        .unwrap();

    assert!(
        res.get::<bool>("ok40").unwrap(),
        "40-hop dangling chain must succeed: err={:?} kind={:?}",
        res.get::<Option<String>>("err40").unwrap(),
        res.get::<Option<String>>("kind40").unwrap()
    );
    assert!(res.get::<bool>("has_hop40").unwrap());
    assert!(!res.get::<bool>("d40_ok").unwrap());
    assert_eq!(res.get::<Option<String>>("dkind40").unwrap(), Some("denied".to_string()));

    assert!(!res.get::<bool>("list41_ok").unwrap());
    assert_eq!(res.get::<Option<String>>("kind41").unwrap(), Some("io_failed".to_string()));
    let err41 = res.get::<Option<String>>("err41").unwrap().unwrap_or_default();
    assert!(err41.contains("too many symbolic links"), "expected too many symbolic links, got: {err41}");

    // Also verify `check_dangling_read_policies` directly at the exact 40 vs 41 hop boundary.
    let pol_val = lua
        .load(format!(
            r#"{{ level = "read-only", restrict_read = true, readable = {{ {ws_str:?} }}, deny_read = {{ {denied_str:?} }} }}"#
        ))
        .eval::<mlua::Value>()
        .unwrap();
    let pol_rust = crate::ossandbox::Policy::from_lua(&lua, &pol_val, &ws).unwrap().unwrap();
    let policies = [pol_rust];

    assert!(check_dangling_read_policies(&policies, &sub_40.join("hop_40"), &sub_40.join("hop_39"), &ws).unwrap());
    match check_dangling_read_policies(&policies, &sub_40_denied.join("dhop_40"), &sub_40_denied.join("dhop_39"), &ws) {
        Err(ReadPoliciesError::Denied { .. }) => {}
        other => panic!("expected 40-hop denied chain to fail Denied, got: {other:?}"),
    }
    match check_dangling_read_policies(&policies, &sub_41.join("hop_41"), &sub_40.join("hop_40"), &ws) {
        Err(ReadPoliciesError::Io(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
            assert!(e.to_string().contains("too many symbolic links"), "expected 'too many symbolic links', got: {e}");
        }
        other => panic!("expected 41-hop chain to fail InvalidInput, got: {other:?}"),
    }
}

#[tokio::test]
async fn dangling_symlink_host_protected_targets_are_filtered_silently() {
    use crate::ossandbox::access::check_dangling_read_policies;

    const CHILD: &str = "MARE_TEST_DANGLING_HOST_PROTECT";
    let Ok(ws_str) = std::env::var(CHILD) else {
        let ws = tempfile::tempdir().unwrap();
        let mare_home = ws.path().join("mare-home");
        std::fs::create_dir_all(&mare_home).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fs::tests::dangling_symlink_host_protected_targets_are_filtered_silently",
                "--nocapture",
            ])
            .env(CHILD, ws.path())
            .env("MARE_HOME", &mare_home)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "child failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}", out.status);
        assert!(
            stdout.contains("DANGLING_HOST_PROTECT_VERIFIED"),
            "missing marker:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        return;
    };

    let ws = dunce::canonicalize(std::path::Path::new(&ws_str)).unwrap();
    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_path_buf();
    mare_shared::private::create_dir_all(&host_dir).unwrap();
    std::fs::write(&token_file, "secret").unwrap();

    let sub = ws.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("ok.txt"), "ok").unwrap();
    std::os::unix::fs::symlink("missing_in_sub.txt", sub.join("dangling_ok")).unwrap();
    let missing_in_host = host_dir.join("missing_backup_token");
    std::os::unix::fs::symlink(&missing_in_host, sub.join("dangling_host")).unwrap();
    std::os::unix::fs::symlink("dangling_host", sub.join("dangling_host_chain")).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    // Even with `strict = true, filter_denied = false` and no `deny_read`/`restrict_read`,
    // `ProtectedHostMatcher` silently filters host-protected dangling symlinks (`Ok(false)`).
    let res: mlua::Table = lua
        .load(
            r#"
            local out = {}
            local pol = { { level = "read-only" } }
            local list, err, kind = mare.fs.list("sub", { strict = true, filter_denied = false, policies = pol })
            out.ok = list ~= nil
            out.err = err
            out.kind = kind
            out.names = {}
            if list then
                for _, e in ipairs(list) do out.names[e.name] = e.kind end
            end
            return out
            "#,
        )
        .eval_async()
        .await
        .unwrap();

    assert!(
        res.get::<bool>("ok").unwrap(),
        "host-protected dangling symlinks must be silently trimmed even with strict+filter_denied=false: err={:?} kind={:?}",
        res.get::<Option<String>>("err").unwrap(),
        res.get::<Option<String>>("kind").unwrap()
    );
    let names: mlua::Table = res.get("names").unwrap();
    assert_eq!(names.get::<Option<String>>("ok.txt").unwrap(), Some("file".to_string()));
    assert_eq!(names.get::<Option<String>>("dangling_ok").unwrap(), Some("other".to_string()));
    assert_eq!(names.get::<Option<String>>("dangling_host").unwrap(), None);
    assert_eq!(names.get::<Option<String>>("dangling_host_chain").unwrap(), None);

    let pol_val = lua.load(r#"{ level = "read-only" }"#).eval::<mlua::Value>().unwrap();
    let policies = [crate::ossandbox::Policy::from_lua(&lua, &pol_val, &ws).unwrap().unwrap()];
    assert!(!check_dangling_read_policies(&policies, &sub.join("dangling_host"), &missing_in_host, &ws).unwrap());
    assert!(
        !check_dangling_read_policies(&policies, &sub.join("dangling_host_chain"), &sub.join("dangling_host"), &ws)
            .unwrap()
    );
    assert!(
        check_dangling_read_policies(&policies, &sub.join("dangling_ok"), &sub.join("missing_in_sub.txt"), &ws)
            .unwrap()
    );
    println!("DANGLING_HOST_PROTECT_VERIFIED");
}

#[cfg(unix)]
#[tokio::test]
async fn handle_authorized_fs_reads_reject_post_check_target_swaps_and_honor_active_and_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();
    let probe = ws.join("probe.txt");
    let exec_secret = ws.join("exec_secret.txt");
    let explicit_secret = ws.join("explicit_secret.txt");
    std::fs::write(&exec_secret, "EXEC-TOP-SECRET").unwrap();
    std::fs::write(&explicit_secret, "EXPLICIT-TOP-SECRET").unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let install_swap_hook = |swap_target: std::path::PathBuf| {
        let p = probe.clone();
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, "benign").unwrap();
        super::read::testing::set_before_open_hook_for_lua(&lua, move || {
            let _ = std::fs::remove_file(&p);
            std::os::unix::fs::symlink(&swap_target, &p).unwrap();
        });
    };

    // 1. `mare.fs.read`, `read_window`, `sniff` all catch pre-open symlink swap to an `exec_ctx`-denied target.
    for call_expr in
        [r#"mare.fs.read("probe.txt")"#, r#"mare.fs.read_window("probe.txt")"#, r#"mare.fs.sniff("probe.txt")"#]
    {
        install_swap_hook(exec_secret.clone());
        let ok: bool = lua
            .load(format!(
                r#"
                mare.proc.sandbox.set_current({{
                    level = "workspace-write",
                    deny_read = {{ "exec_secret.txt" }},
                    accept_partial = {{ "fs_deny_read" }},
                }})
                local ok, err = false, nil
                mare.exec.run({{ tool = "read" }}, function()
                    ok, err = pcall(function() return {call_expr} end)
                end)
                assert(not ok, "expected exec_ctx denial, got ok=" .. tostring(ok) .. " err=" .. tostring(err))
                assert(tostring(err):find("denied", 1, true), "expected denied error: " .. tostring(err))
                return true
                "#
            ))
            .eval_async()
            .await
            .unwrap();
        assert!(ok);
    }

    // 2. `mare.fs.read` and `read_window` catch pre-open swap to an `opts.policies`-denied target -> `(nil, msg, "denied")`.
    for call_expr in [
        r#"mare.fs.read("probe.txt", { policies = { { level = "workspace-write", deny_read = { "explicit_secret.txt" } } } })"#,
        r#"mare.fs.read_window("probe.txt", { policies = { { level = "workspace-write", deny_read = { "explicit_secret.txt" } } } })"#,
    ] {
        install_swap_hook(explicit_secret.clone());
        let kind: String = lua
            .load(format!(
                r#"
                mare.proc.sandbox.set_current(false)
                local v, err, k = {call_expr}
                assert(v == nil, "must not return secret content: " .. tostring(v))
                assert(type(err) == "string")
                return k
                "#
            ))
            .eval_async()
            .await
            .unwrap();
        assert_eq!(kind, "denied", "{call_expr}");
    }

    // 3. `mare.fs.read(p, { no_follow = true })` with permissive `opts.policies` still enforces `active` (`exec_ctx`) on `opened_path`.
    std::fs::write(&probe, "ok").unwrap();
    let p_nf = probe.clone();
    std::fs::remove_file(&p_nf).unwrap();
    std::fs::write(&p_nf, "ok").unwrap();
    let denied_nf: String = lua
        .load(
            r#"
            mare.proc.sandbox.set_current({
                level = "workspace-write",
                deny_read = { "exec_secret.txt" },
                accept_partial = { "fs_deny_read" },
            })
            local ok, err
            mare.exec.run({ tool = "read" }, function()
                ok, err = pcall(function()
                    return mare.fs.read("exec_secret.txt", {
                        no_follow = true,
                        policies = { { level = "workspace-write" } },
                    })
                end)
            end)
            assert(not ok)
            return tostring(err)
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(denied_nf.contains("denied"), "{denied_nf}");
}

#[tokio::test]
async fn read_window_streams_full_hash_and_count_with_bounded_line_and_output_budget() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();

    // 10 lines of 20 ASCII chars (`"lineNN_abcdefghijklm\n"` -> 21 bytes/line = 210 bytes total).
    use std::fmt::Write as _;
    let mut content = String::new();
    for i in 1..=10 {
        let _ = writeln!(content, "line{i:02}_abcdefghijklm");
    }
    let path = ws.join("many.txt");
    std::fs::write(&path, &content).unwrap();
    let expected_hash = crate::hash::sha256_hex(content.as_bytes());

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    // Budget: 64 output bytes, 8 bytes max per line.
    // Each retained prefix = 8 bytes; 7 lines + 6 newlines = 62 <= 64, 8th line would be 71 > 64.
    let res: mlua::Table = lua
        .load(r#"return assert(mare.fs.read_window("many.txt", { offset = 1, limit = 100, max_output_bytes = 64, max_line_bytes = 8 }))"#)
        .eval_async()
        .await
        .unwrap();
    let lines: Vec<String> = res.get("lines").unwrap();
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[0], "line01_a");
    assert_eq!(lines[6], "line07_a");
    assert_eq!(res.get::<usize>("total").unwrap(), 10);
    assert_eq!(res.get::<u64>("size").unwrap(), content.len() as u64);
    assert_eq!(res.get::<String>("hash").unwrap(), expected_hash);
    assert!(res.get::<bool>("truncated").unwrap());
    let tlines: Vec<usize> = res.get("truncated_lines").unwrap();
    assert_eq!(tlines, vec![1, 2, 3, 4, 5, 6, 7]);

    // Huge single line (> 16 MiB MAX_WINDOW_LINE_BYTES) streams cleanly with `max_line_bytes = 8`.
    let huge = format!("a\u{754C}{}\nsecond\n", "x".repeat(17 * 1024 * 1024));
    let huge_path = ws.join("huge_line.txt");
    std::fs::write(&huge_path, huge.as_bytes()).unwrap();
    let huge_hash = crate::hash::sha256_hex(huge.as_bytes());
    let huge_res: mlua::Table = lua
        .load(r#"return assert(mare.fs.read_window("huge_line.txt", { offset = 1, limit = 10, max_output_bytes = 64, max_line_bytes = 3 }))"#)
        .eval_async()
        .await
        .unwrap();
    let huge_lines: Vec<String> = huge_res.get("lines").unwrap();
    // "a界..." truncated to <= 3 bytes on UTF-8 boundary leaves "a" (1 byte, since '界' is 3 bytes);
    // "second" truncated to 3 bytes becomes "sec".
    assert_eq!(huge_lines, vec!["a".to_string(), "sec".to_string()]);
    assert_eq!(huge_res.get::<usize>("total").unwrap(), 2);
    assert_eq!(huge_res.get::<u64>("size").unwrap(), huge.len() as u64);
    assert_eq!(huge_res.get::<String>("hash").unwrap(), huge_hash);
    assert!(!huge_res.get::<bool>("truncated").unwrap());
    assert_eq!(huge_res.get::<Vec<usize>>("truncated_lines").unwrap(), vec![1, 2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fs_rename_works_in_async_and_sync_c_call_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let src_async = root.join("async-src.txt");
    let dst_async = root.join("async-dst.txt");
    let src_sync = root.join("sync-src.txt");
    let dst_sync = root.join("sync-dst.txt");
    std::fs::write(&src_async, "hello-async").unwrap();
    std::fs::write(&src_sync, "hello-sync").unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::fs::install(&lua, &mare, root.clone()).unwrap();
    // Simulate a non-yieldable C-call boundary (such as `mare.task.publish`).
    let sync_call = mare_shared::lua::reg::test_sync_fn(&lua, |_, f: mlua::Function| f.call::<()>(())).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals().set("SYNC_CALL", sync_call).unwrap();
    lua.globals().set("SRC_ASYNC", src_async.to_string_lossy().into_owned()).unwrap();
    lua.globals().set("DST_ASYNC", dst_async.to_string_lossy().into_owned()).unwrap();
    lua.globals().set("SRC_SYNC", src_sync.to_string_lossy().into_owned()).unwrap();
    lua.globals().set("DST_SYNC", dst_sync.to_string_lossy().into_owned()).unwrap();

    lua.load(
        r#"
        mare.fs.rename(SRC_ASYNC, DST_ASYNC)
        SYNC_CALL(function()
            mare.fs.rename(SRC_SYNC, DST_SYNC)
        end)
    "#,
    )
    .eval_async::<()>()
    .await
    .unwrap();

    assert!(!src_async.exists() && dst_async.exists());
    assert_eq!(std::fs::read_to_string(&dst_async).unwrap(), "hello-async");
    assert!(!src_sync.exists() && dst_sync.exists());
    assert_eq!(std::fs::read_to_string(&dst_sync).unwrap(), "hello-sync");
}

#[test]
fn fs_rename_works_inside_localset_block_on_multi_thread_runtime() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let src_async = root.join("localset-async-src.txt");
        let dst_async = root.join("localset-async-dst.txt");
        let src_sync = root.join("localset-sync-src.txt");
        let dst_sync = root.join("localset-sync-dst.txt");
        std::fs::write(&src_async, "localset-async").unwrap();
        std::fs::write(&src_sync, "localset-sync").unwrap();

        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        crate::exec_ctx::install(&lua, &mare).unwrap();
        crate::fs::install(&lua, &mare, root.clone()).unwrap();
        let sync_call = mare_shared::lua::reg::test_sync_fn(&lua, |_, f: mlua::Function| f.call::<()>(())).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("SYNC_CALL", sync_call).unwrap();
        lua.globals().set("SRC_ASYNC", src_async.to_string_lossy().into_owned()).unwrap();
        lua.globals().set("DST_ASYNC", dst_async.to_string_lossy().into_owned()).unwrap();
        lua.globals().set("SRC_SYNC", src_sync.to_string_lossy().into_owned()).unwrap();
        lua.globals().set("DST_SYNC", dst_sync.to_string_lossy().into_owned()).unwrap();

        lua.load(
            r#"
            mare.fs.rename(SRC_ASYNC, DST_ASYNC)
            SYNC_CALL(function()
                mare.fs.rename(SRC_SYNC, DST_SYNC)
            end)
        "#,
        )
        .eval_async::<()>()
        .await
        .unwrap();

        assert!(!src_async.exists() && dst_async.exists());
        assert_eq!(std::fs::read_to_string(&dst_async).unwrap(), "localset-async");
        assert!(!src_sync.exists() && dst_sync.exists());
        assert_eq!(std::fs::read_to_string(&dst_sync).unwrap(), "localset-sync");
    });
}

#[tokio::test]
async fn read_window_preserves_utf8_preview_when_first_line_exceeds_output_budget() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();
    let content = format!("{}\nsecond\n", "中".repeat(40));
    std::fs::write(ws.join("mb.txt"), &content).unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, ws).unwrap();
    lua.globals().set("mare", mare).unwrap();

    for call in [
        r#"return assert(mare.fs.read_window("mb.txt", { offset = 1, limit = 10, max_output_bytes = 100 }))"#,
        r#"return assert(mare.fs.read_window("mb.txt", { offset = 1, limit = 10, max_output_bytes = 100, max_line_bytes = 2000 }))"#,
    ] {
        let res: mlua::Table = lua.load(call).eval_async().await.unwrap();
        let lines: Vec<String> = res.get("lines").unwrap();
        assert_eq!(lines, vec!["中".repeat(33)]);
        assert_eq!(res.get::<usize>("total").unwrap(), 2);
        assert!(res.get::<bool>("truncated").unwrap());
        assert_eq!(res.get::<Vec<usize>>("truncated_lines").unwrap(), vec![1]);
    }
}

#[test]
fn read_window_preserves_trailing_lone_cr_like_str_lines() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, content) in ["abc\r", "a\r\nb\r", "\r"].iter().enumerate() {
        let p = dir.path().join(format!("cr_{idx}.txt"));
        std::fs::write(&p, content.as_bytes()).unwrap();
        let (lines, total, size, _) = super::read::read_window(&p, 1, 100, None, "cr.txt").unwrap();
        let expected: Vec<String> = content.lines().map(str::to_string).collect();
        assert_eq!(lines, expected, "content={content:?}");
        assert_eq!(total, expected.len(), "content={content:?}");
        assert_eq!(size, content.len() as u64);
    }
}

#[test]
fn read_window_preserves_body_cr_before_crlf_across_64kib_chunk_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let buf_cap = 64 * 1024;
    let cases = [
        // Preceding body `\r` is byte 65536 (end of chunk 1); `\r\n` starts chunk 2.
        format!("{}\r\r\nnext\n", "a".repeat(buf_cap - 1)),
        // True CRLF split across the 64 KiB boundary (`\r` at 65536, `\n` at 65537).
        format!("{}\r\nnext\n", "a".repeat(buf_cap - 1)),
        // Two `\r`s at the end of chunk 1 followed by `\n` at the start of chunk 2.
        format!("{}\r\r\nnext\n", "a".repeat(buf_cap - 2)),
        // Lone `\r` at the end of chunk 1 followed by body text and `\n` in chunk 2.
        format!("{}\rx\nnext\n", "a".repeat(buf_cap - 1)),
    ];
    for (idx, content) in cases.iter().enumerate() {
        let p = dir.path().join(format!("boundary_{idx}.txt"));
        std::fs::write(&p, content.as_bytes()).unwrap();
        let (lines, total, size, _) = super::read::read_window(&p, 1, 100, None, "boundary.txt").unwrap();
        let expected: Vec<String> = content.lines().map(str::to_string).collect();
        assert_eq!(lines, expected, "case {idx} must match str::lines byte-for-byte");
        assert_eq!(total, expected.len(), "case {idx}");
        assert_eq!(size, content.len() as u64, "case {idx}");
    }
}

#[tokio::test]
async fn fs_write_expected_hash_rejects_external_modification_as_stale() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(dir.path()).unwrap();
    let target = ws.join("target.txt");
    std::fs::write(&target, "v1\n").unwrap();
    let v1_hash = crate::hash::sha256_hex(b"v1\n");

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, ws.clone()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    // Matching hash succeeds (atomic = true).
    let (ok1, err1, kind1): (Option<bool>, Option<String>, Option<String>) = lua
        .load(format!(
            r#"return mare.fs.write("target.txt", "v2\n", {{ atomic = true, expected_hash = "{v1_hash}" }})"#
        ))
        .eval_async()
        .await
        .unwrap();
    assert_eq!((ok1, err1, kind1), (Some(true), None, None));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2\n");

    // Stale hash fails with kind = "stale" and leaves disk untouched (atomic = true and atomic = false).
    for atomic in [true, false] {
        let (ok, err, kind): (Option<bool>, Option<String>, Option<String>) = lua
            .load(format!(
                r#"return mare.fs.write("target.txt", "overwrite\n", {{ atomic = {atomic}, expected_hash = "{v1_hash}" }})"#
            ))
            .eval_async()
            .await
            .unwrap();
        assert_eq!(ok, None, "atomic={atomic} stale write must fail: {err:?}");
        assert_eq!(kind.as_deref(), Some("stale"), "atomic={atomic} err={err:?}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2\n");
    }

    // Deleted target fails with kind = "stale" rather than recreating the file.
    let v2_hash = crate::hash::sha256_hex(b"v2\n");
    std::fs::remove_file(&target).unwrap();
    let (ok_del, err_del, kind_del): (Option<bool>, Option<String>, Option<String>) = lua
        .load(format!(
            r#"return mare.fs.write("target.txt", "recreated\n", {{ atomic = true, expected_hash = "{v2_hash}" }})"#
        ))
        .eval_async()
        .await
        .unwrap();
    assert_eq!(ok_del, None);
    assert_eq!(kind_del.as_deref(), Some("stale"), "err={err_del:?}");
    assert!(!target.exists(), "stale write must not recreate deleted target");
}

#[test]
fn controlled_write_expected_hash_rejects_mid_write_modification_before_truncation() {
    use super::write::{WriteSeamPoint, set_write_seam};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let policy = workspace_write_policy(&ws);

    for atomic in [true, false] {
        let leaf = ws.join(format!("controlled_{atomic}.txt"));
        std::fs::write(&leaf, b"v1\n").unwrap();
        let v1_hash = crate::hash::sha256_hex(b"v1\n");

        let leaf_mut = leaf.clone();
        set_write_seam(WriteSeamPoint::AfterPostOpenCheckBeforeWrite, move || std::fs::write(&leaf_mut, b"external\n"));

        let err = super::write::write_file_typed(
            &leaf,
            b"stale_overwrite\n",
            WriteOptions { atomic, expected_hash: Some(&v1_hash), policy: Some(&policy), ..Default::default() },
            &None,
        )
        .unwrap_err();
        assert_eq!(err.kind, super::error::FsErrorKind::Stale, "atomic={atomic}: {err:?}");
        assert_eq!(
            std::fs::read(&leaf).unwrap(),
            b"external\n",
            "atomic={atomic}: external content must survive untouched"
        );
    }
}
