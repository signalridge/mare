use super::*;
use serde_json::{Value, json};
use std::io::Write;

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

/// Order is the index's own counter: a row moves up when it gains messages (whatever the
/// clock says), a rename / label / archive changes its column without reordering, and a
/// session written while the index was offline is caught up from its watermark.
#[test]
fn rows_follow_their_files_and_sort_by_activity() {
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let ca = crate::Checkpoint { len: 12, mtime_ns: 34 };
    let cb = crate::Checkpoint { len: 56, mtime_ns: 78 };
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    for version in [0, 1, 99] {
        let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    assert_eq!(ix.unsupported(), [bad.to_string_lossy().to_string()]);
    let (rows, _, warnings) = scan_list_with_unsupported(root, &Query::default()).unwrap();
    assert_eq!(ids(&rows), ["a"]);
    assert_eq!(warnings, [bad.to_string_lossy().to_string()]);
    assert_eq!(std::fs::read(&good).unwrap(), good_before);
    assert_eq!(std::fs::read(&bad).unwrap(), bad_before);
}

#[test]
fn reconcile_removes_stale_row_when_session_becomes_unsupported() {
    let dir = tempfile::tempdir().unwrap();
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
    assert_eq!(index.unsupported(), [changed.to_string_lossy().to_string()]);
    assert_eq!(std::fs::read(&changed).unwrap(), original);
}

#[test]
fn listing_checks_a_stale_page_before_reconcile() {
    let dir = tempfile::tempdir().unwrap();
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
    assert_eq!(index.unsupported(), [changed.to_string_lossy().to_string()]);
}

#[test]
fn a_live_index_guard_prevents_replacing_an_unsupported_schema() {
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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
