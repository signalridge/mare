use super::*;

#[test]
fn latest_session_id_readonly_skips_missing_and_leaves_db_untouched() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let q = Query {
        kinds: Kinds::Sessions,
        archived: Some(false),
        cwd: Some("/work".into()),
        nonempty: true,
        origins: Some(vec!["tui".into(), String::new()]),
        limit: Some(20),
        ..Default::default()
    };

    // Missing database returns None and does not create files.
    assert_eq!(latest_session_id_readonly(&root, &q), None);
    assert!(!root.exists());

    // Corrupt database returns None and is left untouched.
    std::fs::create_dir_all(&root).unwrap();
    let db_path = root.join(DB_NAME);
    std::fs::write(&db_path, b"not a sqlite db").unwrap();
    assert_eq!(latest_session_id_readonly(&root, &q), None);
    assert_eq!(std::fs::read(&db_path).unwrap(), b"not a sqlite db");
    std::fs::remove_file(&db_path).unwrap();

    // Schema mismatch returns None and leaves user_version untouched.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
    }
    assert_eq!(latest_session_id_readonly(&root, &q), None);
    let after_v: i64 = Connection::open(&db_path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(after_v, SCHEMA_VERSION + 1);
    std::fs::remove_file(&db_path).unwrap();

    // Valid database: returns latest matching existing session, skipping deleted top row and
    // ignoring headless / other-cwd / archived rows.
    let slug = root.join("--work--");
    let write_session = |name: &str, mut hdr: Value, ts: i64, archive: bool| -> PathBuf {
        let p = slug.join(name);
        if hdr.get("cwd").is_none() {
            hdr["cwd"] = json!("/work");
        }
        let mut lines = vec![hdr, user("m1", "hello", ts)];
        if archive {
            lines.push(json!({"type":"archive","archived":true,"created_at_ms":ts + 1}));
        }
        append(&p, &lines);
        p
    };
    let s1 = write_session(
        "01.jsonl",
        json!({"type":"session","version":3,"session_id":"s1","origin":"tui","created_at_ms":1}),
        10,
        false,
    );
    let s2 = write_session(
        "02.jsonl",
        json!({"type":"session","version":3,"session_id":"s2","origin":"tui","created_at_ms":2}),
        20,
        false,
    );
    let s3 = write_session(
        "03.jsonl",
        json!({"type":"session","version":3,"session_id":"s3","origin":"headless","created_at_ms":3}),
        30,
        false,
    );
    let s4 = write_session(
        "04.jsonl",
        json!({"type":"session","version":3,"session_id":"s4","origin":"tui","created_at_ms":4}),
        40,
        true,
    );
    let s5 = write_session(
        "05.jsonl",
        json!({"type":"session","version":3,"session_id":"s5","origin":"tui","cwd":"/other","created_at_ms":5}),
        50,
        false,
    );

    let mut ix = Index::open(&root).unwrap();
    ix.ensure_built().unwrap();
    for p in [&s1, &s2, &s3, &s4, &s5] {
        ix.update(p, None).unwrap();
    }
    drop(ix);

    assert_eq!(latest_session_id_readonly(&root, &q).as_deref(), Some("s2"));

    // Deleting the top row's file falls back to the next existing match (`s1`).
    std::fs::remove_file(&s2).unwrap();
    assert_eq!(latest_session_id_readonly(&root, &q).as_deref(), Some("s1"));
}
