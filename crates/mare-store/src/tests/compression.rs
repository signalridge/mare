use super::*;
use crate::compression::{
    BEFORE_MATERIALIZE, BEFORE_PUBLISH, BEFORE_VERIFY, CompressionConfig, CompressionOutcome, compress_cold_sessions,
    compress_file_if_cold, compressed_path,
};
use flate2::{Compression, write::GzEncoder};
use serde_json::json;
use std::io::Write;
use std::time::{Duration, SystemTime};

fn write_jsonl(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = File::create(path).unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
    f.sync_all().unwrap();
}

fn write_gz(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    for l in lines {
        writeln!(enc, "{l}").unwrap();
    }
    std::fs::write(path, enc.finish().unwrap()).unwrap();
}

fn set_age(path: &Path, age: Duration) {
    let target = SystemTime::now().checked_sub(age).unwrap();
    File::options().write(true).open(path).unwrap().set_modified(target).unwrap();
}

#[test]
fn compressed_session_is_discovered_indexed_searched_forked_and_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gz = root.join("--work--/2026-01-01T00-00-00_cold1.jsonl.gz");
    write_gz(
        &gz,
        &[
            json!({"type":"session","version":3,"session_id":"cold1","cwd":"/work","created_at_ms":1000}),
            json!({"type":"message","entry_id":"u1","parent_entry_id":null,"created_at_ms":2000,
                   "message":{"role":"user","content":"find this compressed needle"}}),
            json!({"type":"message","entry_id":"a1","parent_entry_id":"u1","created_at_ms":3000,
                   "message":{"role":"assistant","content":[{"type":"text","text":"found it"}]}}),
        ],
    );

    // Discovery + listing
    assert_eq!(crate::index::session_files(root), vec![gz.clone()]);
    assert_eq!(list_sessions(gz.parent().unwrap()).len(), 1);

    // Header + full read + reverse + search + fork snapshot
    assert_eq!(read_header(&gz).unwrap()["session_id"], "cold1");
    assert_eq!(read_entries(&gz).unwrap().len(), 3);
    assert_eq!(crate::reverse::read_from_compaction(&gz).unwrap().entries.len(), 3);
    assert_eq!(crate::reverse::read_tail(&gz, 2).unwrap().len(), 2);
    assert!(crate::index::file_contains(&gz, "compressed needle"));
    assert_eq!(read_fork_snapshot(&gz, Some("cold1")).unwrap().len(), 3);

    // Index reconcile
    let ix = crate::index::ready(root).unwrap();
    let rec = crate::index::reconcile(&ix).unwrap();
    assert_eq!(rec.files, 1);
    let (rows, total) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].session_id, "cold1");
    assert_eq!(rows[0].message_count, 2);

    // Resume materializes back to plain .jsonl and allows appending
    let mut writer = SessionFile::open_existing(&gz, None).unwrap();
    assert!(writer.path().extension().is_some_and(|e| e == "jsonl"));
    assert!(!gz.exists());
    writer.append(&json!({"type":"name","name":"Resumed Cold"}), true).unwrap();
    drop(writer);
    assert_eq!(read_entries(&gz).unwrap().len(), 4);
}

#[test]
fn cold_compression_compresses_old_logs_and_skips_fresh_active_and_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ws = root.join("--work--");
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);
    let one_day = Duration::from_secs(24 * 60 * 60);

    let cold = ws.join("2026-01-01T00-00-00_cold.jsonl");
    let cold_lines = vec![
        json!({"type":"session","version":3,"session_id":"cold","cwd":"/work","created_at_ms":1000}),
        json!({"type":"message","entry_id":"m1","parent_entry_id":null,"created_at_ms":2000,
               "message":{"role":"user","content":"cold session body"}}),
    ];
    write_jsonl(&cold, &cold_lines);
    set_age(&cold, ten_days);
    let cold_mtime = std::fs::metadata(&cold).unwrap().modified().unwrap();

    let child = ws.join("agents/run-1/000-worker.jsonl");
    write_jsonl(
        &child,
        &[
            json!({"type":"session","version":3,"session_id":"child1","parent_session_id":"cold","run_id":"run-1","cwd":"/work"}),
            json!({"type":"message","entry_id":"c1","parent_entry_id":null,"created_at_ms":2500,
                   "message":{"role":"user","content":"child work"}}),
        ],
    );
    set_age(&child, ten_days);

    let fresh = ws.join("2026-01-10T00-00-00_fresh.jsonl");
    write_jsonl(&fresh, &[json!({"type":"session","version":3,"session_id":"fresh","cwd":"/work"})]);
    set_age(&fresh, one_day);

    let active = ws.join("2026-01-01T00-00-01_active.jsonl");
    write_jsonl(&active, &[json!({"type":"session","version":3,"session_id":"active","cwd":"/work"})]);
    set_age(&active, ten_days);
    let _active_writer = SessionFile::open_existing(&active, None).unwrap();

    let corrupt = ws.join("2026-01-01T00-00-02_corrupt.jsonl");
    std::fs::write(&corrupt, "{\"type\":\"session\",\"version\":3,\"session_id\":\"bad\"}\n{not json\n").unwrap();
    set_age(&corrupt, ten_days);
    let corrupt_bytes = std::fs::read(&corrupt).unwrap();

    let unsupported = ws.join("2026-01-01T00-00-03_future.jsonl");
    write_jsonl(&unsupported, &[json!({"type":"session","version":999,"session_id":"future"})]);
    set_age(&unsupported, ten_days);
    let unsupported_bytes = std::fs::read(&unsupported).unwrap();

    let stats = compress_cold_sessions(root, CompressionConfig::default()).unwrap();
    assert!(!stats.skipped_throttled);
    assert_eq!(stats.scanned, 6);
    assert_eq!(stats.compressed, 2);
    assert_eq!(stats.skipped_not_cold, 1);
    assert_eq!(stats.skipped_busy, 1);
    assert_eq!(stats.skipped_invalid, 2);
    assert_eq!(stats.failed, 0);

    // Cold parent and child replaced with verified .jsonl.gz; original mtime preserved.
    let cold_gz = compressed_path(&cold);
    assert!(!cold.exists());
    assert!(cold_gz.is_file());
    assert_eq!(std::fs::metadata(&cold_gz).unwrap().modified().unwrap(), cold_mtime);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&cold_gz).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(read_entries(&cold_gz).unwrap(), cold_lines);
    assert_eq!(read_entries(&cold).unwrap(), cold_lines, "stale .jsonl path transparently reads .jsonl.gz");
    assert_eq!(crate::bounded::read(&cold_gz, crate::bounded::MAX_BYTES).unwrap(), cold_lines);
    assert!(!child.exists());
    assert!(compressed_path(&child).is_file());

    // Fresh, active, corrupt, and unsupported files remain plain and untouched.
    assert!(fresh.is_file() && !compressed_path(&fresh).exists());
    assert!(active.is_file() && !compressed_path(&active).exists());
    assert_eq!(std::fs::read(&corrupt).unwrap(), corrupt_bytes);
    assert!(!compressed_path(&corrupt).exists());
    assert_eq!(std::fs::read(&unsupported).unwrap(), unsupported_bytes);
    assert!(!compressed_path(&unsupported).exists());
}

#[test]
fn verify_then_replace_preserves_original_on_corrupt_compressed_output_or_concurrent_change() {
    let dir = tempfile::tempdir().unwrap();
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    // 1. Corrupt compressed temp file before verify -> fails, original intact, no .jsonl.gz or leftover temp.
    let p1 = dir.path().join("2026-01-01T00-00-00_v1.jsonl");
    write_jsonl(
        &p1,
        &[
            json!({"type":"session","version":3,"session_id":"v1","cwd":"/w"}),
            json!({"type":"message","entry_id":"u1","message":{"role":"user","content":"important data"}}),
        ],
    );
    set_age(&p1, ten_days);
    let orig1 = std::fs::read(&p1).unwrap();
    BEFORE_VERIFY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|temp_path| {
            std::fs::write(temp_path, b"corrupted gzip payload").unwrap();
        }));
    });
    assert!(compress_file_if_cold(&p1, crate::compression::DEFAULT_MIN_AGE).is_err());
    assert_eq!(std::fs::read(&p1).unwrap(), orig1, "original file must remain untouched");
    assert!(!compressed_path(&p1).exists(), "corrupt compressed file must never be published");
    let temps: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(temps.is_empty(), "temp file must be cleaned up on verify failure");

    // 2. Concurrent source mutation before publish -> SkippedChanged, original (with new write) intact.
    let p2 = dir.path().join("2026-01-01T00-00-01_v2.jsonl");
    write_jsonl(&p2, &[json!({"type":"session","version":3,"session_id":"v2","cwd":"/w"})]);
    set_age(&p2, ten_days);
    BEFORE_PUBLISH.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|src_path| {
            writeln!(
                OpenOptions::new().append(true).open(src_path).unwrap(),
                "{}",
                json!({"type":"name","name":"updated mid-flight"})
            )
            .unwrap();
        }));
    });
    let outcome = compress_file_if_cold(&p2, crate::compression::DEFAULT_MIN_AGE).unwrap();
    assert_eq!(outcome, CompressionOutcome::SkippedChanged);
    assert!(p2.is_file());
    assert!(!compressed_path(&p2).exists());
    assert_eq!(read_entries(&p2).unwrap().len(), 2);
}

#[test]
fn index_preserves_seq_order_and_uses_stat_only_reconcile_across_compression_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ws = root.join("--work--");
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let s1 = ws.join("2026-01-01T00-00-00_s1.jsonl");
    let s2 = ws.join("2026-01-02T00-00-00_s2.jsonl");
    write_jsonl(
        &s1,
        &[
            json!({"type":"session","version":3,"session_id":"s1","cwd":"/work","created_at_ms":1000}),
            json!({"type":"message","entry_id":"u1","created_at_ms":1500,"message":{"role":"user","content":"first"}}),
        ],
    );
    write_jsonl(
        &s2,
        &[
            json!({"type":"session","version":3,"session_id":"s2","cwd":"/work","created_at_ms":2000}),
            json!({"type":"message","entry_id":"u2","created_at_ms":2500,"message":{"role":"user","content":"second"}}),
        ],
    );
    set_age(&s1, ten_days);
    set_age(&s2, ten_days);

    let ix = crate::index::ready(root).unwrap();
    let (before_rows, _) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(before_rows.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);
    let s1_seq = before_rows[1].seq;
    let s2_seq = before_rows[0].seq;
    assert!(s2_seq > s1_seq);

    // Compress only s1, then reconcile -> s1 keeps its seq and stays behind s2.
    assert_eq!(
        compress_file_if_cold(&s1, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    let rec1 = crate::index::reconcile(&ix).unwrap();
    assert_eq!(rec1.files, 2);
    assert_eq!(rec1.updated, 1);
    let rec2 = crate::index::reconcile(&ix).unwrap();
    assert_eq!(rec2.updated, 0, "unchanged .jsonl.gz must be stat-only on reconcile");
    assert_eq!(rec2.removed, 0);

    let (mid_rows, _) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(mid_rows.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);
    assert_eq!(mid_rows[1].seq, s1_seq);
    assert!(mid_rows[1].path.ends_with(".jsonl.gz"));

    // Compress s2 WITHOUT reconciling first -> list_checked refreshes s2 in place without dropping it.
    assert_eq!(
        compress_file_if_cold(&s2, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    let (after_rows, total) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(total, 2);
    assert_eq!(after_rows.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);
    assert_eq!(after_rows[0].seq, s2_seq);
    assert!(after_rows[0].path.ends_with(".jsonl.gz"));

    // Rebuild also preserves seq across compressed representation.
    ix.lock().unwrap().rebuild().unwrap();
    let (rebuilt_rows, _) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(rebuilt_rows.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);

    // Resume s1 -> materializes back to .jsonl; index update without new messages keeps seq.
    let writer = SessionFile::open_existing(&compressed_path(&s1), None).unwrap();
    assert_eq!(writer.path(), s1.as_path());
    drop(writer);
    crate::index::reconcile(&ix).unwrap();
    let (resumed_rows, _) = ix.lock().unwrap().list_checked(&crate::index::Query::default()).unwrap();
    assert_eq!(resumed_rows.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);
    assert!(resumed_rows[1].path.ends_with(".jsonl"));
}

#[test]
fn corrupt_gzip_is_refused_without_losing_file_on_read_or_resume() {
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("bad.jsonl.gz");
    let garbage = b"not a valid gzip stream at all";
    std::fs::write(&gz, garbage).unwrap();

    assert!(read_entries(&gz).unwrap_err().to_string().contains(CORRUPT));
    assert!(read_fork_snapshot(&gz, None).unwrap_err().to_string().contains(CORRUPT));
    assert!(crate::reverse::read_from_compaction(&gz).err().unwrap().to_string().contains(CORRUPT));
    assert!(SessionFile::open_existing(&gz, None).err().unwrap().to_string().contains(CORRUPT));
    assert_eq!(std::fs::read(&gz).unwrap(), garbage, "corrupt .jsonl.gz must remain untouched");
    assert!(!crate::compression::plain_path(&gz).exists(), "no plain .jsonl may be materialized from corrupt gz");
}

/// Resuming a cold session while a sweep runs in the same root: the sweep's stale-temp cleanup
/// must not delete the in-flight decompression temp (it used to carry the old source mtime), and
/// the published file still keeps the source's age.
#[test]
fn materialization_survives_a_concurrent_sweep_and_keeps_the_source_age() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let gz = root.join("--work--/2026-01-01T00-00-00_race1.jsonl.gz");
    write_gz(&gz, &[json!({"type":"session","version":3,"session_id":"race1","cwd":"/work"})]);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);
    set_age(&gz, ten_days);
    let sweep_root = root.clone();
    BEFORE_MATERIALIZE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |temp| {
            let report = compress_cold_sessions(&sweep_root, CompressionConfig::default()).unwrap();
            assert!(!report.skipped_throttled);
            assert!(temp.exists(), "the sweep deleted the in-flight decompression temp");
        }));
    });
    let mut writer = SessionFile::open_existing(&gz, None).unwrap();
    assert!(!gz.exists());
    let age = SystemTime::now().duration_since(std::fs::metadata(writer.path()).unwrap().modified().unwrap()).unwrap();
    assert!(age > Duration::from_secs(9 * 24 * 60 * 60), "published file keeps the source mtime: {age:?}");
    writer.append(&json!({"type":"name","name":"Resumed"}), true).unwrap();
}

#[test]
fn run_marker_throttles_sweeps_and_cleans_stale_temps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ws = root.join("--work--");
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);
    let seven_hours = Duration::from_secs(7 * 60 * 60);

    let s1 = ws.join("2026-01-01T00-00-00_t1.jsonl");
    write_jsonl(&s1, &[json!({"type":"session","version":3,"session_id":"t1","cwd":"/work"})]);
    set_age(&s1, ten_days);

    let stale_tmp = ws.join(".mare-compress-stale.tmp");
    let fresh_tmp = ws.join(".mare-compress-fresh.tmp");
    std::fs::write(&stale_tmp, b"orphan").unwrap();
    set_age(&stale_tmp, seven_hours);
    std::fs::write(&fresh_tmp, b"inflight").unwrap();

    let first = compress_cold_sessions(root, CompressionConfig::default()).unwrap();
    assert!(!first.skipped_throttled);
    assert_eq!(first.compressed, 1);
    assert!(!stale_tmp.exists(), "stale temp must be cleaned up");
    assert!(fresh_tmp.exists(), "fresh temp must not be removed");

    // Second immediate sweep is throttled by compression.lock.
    let s2 = ws.join("2026-01-01T00-00-01_t2.jsonl");
    write_jsonl(&s2, &[json!({"type":"session","version":3,"session_id":"t2","cwd":"/work"})]);
    set_age(&s2, ten_days);
    let second = compress_cold_sessions(root, CompressionConfig::default()).unwrap();
    assert!(second.skipped_throttled);
    assert_eq!(second.compressed, 0);
    assert!(s2.is_file());

    // Once marker is stale (>= 6 h), next sweep runs and compresses s2.
    set_age(&root.join("compression.lock"), seven_hours);
    let third = compress_cold_sessions(root, CompressionConfig::default()).unwrap();
    assert!(!third.skipped_throttled);
    assert_eq!(third.compressed, 1);
    assert!(compressed_path(&s2).is_file());
}

#[test]
fn delete_session_removes_compressed_session_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("--work--");
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let parent = ws.join("2026-01-01T00-00-00_del1.jsonl");
    write_jsonl(&parent, &[json!({"type":"session","version":3,"session_id":"del1","cwd":"/work"})]);
    set_age(&parent, ten_days);

    let attachments = ws.join("2026-01-01T00-00-00_del1.attachments");
    std::fs::create_dir_all(&attachments).unwrap();
    std::fs::write(attachments.join("img.png"), b"png").unwrap();
    let snapshots = ws.join("2026-01-01T00-00-00_del1.jsonl.snapshots");
    std::fs::create_dir_all(&snapshots).unwrap();
    std::fs::write(snapshots.join("index.jsonl"), b"{}\n").unwrap();

    let child = ws.join("agents/r1/000-sub.jsonl");
    write_jsonl(&child, &[json!({"type":"session","version":3,"session_id":"sub1","parent_session_id":"del1"})]);
    set_age(&child, ten_days);

    assert_eq!(
        compress_file_if_cold(&parent, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    assert_eq!(
        compress_file_if_cold(&child, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );

    let parent_gz = compressed_path(&parent);
    let child_gz = compressed_path(&child);
    assert!(parent_gz.is_file() && child_gz.is_file());

    delete_session(&parent_gz).unwrap();
    assert!(!parent_gz.exists());
    assert!(!child_gz.exists());
    assert!(!attachments.exists());
    assert!(!snapshots.exists());
    assert!(!lock_path(&parent_gz).exists());
}

#[test]
fn reverse_read_from_compaction_works_on_compressed_session_with_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("compacted.jsonl.gz");
    write_gz(
        &gz,
        &[
            json!({"type":"session","version":3,"session_id":"cmp1","cwd":"/w"}),
            json!({"type":"message","entry_id":"m1","message":{"role":"user","content":"old"}}),
            json!({"type":"message","entry_id":"m2","message":{"role":"user","content":"kept"}}),
            json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"m2","summary":"sum"}),
            json!({"type":"message","entry_id":"m3","message":{"role":"user","content":"latest"}}),
        ],
    );
    let tail = crate::reverse::read_from_compaction(&gz).unwrap();
    assert!(tail.partial, "older records before first_kept_entry_id must be skipped");
    assert!(tail.stable);
    let ids: Vec<_> = tail.entries.iter().filter_map(|e| e["entry_id"].as_str()).collect();
    assert_eq!(ids, vec!["m2", "c1", "m3"]);
}

#[test]
fn cold_compression_and_materialization_preserve_committed_prefix_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2026-01-01T00-00-00_uncomm.jsonl");
    let gz = compressed_path(&path);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&path).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"uncomm","cwd":"/w"}), true).unwrap();
    writer
        .append(&json!({"type":"message","entry_id":"m1","message":{"role":"user","content":"committed"}}), true)
        .unwrap();
    let durable_len = crate::lock::read_committed_prefix(&path).unwrap().unwrap().len;
    writer
        .append(&json!({"type":"message","entry_id":"m2","message":{"role":"user","content":"uncommitted"}}), false)
        .unwrap();
    drop(writer);

    assert!(std::fs::metadata(&path).unwrap().len() > durable_len);
    assert_eq!(read_fork_snapshot(&path, Some("uncomm")).unwrap().len(), 2);

    set_age(&path, ten_days);
    assert_eq!(
        compress_file_if_cold(&path, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    assert!(!path.exists() && gz.is_file());

    // Uncommitted tail beyond the valid commit watermark must not become forkable after compression.
    let compressed_fork = read_fork_snapshot(&gz, Some("uncomm")).unwrap();
    assert_eq!(compressed_fork.len(), 2, "uncommitted tail leaked after compression: {compressed_fork:?}");

    // Materializing back to plain .jsonl must also preserve the durable commit boundary.
    let reopened = SessionFile::open_existing(&gz, None).unwrap();
    drop(reopened);
    assert!(path.is_file() && !gz.exists());
    let materialized_fork = read_fork_snapshot(&path, Some("uncomm")).unwrap();
    assert_eq!(materialized_fork.len(), 2, "uncommitted tail leaked after materialization: {materialized_fork:?}");
}

#[test]
fn cold_compression_and_materialization_preserve_zero_length_commit_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2026-01-01T00-00-00_zero.jsonl");
    let gz = compressed_path(&path);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&path).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"zero","cwd":"/w"}), false).unwrap();
    drop(writer);
    assert_eq!(crate::lock::read_committed_prefix(&path).unwrap().unwrap().len, 0);
    assert!(read_fork_snapshot(&path, Some("zero")).is_err());

    set_age(&path, ten_days);
    assert_eq!(
        compress_file_if_cold(&path, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    assert!(
        read_fork_snapshot(&gz, Some("zero")).is_err(),
        "zero-length commit must not become forkable after compression"
    );

    let reopened = SessionFile::open_existing(&gz, None).unwrap();
    drop(reopened);
    assert!(
        read_fork_snapshot(&path, Some("zero")).is_err(),
        "zero-length commit must not become forkable after materialization"
    );
}

#[test]
fn corrupt_commit_marker_blocks_cold_compression_and_materialization_without_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_corruptcm.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"corruptcm","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), false).unwrap();
    drop(writer);

    std::fs::write(crate::lock::commit_path(&plain), b"corrupt-commit").unwrap();
    set_age(&plain, ten_days);
    assert_eq!(
        compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::SkippedInvalid
    );
    assert!(plain.is_file() && !gz.exists(), "corrupt commit must leave plain file untouched");

    // Same for compressed log whose commit marker was corrupted: materialize/open must refuse.
    write_gz(
        &gz,
        &[
            json!({"type":"session","version":3,"session_id":"corruptgz","cwd":"/w"}),
            json!({"type":"message","entry_id":"m1"}),
        ],
    );
    std::fs::remove_file(&plain).unwrap();
    std::fs::write(crate::lock::commit_path(&plain), b"corrupt-commit").unwrap();
    assert!(SessionFile::open_existing(&gz, None).is_err());
    assert!(read_fork_snapshot(&gz, Some("corruptgz")).is_err());
    assert!(!plain.exists(), "must not materialize or promote when commit marker is corrupt");
}

#[test]
fn interrupted_materialization_with_both_files_preserves_gz_commit_boundary_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_inter.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"inter","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
    let durable_len = crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len;
    writer.append(&json!({"type":"message","entry_id":"m2"}), false).unwrap();
    drop(writer);
    set_age(&plain, ten_days);

    assert_eq!(
        compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    // Simulate an interrupted materialization: `.jsonl` was decoded onto disk before `.commit`
    // was rebound from `.jsonl.gz` and before `.jsonl.gz` was unlinked.
    {
        let gz_file = File::open(&gz).unwrap();
        let mut dec = flate2::read::GzDecoder::new(&gz_file);
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut buf).unwrap();
        std::fs::write(&plain, buf).unwrap();
    }

    let reopened = SessionFile::open_existing(&plain, None).unwrap();
    drop(reopened);
    assert!(!gz.exists(), "superseded .jsonl.gz must be cleaned up after recovering interrupted materialization");
    let point = crate::lock::read_committed_prefix(&plain).unwrap().unwrap();
    assert_eq!(point.len, durable_len, "must preserve gz commit boundary instead of promoting m2");
    assert_eq!(read_fork_snapshot(&plain, Some("inter")).unwrap().len(), 2);
}

#[test]
fn compress_commit_rebind_failure_cleans_up_gz_and_preserves_plain_session() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_rebindfail.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"rebindfail","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
    let durable_len = crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len;
    writer.append(&json!({"type":"message","entry_id":"m2"}), false).unwrap();
    drop(writer);
    set_age(&plain, ten_days);

    crate::lock::FAIL_COMMIT_WRITE.with(|c| c.set(1));
    assert!(compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).is_err());
    assert!(plain.is_file(), "plain .jsonl must remain on disk when .commit rebind fails");
    assert!(!gz.exists(), "newly persisted .jsonl.gz must be rolled back if .commit rebind fails");
    assert_eq!(crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len, durable_len);
    assert_eq!(read_fork_snapshot(&plain, Some("rebindfail")).unwrap().len(), 2);

    // Missing compressed path must not create an orphan lock file when probing fork snapshot.
    let missing_gz = dir.path().join("2026-01-01T00-00-00_missing.jsonl.gz");
    assert!(read_fork_snapshot(&missing_gz, None).is_err());
    assert!(!lock_path(&missing_gz).exists(), "probing missing .jsonl.gz must not leave an orphan lock file");
}

#[test]
fn compress_post_publish_commit_error_keeps_gz_and_preserves_commit_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_postfail.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"postfail","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
    let durable_len = crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len;
    writer.append(&json!({"type":"message","entry_id":"m2"}), false).unwrap();
    drop(writer);
    set_age(&plain, ten_days);

    crate::lock::FAIL_AFTER_COMMIT_WRITE.with(|c| c.set(1));
    assert!(compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).is_err());

    assert!(plain.is_file(), "plain .jsonl must stay on disk when post-publish commit step fails");
    assert!(gz.is_file(), "published .jsonl.gz must stay on disk once .commit points to it");
    let gz_id = crate::lock::file_id(&File::open(&gz).unwrap()).unwrap();
    let point = crate::lock::read_committed_prefix(&plain).unwrap().unwrap();
    assert_eq!((point.dev, point.ino), gz_id);
    assert_eq!(point.len, durable_len);

    assert_eq!(read_fork_snapshot(&plain, Some("postfail")).unwrap().len(), 2);
    assert_eq!(read_fork_snapshot(&gz, Some("postfail")).unwrap().len(), 2);

    let reopened = SessionFile::open_existing(&plain, None).unwrap();
    drop(reopened);
    assert!(!gz.exists(), "reopening plain session must unlink superseded .jsonl.gz");
    let after = crate::lock::read_committed_prefix(&plain).unwrap().unwrap();
    assert_eq!(after.len, durable_len, "recovery must preserve durable_len and never promote m2");
    assert_eq!(read_fork_snapshot(&plain, Some("postfail")).unwrap().len(), 2);
}

#[test]
fn dual_files_commit_to_gz_selects_gz_for_forks_and_preserves_boundary_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_dualgz.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"dualgz","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
    let durable_len = crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len;
    writer.append(&json!({"type":"message","entry_id":"m2"}), false).unwrap();
    drop(writer);
    let plain_bytes = std::fs::read(&plain).unwrap();
    set_age(&plain, ten_days);

    assert_eq!(
        compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );
    // Simulate stale/partially materialized `.jsonl` alongside `.jsonl.gz` while `.commit -> gz`.
    std::fs::write(&plain, &plain_bytes).unwrap();

    assert_eq!(read_fork_snapshot(&plain, Some("dualgz")).unwrap().len(), 2);
    assert_eq!(read_fork_snapshot(&gz, Some("dualgz")).unwrap().len(), 2);

    let reopened = SessionFile::open_existing(&plain, None).unwrap();
    drop(reopened);
    assert!(!gz.exists());
    assert_eq!(crate::lock::read_committed_prefix(&plain).unwrap().unwrap().len, durable_len);
    assert_eq!(read_fork_snapshot(&plain, Some("dualgz")).unwrap().len(), 2);
}

#[test]
fn dual_files_commit_to_plain_selects_plain_for_forks_and_cleans_stale_gz_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("2026-01-01T00-00-00_dualplain.jsonl");
    let gz = compressed_path(&plain);
    let ten_days = Duration::from_secs(10 * 24 * 60 * 60);

    let mut writer = SessionFile::create_new(&plain).unwrap();
    writer.append(&json!({"type":"session","version":3,"session_id":"dualplain","cwd":"/w"}), true).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
    drop(writer);
    set_age(&plain, ten_days);

    assert_eq!(
        compress_file_if_cold(&plain, crate::compression::DEFAULT_MIN_AGE).unwrap(),
        CompressionOutcome::Compressed
    );

    let mut writer = SessionFile::open_existing(&gz, None).unwrap();
    writer.append(&json!({"type":"message","entry_id":"m2"}), true).unwrap();
    drop(writer);

    // Plant a stale `.jsonl.gz` sibling while `.commit` already points to `plain` (`needs_commit_point == false`).
    write_gz(
        &gz,
        &[
            json!({"type":"session","version":3,"session_id":"dualplain","cwd":"/w"}),
            json!({"type":"message","entry_id":"m1"}),
        ],
    );

    let fork_entries = read_fork_snapshot(&gz, Some("dualplain")).unwrap();
    assert_eq!(fork_entries.len(), 3, "fork read must follow .commit to plain and observe m2");

    let reopened = SessionFile::open_existing(&plain, None).unwrap();
    drop(reopened);
    assert!(!gz.exists(), "open_existing must remove stale .jsonl.gz even when needs_commit_point is false");
}
