//! Session index (`~/.local/share/mare/sessions/index.jsonl`) — what `/resume` reads, so the
//! picker never opens session files (Codex `rollout/src/list.rs` idea, without SQLite).
//!
//! * one JSON object per line: {id, path, cwd, title, preview, updated, seq, messages,
//!   branches, labels, deleted?}; the last line for an id wins
//! * sessions sort by `seq`, a counter the index itself hands out (one more than the highest in
//!   the file) — not by `updated` / file mtimes, which a clock step back or two writes in the
//!   same millisecond misorder (SPEC §8.1; dsh `generation.ts` orders by identity, not clock).
//!   A line that already carries a `seq` (a rename copying its entry) keeps it; lines without
//!   one (older indexes, entries rebuilt from session files) sort below, by `updated`
//! * appends are a single O_APPEND write of a short line (a few hundred bytes), safe with
//!   several mare processes writing at once; an appender holds `<index>.lock` exclusively while
//!   it picks the next `seq` and writes (a short critical section)
//! * compaction takes the lock exclusively and non-blocking (skips when busy), writes a temp
//!   file, fsyncs and renames
//! * readers tolerate a torn last line (another process may be mid-write)
//! * resume checkpoints (SPEC §3.6) are separate lines `{checkpoint: <session path>, len,
//!   mtime_ns}` (no `id`, so session readers ignore them); the last one per path wins and
//!   compaction keeps it

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

/// Keep lines short so concurrent O_APPEND writes stay atomic and the index stays small.
const MAX_FIELD: usize = 160;

fn lock_path(index: &Path) -> PathBuf {
    let mut p = index.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

// std's file locks: flock on Unix, LockFileEx on Windows (SPEC §2.2)

fn open_lock(index: &Path) -> Result<File> {
    if let Some(d) = index.parent() {
        std::fs::create_dir_all(d)?;
    }
    Ok(OpenOptions::new().create(true).truncate(false).write(true).open(lock_path(index))?)
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// Normalize an entry: single-line, bounded string fields.
fn normalize(entry: &Value) -> Value {
    let mut m = entry.as_object().cloned().unwrap_or_default();
    for k in ["title", "preview"] {
        if let Some(Value::String(s)) = m.get(k) {
            let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
            m.insert(k.to_string(), Value::String(truncate_chars(&one_line, MAX_FIELD)));
        }
    }
    Value::Object(m)
}

/// Append one index line (single write). A session line without a `seq` gets the next one;
/// the lock is exclusive so two appenders never pick the same number (and a compaction never
/// runs in between).
pub fn append(index: &Path, entry: &Value) -> Result<()> {
    let lock = open_lock(index)?;
    let _ = lock.lock();
    let mut entry = normalize(entry);
    if let Value::Object(m) = &mut entry
        && m.contains_key("id")
        && !m.get("seq").is_some_and(Value::is_u64)
    {
        m.insert("seq".into(), Value::from(next_seq(index)));
    }
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).read(true).append(true).open(index)?;
    // a half line left by an earlier crash would swallow this one: start on a fresh line
    // (Codex session_index_tests.rs). Two appenders racing here add a blank line at worst.
    if !ends_with_newline(&mut f)? {
        line.insert(0, '\n');
    }
    let r = f.write_all(line.as_bytes());
    let _ = lock.unlock();
    Ok(r?)
}

/// Whether the file is empty or its last byte is '\n'.
fn ends_with_newline(f: &mut File) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(true);
    }
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(len - 1))?;
    f.read_exact(&mut b)?;
    Ok(b[0] == b'\n')
}

/// Raw lines in file order (torn / malformed lines skipped).
fn read_raw(index: &Path) -> Vec<Value> {
    let Ok(data) = std::fs::read(index) else { return vec![] };
    data.split(|&b| b == b'\n').filter(|l| !l.is_empty()).filter_map(|l| serde_json::from_slice(l).ok()).collect()
}

/// Deduplicated sessions (last line per id wins), tombstones removed, newest first.
pub fn read(index: &Path) -> Vec<Value> {
    live_of(read_raw(index))
}

fn live_of(raw: Vec<Value>) -> Vec<Value> {
    let mut by_id: HashMap<String, (usize, Value)> = HashMap::new();
    for (i, v) in raw.into_iter().enumerate() {
        if let Some(id) = v.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), (i, v));
        }
    }
    let mut out: Vec<(usize, Value)> =
        by_id.into_values().filter(|(_, v)| !v.get("deleted").and_then(Value::as_bool).unwrap_or(false)).collect();
    // ties (equal keys) fall back to the line order: the later line is the newer
    out.sort_by(|a, b| newer_first(&a.1, &b.1).then(b.0.cmp(&a.0)));
    out.into_iter().map(|(_, v)| v).collect()
}

/// The next `seq` (caller holds the lock exclusively). The last one handed out is kept in
/// `<index>.seq` so an append stays O(1); without that file (first run, deleted) the highest
/// `seq` in the index is the start. Only monotonic increase matters, not density.
fn next_seq(index: &Path) -> u64 {
    let mut p = index.as_os_str().to_owned();
    p.push(".seq");
    let p = PathBuf::from(p);
    let last = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or_else(|| {
        read_raw(index).iter().filter_map(|v| v.get("seq").and_then(Value::as_u64)).max().unwrap_or(0)
    });
    let next = last + 1;
    // a failed write only risks a repeated number (ties fall back to the line order): never a
    // reason to fail the append
    let _ = std::fs::write(&p, next.to_string());
    next
}

/// Newest first: by `seq`; entries without one after those with, by `updated` (wall clock,
/// only a fallback for lines written before `seq` existed or rebuilt from files).
fn newer_first(a: &Value, b: &Value) -> std::cmp::Ordering {
    let key = |v: &Value| {
        let updated = v.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        match v.get("seq").and_then(Value::as_u64) {
            Some(s) => (1u8, s as f64),
            None => (0u8, updated),
        }
    };
    let (ka, kb) = (key(a), key(b));
    kb.0.cmp(&ka.0).then(kb.1.partial_cmp(&ka.1).unwrap_or(std::cmp::Ordering::Equal))
}

/// Record a session's resume checkpoint (one short O_APPEND line).
pub fn append_checkpoint(index: &Path, session: &Path, c: &crate::Checkpoint) -> Result<()> {
    append(index, &serde_json::json!({ "checkpoint": session.to_string_lossy(), "len": c.len, "mtime_ns": c.mtime_ns }))
}

/// The latest checkpoint per session path.
fn checkpoints(index: &Path) -> HashMap<String, Value> {
    checkpoints_of(&read_raw(index))
}

fn checkpoints_of(raw: &[Value]) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for v in raw.iter().cloned() {
        if let Some(p) = v.get("checkpoint").and_then(Value::as_str) {
            out.insert(p.to_string(), v);
        }
    }
    out
}

/// The latest resume checkpoint recorded for a session file.
pub fn read_checkpoint(index: &Path, session: &Path) -> Option<crate::Checkpoint> {
    checkpoint_of(&checkpoints(index).remove(session.to_string_lossy().as_ref())?)
}

fn checkpoint_of(v: &Value) -> Option<crate::Checkpoint> {
    Some(crate::Checkpoint {
        len: v.get("len")?.as_u64()?,
        // older lines carry no mtime (0): at an unchanged length they never match → full scan
        mtime_ns: v.get("mtime_ns").and_then(Value::as_u64).unwrap_or(0),
    })
}

/// Rewrite the index with one line per live session (and the latest checkpoint per session
/// file that still exists). Returns false when another process holds the lock (skipped, never
/// waits).
pub fn compact(index: &Path) -> Result<bool> {
    let lock = open_lock(index)?;
    if lock.try_lock().is_err() {
        return Ok(false);
    }
    let raw = read_raw(index);
    let cps: Vec<Value> =
        checkpoints_of(&raw).into_iter().filter(|(p, _)| Path::new(p).exists()).map(|(_, v)| v).collect();
    let r = write_all(index, &live_of(raw), &cps);
    let _ = lock.unlock();
    r.map(|_| true)
}

fn write_all(index: &Path, entries: &[Value], checkpoints: &[Value]) -> Result<()> {
    let tmp = index.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        let mut buf = String::new();
        // oldest first, so appends keep "last line wins" semantics
        for e in entries.iter().rev().chain(checkpoints) {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        f.write_all(buf.as_bytes())?;
        f.sync_all()?;
    }
    mare_shared::paths::replace_durable(&tmp, index)?;
    Ok(())
}

/// Number of raw lines vs live entries — compaction is worthwhile when the ratio is high.
pub fn needs_compaction(index: &Path) -> bool {
    // parsed once (this runs after every index append)
    let raw = read_raw(index);
    let n = raw.len();
    if n <= 200 {
        return false;
    }
    let cps = checkpoints_of(&raw).len();
    n > (live_of(raw).len() + cps) * 3
}

fn text_of(msg: &Value) -> Option<String> {
    msg.get("content")?.as_array()?.iter().find_map(|b| {
        (b.get("type")?.as_str()? == "text").then(|| b.get("text")?.as_str().map(str::to_string)).flatten()
    })
}

/// Build an index entry for one session file without reading it fully: the head gives the
/// header and first user message, a reverse read of the tail gives name / last activity.
pub fn entry_for_file(path: &Path) -> Option<Value> {
    let head = crate::reverse::read_head(path, 40, 512 * 1024).ok()?;
    let header = head.iter().find(|e| e.get("type").and_then(Value::as_str) == Some("session"))?;
    let mut m = Map::new();
    m.insert("id".into(), header.get("id")?.clone());
    m.insert("path".into(), Value::String(path.to_string_lossy().into_owned()));
    for k in ["cwd", "created", "parent_session"] {
        if let Some(v) = header.get(k).filter(|v| !v.is_null()) {
            m.insert(k.into(), v.clone());
        }
    }
    let preview = head.iter().find_map(|e| {
        let msg = e.get("message")?;
        (msg.get("role")?.as_str()? == "user").then(|| text_of(msg)).flatten()
    });
    if let Some(p) = preview {
        m.insert("preview".into(), Value::String(p));
    }
    let tail = crate::reverse::read_tail(path, 64).unwrap_or_default();
    if let Some(name) = head
        .iter()
        .chain(tail.iter())
        .rev()
        .find_map(|e| (e.get("type")?.as_str()? == "name").then(|| e.get("name").cloned()).flatten())
    {
        m.insert("title".into(), name);
    }
    let mtime = std::fs::metadata(path)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0);
    m.insert("updated".into(), serde_json::json!(mtime));
    Some(normalize(&Value::Object(m)))
}

/// Session files under `root/<cwd-slug>/`, newest first by the timestamp in the file name
/// (`2026-11-08T07-49-17_<id>.jsonl`) — sorting never reads file contents.
pub fn session_files(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for d in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !d.path().is_dir() {
            continue;
        }
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                out.push(p);
            }
        }
    }
    out.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    out
}

/// Rebuild the index from session files (missing / corrupt index). Returns the entry count,
/// or None when another process is compacting/rebuilding.
pub fn rebuild(root: &Path, index: &Path) -> Result<Option<usize>> {
    let lock = open_lock(index)?;
    if lock.try_lock().is_err() {
        return Ok(None);
    }
    // what the index already knows wins (message count, labels, a name set after the head /
    // before the tail window — none of it is cheap to derive from the file); files the index
    // doesn't know get a head + tail entry
    let raw = read_raw(index);
    let known: HashMap<String, Value> =
        live_of(raw.clone()).into_iter().filter_map(|v| Some((v.get("path")?.as_str()?.to_string(), v))).collect();
    let mut entries: Vec<Value> = session_files(root)
        .iter()
        .filter_map(|p| {
            let derived = entry_for_file(p)?;
            let Some(Value::Object(mut prev)) = known.get(p.to_string_lossy().as_ref()).cloned() else {
                return Some(derived);
            };
            if let Value::Object(d) = derived {
                for (k, v) in d {
                    prev.entry(k).or_insert(v);
                }
            }
            Some(Value::Object(prev))
        })
        .collect();
    entries.sort_by(newer_first);
    // checkpoints are not derivable from session files: keep the ones still valid (a session
    // without one is fully scanned on its next open — slower, never wrong)
    let cps: Vec<Value> = checkpoints_of(&raw).into_values().collect();
    let r = write_all(index, &entries, &cps);
    let _ = lock.unlock();
    r.map(|_| Some(entries.len()))
}

/// Case-insensitive substring search in one session file's message texts (streamed line by
/// line; used for `/resume search`, one file at a time so it can be cancelled).
pub fn file_contains(path: &Path, query: &str) -> bool {
    content_snippet(path, query).is_some()
}

/// First match of `query` in a session's *message text* (case-insensitive), as a short snippet
/// around it (Codex `rollout/src/search.rs`): JSON keys, tool arguments and metadata don't match.
/// Lines are pre-filtered on the JSON-escaped query (so `"` or newlines in it still match),
/// then only message entries are decoded.
pub fn content_snippet(path: &Path, query: &str) -> Option<String> {
    use std::io::BufRead;
    let q = query.to_lowercase();
    if q.is_empty() {
        return None;
    }
    let escaped = serde_json::to_string(&q).ok()?;
    let escaped = escaped.trim_matches('"').to_string();
    let f = File::open(path).ok()?;
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        if !line.to_lowercase().contains(&escaped) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        if v.get("type").and_then(|t| t.as_str()) != Some("message") {
            continue;
        }
        let content = &v["message"]["content"];
        let texts: Vec<&str> = match content {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(a) => a
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect(),
            _ => vec![],
        };
        for t in texts {
            if let Some(s) = snippet(t, &q) {
                return Some(s);
            }
        }
    }
    None
}

/// `…context match context…` (about 40 chars of context each side, on char boundaries)
fn snippet(text: &str, q_lower: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let at = lower.find(q_lower)?;
    // lowercasing can change byte lengths (non-ASCII): fall back to the lowercased text then
    let src = if lower.len() == text.len() { text } else { lower.as_str() };
    let chars: Vec<(usize, char)> = src.char_indices().collect();
    let ci = chars.iter().position(|(b, _)| *b >= at).unwrap_or(0);
    let qn = q_lower.chars().count();
    let from = ci.saturating_sub(40);
    let to = (ci + qn + 40).min(chars.len());
    let mut out: String = chars[from..to].iter().map(|(_, c)| if c.is_whitespace() { ' ' } else { *c }).collect();
    if from > 0 {
        out.insert(0, '…');
    }
    if to < chars.len() {
        out.push('…');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::path::Path;

    // --- moved from mare-cli tests/session_index.rs: concurrency, rebuild, benchmark ---------
    const LINES_PER_WRITER: usize = 200;

    /// Child mode: when MARE_INDEX_CHILD is set, this "test" is a writer process.
    #[test]
    fn index_writer_child() {
        let Ok(path) = std::env::var("MARE_INDEX_CHILD") else { return };
        let who = std::env::var("MARE_INDEX_WHO").unwrap_or_default();
        for i in 0..LINES_PER_WRITER {
            let preview = format!("writer {who} line {i} {}", "x".repeat(120));
            super::append(Path::new(&path), &json!({ "id": format!("{who}-{i}"), "updated": i, "preview": preview }))
                .unwrap();
        }
    }

    #[test]
    fn checkpoints_survive_index_compaction_and_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index.jsonl");
        let sess = dir.path().join("s.jsonl");
        std::fs::write(&sess, "{}\n").unwrap();
        let c1 = crate::Checkpoint { len: 3, mtime_ns: 7 };
        let c2 = crate::Checkpoint { len: 9, mtime_ns: 8 };
        super::append_checkpoint(&idx, &sess, &c1).unwrap();
        super::append(&idx, &json!({"id":"x","updated":1})).unwrap();
        super::append_checkpoint(&idx, &sess, &c2).unwrap();
        assert_eq!(super::read_checkpoint(&idx, &sess), Some(c2.clone()), "last one wins");
        assert_eq!(super::read(&idx).len(), 1, "checkpoint lines are not sessions");
        assert!(super::compact(&idx).unwrap());
        assert_eq!(super::read_checkpoint(&idx, &sess), Some(c2.clone()));
        super::rebuild(&dir.path().join("none"), &idx).unwrap();
        assert_eq!(super::read_checkpoint(&idx, &sess), Some(c2));
    }

    #[test]
    fn concurrent_appends_from_processes() {
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var("MARE_INDEX_CHILD").is_ok() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index.jsonl");
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..6)
            .map(|w| {
                std::process::Command::new(&exe)
                    .args(["--exact", "index::tests::index_writer_child", "--test-threads=1"])
                    .env("MARE_INDEX_CHILD", &idx)
                    .env("MARE_INDEX_WHO", w.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        // compact concurrently: must either run under the lock or skip, never lose lines
        for _ in 0..5 {
            let _ = super::compact(&idx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for mut c in children {
            assert!(c.wait().unwrap().success());
        }
        let raw = std::fs::read_to_string(&idx).unwrap();
        for line in raw.lines() {
            serde_json::from_str::<serde_json::Value>(line).expect("every line parses");
        }
        assert_eq!(super::read(&idx).len(), 6 * LINES_PER_WRITER, "no update was lost");
    }

    #[test]
    fn search_matches_message_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let lines = [
            json!({"type":"session","id":"s","cwd":"/w"}),
            json!({"type":"message","id":"a","message":{"role":"assistant","content":[
                {"type":"tool_call","name":"read","arguments":{"path":"needle.rs"}}]}}),
            json!({"type":"message","id":"b","message":{"role":"user","content":[
                {"type":"text","text":"please fix the \"Needle\" parser\nin src"}]}}),
        ];
        std::fs::write(&p, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        // tool arguments and keys don't match; message text does, with quotes in the query
        assert_eq!(content_snippet(&p, "type"), None);
        assert!(content_snippet(&p, "needle.rs").is_none());
        let s = content_snippet(&p, "\"needle\" parser").unwrap();
        assert!(s.contains("\"Needle\" parser"), "{s}");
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
        assert_eq!(super::rebuild(&root, &idx).unwrap(), Some(2));
        let v = super::read(&idx);
        assert_eq!(v.len(), 2);
        let b = v.iter().find(|e| e["id"] == "bbbb").unwrap();
        assert_eq!(b["title"], "title bbbb");
        assert_eq!(b["preview"], "bbbb message 0");
        assert_eq!(super::session_files(&root)[0].file_name().unwrap(), "2026-02-01T00-00-00_bbbb.jsonl");
    }

    /// `cargo test -p mare-store bench_500 -- --ignored --nocapture`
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
            super::append(&idx, &json!({"id":id,"path":proj.join(&name),"cwd":"/w","preview":format!("first message of {id}"),"updated":i,"messages":msgs})).unwrap();
        }
        let total: u64 = super::session_files(&root).iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
        // /resume: read the index → first page
        let t = std::time::Instant::now();
        let list = super::read(&idx);
        let first_page: Vec<_> = list.iter().take(50).collect();
        let read_ms = t.elapsed().as_secs_f64() * 1000.0;
        // rebuild (index missing): heads + tails only
        let t = std::time::Instant::now();
        let n = super::rebuild(&root, &idx).unwrap().unwrap();
        let rebuild_ms = t.elapsed().as_secs_f64() * 1000.0;
        // resume one big session: reverse read (no compaction → whole file) vs tail of 64
        let big = &super::session_files(&root).last().cloned().unwrap();
        let t = std::time::Instant::now();
        let tail = crate::reverse::read_tail(big, 64).unwrap();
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

    /// A half line left by a crash doesn't swallow the next append (Codex
    /// session_index_tests.rs:241).
    #[test]
    fn an_append_after_a_torn_line_starts_a_new_line() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index.jsonl");
        append(&idx, &json!({"id":"a","updated":1})).unwrap();
        OpenOptions::new().append(true).open(&idx).unwrap().write_all(b"{\"id\":\"half").unwrap();
        append(&idx, &json!({"id":"b","updated":2})).unwrap();
        let ids: Vec<_> = read(&idx).iter().map(|v| v["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    /// A rebuild keeps what only the index knew (message count, labels, a name outside the
    /// head / tail window); a tombstone hides a session without any rebuild.
    #[test]
    fn rebuild_keeps_messages_labels_and_titles_and_tombstones_hide() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let proj = root.join("--w--");
        std::fs::create_dir_all(&proj).unwrap();
        write_session(&proj, "2026-01-01T00-00-00_aaaa.jsonl", "aaaa", 4);
        write_session(&proj, "2026-01-02T00-00-00_cccc.jsonl", "cccc", 2);
        let idx = dir.path().join("index.jsonl");
        let pa = proj.join("2026-01-01T00-00-00_aaaa.jsonl");
        append(
            &idx,
            &json!({"id":"aaaa","path":pa,"messages":4,"labels":["checkpoint"],"title":"renamed","updated":5}),
        )
        .unwrap();
        assert_eq!(rebuild(&root, &idx).unwrap(), Some(2));
        let v = read(&idx);
        let a = v.iter().find(|e| e["id"] == "aaaa").unwrap();
        assert_eq!(
            (a["messages"].as_i64(), a["labels"][0].as_str(), a["title"].as_str()),
            (Some(4), Some("checkpoint"), Some("renamed"))
        );
        assert!(a["cwd"].is_string(), "file-derived fields fill the gaps");
        append(&idx, &json!({"id":"aaaa","deleted":true})).unwrap();
        assert!(read(&idx).iter().all(|e| e["id"] != "aaaa"), "tombstone hides it");
        assert!(!needs_compaction(&idx));
    }

    /// Sessions sort by the index's own counter: a clock stepped back (an older `updated`) or
    /// equal timestamps don't reorder them; a rename keeps its place; compaction and rebuild
    /// keep the order; lines from before `seq` existed sort below, by time (the clock-skewed
    /// "first" entry, stamped far in the future, still sorts by its seq).
    #[test]
    fn sessions_sort_by_seq_not_by_clock() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index.jsonl");
        append(&idx, &json!({"id":"first","updated":9_000_000,"seq":null})).unwrap();
        // a pre-seq line (written by an older mare): no seq field at all
        OpenOptions::new().append(true).open(&idx).unwrap().write_all(b"{\"id\":\"old\",\"updated\":5}\n").unwrap();
        append(&idx, &json!({"id":"a","updated":2000})).unwrap();
        append(&idx, &json!({"id":"b","updated":1000})).unwrap(); // the clock went back
        append(&idx, &json!({"id":"c","updated":1000})).unwrap(); // same millisecond
        let ids = |idx: &Path| read(idx).iter().map(|v| v["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&idx)[..3], ["c", "b", "a"]);
        // a rename copies the entry (with its seq): it keeps its place
        let a = read(&idx).into_iter().find(|v| v["id"] == "a").unwrap();
        let mut renamed = a.clone();
        renamed["title"] = json!("renamed");
        append(&idx, &renamed).unwrap();
        assert_eq!(ids(&idx)[..3], ["c", "b", "a"]);
        // activity (a fresh entry) moves it to the top
        append(&idx, &json!({"id":"a","updated":1})).unwrap();
        assert_eq!(ids(&idx), ["a", "c", "b", "first", "old"]);
        assert!(compact(&idx).unwrap());
        assert_eq!(ids(&idx), ["a", "c", "b", "first", "old"]);
        let seqs: Vec<u64> = read(&idx).iter().filter_map(|v| v["seq"].as_u64()).collect();
        assert!(seqs.windows(2).all(|w| w[0] > w[1]), "{seqs:?}");
    }

    #[test]
    fn last_line_wins_and_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index.jsonl");
        append(&idx, &json!({"id":"a","updated":1,"title":"one"})).unwrap();
        append(&idx, &json!({"id":"b","updated":2})).unwrap();
        append(&idx, &json!({"id":"a","updated":3,"title":"one renamed\nwith newline"})).unwrap();
        append(&idx, &json!({"id":"b","deleted":true,"updated":4})).unwrap();
        // torn last line from a concurrent writer
        OpenOptions::new().append(true).open(&idx).unwrap().write_all(b"{\"id\":\"c\",\"upd").unwrap();
        let v = read(&idx);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["title"], "one renamed with newline");
        assert!(compact(&idx).unwrap());
        assert_eq!(read_raw(&idx).len(), 1);
    }
}
