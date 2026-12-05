use super::*;
use serde_json::json;

#[test]
fn delete_takes_the_lock_and_removes_everything_of_the_session() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("2026-01-01T00-00-00_abcd.jsonl");
    std::fs::write(&p, "{\"type\":\"session\",\"session_id\":\"S1\",\"version\":3}\n").unwrap();
    let att = dir.path().join("2026-01-01T00-00-00_abcd.attachments");
    std::fs::create_dir_all(&att).unwrap();
    std::fs::write(att.join("x.png"), "img").unwrap();
    let snaps = dir.path().join("2026-01-01T00-00-00_abcd.jsonl.snapshots");
    std::fs::create_dir_all(snaps.join("blobs")).unwrap();
    // sub-agent sessions: a run of only ours goes whole; a shared run keeps the others'
    let mine = dir.path().join("agents/run1");
    let shared = dir.path().join("agents/run2");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    let child = |d: &Path, n: &str, parent: &str| {
        std::fs::write(
            d.join(n),
            format!(
                "{{\"type\":\"session\",\"version\":3,\"session_id\":\"{n}\",\"parent_session_id\":\"{parent}\"}}\n"
            ),
        )
        .unwrap()
    };
    child(&mine, "000-a.jsonl", "S1");
    child(&shared, "000-b.jsonl", "S1");
    child(&shared, "001-c.jsonl", "OTHER");
    // locked by another holder (stands in for another process): refused, nothing removed
    let other = File::open(lock_path(&p)).or_else(|_| File::create(lock_path(&p))).unwrap();
    other.try_lock().unwrap();
    let err = delete_session(&p).unwrap_err().to_string();
    assert!(err.contains(LOCKED), "{err}");
    assert!(p.exists() && att.exists() && mine.exists());
    drop(other);
    delete_session(&p).unwrap();
    for gone in [p.clone(), lock_path(&p), att, snaps, mine, shared.join("000-b.jsonl")] {
        assert!(!gone.exists(), "{} left behind", gone.display());
    }
    assert!(shared.join("001-c.jsonl").exists(), "another session's sub-agent stays");
    assert!(delete_session(&p).unwrap_err().to_string().contains(NOT_FOUND));
}

#[test]
fn deleting_a_session_rejects_non_sessions_and_preserves_unrelated_child_files() {
    let dir = tempfile::tempdir().unwrap();
    let ordinary = dir.path().join("ordinary.txt");
    std::fs::write(&ordinary, "keep me").unwrap();
    assert!(delete_session(&ordinary).is_err());
    assert_eq!(std::fs::read_to_string(&ordinary).unwrap(), "keep me");
    let session = dir.path().join("session.jsonl");
    std::fs::write(&session, "{\"type\":\"session\",\"version\":3,\"session_id\":\"S\"}\n").unwrap();
    let run = dir.path().join("agents/run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(
        run.join("000-child.jsonl"),
        "{\"type\":\"session\",\"version\":3,\"session_id\":\"C\",\"parent_session_id\":\"S\"}\n",
    )
    .unwrap();
    std::fs::write(run.join("unrelated.txt"), "keep me too").unwrap();
    std::fs::write(run.join("unrelated.jsonl"), "{\"type\":\"other\",\"parent_session_id\":\"S\"}\n").unwrap();
    delete_session(&session).unwrap();
    assert!(!run.join("000-child.jsonl").exists());
    assert_eq!(std::fs::read_to_string(run.join("unrelated.txt")).unwrap(), "keep me too");
    assert!(run.join("unrelated.jsonl").exists(), "a non-session record is not a child session");
}

#[cfg(unix)]
#[test]
fn deleting_a_session_does_not_follow_an_agents_directory_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    std::fs::write(&session, "{\"type\":\"session\",\"version\":3,\"session_id\":\"S\"}\n").unwrap();
    let run = outside.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let child = run.join("child.jsonl");
    std::fs::write(&child, "{\"type\":\"session\",\"version\":3,\"session_id\":\"C\",\"parent_session_id\":\"S\"}\n")
        .unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("agents")).unwrap();
    delete_session(&session).unwrap();
    assert!(child.exists(), "an agents symlink must not make outside files part of the session");
}

#[test]
fn slug() {
    assert_eq!(cwd_slug(Path::new("/Users/me/my proj")), "--Users-me-my-proj--");
}

#[test]
fn deletion_refuses_a_parent_with_an_open_child_transcript() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.jsonl");
    let child = dir.path().join("agents/run/001-child.jsonl");
    let mut p = SessionFile::open(&parent).unwrap();
    p.append(&json!({"type":"session", "version":CURRENT_VERSION, "session_id":"parent"}), true).unwrap();
    drop(p);
    let mut c = SessionFile::open(&child).unwrap();
    c.append(
        &json!({"type":"session", "version":CURRENT_VERSION, "session_id":"child", "parent_session_id":"parent"}),
        true,
    )
    .unwrap();
    let err = delete_session(&parent).unwrap_err().to_string();
    assert!(err.contains(OPEN_HERE), "{err}");
    assert!(parent.exists() && child.exists(), "refusal leaves both files intact");
    c.append(&json!({"type":"state", "state":"closed"}), true).unwrap();
    drop(c);
    delete_session(&parent).unwrap();
    assert!(!parent.exists() && !child.exists());
}

#[test]
fn deletion_refuses_a_child_created_after_its_snapshot() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.jsonl");
    let child = dir.path().join("agents/run/001-late.jsonl");
    let mut p = SessionFile::open(&parent).unwrap();
    p.append(&json!({"type":"session", "version":CURRENT_VERSION, "session_id":"parent"}), true).unwrap();
    drop(p);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = std::rc::Rc::new(std::cell::RefCell::new(None));
    let child_for_hook = child.clone();
    let worker_for_hook = worker.clone();
    crate::files::AFTER_CHILD_SNAPSHOT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            // A separate writer disregards the parent lock and starts after the snapshot.
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let join = std::thread::spawn(move || {
                let mut f = SessionFile::open(&child_for_hook).unwrap();
                f.append(
                    &json!({"type":"session", "version":CURRENT_VERSION, "session_id":"late", "parent_session_id":"parent"}),
                    true,
                )
                .unwrap();
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                drop(f);
            });
            ready_rx.recv().unwrap();
            *worker_for_hook.borrow_mut() = Some(join);
        }));
    });
    let error = delete_session(&parent).unwrap_err().to_string();
    assert!(error.contains("child sessions changed"), "{error}");
    assert!(parent.exists() && child.exists(), "no file was removed");
    release_tx.send(()).unwrap();
    worker.borrow_mut().take().unwrap().join().unwrap();
    delete_session(&parent).unwrap();
    assert!(!parent.exists() && !child.exists());
}

#[test]
fn unsupported_child_is_locked_before_deleting_parent_and_all_backups() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.jsonl");
    let child = dir.path().join("agents/r/child.jsonl");
    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
    std::fs::write(&parent, SESSION).unwrap();
    let body = "{\"type\":\"session\",\"session_id\":\"c\",\"parent_session_id\":\"s\",\"version\":99}\n";
    std::fs::write(&child, body).unwrap();
    let unrelated = dir.path().join("parent.jsonl.v1.bak");
    std::fs::write(&unrelated, "keep").unwrap();
    let held = lock_session(&child).unwrap();
    assert!(delete_session(&parent).is_err(), "an active child still prevents deletion");
    assert_eq!(std::fs::read_to_string(&parent).unwrap(), SESSION);
    assert_eq!(std::fs::read_to_string(&child).unwrap(), body);
    assert_eq!(std::fs::read_to_string(&unrelated).unwrap(), "keep");
    drop(held);
    delete_session(&parent).unwrap();
    assert!(!parent.exists() && !child.exists());
    assert!(unrelated.exists(), "legacy .v<N>.bak migration backups are no longer managed session files");
}

#[test]
fn delete_session_removes_all_surviving_representations_and_markers() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_both.jsonl");
    let gz = crate::compression::compressed_path(&plain);
    let header = "{\"type\":\"session\",\"version\":3,\"session_id\":\"both\"}\n";
    std::fs::write(&plain, header).unwrap();
    {
        let mut enc = flate2::write::GzEncoder::new(File::create(&gz).unwrap(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, header.as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    let rollback = crate::lock::rollback_path(&plain);
    let commit = crate::lock::commit_path(&plain);
    std::fs::write(&rollback, b"stale-rollback").unwrap();
    std::fs::write(&commit, b"stale-commit").unwrap();

    delete_session(&plain).unwrap();
    assert!(!plain.exists(), "plain .jsonl must be deleted");
    assert!(!gz.exists(), "surviving .jsonl.gz sibling must also be deleted");
    assert!(!lock_path(&plain).exists(), "lock must be deleted");
    assert!(!rollback.exists(), "rollback marker must be deleted");
    assert!(!commit.exists(), "commit marker must be deleted");
}

#[test]
fn delete_session_recursively_removes_nested_subagents_and_preserves_user_forks() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.jsonl");
    let fork = dir.path().join("fork.jsonl");
    let child = dir.path().join("agents/run1/000-child.jsonl");
    let grandchild = dir.path().join("agents/run2/000-grandchild.jsonl");
    let great_grandchild_gz = dir.path().join("agents/run3/000-great.jsonl.gz");
    let other_child = dir.path().join("agents/run2/001-other.jsonl");

    std::fs::write(&parent, "{\"type\":\"session\",\"version\":3,\"session_id\":\"P\"}\n").unwrap();
    std::fs::write(&fork, "{\"type\":\"session\",\"version\":3,\"session_id\":\"F\",\"parent_session_id\":\"P\"}\n")
        .unwrap();
    for (p, id, pid) in [(&child, "C1", "P"), (&grandchild, "G1", "C1"), (&other_child, "O1", "OTHER")] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            p,
            format!("{{\"type\":\"session\",\"version\":3,\"session_id\":\"{id}\",\"parent_session_id\":\"{pid}\"}}\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(great_grandchild_gz.parent().unwrap()).unwrap();
    {
        let mut enc =
            flate2::write::GzEncoder::new(File::create(&great_grandchild_gz).unwrap(), flate2::Compression::default());
        std::io::Write::write_all(
            &mut enc,
            b"{\"type\":\"session\",\"version\":3,\"session_id\":\"GG1\",\"parent_session_id\":\"G1\"}\n",
        )
        .unwrap();
        enc.finish().unwrap();
    }

    delete_session(&parent).unwrap();
    assert!(!parent.exists());
    assert!(!child.exists(), "direct child subagent must be deleted");
    assert!(!grandchild.exists(), "grandchild subagent must be deleted");
    assert!(!great_grandchild_gz.exists(), "compressed great-grandchild subagent must be deleted");
    assert!(fork.exists(), "independent user fork must remain untouched");
    assert!(other_child.exists(), "unrelated session subagent must remain untouched");
}

#[test]
fn delete_session_by_plain_path_removes_compressed_only_and_interrupted_temp_artifacts() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_gzonly.jsonl");
    let gz = crate::compression::compressed_path(&plain);
    let other_plain = dir.path().join("2026-01-01T00-00-01_other.jsonl");
    {
        let mut enc = flate2::write::GzEncoder::new(File::create(&gz).unwrap(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, b"{\"type\":\"session\",\"version\":3,\"session_id\":\"gzonly\"}\n")
            .unwrap();
        enc.finish().unwrap();
    }
    let c_temp = dir.path().join(format!(
        "{}crash{}",
        crate::compression::session_temp_prefix(crate::compression::COMPRESS_TEMP_PREFIX, &plain),
        crate::compression::TEMP_SUFFIX
    ));
    let d_temp = dir.path().join(format!(
        "{}crash{}",
        crate::compression::session_temp_prefix(crate::compression::DECOMPRESS_TEMP_PREFIX, &plain),
        crate::compression::TEMP_SUFFIX
    ));
    let unrelated_temp = dir.path().join(format!(
        "{}keep{}",
        crate::compression::session_temp_prefix(crate::compression::COMPRESS_TEMP_PREFIX, &other_plain),
        crate::compression::TEMP_SUFFIX
    ));
    std::fs::write(&c_temp, b"partial-compress").unwrap();
    std::fs::write(&d_temp, b"partial-decompress").unwrap();
    std::fs::write(&unrelated_temp, b"other-session-temp").unwrap();

    let files = session_files(&plain);
    assert!(files.contains(&plain) && files.contains(&gz));
    assert!(files.contains(&c_temp) && files.contains(&d_temp));
    assert!(!files.contains(&unrelated_temp));

    delete_session(&plain).unwrap();
    assert!(!gz.exists(), "delete via plain path must remove compressed-only representation");
    assert!(!c_temp.exists(), "interrupted compression temp file must be deleted");
    assert!(!d_temp.exists(), "interrupted decompression temp file must be deleted");
    assert!(unrelated_temp.exists(), "unrelated session temp file must remain untouched");
    assert!(!lock_path(&plain).exists());
}

#[test]
fn deleting_a_session_with_70kib_legacy_headers_removes_parent_and_children() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent-70k.jsonl");
    let child = dir.path().join("agents/run1/000-child-70k.jsonl");
    let grandchild_gz = dir.path().join("agents/run2/000-grand-70k.jsonl.gz");
    let other = dir.path().join("agents/run1/001-other.jsonl");

    let big_blob = "m".repeat(70 * 1024);
    let parent_hdr = json!({
        "type": "session",
        "version": CURRENT_VERSION,
        "session_id": "P-70K",
        "meta": { "blob": big_blob },
    });
    let child_hdr = json!({
        "type": "session",
        "version": CURRENT_VERSION,
        "session_id": "C-70K",
        "parent_session_id": "P-70K",
        "meta": { "blob": big_blob },
    });
    let grand_hdr = json!({
        "type": "session",
        "version": CURRENT_VERSION,
        "session_id": "G-70K",
        "parent_session_id": "C-70K",
        "meta": { "blob": big_blob },
    });

    std::fs::write(&parent, format!("{parent_hdr}\n")).unwrap();
    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
    std::fs::write(&child, format!("{child_hdr}\n")).unwrap();
    std::fs::write(
        &other,
        "{\"type\":\"session\",\"version\":3,\"session_id\":\"OTHER\",\"parent_session_id\":\"X\"}\n",
    )
    .unwrap();
    std::fs::create_dir_all(grandchild_gz.parent().unwrap()).unwrap();
    {
        let mut enc =
            flate2::write::GzEncoder::new(File::create(&grandchild_gz).unwrap(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, format!("{grand_hdr}\n").as_bytes()).unwrap();
        enc.finish().unwrap();
    }

    let discovered = session_files(&parent);
    assert!(discovered.contains(&parent));
    assert!(discovered.contains(&child));
    assert!(discovered.contains(&grandchild_gz));
    assert!(!discovered.contains(&other));

    delete_session(&parent).unwrap();
    assert!(!parent.exists(), "70 KiB parent session must delete cleanly");
    assert!(!child.exists(), "70 KiB child session must not be orphaned on parent delete");
    assert!(!grandchild_gz.exists(), "70 KiB gzip grandchild must not be orphaned on parent delete");
    assert!(other.exists(), "unrelated sibling in run dir must remain intact");
}
