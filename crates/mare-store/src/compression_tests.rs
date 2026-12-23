use super::*;

#[test]
fn read_header_from_file_rejects_oversized_plain_and_gzip_headers_without_newline() {
    let dir = tempfile::tempdir().unwrap();
    let max_bytes = crate::bounded::MAX_BYTES as usize;

    // Plain `.jsonl` exceeding `bounded::MAX_BYTES` with no newline.
    let plain = dir.path().join("oversized.jsonl");
    std::fs::write(&plain, vec![b'a'; max_bytes + 1]).unwrap();
    let mut f = File::open(&plain).unwrap();
    let err = read_header_from_file(&mut f, false).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains(&max_bytes.to_string()), "{err}");
    assert!(crate::read_checked_header(&plain).is_err());
    assert!(crate::read_header(&plain).is_none());

    // Compressed `.jsonl.gz` bomb (> 8 MiB of 'a' without newline) stops at `bounded::MAX_BYTES`.
    let gz = dir.path().join("oversized.jsonl.gz");
    {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..9 {
            enc.write_all(&chunk).unwrap();
        }
        std::fs::write(&gz, enc.finish().unwrap()).unwrap();
    }
    let mut gzf = File::open(&gz).unwrap();
    let gz_err = read_header_from_file(&mut gzf, true).unwrap_err();
    assert_eq!(gz_err.kind(), io::ErrorKind::InvalidData);
    assert!(gz_err.to_string().contains(&max_bytes.to_string()), "{gz_err}");
    assert!(crate::read_checked_header(&gz).is_err());
    assert!(crate::read_header(&gz).is_none());
}

#[test]
fn read_header_from_file_accepts_exact_bound_and_rejects_bound_plus_one() {
    let dir = tempfile::tempdir().unwrap();
    let max_bytes = crate::bounded::MAX_BYTES as usize;
    let prefix = format!("{{\"type\":\"session\",\"version\":{},\"pad\":\"", crate::CURRENT_VERSION);
    let suffix = "\"}\n";
    let exact_pad_len = max_bytes - prefix.len() - suffix.len();
    let exact_line = format!("{prefix}{}{suffix}", "x".repeat(exact_pad_len));
    assert_eq!(exact_line.len(), max_bytes);

    let too_long_line = format!("{prefix}{}{suffix}", "x".repeat(exact_pad_len + 1));
    assert_eq!(too_long_line.len(), max_bytes + 1);

    let plain_ok = dir.path().join("exact.jsonl");
    std::fs::write(&plain_ok, &exact_line).unwrap();
    assert_eq!(read_header_from_file(&mut File::open(&plain_ok).unwrap(), false).unwrap(), exact_line);
    assert!(crate::read_checked_header(&plain_ok).is_ok());

    let gz_ok = dir.path().join("exact.jsonl.gz");
    {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(exact_line.as_bytes()).unwrap();
        std::fs::write(&gz_ok, enc.finish().unwrap()).unwrap();
    }
    assert_eq!(read_header_from_file(&mut File::open(&gz_ok).unwrap(), true).unwrap(), exact_line);
    assert!(crate::read_checked_header(&gz_ok).is_ok());

    let plain_bad = dir.path().join("over1.jsonl");
    std::fs::write(&plain_bad, &too_long_line).unwrap();
    assert_eq!(
        read_header_from_file(&mut File::open(&plain_bad).unwrap(), false).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let gz_bad = dir.path().join("over1.jsonl.gz");
    {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(too_long_line.as_bytes()).unwrap();
        std::fs::write(&gz_bad, enc.finish().unwrap()).unwrap();
    }
    assert_eq!(
        read_header_from_file(&mut File::open(&gz_bad).unwrap(), true).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn append_batch_rejects_oversized_header_without_writing_and_allows_exact_bound() {
    let dir = tempfile::tempdir().unwrap();
    let max_bytes = crate::bounded::MAX_BYTES as usize;

    let over_path = dir.path().join("over-bound.jsonl");
    let mut writer = crate::SessionFile::create_new(&over_path).unwrap();
    let err = writer
        .append_batch(
            &[
                serde_json::json!({
                    "type": "session",
                    "version": crate::CURRENT_VERSION,
                    "session_id": "s-over",
                    "meta": { "blob": "x".repeat(max_bytes) },
                }),
                serde_json::json!({ "type": "state", "state": "running", "created_at_ms": 1 }),
            ],
            true,
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains(crate::INVALID_RECORD) && err.contains(&max_bytes.to_string()), "{err}");
    assert_eq!(std::fs::metadata(&over_path).unwrap().len(), 0, "rejected header must write zero bytes");
    drop(writer);
    assert!(crate::read_checked_header(&over_path).is_err());
    assert!(crate::SessionFile::open_existing(&over_path, None).is_err());

    // Exact `bounded::MAX_BYTES` boundary (including trailing '\n') succeeds for both write and read_checked_header.
    let exact_path = dir.path().join("exact-bound.jsonl");
    let base_header = serde_json::json!({
        "type": "session",
        "version": crate::CURRENT_VERSION,
        "session_id": "s-exact",
        "pad": "",
    });
    let base_len = serde_json::to_string(&base_header).unwrap().len() + 1;
    let pad_len = max_bytes - base_len;
    let exact_header = serde_json::json!({
        "type": "session",
        "version": crate::CURRENT_VERSION,
        "session_id": "s-exact",
        "pad": "p".repeat(pad_len),
    });
    assert_eq!(serde_json::to_string(&exact_header).unwrap().len() + 1, max_bytes);

    let mut ok_writer = crate::SessionFile::create_new(&exact_path).unwrap();
    ok_writer
        .append_batch(
            &[exact_header, serde_json::json!({ "type": "state", "state": "running", "created_at_ms": 2 })],
            true,
        )
        .unwrap();
    drop(ok_writer);
    assert_eq!(crate::read_checked_header(&exact_path).unwrap()["session_id"], "s-exact");
    assert!(crate::SessionFile::open_existing(&exact_path, None).is_ok());

    // Exact + 1 byte fails before writing any bytes.
    let over1_path = dir.path().join("over-bound-plus-1.jsonl");
    let over1_header = serde_json::json!({
        "type": "session",
        "version": crate::CURRENT_VERSION,
        "session_id": "s-over1",
        "pad": "p".repeat(pad_len + 1),
    });
    assert_eq!(serde_json::to_string(&over1_header).unwrap().len() + 1, max_bytes + 1);
    let mut over1_writer = crate::SessionFile::create_new(&over1_path).unwrap();
    assert!(over1_writer.append_batch(&[over1_header], true).is_err());
    assert_eq!(std::fs::metadata(&over1_path).unwrap().len(), 0);
}

#[test]
fn check_header_rejects_malformed_run_id_and_allows_absent_or_nonempty_string() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, bad) in [
        serde_json::json!(42),
        serde_json::json!(false),
        serde_json::json!(""),
        serde_json::Value::Null,
        serde_json::json!([]),
        serde_json::json!({ "nested": "run" }),
    ]
    .into_iter()
    .enumerate()
    {
        let header = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": format!("bad-{idx}"),
            "run_id": bad,
        });
        assert!(crate::check_header(&header).is_err(), "malformed run_id must fail: {header}");
        let path = dir.path().join(format!("bad-{idx}.jsonl"));
        std::fs::write(&path, format!("{header}\n")).unwrap();
        assert!(crate::read_checked_header(&path).is_err(), "read_checked_header must reject {header}");
    }

    for good in [
        serde_json::json!({ "type": "session", "version": crate::CURRENT_VERSION, "session_id": "absent" }),
        serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "present",
            "run_id": "run-ok"
        }),
    ] {
        assert!(crate::check_header(&good).is_ok(), "valid header must pass: {good}");
    }
}
