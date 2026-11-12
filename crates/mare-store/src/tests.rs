use super::*;
use crate::files::backup_path;
use crate::lock::BETWEEN_OPEN_AND_LOCK;
use crate::session_file::FAIL_NEXT_SYNC;
use serde_json::json;

#[test]
fn session_lock_is_exclusive_across_handles() {
    // a child forked by another test inherits our fds until it execs, keeping the flock alive
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let mut a = SessionFile::open(&p).unwrap();
    // a second open in the same process is refused (in-process registry), never interleaved
    let err = SessionFile::open(&p).err().expect("second open refused").to_string();
    assert!(err.contains(OPEN_HERE), "{err}");
    a.append(&json!({"type":"message","id":"a"}), true).unwrap();
    drop(a);
    // once closed, it can be opened again
    drop(SessionFile::open(&p).unwrap());
    // another holder (stands in for another process): opening fails with LOCKED
    let other = std::fs::File::open(lock_path(&p)).unwrap();
    other.try_lock().unwrap();
    let err = SessionFile::open(&p).err().unwrap().to_string();
    assert!(err.contains(LOCKED), "{err}");
    drop(other);
    SessionFile::open(&p).unwrap();
}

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

const V1: &str = "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"m\"}\n";

#[test]
fn migration_keeps_a_backup_and_rewrites_the_session_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    std::fs::write(&p, V1).unwrap();
    let mut f = SessionFile::open(&p).unwrap(); // writers migrate (under the lock)
    assert_eq!(f.path(), p.as_path(), "same file");
    f.append(&json!({"type":"message","id":"m2"}), true).unwrap();
    drop(f);
    assert_eq!(std::fs::read_to_string(dir.path().join("old.jsonl.v1.bak")).unwrap(), V1, "backup of the original");
    let back = read_entries(&p).unwrap();
    assert_eq!(back[0]["version"], CURRENT_VERSION);
    assert_eq!(back.len(), 3);
    assert_eq!(list_sessions(dir.path()).len(), 1, "the backup isn't a session");
    assert_eq!(session_files(&p).len(), 3, "session, lock and backup are deleted together");
    assert!(
        std::fs::read_dir(dir.path()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp"))
    );
}

#[test]
fn read_only_access_to_an_old_format_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    std::fs::write(&p, V1).unwrap();
    let back = read_entries(&p).unwrap();
    assert_eq!(back[0]["version"], CURRENT_VERSION, "migrated in memory");
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(names, vec![std::ffi::OsString::from("old.jsonl")], "no file written");
}

const SESSION: &str = "{\"type\":\"session\",\"id\":\"s\",\"version\":2}\n";

/// Windows: private DACLs (`mare_shared::private`), below a directory open to everyone.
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
    std::fs::write(&p, "{\"id\":\"a\"}\n{\"id\":\"b\"}\nnot json\n{\"id\":\"c\"}\n").unwrap();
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
fn migration_under_the_lock_keeps_the_lock_valid() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    std::fs::write(&p, "{\"type\":\"session\",\"id\":\"s\"}\n").unwrap();
    let f = SessionFile::open(&p).unwrap(); // migrates: temp file + rename over the session
    assert_eq!(read_header(&p).unwrap()["version"], CURRENT_VERSION);
    // the lock lives on <session>.lock, so the rename did not drop it
    let other = File::open(lock_path(&p)).unwrap();
    assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    drop(f);
    other.try_lock().unwrap();
}

#[test]
fn reads_never_modify_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    // an old format, a torn tail: a writer would migrate and repair — readers must not
    let body = "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"m\"}\n{\"ty";
    std::fs::write(&p, body).unwrap();
    read_entries(&p).unwrap();
    read_entries_lenient(&p).unwrap();
    reverse::read_from_compaction(&p).unwrap();
    reverse::read_tail(&p, 5).unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
    assert!(!dir.path().join("old.jsonl.v1.bak").exists(), "no migration backup from a read");
}

/// Child half of `one_writer_across_processes`: open the session, report, hold it a while.
#[test]
fn session_writer_child() {
    let Ok(path) = std::env::var("MARE_SESSION_CHILD") else { return };
    match SessionFile::open(Path::new(&path)) {
        Ok(mut f) => {
            f.append(&json!({"type":"message","id":std::process::id().to_string()}), true).unwrap();
            println!("RESULT writer");
            std::thread::sleep(std::time::Duration::from_millis(800));
        }
        Err(e) if e.to_string().contains(LOCKED) => println!("RESULT locked"),
        Err(e) => println!("RESULT error {e}"),
    }
}

#[test]
fn one_writer_across_processes() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var("MARE_SESSION_CHILD").is_ok() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    // an old-format file: whoever wins also migrates (rename) — the loser must still be refused
    std::fs::write(&p, "{\"type\":\"session\",\"id\":\"s\"}\n").unwrap();
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..2)
        .map(|_| {
            std::process::Command::new(&exe)
                .args(["--exact", "tests::session_writer_child", "--test-threads=1", "--nocapture"])
                .env("MARE_SESSION_CHILD", &p)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let results: Vec<String> = children
        .into_iter()
        .map(|c| {
            let out = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap();
            out.lines().find_map(|l| l.split_once("RESULT ").map(|(_, r)| r.trim().to_string())).unwrap_or_default()
        })
        .collect();
    let writers = results.iter().filter(|r| *r == "writer").count();
    let locked = results.iter().filter(|r| *r == "locked").count();
    assert_eq!((writers, locked), (1, 1), "{results:?}");
    assert_eq!(read_entries(&p).unwrap().len(), 2, "exactly one writer appended");
}

/// Child half of `reader_freezes_the_end_and_skips_an_entry_still_being_written`: the
/// writer, mid-way through writing an entry, finishes it when told to (stdin).
#[test]
fn half_written_child() {
    let Ok(path) = std::env::var("MARE_HALF_CHILD") else { return };
    let mut f = SessionFile::open(Path::new(&path)).unwrap();
    f.append_batch(&[json!({"type":"message","id":"m0"}), json!({"type":"message","id":"m1"})], true).unwrap();
    // an entry in flight: the first half reached the file, the rest hasn't yet
    let mut raw = OpenOptions::new().append(true).open(&path).unwrap();
    raw.write_all(b"{\"type\":\"message\",").unwrap();
    println!("MARK half");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    raw.write_all(b"\"id\":\"m2\"}\n").unwrap();
    raw.sync_data().unwrap();
    println!("MARK done");
    line.clear();
    std::io::stdin().read_line(&mut line).unwrap();
    drop(f);
}

#[test]
fn reader_freezes_the_end_and_skips_an_entry_still_being_written() {
    use std::io::BufRead;
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var("MARE_HALF_CHILD").is_ok() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::half_written_child", "--test-threads=1", "--nocapture"])
        .env("MARE_HALF_CHILD", &p)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    let wait_for = |out: &mut std::io::BufReader<std::process::ChildStdout>, mark: &str| {
        let mut line = String::new();
        while out.read_line(&mut line).unwrap() > 0 {
            if line.contains(mark) {
                return;
            }
            line.clear();
        }
        panic!("child ended before {mark}");
    };
    let ids = |v: Vec<Value>| v.iter().map(|e| e["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    wait_for(&mut out, "MARK half");
    let before = std::fs::read(&p).unwrap();
    // lock-free readers while the writer holds the lock: only complete entries count
    assert_eq!(ids(read_entries(&p).unwrap()), ["m0", "m1"]);
    assert_eq!(ids(reverse::read_from_compaction(&p).unwrap().entries), ["m0", "m1"]);
    assert_eq!(ids(read_entries_lenient(&p).unwrap().0), ["m0", "m1"]);
    assert_eq!(std::fs::read(&p).unwrap(), before, "readers never touch the file");
    // a reverse scan freezes its end when it starts: later appends are not seen
    let mut frozen = reverse::ReverseLines::open(&p).unwrap();
    writeln!(stdin, "finish").unwrap();
    wait_for(&mut out, "MARK done");
    assert!(frozen.all(|l| !String::from_utf8_lossy(&l.unwrap()).contains("m2")));
    assert_eq!(ids(read_entries(&p).unwrap()), ["m0", "m1", "m2"]);
    writeln!(stdin, "exit").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn lock_is_retried_when_the_lock_file_was_replaced_before_locking() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let lp = lock_path(&p);
    std::fs::write(&lp, "").unwrap();
    // between our open and our flock, someone unlinks the lock file, recreates it and holds
    // the new one: our flock on the old inode succeeds, but the re-check must catch it
    let held = std::rc::Rc::new(std::cell::RefCell::new(None));
    let h2 = held.clone();
    let lp2 = lp.clone();
    BETWEEN_OPEN_AND_LOCK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            std::fs::remove_file(&lp2).unwrap();
            let f = OpenOptions::new().create(true).truncate(false).write(true).open(&lp2).unwrap();
            f.try_lock().unwrap();
            *h2.borrow_mut() = Some(f);
        }));
    });
    let err = SessionFile::open(&p).err().expect("the live lock file is held").to_string();
    assert!(err.contains(LOCKED), "{err}");
    drop(held.borrow_mut().take());
    SessionFile::open(&p).unwrap();
}

#[test]
fn failed_batch_is_truncated_back_to_before_it() {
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
fn migration_keeps_unknown_fields_and_entry_types() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("old.jsonl");
    let body = "{\"type\":\"session\",\"id\":\"s\",\"future\":{\"x\":1}}\n\
                {\"type\":\"hologram\",\"id\":\"h\",\"payload\":[1,2]}\n\
                {\"type\":\"message\",\"id\":\"m\",\"extra\":\"kept\"}\n";
    std::fs::write(&p, body).unwrap();
    drop(SessionFile::open(&p).unwrap()); // migrates under the lock
    let back = read_entries(&p).unwrap();
    assert_eq!(back[0]["version"], CURRENT_VERSION);
    assert_eq!(back[0]["future"]["x"], 1, "unknown header field kept");
    assert_eq!(back[1]["type"], "hologram", "unknown entry type kept");
    assert_eq!(back[1]["payload"][1], 2);
    assert_eq!(back[2]["extra"], "kept");
}

/// `/delete`: under the lock — refused while another holder has the session; otherwise the
/// session goes with everything that belongs to it, including its sub-agents' sessions.
#[test]
fn delete_takes_the_lock_and_removes_everything_of_the_session() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("2026-01-01T00-00-00_abcd.jsonl");
    std::fs::write(&p, "{\"type\":\"session\",\"id\":\"S1\",\"version\":2}\n").unwrap();
    std::fs::write(backup_path(&p, 1), "old").unwrap();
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
        std::fs::write(d.join(n), format!("{{\"type\":\"session\",\"id\":\"{n}\",\"parent_session\":\"{parent}\"}}\n"))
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
    for gone in [p.clone(), lock_path(&p), backup_path(&p, 1), att, snaps, mine, shared.join("000-b.jsonl")] {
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
    std::fs::write(&session, "{\"type\":\"session\",\"id\":\"S\"}\n").unwrap();
    let run = dir.path().join("agents/run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("000-child.jsonl"), "{\"type\":\"session\",\"id\":\"C\",\"parent_session\":\"S\"}\n")
        .unwrap();
    std::fs::write(run.join("unrelated.txt"), "keep me too").unwrap();
    std::fs::write(run.join("unrelated.jsonl"), "{\"type\":\"other\",\"parent_session\":\"S\"}\n").unwrap();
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
    std::fs::write(&session, "{\"type\":\"session\",\"id\":\"S\"}\n").unwrap();
    let run = outside.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let child = run.join("child.jsonl");
    std::fs::write(&child, "{\"type\":\"session\",\"id\":\"C\",\"parent_session\":\"S\"}\n").unwrap();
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
    p.append(&json!({"type":"session", "version":CURRENT_VERSION, "id":"parent"}), true).unwrap();
    drop(p);
    let mut c = SessionFile::open(&child).unwrap();
    c.append(&json!({"type":"session", "version":CURRENT_VERSION, "id":"child", "parent_session":"parent"}), true)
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
    p.append(&json!({"type":"session", "version":CURRENT_VERSION, "id":"parent"}), true).unwrap();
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
                    &json!({"type":"session", "version":CURRENT_VERSION, "id":"late", "parent_session":"parent"}),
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
