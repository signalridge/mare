//! Session index: concurrent appends from several processes stay parseable; rebuild from
//! session files reads only heads/tails; reverse resume stops at the latest compaction.

use std::io::Write;
use std::path::Path;

use mare_store::index;
use serde_json::json;

const LINES_PER_WRITER: usize = 200;

/// Child mode: when MARE_INDEX_CHILD is set, this "test" is a writer process.
#[test]
fn index_writer_child() {
    let Ok(path) = std::env::var("MARE_INDEX_CHILD") else { return };
    let who = std::env::var("MARE_INDEX_WHO").unwrap_or_default();
    for i in 0..LINES_PER_WRITER {
        let preview = format!("writer {who} line {i} {}", "x".repeat(120));
        index::append(Path::new(&path), &json!({ "id": format!("{who}-{i}"), "updated": i, "preview": preview }))
            .unwrap();
    }
}

#[test]
fn concurrent_appends_from_processes() {
    if std::env::var("MARE_INDEX_CHILD").is_ok() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let idx = dir.path().join("index.jsonl");
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..6)
        .map(|w| {
            std::process::Command::new(&exe)
                .args(["--exact", "index_writer_child", "--test-threads=1"])
                .env("MARE_INDEX_CHILD", &idx)
                .env("MARE_INDEX_WHO", w.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    // compact concurrently: must either run under the lock or skip, never lose lines
    for _ in 0..5 {
        let _ = index::compact(&idx);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    let raw = std::fs::read_to_string(&idx).unwrap();
    for line in raw.lines() {
        serde_json::from_str::<serde_json::Value>(line).expect("every line parses");
    }
    assert_eq!(index::read(&idx).len(), 6 * LINES_PER_WRITER, "no update was lost");
}

fn write_session(dir: &Path, name: &str, id: &str, msgs: usize) {
    let mut f = std::io::BufWriter::new(std::fs::File::create(dir.join(name)).unwrap());
    writeln!(f, "{}", json!({"type":"session","version":2,"id":id,"cwd":"/w"})).unwrap();
    for i in 0..msgs {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        writeln!(f, "{}", json!({"type":"message","id":format!("m{i}"),"message":{"role":role,"content":[{"type":"text","text":format!("{id} message {i}")}]}})).unwrap();
    }
    writeln!(f, "{}", json!({"type":"name","name":format!("title {id}")})).unwrap();
}

#[test]
fn rebuild_from_session_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sessions");
    let proj = root.join("--w--");
    std::fs::create_dir_all(&proj).unwrap();
    write_session(&proj, "2026-01-01T00-00-00_aaaa.jsonl", "aaaa", 4);
    write_session(&proj, "2026-02-01T00-00-00_bbbb.jsonl", "bbbb", 2000);
    let idx = dir.path().join("index.jsonl");
    assert_eq!(index::rebuild(&root, &idx).unwrap(), Some(2));
    let v = index::read(&idx);
    assert_eq!(v.len(), 2);
    let b = v.iter().find(|e| e["id"] == "bbbb").unwrap();
    assert_eq!(b["title"], "title bbbb");
    assert_eq!(b["preview"], "bbbb message 0");
    assert_eq!(index::session_files(&root)[0].file_name().unwrap(), "2026-02-01T00-00-00_bbbb.jsonl");
}

/// `cargo test --test session_index bench_500 -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_500_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sessions");
    let proj = root.join("--w--");
    std::fs::create_dir_all(&proj).unwrap();
    let idx = dir.path().join("index.jsonl");
    for i in 0..500 {
        let id = format!("s{i:04}");
        let name = format!("2026-01-01T00-{:02}-{:02}_{id}.jsonl", i / 60, i % 60);
        // every 50th session is big (~30MB): thousands of messages with padded text
        let msgs = if i % 50 == 0 { 30_000 } else { 40 };
        let mut f = std::io::BufWriter::new(std::fs::File::create(proj.join(&name)).unwrap());
        writeln!(f, "{}", json!({"type":"session","version":2,"id":id,"cwd":"/w"})).unwrap();
        for m in 0..msgs {
            let text = format!("message {m} {}", "lorem ipsum ".repeat(if msgs > 1000 { 80 } else { 4 }));
            writeln!(f, "{}", json!({"type":"message","id":format!("m{m}"),"message":{"role":"user","content":[{"type":"text","text":text}]}})).unwrap();
        }
        drop(f);
        index::append(&idx, &json!({"id":id,"path":proj.join(&name),"cwd":"/w","preview":format!("first message of {id}"),"updated":i,"messages":msgs})).unwrap();
    }
    let total: u64 = index::session_files(&root).iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
    // /resume: read the index → first page
    let t = std::time::Instant::now();
    let list = index::read(&idx);
    let first_page: Vec<_> = list.iter().take(50).collect();
    let read_ms = t.elapsed().as_secs_f64() * 1000.0;
    // rebuild (index missing): heads + tails only
    let t = std::time::Instant::now();
    let n = index::rebuild(&root, &idx).unwrap().unwrap();
    let rebuild_ms = t.elapsed().as_secs_f64() * 1000.0;
    // resume one big session: reverse read (no compaction → whole file) vs tail of 64
    let big = &index::session_files(&root).last().cloned().unwrap();
    let t = std::time::Instant::now();
    let tail = mare_store::reverse::read_tail(big, 64).unwrap();
    let tail_ms = t.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "500 sessions ({:.0} MB): /resume first page {read_ms:.2} ms ({} rows) · rebuild {rebuild_ms:.0} ms ({n}) · tail-64 of a {:.0} MB file {tail_ms:.2} ms ({})",
        total as f64 / 1e6,
        first_page.len(),
        std::fs::metadata(big).unwrap().len() as f64 / 1e6,
        tail.len()
    );
    assert!(read_ms < 100.0);
}
