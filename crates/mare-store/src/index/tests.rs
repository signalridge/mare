use super::*;
use serde_json::{Value, json};
use std::io::Write;

/// Own every cached index opened below a test directory before deleting its files.
struct OwnedTempDir(Option<tempfile::TempDir>);

impl OwnedTempDir {
    fn new() -> Self {
        Self(Some(tempfile::tempdir().unwrap()))
    }

    fn path(&self) -> &Path {
        self.0.as_ref().unwrap().path()
    }

    fn cleanup(&mut self) -> Result<()> {
        let Some(directory) = self.0.take() else { return Ok(()) };
        let roots: Vec<_> = OPEN
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(root, _)| root.starts_with(directory.path()))
            .map(|(root, _)| root.clone())
            .collect();
        let mut errors = Vec::new();
        for root in roots {
            if let Err(error) = close_idle(&root) {
                errors.push(format!("close test index {}: {error}", root.display()));
            }
        }
        let path = directory.path().to_path_buf();
        if let Err(error) = directory.close() {
            errors.push(format!("remove test directory {}: {error}", path.display()));
        }
        anyhow::ensure!(errors.is_empty(), "{}", errors.join("\n"));
        Ok(())
    }

    fn close(mut self) -> Result<()> {
        self.cleanup()
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            if std::thread::panicking() {
                eprintln!("{error:#}");
            } else {
                panic!("{error:#}");
            }
        }
    }
}

fn append(p: &Path, lines: &[Value]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
}

fn header(id: &str, cwd: &str) -> Value {
    json!({"type":"session","version":2,"id":id,"cwd":cwd,"created":1})
}

fn user(id: &str, text: &str, ts: i64) -> Value {
    json!({"type":"message","id":id,"timestamp":ts,"message":{"role":"user","content":[{"type":"text","text":text}]}})
}

fn ids(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|r| r.id.as_str()).collect()
}

fn all(ix: &Index) -> Vec<Row> {
    ix.list(&Query { kinds: Kinds::Any, ..Default::default() }).unwrap().0
}

fn checkpoint(path: &Path) -> crate::Checkpoint {
    let mut file = crate::SessionFile::open_existing(path, None).unwrap();
    file.checkpoint().unwrap().unwrap()
}

/// Order is the index's own counter: a row moves up when it gains messages (whatever the
/// clock says), a rename / label / archive changes its column without reordering, and a
/// session written while the index was offline is caught up from its watermark.
#[test]
fn rows_follow_their_files_and_sort_by_activity() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let (a, b) = (root.join("--w--/a.jsonl"), root.join("--w--/b.jsonl"));
    let mut ix = Index::open(root).unwrap();
    assert_eq!(ix.status(), &Status::Created);
    assert!(ix.ensure_built().unwrap());
    append(&a, &[header("a", "/w"), user("1", "first", 2000)]);
    append(&b, &[header("b", "/w"), user("1", "second", 1000)]); // the clock went back
    ix.update(&a, Some("/w")).unwrap();
    ix.update(&b, Some("/w")).unwrap();
    assert_eq!(ids(&all(&ix)), ["b", "a"]);
    append(&a, &[json!({"type":"name","name":"Named"}), json!({"type":"archive","archived":true,"timestamp":5})]);
    let r = ix.update(&a, None).unwrap().unwrap();
    assert_eq!((r.title.as_deref(), r.archived_at), (Some("Named"), Some(5)));
    assert_eq!(ids(&all(&ix)), ["b", "a"], "a rename / archive doesn't reorder");
    append(&a, &[user("2", "more", 10)]);
    ix.update(&a, None).unwrap();
    assert_eq!(ids(&all(&ix)), ["a", "b"], "new messages move it up");
    assert_eq!(all(&ix)[0].message_count, 2);
    // the live writer's directory is kept over the header's
    assert_eq!(all(&ix)[0].cwd, "/w");
    let unchanged = all(&ix);
    ix.update(&a, None).unwrap();
    assert_eq!(all(&ix), unchanged, "nothing appended: nothing changes");
    // a file deleted behind the index's back loses its row on the next update
    std::fs::remove_file(&b).unwrap();
    assert_eq!(ix.update(&b, None).unwrap(), None);
    assert_eq!(ids(&all(&ix)), ["a"]);
}

#[test]
fn listing_filters_pages_and_counts() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let mut ix = Index::open(root).unwrap();
    ix.ensure_built().unwrap();
    for (i, cwd) in ["/w", "/w", "/x", "/w"].iter().enumerate() {
        let p = root.join(format!("--s--/{i}.jsonl"));
        append(&p, &[header(&format!("id{i}"), cwd), user("1", "hi", i as i64)]);
        ix.update(&p, None).unwrap();
    }
    let empty = root.join("--s--/empty.jsonl");
    append(&empty, &[header("idE", "/w")]);
    ix.update(&empty, None).unwrap();
    let agent = root.join("--s--/agents/r/000-a.jsonl");
    append(&agent, &[json!({"type":"session","version":2,"id":"ag","parent_session":"id0","cwd":"/w"})]);
    ix.update(&agent, None).unwrap();
    append(&root.join("--s--/1.jsonl"), &[json!({"type":"archive","archived":true})]);
    ix.update(&root.join("--s--/1.jsonl"), None).unwrap();

    let q = |f: &dyn Fn(&mut Query)| {
        let mut q = Query { archived: Some(false), ..Default::default() };
        f(&mut q);
        let (rows, total) = ix.list(&q).unwrap();
        (ids(&rows).into_iter().map(str::to_string).collect::<Vec<_>>(), total)
    };
    assert_eq!(q(&|_| {}).0, ["idE", "id3", "id2", "id0"], "no agents, no archived");
    assert_eq!(q(&|q| q.nonempty = true).0, ["id3", "id2", "id0"]);
    assert_eq!(q(&|q| q.cwd = Some("/w".into())).0, ["idE", "id3", "id0"]);
    assert_eq!(q(&|q| q.archived = Some(true)).0, ["id1"]);
    assert_eq!(q(&|q| (q.limit, q.offset) = (Some(2), 1)), (vec!["id3".to_string(), "id2".to_string()], 4));
    assert_eq!(q(&|q| q.id_prefix = Some("id2".into())).0, ["id2"]);
    assert_eq!(q(&|q| (q.kinds, q.parent) = (Kinds::Agent, Some("id0".into()))).0, ["ag"]);
    // the degraded listing (no database) filters the same way
    let mut dq = Query { archived: Some(false), cwd: Some("/w".into()), ..Default::default() };
    let (rows, _) = scan_list(root, &dq).unwrap();
    let mut got = ids(&rows);
    got.sort();
    assert_eq!(got, ["id0", "id3", "idE"]);
    dq.kinds = Kinds::Agent;
    assert_eq!(ids(&scan_list(root, &dq).unwrap().0), ["ag"]);
    // deleting a session drops its sub-agents' rows too
    ix.remove(Some("id0"), None).unwrap();
    assert!(all(&ix).iter().all(|r| r.id != "id0" && r.id != "ag"));
}

#[test]
fn first_build_ignores_legacy_jsonl_index() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let session = root.join("--w--/a.jsonl");
    append(&session, &[header("a", "/w"), user("1", "x", 1)]);
    let old = dir.path().join("data/index.jsonl");
    append(&old, &[json!({"checkpoint":session,"len":12,"mtime_ns":34})]);
    let before = std::fs::read(&old).unwrap();
    let mut ix = Index::open(&root).unwrap();
    assert!(ix.ensure_built().unwrap());
    assert_eq!(ids(&all(&ix)), ["a"]);
    assert_eq!(ix.checkpoint(&session).unwrap(), None);
    assert_eq!(std::fs::read(&old).unwrap(), before);
    assert!(!dir.path().join("data/index.jsonl.migrated").exists());
}

#[test]
fn rebuilding_preserves_existing_sequence_and_exact_checkpoints() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let (a, b, c) = (root.join("--w--/a.jsonl"), root.join("--w--/b.jsonl"), root.join("--w--/c.jsonl"));
    append(&a, &[header("a", "/w"), user("1", "x", 3000)]);
    append(&b, &[header("b", "/w"), user("1", "y", 1000)]);
    append(&c, &[header("c", "/w"), user("1", "z", 2000)]);
    let mut index = Index::open(root).unwrap();
    assert!(index.ensure_built().unwrap());
    // Set an order which differs from wall-clock timestamps.
    append(&a, &[user("2", "later", 4)]);
    index.update(&a, None).unwrap();
    append(&b, &[user("2", "later", 5)]);
    index.update(&b, None).unwrap();
    let expected: Vec<String> = all(&index).iter().map(|row| row.id.clone()).collect();
    assert_eq!(expected[..2], ["b", "a"]);
    let ca = checkpoint(&a);
    let cb = checkpoint(&b);
    index.set_checkpoint(&a, &ca).unwrap();
    index.set_checkpoint(&b, &cb).unwrap();
    assert!(!index.ensure_built().unwrap(), "the initial build is not repeated");
    for _ in 0..2 {
        assert_eq!(index.rebuild().unwrap(), 3);
        assert_eq!(all(&index).iter().map(|row| row.id.clone()).collect::<Vec<_>>(), expected);
        assert_eq!(index.checkpoint(&a).unwrap(), Some(ca.clone()));
        assert_eq!(index.checkpoint(&b).unwrap(), Some(cb.clone()));
    }
}

/// A corrupt database is set aside and rebuilt from the session files.
#[test]
fn an_unusable_database_is_set_aside_and_rebuilt() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let a = root.join("--w--/a.jsonl");
    append(&a, &[header("a", "/w"), user("1", "x", 1)]);
    let db = root.join(DB_NAME);
    std::fs::write(&db, b"not a database, just some text that is long enough to have a header").unwrap();
    let mut ix = Index::open(root).unwrap();
    assert!(matches!(ix.status(), Status::Rebuilt(_)), "{:?}", ix.status());
    assert!(ix.ensure_built().unwrap());
    assert!(ix.take_notice().is_some());
    assert_eq!(ix.take_notice(), None);
    assert_eq!(ids(&all(&ix)), ["a"]);
    let kept = std::fs::read_dir(root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".bad-"));
    assert!(kept, "the corrupt file is kept aside");
}

/// Reconcile: unchanged files are only stat'ed, grown ones caught up, unknown ones added, rows
/// of deleted files dropped.
#[test]
fn reconcile_brings_the_index_in_line_with_the_files() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let (a, b) = (root.join("--w--/a.jsonl"), root.join("--w--/b.jsonl"));
    append(&a, &[header("a", "/w"), user("1", "x", 1)]);
    append(&b, &[header("b", "/w"), user("1", "y", 2)]);
    let s = ready(&root).unwrap();
    assert_eq!(reconcile(&s).unwrap(), Reconciled { files: 2, ..Default::default() }, "nothing to do");
    append(&a, &[user("2", "more", 3)]); // written by a mare that crashed before indexing it
    std::fs::remove_file(&b).unwrap();
    let c = root.join("--v--/c.jsonl");
    append(&c, &[header("c", "/v")]);
    let r = reconcile(&s).unwrap();
    assert_eq!((r.files, r.updated, r.removed), (2, 2, 1));
    let ix = s.lock().unwrap();
    let rows = all(&ix);
    assert_eq!(ids(&rows), ["a", "c"]);
    assert_eq!(rows[0].message_count, 2);
}

#[cfg(unix)]
#[test]
fn reconcile_does_not_catch_up_across_an_atomically_replaced_session() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("aaaa", "/old"), user("1", "first", 1)]);
    let s = ready(&root).unwrap();
    let before = all(&s.lock().unwrap());
    assert_eq!(ids(&before), ["aaaa"]);
    assert_eq!(before[0].indexed_len as u64, std::fs::metadata(&path).unwrap().len());

    // Keep the old prefix's byte length while replacing its id, then add a longer tail. A
    // watermark-only catch-up reads the tail and incorrectly combines it with the old row.
    let replacement = path.with_extension("replacement");
    append(
        &replacement,
        &[
            header("bbbb", "/new"),
            user("1", "first", 1),
            json!({
                "type":"message",
                "id":"2",
                "timestamp":2,
                "message":{"role":"assistant","model":"new-model","provider":"new-provider","usage":{"input":7,"output":9},"content":[]}
            }),
        ],
    );
    assert!(std::fs::metadata(&replacement).unwrap().len() > before[0].indexed_len as u64);
    std::fs::rename(&replacement, &path).unwrap();

    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["bbbb"]);
    assert_eq!(rows[0].cwd, "/new");
    assert_eq!(rows[0].message_count, 2);
    assert_eq!(rows[0].model.as_deref(), Some("new-model"));
    assert_eq!(rows[0].provider.as_deref(), Some("new-provider"));
    assert_eq!((rows[0].tokens_in, rows[0].tokens_out), (7, 9));
}

#[cfg(unix)]
#[test]
fn reconcile_retries_when_the_source_is_replaced_during_catch_up() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("aaaa", "/old"), user("1", "first", 1)]);
    let s = ready(&root).unwrap();
    append(&path, &[user("2", "append that triggers catch-up", 2)]);

    let replacement = path.with_extension("replacement");
    append(
        &replacement,
        &[
            header("bbbb", "/new"),
            user("1", "first", 1),
            json!({
                "type":"message",
                "id":"2",
                "timestamp":2,
                "message":{"role":"assistant","model":"new-model","provider":"new-provider","usage":{"input":7,"output":9},"content":[]}
            }),
        ],
    );

    let (opened_tx, opened_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    scan::after_next_read_from_open(move || {
        opened_tx.send(()).unwrap();
        release_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    });
    let source = path.clone();
    let replacer = std::thread::spawn(move || {
        opened_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        std::fs::rename(&replacement, &source).unwrap();
        release_tx.send(()).unwrap();
    });

    let reconciled = reconcile(&s).unwrap();
    replacer.join().unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["bbbb"]);
    assert_eq!(rows[0].message_count, 2);
    assert_eq!(rows[0].cwd, "/new");
    assert_eq!(rows[0].model.as_deref(), Some("new-model"));
}

#[cfg(unix)]
#[test]
fn reconcile_detects_an_aba_replacement_with_the_same_id_length_and_mtime() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("same-id", "/w"), user("1", "same body", 1)]);
    let original = std::fs::read(&path).unwrap();
    let original_stamp = crate::stamp(&path).unwrap();
    let original_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let s = ready(&root).unwrap();
    let initial = all(&s.lock().unwrap()).remove(0);
    let checkpoint = checkpoint(&path);
    s.lock().unwrap().set_checkpoint(&path, &checkpoint).unwrap();

    // The path changes A -> B -> A, and the final A has the original byte length and mtime but
    // a new inode. The indexed file identity must distinguish this from an unchanged file.
    let between = path.with_extension("between");
    let replacement = path.with_extension("replacement");
    let final_a = path.with_extension("final");
    append(&replacement, &[header("other-id", "/other"), user("1", "other body", 2)]);
    std::fs::rename(&path, &between).unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    std::fs::rename(&path, &replacement).unwrap();
    std::fs::write(&final_a, original).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&final_a).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(original_modified)).unwrap();
    std::fs::rename(&final_a, &path).unwrap();

    let final_stamp = crate::stamp(&path).unwrap();
    assert_eq!(final_stamp.len, original_stamp.len);
    assert_eq!(final_stamp.mtime_ns, original_stamp.mtime_ns);
    assert_ne!((final_stamp.dev, final_stamp.ino), (original_stamp.dev, original_stamp.ino));

    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["same-id"]);
    assert_eq!(rows[0].seq, initial.seq, "same logical session keeps its order");
    assert_eq!(s.lock().unwrap().checkpoint(&path).unwrap(), None, "the old file's checkpoint is invalid");
}

#[cfg(unix)]
#[test]
fn replacing_a_path_with_an_existing_id_removes_its_old_row() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let old_path = root.join("--w--/old.jsonl");
    let canonical_path = root.join("--w--/canonical.jsonl");
    append(&old_path, &[header("old-id", "/w"), user("1", "old", 1)]);
    append(&canonical_path, &[header("new-id", "/w"), user("1", "canonical", 2)]);
    let s = ready(&root).unwrap();

    let replacement = old_path.with_extension("replacement");
    append(&replacement, &[header("new-id", "/w"), user("1", "duplicate", 3)]);
    std::fs::rename(&replacement, &old_path).unwrap();
    let reconciled = reconcile(&s).unwrap();
    assert_eq!((reconciled.updated, reconciled.removed), (0, 1));

    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].path, norm(&canonical_path));
    assert_eq!(s.lock().unwrap().count().unwrap(), 1);

    // A second physical copy of an already-indexed ID also stays out of the unique-ID index.
    append(&old_path, &[header("new-id", "/w"), user("1", "duplicate", 3)]);
    let reconciled = reconcile(&s).unwrap();
    assert_eq!((reconciled.updated, reconciled.removed), (0, 0));
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].path, norm(&canonical_path));
    assert_eq!(s.lock().unwrap().count().unwrap(), 1);
}

#[cfg(unix)]
#[test]
fn list_checked_reloads_after_a_duplicate_id_removes_the_requested_row() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let changed = root.join("--w--/changed.jsonl");
    let canonical = root.join("--w--/canonical.jsonl");
    append(&changed, &[header("old-id", "/w"), user("1", "old", 1)]);
    append(&canonical, &[header("new-id", "/w"), user("1", "canonical", 2)]);
    let mut index = Index::open(&root).unwrap();
    index.ensure_built().unwrap();

    let replacement = changed.with_extension("replacement");
    append(&replacement, &[header("new-id", "/w"), user("1", "duplicate", 3)]);
    std::fs::rename(&replacement, &changed).unwrap();

    let query = Query { kinds: Kinds::Any, id: Some("old-id".into()), ..Default::default() };
    let (rows, total) = index.list_checked(&query).unwrap();
    assert!(rows.is_empty(), "list_checked must rerun the query after the update deletes its old row");
    assert_eq!(total, 0);
    assert_eq!(ids(&all(&index)), ["new-id"]);
}

#[cfg(unix)]
#[test]
fn duplicate_resolution_checks_the_other_paths_current_header() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let changed = root.join("--w--/z-changed.jsonl");
    let prior_duplicate = root.join("--w--/a-prior.jsonl");
    append(&changed, &[header("old-id", "/w"), user("1", "old", 1)]);
    append(&prior_duplicate, &[header("new-id", "/w"), user("1", "prior", 2)]);
    let s = ready(&root).unwrap();

    // Reconcile visits z-changed first. The row at a-prior still has new-id, while its current
    // file has already changed to other-id. Validate the duplicate path before suppressing z.
    let changed_replacement = changed.with_extension("replacement");
    append(&changed_replacement, &[header("new-id", "/w"), user("1", "new", 3)]);
    std::fs::rename(&changed_replacement, &changed).unwrap();
    let prior_replacement = prior_duplicate.with_extension("replacement");
    append(&prior_replacement, &[header("other-id", "/w"), user("1", "other", 4)]);
    std::fs::rename(&prior_replacement, &prior_duplicate).unwrap();

    let reconciled = reconcile(&s).unwrap();
    assert_eq!((reconciled.updated, reconciled.removed), (2, 1));
    let rows = all(&s.lock().unwrap());
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.id == "new-id" && row.path == norm(&changed)));
    assert!(rows.iter().any(|row| row.id == "other-id" && row.path == norm(&prior_duplicate)));
}

#[cfg(unix)]
#[test]
fn rebuilding_does_not_transfer_a_checkpoint_or_writer_metadata_to_a_new_id() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("old-id", "/header-old"), user("1", "old", 1)]);
    let s = ready(&root).unwrap();
    s.lock().unwrap().update(&path, Some("/writer-override")).unwrap();
    s.lock().unwrap().set_checkpoint(&path, &checkpoint(&path)).unwrap();

    let replacement = path.with_extension("replacement");
    append(&replacement, &[header("new-id", "/header-new"), user("1", "new", 2)]);
    std::fs::rename(&replacement, &path).unwrap();
    assert_eq!(s.lock().unwrap().rebuild().unwrap(), 1);

    let ix = s.lock().unwrap();
    let rows = all(&ix);
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].cwd, "/header-new");
    assert_eq!(ix.checkpoint(&path).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn a_path_checkpoint_is_rechecked_against_file_identity_before_prefix_validation() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("same-id", "/w"), user("1", "old valid row", 1)]);
    let original = std::fs::read(&path).unwrap();
    let shared = ready(&root).unwrap();

    let mut writer = crate::SessionFile::open_existing(&path, None).unwrap();
    let checkpoint = writer.checkpoint().unwrap().unwrap();
    drop(writer);
    shared.lock().unwrap().set_checkpoint(&path, &checkpoint).unwrap();
    let indexed_checkpoint = shared.lock().unwrap().checkpoint(&path).unwrap().unwrap();
    assert_eq!(indexed_checkpoint, checkpoint);

    // The checkpoint ends at a newline in both files. An old path-only lookup skips this bad
    // prefix because the replacement is longer, even though it has a different physical file.
    let header_len = original.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let old_tail_len = checkpoint.len as usize - header_len;
    let mut replacement_bytes = original[..header_len].to_vec();
    replacement_bytes.extend(vec![b'x'; old_tail_len - 1]);
    replacement_bytes.push(b'\n');
    replacement_bytes.extend_from_slice(b"{\"type\":\"name\",\"name\":\"valid tail\"}\n");
    let replacement = path.with_extension("replacement");
    std::fs::write(&replacement, replacement_bytes).unwrap();
    std::fs::rename(&replacement, &path).unwrap();

    assert!(shared.lock().unwrap().checkpoint(&path).unwrap().is_none());
    let error = match crate::SessionFile::open_existing(&path, Some(&indexed_checkpoint)) {
        Ok(_) => panic!("a checkpoint from the replaced file must not skip its malformed prefix"),
        Err(error) => error,
    };
    assert!(error.to_string().contains(crate::CORRUPT), "{error}");
}

#[test]
fn a_schema_v3_index_is_rebuilt_with_physical_file_identity() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let session = root.join("--w--/session.jsonl");
    append(&session, &[header("session", "/w"), user("1", "body", 1)]);
    let c = Connection::open(root.join(DB_NAME)).unwrap();
    c.execute_batch("CREATE TABLE sessions (id, path, indexed_len, indexed_mtime); PRAGMA user_version = 3;").unwrap();
    drop(c);

    let s = ready(root).unwrap();
    let mut ix = s.lock().unwrap();
    assert!(matches!(ix.status(), Status::Rebuilt(_)));
    assert!(ix.take_notice().unwrap().contains("schema version 3"));
    let rows = all(&ix);
    assert_eq!(ids(&rows), ["session"]);
    let stamp = crate::stamp(&session).unwrap();
    assert_eq!((rows[0].indexed_dev as u64, rows[0].indexed_ino as u64), (stamp.dev, stamp.ino));
}

#[test]
fn a_schema_v4_index_is_rebuilt_with_rollback_revision_watermarks() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let session = root.join("--w--/session.jsonl");
    append(&session, &[header("session", "/w"), user("1", "body", 1)]);
    let c = Connection::open(root.join(DB_NAME)).unwrap();
    c.execute_batch(
        "CREATE TABLE sessions (id, path, indexed_len, indexed_mtime, indexed_dev, indexed_ino); PRAGMA user_version = 4;",
    )
    .unwrap();
    drop(c);

    let s = ready(root).unwrap();
    let mut ix = s.lock().unwrap();
    assert!(matches!(ix.status(), Status::Rebuilt(_)));
    assert!(ix.take_notice().unwrap().contains("schema version 4"));
    let row = all(&ix).remove(0);
    let rollback = scan::rollback_revision(&session).unwrap();
    assert_eq!((row.indexed_lock_dev, row.indexed_lock_ino, row.indexed_lock_len), rollback);
}

#[test]
fn a_schema_v5_index_is_discarded_and_rebuilt_from_session_jsonl() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("session", "/header"), user("1", "body", 1)]);
    let mut index = Index::open(root).unwrap();
    index.ensure_built().unwrap();
    index.update(&path, Some("/writer-override")).unwrap();
    index.set_checkpoint(&path, &checkpoint(&path)).unwrap();
    assert!(index.checkpoint(&path).unwrap().is_some());
    drop(index);

    Connection::open(root.join(DB_NAME)).unwrap().execute_batch("PRAGMA user_version = 5;").unwrap();
    let mut upgraded = Index::open(root).unwrap();
    assert!(matches!(upgraded.status(), Status::Rebuilt(why) if why.contains("schema version 5")));
    assert!(all(&upgraded).is_empty(), "the old projection is discarded before rebuilding");
    assert!(upgraded.ensure_built().unwrap(), "the projection is rebuilt from session JSONL");
    let rows = all(&upgraded);
    assert_eq!(ids(&rows), ["session"]);
    assert_eq!(rows[0].cwd, "/header", "writer-only metadata is not migrated");
    assert_eq!(rows[0].message_count, 1);
    assert_eq!(rows[0].last_input.as_deref(), Some("body"));
    assert_eq!(upgraded.checkpoint(&path).unwrap(), None);
    assert_eq!(
        Connection::open(root.join(DB_NAME))
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
}

#[test]
fn a_cancelled_append_rollback_is_rebuilt_before_the_retry_is_indexed() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("session", "/w"), user("1", "first", 1)]);
    let original = std::fs::read(&path).unwrap();
    let s = ready(&root).unwrap();
    s.lock().unwrap().set_checkpoint(&path, &checkpoint(&path)).unwrap();

    append(&path, &[user("2", "cancelled", 2)]);
    s.lock().unwrap().update(&path, None).unwrap();
    assert_eq!(all(&s.lock().unwrap())[0].message_count, 2);

    // Model the writer truncating an uncommitted/cancelled append back to its previous boundary.
    std::fs::write(&path, original).unwrap();
    s.lock().unwrap().update(&path, None).unwrap();
    let ix = s.lock().unwrap();
    let row = all(&ix).remove(0);
    assert_eq!(row.message_count, 1);
    assert_eq!(row.last_input.as_deref(), Some("first"));
    assert_eq!(ix.checkpoint(&path).unwrap(), None, "rollback invalidates the append-era checkpoint");
    drop(ix);

    append(&path, &[user("2", "retried", 3)]);
    s.lock().unwrap().update(&path, None).unwrap();
    let rows = all(&s.lock().unwrap());
    assert_eq!(rows[0].message_count, 2, "the retried record is counted once");
    assert_eq!(rows[0].last_input.as_deref(), Some("retried"));
}

#[test]
fn reconcile_catches_a_retry_after_indexing_an_in_flight_batch() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    let mut writer = crate::SessionFile::open(&path).unwrap();
    writer.append_batch(&[header("session", "/w"), user("1", "first", 1)], true).unwrap();
    let s = ready(&root).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let source = path.clone();
    let writer_thread = std::thread::spawn(move || {
        crate::session_file::BEFORE_ROLLBACK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            }));
        });
        crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(writer.append_batch(&[user("2", "cancelled", 2)], true).is_err());
        // Retry immediately after the rollback, without an intervening reconcile.
        writer
            .append_batch(
                &[
                    user("2", "retried??", 2),
                    json!({
                        "type":"message",
                        "id":"3",
                        "timestamp":3,
                        "message":{"role":"assistant","model":"retry-model","provider":"retry-provider","usage":{"input":7,"output":9},"content":[]}
                    }),
                ],
                true,
            )
            .unwrap();
    });

    // Pause the failed append after its complete bytes are visible but before truncation. A
    // real concurrent index catch-up advances beyond the writer's rollback point.
    entered_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    let indexed = s.lock().unwrap().update(&path, None).unwrap().unwrap();
    assert_eq!(indexed.last_input.as_deref(), Some("cancelled"));
    release_tx.send(()).unwrap();
    writer_thread.join().unwrap();

    // The retry reuses the cancelled record's byte length, making the stale watermark a valid
    // line boundary again, and appends farther beyond it.
    let bytes = std::fs::read(&source).unwrap();
    assert_eq!(scan::rollback_revision(&source).unwrap().2, 2, "only the failed batch advances the rollback revision");
    assert!(bytes.len() > indexed.indexed_len as usize);
    assert_eq!(bytes[indexed.indexed_len as usize - 1], b'\n');

    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["session"]);
    assert_eq!(rows[0].message_count, 3);
    assert_eq!(rows[0].last_input.as_deref(), Some("retried??"));
    assert_eq!(rows[0].model.as_deref(), Some("retry-model"));
    assert_eq!((rows[0].tokens_in, rows[0].tokens_out), (7, 9));
}

#[test]
fn reconcile_reports_a_live_rollback_as_pending_until_the_writer_finishes() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    let mut initial = crate::SessionFile::open(&path).unwrap();
    initial.append_batch(&[header("session", "/w"), user("1", "first", 1)], true).unwrap();
    drop(initial);
    let s = ready(&root).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let mut writer = crate::SessionFile::open(&writer_path).unwrap();
        crate::session_file::AFTER_ROLLBACK_TRUNCATE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            }));
        });
        crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(writer.append_batch(&[user("2", "cancelled", 2)], true).is_err());
    });

    entered_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    let during = reconcile(&s).unwrap();
    assert_eq!(during.pending, 1, "a picker can distinguish an in-flight rollback from a failed file");
    assert_eq!(during.failed, 0);
    release_tx.send(()).unwrap();
    writer.join().unwrap();

    let after = reconcile(&s).unwrap();
    assert_eq!(after.pending, 0);
    assert_eq!(after.failed, 0);
    let rows = all(&s.lock().unwrap());
    assert_eq!(rows[0].message_count, 1);
    assert_eq!(rows[0].last_input.as_deref(), Some("first"));
}

#[test]
fn reconcile_removes_a_first_batch_rolled_back_to_an_empty_file() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/new.jsonl");
    let mut writer = crate::SessionFile::open(&path).unwrap();
    let s = ready(&root).unwrap();
    let source_for_index = path.clone();
    let index_for_hook = s.clone();
    crate::session_file::BEFORE_ROLLBACK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            index_for_hook.lock().unwrap().update(&source_for_index, None).unwrap();
        }));
    });
    crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
    assert!(writer.append_batch(&[header("new-session", "/w"), user("1", "cancelled", 1)], true).is_err());
    assert_eq!(ids(&all(&s.lock().unwrap())), ["new-session"], "the racing catch-up saw the batch before rollback");

    let reconciled = reconcile(&s).unwrap();
    assert_eq!((reconciled.updated, reconciled.removed), (0, 1));
    assert_eq!(s.lock().unwrap().count().unwrap(), 0);

    writer.append_batch(&[header("new-session", "/w"), user("1", "retried", 2)], true).unwrap();
    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["new-session"]);
    assert_eq!(rows[0].last_input.as_deref(), Some("retried"));
}

#[test]
fn reopen_recovers_a_rollback_interrupted_between_the_two_durable_marks() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    let mut writer = crate::SessionFile::open(&path).unwrap();
    writer.append_batch(&[header("session", "/w"), user("1", "first", 1)], true).unwrap();
    let s = ready(&root).unwrap();
    let source_for_index = path.clone();
    let index_for_hook = s.clone();
    crate::session_file::BEFORE_ROLLBACK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            index_for_hook.lock().unwrap().update(&source_for_index, None).unwrap();
        }));
    });
    let pending_path = path.clone();
    crate::session_file::AFTER_ROLLBACK_TRUNCATE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let error = scan::rollback_revision(&pending_path).unwrap_err().to_string();
            assert!(error.contains(crate::ROLLBACK_IN_PROGRESS), "{error}");
            std::panic::resume_unwind(Box::new("simulated process exit before the final revision sync"))
        }));
    });
    crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));

    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        writer.append_batch(&[user("2", "cancelled", 2)], true).unwrap();
    }));
    assert!(crashed.is_err(), "the crash seam fires after the truncated prefix was synced");
    drop(writer); // process exit releases the OS session lock; the durable revision remains pending/odd
    let pending = scan::rollback_revision(&path).unwrap_err().to_string();
    assert!(pending.contains(crate::ROLLBACK_IN_PROGRESS), "the index observes, but does not clear, pending state");

    // Reopening under the exclusive session lock completes the pending revision before retrying.
    let mut retry = crate::SessionFile::open(&path).unwrap();
    assert_eq!(scan::rollback_revision(&path).unwrap().2, 2, "only the journal reopen completes the revision");
    retry
        .append_batch(
            &[
                user("2", "retried??", 2),
                json!({
                    "type":"message",
                    "id":"3",
                    "timestamp":3,
                    "message":{"role":"assistant","model":"retry-model","provider":"retry-provider","usage":{"input":7,"output":9},"content":[]}
                }),
            ],
            true,
        )
        .unwrap();
    drop(retry);

    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(rows[0].message_count, 3);
    assert_eq!(rows[0].last_input.as_deref(), Some("retried??"));
    assert_eq!(rows[0].model.as_deref(), Some("retry-model"));
    assert_eq!((rows[0].tokens_in, rows[0].tokens_out), (7, 9));
}

/// Child process for `failed_batch_is_truncated_after_a_process_exit_before_rollback_truncate`.
#[test]
fn rollback_crash_child() {
    let Some(path) = std::env::var_os("MARE_STORE_ROLLBACK_CRASH_PATH") else { return };
    let path = std::path::PathBuf::from(path);
    let mut writer = crate::SessionFile::open(&path).unwrap();
    crate::session_file::AFTER_ROLLBACK_MARKER.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| std::process::exit(73)));
    });
    crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
    writer.append(&json!({"type":"custom","kind":"agent/run-end","data":{"run_id":"failed"}}), true).unwrap();
    panic!("the child must exit after persisting rollback intent");
}

#[test]
fn failed_batch_is_truncated_after_a_process_exit_before_rollback_truncate() {
    let dir = OwnedTempDir::new();
    let path = dir.path().join("--w--/session.jsonl");
    let mut writer = crate::SessionFile::open(&path).unwrap();
    writer.append_batch(&[header("session", "/w"), user("1", "committed", 1)], true).unwrap();
    drop(writer);

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "index::tests::rollback_crash_child"])
        .env("MARE_STORE_ROLLBACK_CRASH_PATH", &path)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73), "child must exit at the durable rollback intent");
    assert!(crate::read_entries(&path).unwrap().iter().any(|entry| entry["kind"] == "agent/run-end"));
    assert!(
        scan::rollback_revision(&path).unwrap_err().to_string().contains(crate::ROLLBACK_IN_PROGRESS),
        "an interrupted rollback must stay unavailable to index readers"
    );

    let recovered = crate::SessionFile::open(&path).unwrap();
    drop(recovered);
    let entries = crate::read_entries(&path).unwrap();
    assert_eq!(entries.len(), 2, "reopen truncates the failed batch back to its saved start offset");
    assert!(!entries.iter().any(|entry| entry["kind"] == "agent/run-end"));
    assert!(!crate::lock::rollback_path(&path).exists());
}

#[test]
fn reconcile_does_not_read_unchanged_session_contents() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    append(&root.join("--w--/session.jsonl"), &[header("session", "/w"), user("1", "first", 1)]);
    let s = ready(&root).unwrap();

    scan::reset_read_from_opens();
    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 0);
    assert_eq!(reconciled.failed, 0);
    assert_eq!(scan::read_from_opens(), 0, "the unchanged reconcile path must stay stat-only");
}

#[cfg(unix)]
#[test]
fn initial_ready_build_retries_if_a_source_is_replaced_before_commit() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("old-id", "/old"), user("1", "old", 1)]);
    let replacement = path.with_extension("replacement");
    append(&replacement, &[header("new-id", "/new"), user("1", "new", 2)]);
    let source = path.clone();
    after_next_build_scan(move || std::fs::rename(&replacement, &source).unwrap());

    // `ready` is the same lazy build path used by app/session index reads.
    let s = ready(&root).unwrap();
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].cwd, "/new");
    assert_eq!(rows[0].message_count, 1);
}

const ROWS_PER_WRITER: usize = 25;

/// Child mode: when MARE_INDEX_CHILD is set, this "test" is a writer process.
#[test]
fn index_writer_child() {
    let Ok(root) = std::env::var("MARE_INDEX_CHILD") else { return };
    let who = std::env::var("MARE_INDEX_WHO").unwrap_or_default();
    let root = PathBuf::from(root);
    let mut ix = Index::open(&root).unwrap();
    for i in 0..ROWS_PER_WRITER {
        let p = root.join(format!("--w{who}--/{i}.jsonl"));
        append(&p, &[header(&format!("{who}-{i}"), "/w"), user("1", "x", i as i64)]);
        ix.update(&p, None).unwrap();
        append(&p, &[user("2", "y", i as i64)]);
        ix.update(&p, None).unwrap();
    }
}

/// Several processes writing at once: every row lands, every `seq` is distinct.
#[test]
fn concurrent_writers_from_processes() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var("MARE_INDEX_CHILD").is_ok() {
        return;
    }
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let s = ready(&root).unwrap();
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..4)
        .map(|w| {
            std::process::Command::new(&exe)
                .args(["--exact", "index::tests::index_writer_child", "--test-threads=1"])
                .env("MARE_INDEX_CHILD", &root)
                .env("MARE_INDEX_WHO", w.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    // reconcile concurrently: it must interleave, never lose a row
    for _ in 0..5 {
        let _ = reconcile(&s);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    let ix = s.lock().unwrap();
    let rows = all(&ix);
    assert_eq!(rows.len(), 4 * ROWS_PER_WRITER);
    assert!(rows.iter().all(|r| r.message_count == 2), "every catch-up landed");
    let seqs: HashSet<i64> = rows.iter().map(|r| r.seq).collect();
    assert_eq!(seqs.len(), rows.len());
}

/// `cargo test -p mare-store bench_500 -- --ignored --nocapture`
#[test]
#[ignore = "benchmark, not a test: run by hand with --ignored --nocapture"]
fn bench_500_sessions() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let proj = root.join("--w--");
    for i in 0..500 {
        let p = proj.join(format!("2026-01-01T00-{:02}-{:02}_s{i:04}.jsonl", i / 60, i % 60));
        // every 50th session is big (~30MB): thousands of messages with padded text
        let msgs = if i % 50 == 0 { 30_000 } else { 40 };
        let mut lines = vec![header(&format!("s{i:04}"), "/w")];
        for m in 0..msgs {
            let text = format!("message {m} {}", "lorem ipsum ".repeat(if msgs > 1000 { 80 } else { 4 }));
            lines.push(user(&format!("m{m}"), &text, m));
        }
        append(&p, &lines);
    }
    let total: u64 = session_files(&root).iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
    let t = std::time::Instant::now();
    let s = ready(&root).unwrap();
    let build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = std::time::Instant::now();
    let r = reconcile(&s).unwrap();
    let reconcile_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = std::time::Instant::now();
    let (page, n) = s.lock().unwrap().list(&Query { limit: Some(100), ..Default::default() }).unwrap();
    let list_ms = t.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "500 sessions ({:.0} MB): build {build_ms:.0} ms · reconcile (unchanged) {reconcile_ms:.1} ms ({} files) · \
         first page {list_ms:.2} ms ({} of {n})",
        total as f64 / 1e6,
        r.files,
        page.len()
    );
    assert!(list_ms < 100.0);
}

/// An index of an older schema (with the dropped `cost_usd` / `branch_count` columns) is set
/// aside and rebuilt from the files, with one notice naming the reason.
#[test]
fn a_schema_bump_rebuilds_the_index_with_one_notice() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    append(&root.join("--w--/a.jsonl"), &[header("a", "/w"), user("1", "x", 1)]);
    let c = Connection::open(root.join(DB_NAME)).unwrap();
    c.execute_batch("CREATE TABLE sessions (id, cost_usd, branch_count); PRAGMA user_version = 1;").unwrap();
    drop(c);
    let s = ready(root).unwrap();
    let mut ix = s.lock().unwrap();
    assert!(matches!(ix.status(), Status::Rebuilt(_)));
    let why = ix.take_notice().expect("a notice");
    assert!(why.contains("schema version 1"), "{why}");
    assert_eq!(ix.take_notice(), None);
    assert_eq!(ids(&all(&ix)), ["a"]);
    let cols: Vec<String> = ix
        .conn
        .prepare("SELECT name FROM pragma_table_info('sessions')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .flatten()
        .collect();
    assert!(!cols.iter().any(|c| c == "cost_usd" || c == "branch_count"), "{cols:?}");
    drop(ix);
    // reopened: the current schema, nothing to report
    let again = Index::open(root).unwrap();
    assert_eq!(again.status(), &Status::Ok);
}

/// The project scope lists the sessions of every directory under the repository's root, and
/// only those; the cwd scope stays exact.
#[test]
fn project_scope_includes_subdirectories_of_the_repository() {
    let dir = OwnedTempDir::new();
    let repo = dir.path().join("repo");
    let sub = repo.join("crates/x");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let root = dir.path().join("sessions");
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let (r, sb, o) = (s(&repo), s(&sub), s(&other));
    append(&root.join("--r--/a.jsonl"), &[header("a", &r), user("1", "x", 1)]);
    append(&root.join("--s--/b.jsonl"), &[header("b", &sb), user("1", "y", 2)]);
    append(&root.join("--o--/c.jsonl"), &[header("c", &o), user("1", "z", 3)]);
    let mut ix = Index::open(&root).unwrap();
    ix.ensure_built().unwrap();
    let list = |q: Query| ix.list(&Query { kinds: Kinds::Any, ..q }).unwrap().0;
    // asked from the subdirectory, the repository root's sessions come along
    let here = list(Query { project_root: Some(project_root(&sb)), ..Default::default() });
    assert_eq!(ids(&here), ["b", "a"]);
    assert_eq!(list(Query { cwd: Some(sb.clone()), ..Default::default() }).len(), 1);
    assert_eq!(ids(&list(Query { project_root: Some(project_root(&o)), ..Default::default() })), ["c"]);
}

#[test]
fn unknown_schema_is_discarded_and_rebuilt_from_sessions_without_backup() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    for version in [0, 1, 99] {
        let dir = OwnedTempDir::new();
        let root = dir.path();
        let session = root.join("--w--/s.jsonl");
        append(&session, &[header("s", "/w"), user("m", "hello", 1)]);
        let before = std::fs::read(&session).unwrap();
        let db = root.join(DB_NAME);
        let c = Connection::open(&db).unwrap();
        c.execute_batch(&format!("CREATE TABLE old (x); PRAGMA user_version = {version};")).unwrap();
        drop(c);
        let mut ix = Index::open(root).unwrap();
        ix.ensure_built().unwrap();
        assert_eq!(ids(&all(&ix)), ["s"]);
        assert_eq!(std::fs::read(&session).unwrap(), before);
        assert!(!std::fs::read_dir(root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".bad-")));
    }
}

#[test]
fn incompatible_session_is_skipped_without_changing_any_session() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let good = root.join("--w--/a.jsonl");
    let bad = root.join("--w--/future.jsonl");
    append(&good, &[header("a", "/w")]);
    append(&bad, &[json!({"type":"session","version":99,"id":"future"})]);
    let good_before = std::fs::read(&good).unwrap();
    let bad_before = std::fs::read(&bad).unwrap();
    let mut ix = Index::open(root).unwrap();
    assert!(ix.ensure_built().unwrap());
    assert_eq!(ids(&all(&ix)), ["a"]);
    assert_eq!(ix.unsupported(), [norm(&bad)]);
    let (rows, _, warnings) = scan_list_with_unsupported(root, &Query::default()).unwrap();
    assert_eq!(ids(&rows), ["a"]);
    assert_eq!(warnings, [norm(&bad)]);
    assert_eq!(std::fs::read(&good).unwrap(), good_before);
    assert_eq!(std::fs::read(&bad).unwrap(), bad_before);
}

#[test]
fn reconcile_removes_stale_row_when_session_becomes_unsupported() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let good = root.join("--w--/good.jsonl");
    let changed = root.join("--w--/changed.jsonl");
    append(&good, &[header("good", "/w")]);
    append(&changed, &[header("changed", "/w")]);
    let index = Arc::new(Mutex::new(Index::open(root).unwrap()));
    index.lock().unwrap().ensure_built().unwrap();
    std::fs::write(&changed, "{\"type\":\"session\",\"version\":99,\"id\":\"changed\"}\n").unwrap();
    let original = std::fs::read(&changed).unwrap();
    let result = reconcile(&index).unwrap();
    assert_eq!(result.removed, 1);
    let index = index.lock().unwrap();
    assert_eq!(ids(&all(&index)), ["good"]);
    assert_eq!(index.unsupported(), [norm(&changed)]);
    assert_eq!(std::fs::read(&changed).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn rebuilding_retries_when_an_unsupported_path_is_atomically_replaced() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("old-id", "/old"), user("1", "old row", 1)]);
    let shared = ready(&root).unwrap();
    std::fs::write(&path, "{\"type\":\"session\",\"version\":99,\"id\":\"future\"}\n").unwrap();

    let replacement = path.with_extension("replacement");
    append(&replacement, &[header("new-id", "/new"), user("1", "replacement row", 2)]);
    let source = path.clone();
    after_next_build_scan(move || std::fs::rename(&replacement, &source).unwrap());

    let rebuilt = shared.lock().unwrap().rebuild().unwrap();
    assert_eq!(rebuilt, 1);
    let index = shared.lock().unwrap();
    let rows = all(&index);
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].preview.as_deref(), Some("replacement row"));
    assert!(index.unsupported().is_empty());
}

#[cfg(unix)]
#[test]
fn reconcile_does_not_delete_a_new_row_after_an_unsupported_scan() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("old-id", "/old"), user("1", "old row", 1)]);
    let shared = ready(&root).unwrap();
    std::fs::write(&path, "{\"type\":\"session\",\"version\":99,\"id\":\"future\"}\n").unwrap();

    let replacement = path.with_extension("replacement");
    append(&replacement, &[header("new-id", "/new"), user("1", "replacement row", 2)]);
    let path_for_hook = path.clone();
    let shared_for_hook = shared.clone();
    after_next_unsupported_update(move || {
        std::fs::rename(&replacement, &path_for_hook).unwrap();
        shared_for_hook.lock().unwrap().update(&path_for_hook, None).unwrap();
    });

    let result = reconcile(&shared).unwrap();
    let index = shared.lock().unwrap();
    let rows = all(&index);
    assert_eq!(ids(&rows), ["new-id"]);
    assert_eq!(rows[0].preview.as_deref(), Some("replacement row"));
    assert!(index.unsupported().is_empty());
    assert_eq!(result.removed, 0, "the scan must not delete the replacement's row");
}

#[test]
fn listing_checks_a_stale_page_before_reconcile() {
    let dir = OwnedTempDir::new();
    let good = dir.path().join("--w--/good.jsonl");
    let changed = dir.path().join("--w--/changed.jsonl");
    append(&good, &[header("good", "/w")]);
    append(&changed, &[header("changed", "/w")]);
    let mut index = Index::open(dir.path()).unwrap();
    index.ensure_built().unwrap();
    std::fs::write(&changed, "{\"type\":\"session\",\"version\":99,\"id\":\"changed\"}\n").unwrap();
    let query = Query { kinds: Kinds::Any, ..Default::default() };
    let (rows, total) = index.list_checked(&query).unwrap();
    assert_eq!(ids(&rows), ["good"]);
    assert_eq!(total, 1);
    assert_eq!(index.unsupported(), [norm(&changed)]);
}

#[test]
fn a_live_index_guard_prevents_replacing_an_unsupported_schema() {
    // This test reopens an exclusive lock immediately after dropping the live connection. A
    // concurrent fork can briefly inherit the shared-lock descriptor between fork and exec, so
    // coordinate with the subprocess tests instead of serializing the whole test binary.
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let session = root.join("--w--/s.jsonl");
    append(&session, &[header("s", "/w")]);
    let ix = Index::open(root).unwrap();
    ix.conn.pragma_update(None, "user_version", 99).unwrap();
    let err = match Index::open(root) {
        Ok(_) => panic!("live index was replaced"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("in use") && err.contains("cannot rebuild"), "{err}");
    assert_eq!(ix.conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 99);
    drop(ix);
    let mut rebuilt = Index::open(root).unwrap();
    rebuilt.ensure_built().unwrap();
    assert_eq!(ids(&all(&rebuilt)), ["s"]);
}

#[test]
fn schema_version_committed_in_wal_is_detected() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = OwnedTempDir::new();
    let live = dir.path().join("live");
    let snapshot = dir.path().join("snapshot");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&snapshot).unwrap();
    let db = live.join(DB_NAME);
    let c = Connection::open(&db).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE x(a); PRAGMA user_version=99;")
        .unwrap();
    std::fs::copy(&db, snapshot.join(DB_NAME)).unwrap();
    std::fs::copy(live.join("index.sqlite-wal"), snapshot.join("index.sqlite-wal")).unwrap();
    drop(c);
    append(&snapshot.join("--w--/s.jsonl"), &[header("s", "/w")]);
    let mut ix = Index::open(&snapshot).unwrap();
    assert!(matches!(ix.status(), Status::Rebuilt(why) if why.contains("schema version 99")));
    ix.ensure_built().unwrap();
    assert_eq!(ids(&all(&ix)), ["s"]);
}

#[cfg(unix)]
#[test]
fn inaccessible_index_directory_reports_error_and_preserves_session() {
    let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    use std::os::unix::fs::PermissionsExt;
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let session = root.join("--w--/s.jsonl");
    append(&session, &[header("s", "/w")]);
    let before = std::fs::read(&session).unwrap();
    let db = root.join(DB_NAME);
    let c = Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE old(x); PRAGMA user_version=99;").unwrap();
    drop(c);
    std::fs::write(root.join("index.sqlite.lock"), "").unwrap();
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = Index::open(root);
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = match result {
        Ok(_) => panic!("read-only index directory accepted"),
        Err(e) => e,
    };
    assert!(must_report_error(&error), "{error:#}");
    assert!(format!("{error:#}").contains("opening") || format!("{error:#}").contains("removing"), "{error:#}");
    assert_eq!(std::fs::read(&session).unwrap(), before);
}

#[test]
fn failing_to_remove_index_sidecar_is_reported_without_touching_files() {
    let dir = OwnedTempDir::new();
    let root = dir.path();
    let db = root.join(DB_NAME);
    let session = root.join("s.jsonl");
    std::fs::write(&db, "derived index").unwrap();
    std::fs::write(&session, "session bytes").unwrap();
    std::fs::create_dir(root.join("index.sqlite-wal")).unwrap();
    let err = remove_index(&db).unwrap_err().to_string();
    assert!(err.contains("removing session index") && err.contains("index.sqlite-wal"), "{err}");
    assert_eq!(std::fs::read_to_string(&db).unwrap(), "derived index");
    assert_eq!(std::fs::read_to_string(&session).unwrap(), "session bytes");
}

#[cfg(unix)]
#[test]
fn listing_preserves_a_valid_replacement_in_the_unsupported_delete_window() {
    let dir = OwnedTempDir::new();
    let path = dir.path().join("--w--/session.jsonl");
    append(&path, &[header("same", "/w"), user("1", "valid", 1)]);
    let mut index = Index::open(dir.path()).unwrap();
    index.ensure_built().unwrap();
    index.set_checkpoint(&path, &checkpoint(&path)).unwrap();
    let before = all(&index);
    let bytes = std::fs::read(&path).unwrap();
    let replacement = path.with_extension("replacement");
    std::fs::rename(&path, &replacement).unwrap();
    append(&path, &[json!({"type":"session","version":99,"id":"future"})]);
    let source = path.clone();
    BEFORE_STALE_DELETE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            std::fs::rename(replacement, source).unwrap();
        }))
    });
    let (rows, total) = index.list_checked(&Query::default()).unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows, before, "the restored source retains order and checkpoint");
    assert!(index.unsupported().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn reconcile_preserves_a_writer_in_the_missing_delete_window() {
    let dir = OwnedTempDir::new();
    let path = dir.path().join("--w--/session.jsonl");
    append(&path, &[header("same", "/w"), user("1", "valid", 1)]);
    let shared = ready(dir.path()).unwrap();
    let replacement = path.with_extension("replacement");
    std::fs::rename(&path, &replacement).unwrap();
    let source = path.clone();
    let other = shared.clone();
    let expected = Arc::new(Mutex::new(Vec::new()));
    let saved = expected.clone();
    BEFORE_STALE_DELETE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            std::fs::rename(replacement, &source).unwrap();
            append(&source, &[user("2", "writer update", 2)]);
            let mut index = other.lock().unwrap();
            index.update(&source, None).unwrap();
            index.set_checkpoint(&source, &checkpoint(&source)).unwrap();
            *saved.lock().unwrap() = all(&index);
        }))
    });
    let result = reconcile(&shared).unwrap();
    assert_eq!(result.removed, 0);
    assert_eq!(all(&shared.lock().unwrap()), *expected.lock().unwrap());
    assert!(shared.lock().unwrap().checkpoint(&path).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn stale_deletion_rolls_back_if_the_source_returns_after_sql_delete() {
    for unsupported in [false, true] {
        let dir = OwnedTempDir::new();
        let path = dir.path().join("--w--/session.jsonl");
        append(&path, &[header("same", "/w"), user("1", "valid", 1)]);
        let shared = ready(dir.path()).unwrap();
        shared.lock().unwrap().set_checkpoint(&path, &checkpoint(&path)).unwrap();
        let before = all(&shared.lock().unwrap());
        let replacement = path.with_extension("replacement");
        std::fs::rename(&path, &replacement).unwrap();
        if unsupported {
            append(&path, &[json!({"type":"session","version":99,"id":"future"})]);
        }
        let source = path.clone();
        AFTER_STALE_DELETE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || std::fs::rename(replacement, source).unwrap()));
        });
        if unsupported {
            assert_eq!(shared.lock().unwrap().list_checked(&Query::default()).unwrap(), (before.clone(), 1));
        } else {
            assert_eq!(reconcile(&shared).unwrap().removed, 0);
        }
        assert_eq!(all(&shared.lock().unwrap()), before);
        assert!(shared.lock().unwrap().unsupported().is_empty());
    }
}

#[test]
fn close_idle_refuses_active_owners_without_losing_checkpoint_validation() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("close-idle", "/w"), user("1", "body", 1)]);
    let index = ready(&root).unwrap();
    let checkpoint = checkpoint(&path);
    index.lock().unwrap().set_checkpoint(&path, &checkpoint).unwrap();
    let generation = checkpoint_generation(&path).unwrap();
    let identity = (generation.file_dev as u64, generation.file_ino as u64);
    assert!(close_idle(&root).unwrap_err().to_string().contains("active owners"));
    assert!(checkpoint_is_current(&path, &checkpoint, identity).unwrap());
    index.lock().unwrap().conn.execute("UPDATE sessions SET verified_len = NULL", []).unwrap();
    assert!(!checkpoint_is_current(&path, &checkpoint, identity).unwrap());
    drop(index);
    close_idle(&root).unwrap();
    dir.close().unwrap();
}

#[test]
fn close_idle_releases_cached_files_before_root_removal() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let index = shared(&root).unwrap();
    let weak = Arc::downgrade(&index);
    drop(index);
    assert!(weak.upgrade().is_some(), "the process cache owns the connection");
    #[cfg(windows)]
    {
        let error =
            std::fs::remove_dir_all(dir.path()).expect_err("cached SQLite and lock handles must block deletion");
        eprintln!(
            "cached index deletion proof: {}: {error}; entries: {:?}",
            dir.path().display(),
            std::fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>()
        );
    }
    close_idle(&root).unwrap();
    assert!(weak.upgrade().is_none(), "explicit close must release the cache owner");
    dir.close().unwrap();
}

#[test]
fn close_idle_restores_cache_when_sqlite_close_fails() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let index = shared(&root).unwrap();
    // SAFETY: the raw statement is kept valid by the cached connection until finalized below.
    let statement = unsafe {
        let connection = index.lock().unwrap();
        let mut statement = std::ptr::null_mut();
        let result = rusqlite::ffi::sqlite3_prepare_v2(
            connection.conn.handle(),
            c"SELECT 1".as_ptr(),
            -1,
            &mut statement,
            std::ptr::null_mut(),
        );
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        statement
    };
    drop(index);
    assert!(close_idle(&root).is_err(), "unfinalized statement must report SQLITE_BUSY");
    let reopened = shared(&root).unwrap();
    assert_eq!(reopened.lock().unwrap().conn.query_row("SELECT 2", [], |row| row.get::<_, i64>(0)).unwrap(), 2);
    // SAFETY: this is the live statement created above, finalized exactly once.
    unsafe { assert_eq!(rusqlite::ffi::sqlite3_finalize(statement), rusqlite::ffi::SQLITE_OK) };
    drop(reopened);
    close_idle(&root).unwrap();
    dir.close().unwrap();
}
