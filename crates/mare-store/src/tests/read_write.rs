use super::*;
use crate::files::backup_path;
use crate::session_file::FAIL_NEXT_SYNC;
use serde_json::json;

#[test]
fn roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a/b.jsonl");
    let mut f = SessionFile::open(&p).unwrap();
    let entries = vec![
        json!({"type":"session","id":"s1","cwd":"/x","version":2}),
        json!({"type":"message","id":"m1","parent":null,"message":{"role":"user","content":[{"type":"text","text":"你好\nworld"}]}}),
        json!({"type":"message","id":"m2","parent":"m1","message":{"role":"assistant","content":[]}}),
    ];
    for e in &entries {
        f.append(e, true).unwrap();
    }
    drop(f);
    // torn trailing write is tolerated
    std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"type\":\"mess").unwrap();
    let back = read_entries(&p).unwrap();
    assert_eq!(back, entries);
    assert_eq!(read_header(&p).unwrap()["id"], "s1");
    // reopen and append continues the same file
    let mut f = SessionFile::open(&p).unwrap();
    f.append(&json!({"type":"leaf","target":"m1"}), false).unwrap();
    assert!(f.flush().unwrap());
    let back = read_entries(&p).unwrap();
    // the torn line is skipped; the new entry starts on its own line
    assert_eq!(&back[..3], &entries[..]);
    assert_eq!(back.len(), 4);
    assert_eq!(back[3]["type"], "leaf");
    let list = list_sessions(&dir.path().join("a"));
    assert_eq!(list.len(), 1);
}

#[test]
fn session_dirs_and_files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(dir.path());
    let p = dir.path().join("proj/s.jsonl");
    let mut f = SessionFile::open(&p).unwrap();
    f.append(&json!({"type":"session","id":"s","version":CURRENT_VERSION}), true).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("proj")), 0o700);
        assert_eq!(mode(&p), 0o600);
        assert_eq!(mode(&lock_path(&p)), 0o600);
    }
    #[cfg(windows)]
    for p in [dir.path().join("proj"), p.clone(), lock_path(&p)] {
        assert_eq!(mare_shared::private::check(&p), Ok(()));
    }
}

#[test]
fn lenient_read_reports_skipped_lines_and_the_intact_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    std::fs::write(&p, "{\"type\":\"session\",\"version\":2,\"id\":\"a\"}\n{\"id\":\"b\"}\nnot json\n{\"id\":\"c\"}\n")
        .unwrap();
    let (entries, skipped, intact) = read_entries_lenient(&p).unwrap();
    // the view shows everything readable and says how much was skipped; a fork copies only
    // what precedes the first bad line
    assert_eq!((entries.len(), skipped, intact), (3, 1, 2));
}

#[test]
fn corrupt_middle_line_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let body =
        format!("{SESSION}{{\"type\":\"message\",\"id\":\"m1\"}}\nnot json\n{{\"type\":\"message\",\"id\":\"m2\"}}\n");
    std::fs::write(&p, &body).unwrap();
    let err = SessionFile::open(&p).err().expect("not opened writable").to_string();
    assert!(err.contains(CORRUPT) && err.contains("line 3"), "{err}");
    assert!(read_entries(&p).unwrap_err().to_string().contains(CORRUPT));
    assert!(reverse::read_from_compaction(&p).err().unwrap().to_string().contains(CORRUPT));
    // the read-only view still shows what parses, and says how much it skipped
    let (entries, skipped, _) = read_entries_lenient(&p).unwrap();
    assert_eq!((entries.len(), skipped), (3, 1));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "bytes unchanged");
}

#[test]
fn torn_tail_is_ignored_by_readers_and_cut_before_the_next_append() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    // an unterminated final entry is torn even when it happens to parse
    for tail in ["{\"type\":\"mess", "{\"type\":\"message\",\"id\":\"half\"}"] {
        let body = format!("{SESSION}{{\"type\":\"message\",\"id\":\"m1\"}}\n{tail}");
        std::fs::write(&p, &body).unwrap();
        assert_eq!(read_entries(&p).unwrap().len(), 2, "torn final entry not counted");
        assert_eq!(check_file(&p).unwrap(), tail.len() as u64, "doctor sees the torn tail");
        assert_eq!(reverse::read_from_compaction(&p).unwrap().entries.len(), 2);
        let mut f = SessionFile::open(&p).unwrap();
        assert_eq!(f.stats().torn_bytes, tail.len() as u64);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "opening alone changes nothing");
        f.append(&json!({"type":"message","id":"m2"}), true).unwrap();
        drop(f);
        let back = read_entries(&p).unwrap();
        assert_eq!(back.iter().map(|e| e["id"].as_str().unwrap()).collect::<Vec<_>>(), ["s", "m1", "m2"]);
        assert_eq!(check_file(&p).unwrap(), 0, "repaired by the append");
    }
    // a bad complete line is damage, not a torn tail
    std::fs::write(&p, format!("{SESSION}not json\n")).unwrap();
    assert!(check_file(&p).unwrap_err().to_string().contains(CORRUPT));
}

#[test]
fn reads_never_modify_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    // a torn tail: a writer would repair it — readers must not
    let body = "{\"type\":\"session\",\"id\":\"s\",\"version\":2}\n{\"type\":\"message\",\"id\":\"m\"}\n{\"ty";
    std::fs::write(&p, body).unwrap();
    read_entries(&p).unwrap();
    read_entries_lenient(&p).unwrap();
    reverse::read_from_compaction(&p).unwrap();
    reverse::read_tail(&p, 5).unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
    assert!(!dir.path().join("old.jsonl.v1.bak").exists(), "no migration backup from a read");
}

#[test]
fn failed_batch_is_truncated_back_to_before_it() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let mut f = SessionFile::open(&p).unwrap();
    f.append(&json!({"type":"session","id":"s","version":2}), true).unwrap();
    let before = std::fs::read(&p).unwrap();
    FAIL_NEXT_SYNC.with(|f| f.set(true));
    let batch = [json!({"type":"message","id":"a"}), json!({"type":"message","id":"b"})];
    assert!(f.append_batch(&batch, true).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), before, "the failed batch left nothing behind");
    // the writer's bookkeeping matches the file: retrying the batch gives a consistent file
    f.append_batch(&batch, true).unwrap();
    let c = f.checkpoint().unwrap().unwrap();
    drop(f);
    assert_eq!(read_entries(&p).unwrap().len(), 3);
    // a fresh full open agrees on the anchor
    assert_eq!(SessionFile::open(&p).unwrap().checkpoint().unwrap().unwrap(), c);
}

fn checkpointed(dir: &Path) -> (PathBuf, Checkpoint) {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("s.jsonl");
    std::fs::write(&p, SESSION).unwrap();
    let mut f = SessionFile::open(&p).unwrap();
    for i in 0..3 {
        f.append(&json!({"type":"message","id":format!("m{i}"),"text":"hello"}), false).unwrap();
    }
    let c = f.checkpoint().unwrap().unwrap();
    assert_eq!(c.len, std::fs::metadata(&p).unwrap().len());
    (p, c)
}

#[test]
fn matching_checkpoint_validates_only_what_follows_it() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let (p, c) = checkpointed(dir.path());
    // appended after the checkpoint (e.g. by a run that later crashed)
    OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"type\":\"leaf\"}\n").unwrap();
    let mut f = SessionFile::open_with(&p, Some(&c)).unwrap();
    // only length + mtime were compared: nothing before the checkpoint was read
    assert_eq!((f.stats().scanned_from, f.stats().checkpoint_mismatch), (c.len, false));
    let c2 = f.checkpoint().unwrap().unwrap();
    drop(f);
    assert_eq!(c2.len, std::fs::metadata(&p).unwrap().len());
}

#[test]
fn checkpoint_mismatch_forces_a_full_scan_before_writing() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    // edited outside mare, same length: the mtime moved → full scan (still valid JSON, so it
    // opens; content integrity of valid JSON is out of scope — SPEC §3.6 part four)
    let (p, c) = checkpointed(&dir.path().join("edit"));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let body = std::fs::read_to_string(&p).unwrap().replacen("hello", "HELLO", 1);
    std::fs::write(&p, &body).unwrap();
    let f = SessionFile::open_with(&p, Some(&c)).unwrap();
    assert_eq!((f.stats().scanned_from, f.stats().checkpoint_mismatch), (0, true));
    drop(f);
    // shorter than the checkpoint, with a bad line in the old prefix: caught by the full scan
    let (p, c) = checkpointed(&dir.path().join("bad"));
    let body = std::fs::read_to_string(&p).unwrap().replacen("{\"type\":\"message\"", "{oops", 1);
    std::fs::write(&p, &body).unwrap();
    let err = SessionFile::open_with(&p, Some(&c)).err().unwrap().to_string();
    assert!(err.contains(CORRUPT), "{err}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "left untouched");
}

#[test]
fn readers_retry_while_the_file_changes_and_report_instability() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    std::fs::write(&p, SESSION).unwrap();
    let grow = |p: &Path| OpenOptions::new().append(true).open(p).unwrap().write_all(b"{\"type\":\"leaf\"}\n").unwrap();
    // changed during the first read only (a batch landing): read again, then stable
    let mut calls = 0;
    let (_, stable) = stable_read(&p, || {
        calls += 1;
        if calls == 1 {
            grow(&p);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!((calls, stable), (2, true));
    // shrinking during the read (a writer rolling back its failed batch) also re-reads
    let len = std::fs::metadata(&p).unwrap().len();
    let mut calls = 0;
    let (_, stable) = stable_read(&p, || {
        calls += 1;
        if calls == 1 {
            OpenOptions::new().write(true).open(&p).unwrap().set_len(len - 16).unwrap();
        }
        Ok(())
    })
    .unwrap();
    assert_eq!((calls, stable), (2, true));
    // changing on every try: give up after STABLE_READ_TRIES, marked unstable
    let mut calls = 0;
    let (_, stable) = stable_read(&p, || {
        calls += 1;
        grow(&p);
        Ok(())
    })
    .unwrap();
    assert_eq!((calls, stable), (STABLE_READ_TRIES, false));
    assert!(read_entries_stable(&p).unwrap().1, "quiet file: stable");
}

#[test]
fn resuming_a_missing_file_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("proj/gone.jsonl");
    let err = SessionFile::open_existing(&p, None).err().expect("refused").to_string();
    assert!(err.contains(NOT_FOUND), "{err}");
    assert!(!p.exists() && !lock_path(&p).exists(), "no headerless session, no lock file");
    // an existing one opens; opening alone never touches it (no mtime change; Codex
    // recorder_tests.rs:150)
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, SESSION).unwrap();
    let before = std::fs::metadata(&p).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    drop(SessionFile::open_existing(&p, None).unwrap());
    assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), SESSION);
}

#[test]
fn unsupported_session_version_cannot_be_opened_for_writing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("future.jsonl");
    let body = "{\"type\":\"session\",\"id\":\"s\",\"version\":99}\n{\"type\":\"message\"}\n{\"torn\"";
    std::fs::write(&p, body).unwrap();
    std::fs::write(backup_path(&p, 1), "backup").unwrap();
    let stamp = crate::stamp(&p).unwrap();
    let checkpoint = Checkpoint { len: body.find("{\"torn\"").unwrap() as u64, mtime_ns: stamp.mtime_ns };
    for result in
        [SessionFile::open(&p), SessionFile::open_existing(&p, None), SessionFile::open_with(&p, Some(&checkpoint))]
    {
        assert!(result.is_err(), "unsupported version must be refused");
    }
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
    assert_eq!(std::fs::read_to_string(backup_path(&p, 1)).unwrap(), "backup");
}

#[test]
fn unsupported_versions_are_rejected_by_all_session_paths_without_mutation() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    for (index, version) in
        ["1", "0", "-1", "2.5", "\"2\"", "null", "18446744073709551616", "99", "missing"].into_iter().enumerate()
    {
        let p = dir.path().join(format!("version-{index}.jsonl"));
        let v = if version == "missing" { String::new() } else { format!(",\"version\":{version}") };
        let body = format!("{{\"type\":\"session\",\"id\":\"s\"{v}}}\n{{\"type\":\"message\"}}\n{{\"torn\"");
        std::fs::write(&p, &body).unwrap();
        let backup = backup_path(&p, 1);
        std::fs::write(&backup, "keep").unwrap();
        let error = SessionFile::open_existing(&p, None).err().unwrap().to_string();
        assert!(error.contains(UNSUPPORTED_VERSION), "{version}: {error}");
        for result in [
            read_entries(&p).map(|_| ()),
            read_entries_stable(&p).map(|_| ()),
            read_entries_lenient(&p).map(|_| ()),
            read_entries_lenient_stable(&p).map(|_| ()),
            reverse::read_from_compaction(&p).map(|_| ()),
            reverse::read_tail(&p, 3).map(|_| ()),
            reverse::read_head(&p, 3, 1000).map(|_| ()),
            check_file(&p).map(|_| ()),
        ] {
            assert!(result.unwrap_err().to_string().contains(UNSUPPORTED_VERSION), "{version}");
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "keep");
        delete_session(&p).expect("a verified session file can be explicitly deleted even if its version is unknown");
        assert!(!p.exists());
        assert!(!backup.exists());
    }
}

#[test]
fn failed_first_batch_can_reopen_empty_new_session_and_retry() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("new.jsonl");
    let entries = [json!({"type":"session","version":2,"id":"s"}), json!({"type":"message","id":"m"})];
    let mut file = SessionFile::open(&p).unwrap();
    FAIL_NEXT_SYNC.with(|f| f.set(true));
    assert!(file.append_batch(&entries, true).is_err());
    assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
    drop(file);
    assert!(SessionFile::open_existing(&p, None).is_err(), "an empty file is not a resumable session");
    let mut reopened = SessionFile::open(&p).expect("retry the first write after rollback");
    assert!(reopened.append(&json!({"type":"message","id":"bad"}), true).is_err());
    reopened.append_batch(&entries, true).unwrap();
    drop(reopened);
    assert_eq!(read_entries(&p).unwrap(), entries);
}

#[test]
fn new_session_requires_supported_header_before_first_append() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("new.jsonl");
    let mut f = SessionFile::open(&p).unwrap();
    assert!(
        f.append(&json!({"type":"session","version":99}), true).unwrap_err().to_string().contains(UNSUPPORTED_VERSION)
    );
    assert!(f.append(&json!({"type":"message"}), true).is_err());
    assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
    f.append(&json!({"type":"session","version":CURRENT_VERSION,"id":"s","future":{"x":1}}), true).unwrap();
    drop(f);
    let mut f = SessionFile::open(&p).unwrap();
    f.append(&json!({"type":"unrecognized","value":42}), true).unwrap();
    drop(f);
    let entries = read_entries(&p).unwrap();
    assert_eq!(entries[0]["future"]["x"], 1);
    assert_eq!(entries[1]["type"], "unrecognized");
}

#[test]
fn a_new_session_file_can_be_opened_written_and_reopened() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new-session.jsonl");
    let mut file = SessionFile::open(&path).unwrap();
    file.append(&json!({"type":"session", "version":CURRENT_VERSION, "id":"new"}), true).unwrap();
    drop(file);
    let file = SessionFile::open_existing(&path, None).unwrap();
    assert_eq!(read_entries(&path).unwrap()[0]["id"], "new");
    drop(file);
}

#[test]
fn create_new_never_opens_or_changes_an_existing_session() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("existing.jsonl");
    std::fs::write(&p, SESSION).unwrap();
    assert!(SessionFile::create_new(&p).err().unwrap().to_string().contains("already exists"));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), SESSION);
}

#[test]
fn a_create_new_session_file_can_be_opened_written_and_reopened() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new-session.jsonl");
    let mut file = SessionFile::create_new(&path).unwrap();
    file.append(&json!({"type":"session", "version":CURRENT_VERSION, "id":"new"}), true).unwrap();
    drop(file);
    let file = SessionFile::open_existing(&path, None).unwrap();
    assert_eq!(read_entries(&path).unwrap()[0]["id"], "new");
    drop(file);
}
