#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mlua::{Lua, Table};

use mare_store::SessionFile;

use super::attachments::{
    StagingDir, attachment_dir, before_attachment_directory_sync, install_staged_attachments, write_staged_attachment,
};
use super::index::BEFORE_INDEX_WORK;
use super::install;
use super::session::{
    BEFORE_CLOSE_SIGNAL, BEFORE_FINISH_CLOSE_CHECKPOINT, LuaSessionFile, SessionState, SnapshotRevision,
    await_pending_closes, finish_close_file, read_session,
};

/// Session close can finish on a worker thread and populate the process index cache.
struct OwnedSessionDir {
    directory: Option<tempfile::TempDir>,
    blocking: crate::blocking::Scope,
}

impl OwnedSessionDir {
    fn new() -> Self {
        Self { directory: Some(tempfile::tempdir().unwrap()), blocking: crate::blocking::Scope::default() }
    }

    fn path(&self) -> &Path {
        self.directory.as_ref().unwrap().path()
    }
}

impl Drop for OwnedSessionDir {
    fn drop(&mut self) {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(self.blocking.close_and_wait());
        let directory = self.directory.take().unwrap();
        let mut errors = Vec::new();
        if let Err(error) = mare_store::index::close_idle(directory.path()) {
            errors.push(format!("close binding test index {}: {error}", directory.path().display()));
        }
        let path = directory.path().to_path_buf();
        if let Err(error) = directory.close() {
            errors.push(format!("remove binding test directory {}: {error}", path.display()));
        }
        if !errors.is_empty() {
            let message = errors.join("\n");
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

#[test]
fn queued_index_work_keeps_its_submitted_home() {
    const CHILD: &str = "MARE_TEST_INDEX_HOME_SWITCH";
    if let Some(directory) = std::env::var_os(CHILD) {
        let directory = PathBuf::from(directory);
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
            tokio::task::LocalSet::new().run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                install(&lua, &mare).unwrap();
                let store: Table = mare.get("store").unwrap();
                let reconcile: mlua::Function = store.get("index_reconcile").unwrap();
                let (started, start) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel();
                *BEFORE_INDEX_WORK.lock().unwrap() = Some(Box::new(move || {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                }));
                let pending = tokio::task::spawn_local(async move { reconcile.call_async::<Table>(()).await });
                start.await.unwrap();
                // SAFETY: this branch runs in an isolated child process; the worker has
                // reached the barrier after capturing its submitted root.
                unsafe { std::env::set_var("MARE_HOME", directory.join("other")) };
                release.send(()).unwrap();
                pending.await.unwrap().unwrap();
                crate::blocking::close_and_wait(&lua).await;
                let root = directory.join("original/state/sessions");
                assert!(root.join("index.sqlite").is_file());
                assert!(!directory.join("other").exists());
                mare_store::index::close_idle(&root).unwrap();
            }),
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "store::staged_attachment_tests::queued_index_work_keeps_its_submitted_home", "--nocapture"])
        .env(CHILD, directory.path())
        .env("MARE_HOME", directory.path().join("original"))
        .output()
        .unwrap();
    assert!(result.status.success(), "isolated index work failed: {result:?}");
    directory.close().unwrap();
}

#[test]
fn active_read_does_not_block_close_marker_or_identity_check() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = OwnedSessionDir::new();
    let path = dir.path().join("session.jsonl");
    let mut writer = SessionFile::create_new(&path).unwrap();
    writer
        .append(&serde_json::json!({"type":"session", "version":mare_store::CURRENT_VERSION, "session_id":"old"}), true)
        .unwrap();
    let file = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), dir.blocking.clone()));
    let lua = Lua::new();
    let handle = lua
        .create_userdata(LuaSessionFile {
            file: file.clone(),
            journal: crate::exec_gate::JournalHold::new(&lua, true, false).unwrap(),
            created_new: true,
        })
        .unwrap();
    lua.globals().set("handle", handle).unwrap();
    lua.globals().set("path", path.to_string_lossy().to_string()).unwrap();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let revision = lua
        .create_userdata(SnapshotRevision {
            file: file.clone(),
            stamp: mare_store::stamp(&path).unwrap(),
            generation: 0,
        })
        .unwrap();
    lua.globals().set("revision", revision).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let reader_file = file.clone();
    let reader = std::thread::spawn(move || {
        read_session(&reader_file, None, |f| {
            ready_tx.send(()).unwrap();
            assert!(release_rx.recv_timeout(Duration::from_secs(30)).is_ok(), "reader timed out waiting for release");
            f.read_snapshot(None)
        })
    });
    ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    lua.load("assert(handle:matches_path(path)); assert(mare.store.snapshot_matches(handle, revision)); handle:append({type='state', state='closed'}, {sync=true}); assert(not mare.store.snapshot_matches(handle, revision)); handle:close()").exec().unwrap();
    assert!(SessionFile::open_existing(&path, None).is_err(), "the reader must retain the session lock");
    release_tx.send(()).unwrap();
    let read_error = reader.join().unwrap().unwrap_err();
    assert!(read_error.to_string().contains("changed"), "{read_error}");
    assert!(SessionFile::open_existing(&path, None).is_ok(), "session must be released after reading");
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert!(bytes.contains("\"state\":\"closed\""));
}

#[test]
fn close_during_blocking_read_returns_before_read_releases_session() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = OwnedSessionDir::new();
    let path = dir.path().join("session.jsonl");
    let file = Arc::new(SessionState::new(
        SessionFile::create_new(&path).unwrap(),
        dir.path().to_path_buf(),
        dir.blocking.clone(),
    ));
    let lua = Lua::new();
    let handle = lua
        .create_userdata(LuaSessionFile {
            file: file.clone(),
            journal: crate::exec_gate::JournalHold::new(&lua, true, false).unwrap(),
            created_new: true,
        })
        .unwrap();
    lua.globals().set("handle", handle).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker_file = file.clone();
    let worker = std::thread::spawn(move || {
        let _guard = worker_file.file.lock().unwrap();
        ready_tx.send(()).unwrap();
        // Bound the regression even if close incorrectly waits for this lock.
        assert!(release_rx.recv_timeout(Duration::from_secs(30)).is_ok(), "worker timed out waiting for release");
    });
    ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    lua.load("handle:close()").exec().unwrap();
    assert!(file.lock().is_err(), "closed handle must reject new work immediately");
    lua.load("assert(not pcall(function() handle:matches_path('unused') end)); handle:close()").exec().unwrap();
    assert!(SessionFile::open_with(&path, None).is_err(), "read still owns session lock");
    release_tx.send(()).unwrap();
    worker.join().unwrap();
    tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(dir.blocking.close_and_wait());
    assert!(SessionFile::open_with(&path, None).is_ok(), "session was not released after read completed");
}

#[cfg(unix)]
#[test]
fn staging_crash_child() {
    let Some(path) = std::env::var_os("MARE_TEST_STAGING_CRASH") else { return };
    let path = PathBuf::from(path);
    mare_shared::private::create_dir_new(&path).unwrap();
    let _stage = Arc::new(StagingDir::capture(path.clone()).unwrap());
    std::fs::write(path.join("image.png"), b"staged").unwrap();
    println!("STAGING_READY");
    std::io::stdout().flush().unwrap();
    std::thread::park();
}

#[cfg(unix)]
#[test]
fn hard_process_kill_can_leave_a_private_staging_directory() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stage");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "store::staged_attachment_tests::staging_crash_child", "--nocapture"])
        .env("MARE_TEST_STAGING_CRASH", &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0, "child exited before staging");
        if line.contains("STAGING_READY") {
            break;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(std::fs::read(path.join("image.png")).unwrap(), b"staged");
}

#[test]
fn cancelled_owner_cleans_only_after_the_blocking_write_releases_its_reference() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stage");
    mare_shared::private::create_dir_new(&path).unwrap();
    let stage = Arc::new(StagingDir::capture(path.clone()).unwrap());
    let worker = stage.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        write_staged_attachment(worker, "image.png".into(), b"image".to_vec()).unwrap();
    });
    ready_rx.recv().unwrap();
    drop(stage);
    assert!(path.exists(), "a running write still owns the directory");
    release_tx.send(()).unwrap();
    handle.join().unwrap();
    assert!(!path.exists(), "the last write must clean up after itself");
}

#[test]
fn install_refuses_replaced_stage_and_target_directories() {
    let root = tempfile::tempdir().unwrap();
    let stage_path = root.path().join("stage.attachments");
    mare_shared::private::create_dir_new(&stage_path).unwrap();
    let stage = Arc::new(StagingDir::capture(stage_path.clone()).unwrap());
    write_staged_attachment(stage.clone(), "image.png".into(), b"image".to_vec()).unwrap();

    let journal = root.path().join("fork.jsonl");
    std::fs::write(&journal, b"").unwrap();
    let displaced_stage = root.path().join("stage-displaced");
    std::fs::rename(&stage_path, &displaced_stage).unwrap();
    mare_shared::private::create_dir_new(&stage_path).unwrap();
    let lua = Lua::new();
    assert!(
        install_staged_attachments(&lua, &stage, &journal).is_err(),
        "replacing the staging directory must be refused before installation"
    );
    assert!(!attachment_dir(&journal).exists(), "failed stage check must not create target attachments");

    // Restore a valid stage and replace the target parent during directory sync.
    let stage2_path = root.path().join("stage2.attachments");
    mare_shared::private::create_dir_new(&stage2_path).unwrap();
    let stage2 = Arc::new(StagingDir::capture(stage2_path).unwrap());
    write_staged_attachment(stage2.clone(), "image.png".into(), b"image".to_vec()).unwrap();

    let target_dir = root.path().join("session-dir");
    mare_shared::private::create_dir_new(&target_dir).unwrap();
    let target_journal = target_dir.join("fork.jsonl");
    std::fs::write(&target_journal, b"").unwrap();
    let displaced_target = root.path().join("session-dir-displaced");
    let target_dir_clone = target_dir.clone();
    let displaced_target_clone = displaced_target.clone();
    before_attachment_directory_sync(&lua, move |_| {
        std::fs::rename(&target_dir_clone, &displaced_target_clone)?;
        mare_shared::private::create_dir_new(&target_dir_clone)
    });
    assert!(
        install_staged_attachments(&lua, &stage2, &target_journal).is_err(),
        "replacing the target parent directory before sync must be refused"
    );
}

#[test]
fn lua_close_recovers_pending_rollback_after_sync_and_marker_failure() {
    for marker_failures in [1usize, 2usize] {
        let dir = OwnedSessionDir::new();
        let path = dir.path().join(format!("close-rollback-{marker_failures}.jsonl"));
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer
            .append(
                &serde_json::json!({"type":"session", "version":mare_store::CURRENT_VERSION, "session_id":"s"}),
                true,
            )
            .unwrap();
        let file = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), dir.blocking.clone()));
        let lua = Lua::new();
        let handle = lua
            .create_userdata(LuaSessionFile {
                file: file.clone(),
                journal: crate::exec_gate::JournalHold::new(&lua, true, false).unwrap(),
                created_new: true,
            })
            .unwrap();
        lua.globals().set("handle", handle).unwrap();

        mare_store::test_support::set_fail_write_rollback_marker(marker_failures);
        mare_store::test_support::set_fail_next_sync(true);
        let err = lua
            .load("handle:append({type='state', state='closed', created_at_ms=1}, {sync=true})")
            .exec()
            .unwrap_err()
            .to_string();
        assert!(err.contains("rollback could not be recorded"), "{err}");

        lua.load("handle:close()").exec().unwrap();
        mare_store::test_support::set_fail_write_rollback_marker(0);

        let entries = mare_store::read_entries(&path).unwrap();
        assert_eq!(
            entries.len(),
            1,
            "uncommitted line leaked across close() for marker_failures={marker_failures}: {entries:?}"
        );
    }
}

#[test]
fn contended_sync_close_holds_pending_completion_until_lock_releases() {
    let dir = OwnedSessionDir::new();
    let path = dir.path().join("contended-close.jsonl");
    let writer = SessionFile::create_new(&path).unwrap();
    let state = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), dir.blocking.clone()));

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker_state = Arc::clone(&state);
    let holder = std::thread::spawn(move || {
        let _guard = worker_state.lock().unwrap();
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        // Contended sync close hits WouldBlock, registers PENDING_CLOSES, and must NOT signal
        // close_tx while SessionFile is still alive behind the mutex guard.
        state.close(false);
        assert!(!*state.close_rx.borrow(), "close_tx must stay false while SessionFile is held");

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(40), await_pending_closes(&path)).await.is_err(),
            "await_pending_closes must not resolve before contended close actually releases SessionFile"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), await_pending_closes(&path))
            .await
            .expect("contended close worker must signal completion after releasing SessionFile");
        assert!(*state.close_rx.borrow());
        assert!(state.file.lock().unwrap().is_none(), "SessionFile must have been taken and dropped");
    });
}

#[tokio::test]
async fn contended_sync_close_after_scope_shutdown_does_not_signal_while_file_held() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shutdown-contended-close.jsonl");
    let blocking = crate::blocking::Scope::default();
    blocking.close_and_wait().await;

    let writer = SessionFile::create_new(&path).unwrap();
    let state = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), blocking));

    let guard = state.file.lock().unwrap();
    state.close(false);
    assert!(
        !*state.close_rx.borrow(),
        "failed blocking::token spawn on WouldBlock must NOT falsely signal close_tx while SessionFile is held"
    );
    assert!(guard.is_some());
    drop(guard);
    drop(state);

    // Wait for background index cleanup before TempDir removal.
    let _ = mare_store::index::close_idle(dir.path());
}

fn create_session_with_header(dir: &Path, name: &str, id: &str) -> (PathBuf, SessionFile) {
    let path = dir.join(name);
    let mut writer = SessionFile::create_new(&path).unwrap();
    writer
        .append(
            &serde_json::json!({
                "type": "session",
                "version": mare_store::CURRENT_VERSION,
                "session_id": id,
                "cwd": dir,
                "created_at_ms": 1
            }),
            true,
        )
        .unwrap();
    (path, writer)
}

#[tokio::test]
async fn poisoned_close_async_after_scope_shutdown_releases_file_and_signals_done() {
    let dir = tempfile::tempdir().unwrap();
    let blocking = crate::blocking::Scope::default();
    blocking.close_and_wait().await;

    let (path, writer) = create_session_with_header(dir.path(), "poisoned-close-async.jsonl", "s-async");
    let state = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), blocking));

    let poison_state = Arc::clone(&state);
    let _ = std::thread::spawn(move || {
        let _guard = poison_state.file.lock().unwrap();
        panic!("poison session mutex");
    })
    .join();
    assert!(state.file.is_poisoned());

    state.close_async(false).await;
    assert!(*state.close_rx.borrow(), "poisoned close_async must still signal close_tx");
    assert!(
        state.file.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
        "poisoned close_async must take and drop SessionFile"
    );
    SessionFile::open_existing(&path, None).expect("lock must be released after poisoned close_async fallback");
    let _ = mare_store::index::close_idle(dir.path());
}

#[test]
fn finish_close_file_panic_and_poisoned_drop_release_file_before_signaling_close_tx() {
    use std::cell::Cell;
    use std::rc::Rc;

    let dir = tempfile::tempdir().unwrap();
    let (path, writer) = create_session_with_header(dir.path(), "finish-close-panic.jsonl", "s-panic");
    let (close_tx, close_rx) = tokio::sync::watch::channel(false);

    // Synchronously verify inside BEFORE_CLOSE_SIGNAL (invoked immediately before close_tx.send(true))
    // that SessionFile has already dropped and released its lock, even on panic unwind.
    let unlocked_at_signal = Rc::new(Cell::new(None::<bool>));
    let seen_done_at_signal = Rc::new(Cell::new(None::<bool>));
    let probe_unlocked = Rc::clone(&unlocked_at_signal);
    let probe_done = Rc::clone(&seen_done_at_signal);
    let path_probe = path.clone();
    let rx_probe = close_rx.clone();
    BEFORE_CLOSE_SIGNAL.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            probe_done.set(Some(*rx_probe.borrow()));
            probe_unlocked.set(Some(SessionFile::open_existing(&path_probe, None).is_ok()));
        }));
    });

    *BEFORE_FINISH_CLOSE_CHECKPOINT.lock().unwrap() = Some(Box::new(|| {
        panic!("injected panic before checkpoint/flush");
    }));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finish_close_file(Some(writer), dir.path(), true, &close_tx);
    }));
    BEFORE_CLOSE_SIGNAL.with(|slot| {
        *slot.borrow_mut() = None;
    });
    assert!(panicked.is_err());
    assert_eq!(seen_done_at_signal.get(), Some(false), "hook must run strictly before close_tx.send(true)");
    assert_eq!(
        unlocked_at_signal.get(),
        Some(true),
        "SessionFile lock must already be released when finish_close_file signals close_tx on panic unwind"
    );
    assert!(*close_rx.borrow());

    // Also verify poisoned SessionState::drop drops SessionFile strictly before signaling close_tx.
    let (drop_path, drop_writer) = create_session_with_header(dir.path(), "poisoned-drop.jsonl", "s-drop");
    let drop_state =
        Arc::new(SessionState::new(drop_writer, dir.path().to_path_buf(), crate::blocking::Scope::default()));
    let poison_target = Arc::clone(&drop_state);
    let _ = std::thread::spawn(move || {
        let _guard = poison_target.file.lock().unwrap();
        panic!("poison mutex before drop");
    })
    .join();
    let drop_rx = drop_state.close_rx.clone();
    let drop_unlocked = Rc::new(Cell::new(None::<bool>));
    let drop_seen_done = Rc::new(Cell::new(None::<bool>));
    let drop_probe_unlocked = Rc::clone(&drop_unlocked);
    let drop_probe_done = Rc::clone(&drop_seen_done);
    let drop_path_probe = drop_path.clone();
    let drop_rx_probe = drop_rx.clone();
    BEFORE_CLOSE_SIGNAL.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            drop_probe_done.set(Some(*drop_rx_probe.borrow()));
            drop_probe_unlocked.set(Some(SessionFile::open_existing(&drop_path_probe, None).is_ok()));
        }));
    });
    drop(drop_state);
    BEFORE_CLOSE_SIGNAL.with(|slot| {
        *slot.borrow_mut() = None;
    });
    assert_eq!(drop_seen_done.get(), Some(false), "hook must run strictly before close_tx.send(true)");
    assert_eq!(
        drop_unlocked.get(),
        Some(true),
        "poisoned SessionState::drop must drop SessionFile before close_tx.send(true)"
    );
    assert!(*drop_rx.borrow());

    let _ = mare_store::index::close_idle(dir.path());
}
