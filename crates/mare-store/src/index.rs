//! Session index (`~/.local/share/mare/sessions/index.jsonl`) — what `/resume` reads, so the
//! picker never opens session files (Codex `rollout/src/list.rs` idea, without SQLite).
//!
//! * one JSON object per line: {id, path, cwd, title, preview, updated, messages, branches,
//!   labels, deleted?}; the last line for an id wins
//! * appends are a single O_APPEND write of a short line (a few hundred bytes), safe with
//!   several mare processes writing at once; appenders hold a shared flock on `<index>.lock`
//! * compaction takes the lock exclusively and non-blocking (skips when busy), writes a temp
//!   file, fsyncs and renames
//! * readers tolerate a torn last line (another process may be mid-write)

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

/// Append one index line (single write, shared lock against a concurrent compaction).
pub fn append(index: &Path, entry: &Value) -> Result<()> {
    let lock = open_lock(index)?;
    let _ = lock.lock_shared();
    let mut line = serde_json::to_string(&normalize(entry))?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).append(true).open(index)?;
    f.write_all(line.as_bytes())?;
    let _ = lock.unlock();
    Ok(())
}

/// Raw lines in file order (torn / malformed lines skipped).
fn read_raw(index: &Path) -> Vec<Value> {
    let Ok(data) = std::fs::read(index) else { return vec![] };
    data.split(|&b| b == b'\n').filter(|l| !l.is_empty()).filter_map(|l| serde_json::from_slice(l).ok()).collect()
}

/// Deduplicated sessions (last line per id wins), tombstones removed, newest first.
pub fn read(index: &Path) -> Vec<Value> {
    let mut by_id: HashMap<String, (usize, Value)> = HashMap::new();
    for (i, v) in read_raw(index).into_iter().enumerate() {
        if let Some(id) = v.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), (i, v));
        }
    }
    let mut out: Vec<(usize, Value)> =
        by_id.into_values().filter(|(_, v)| !v.get("deleted").and_then(Value::as_bool).unwrap_or(false)).collect();
    out.sort_by(|a, b| {
        let ua = a.1.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        let ub = b.1.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        ub.partial_cmp(&ua).unwrap_or(std::cmp::Ordering::Equal).then(b.0.cmp(&a.0))
    });
    out.into_iter().map(|(_, v)| v).collect()
}

/// Rewrite the index with one line per live session. Returns false when another process holds
/// the lock (skipped, never waits).
pub fn compact(index: &Path) -> Result<bool> {
    let lock = open_lock(index)?;
    if lock.try_lock().is_err() {
        return Ok(false);
    }
    let live = read(index);
    let r = write_all(index, &live);
    let _ = lock.unlock();
    r.map(|_| true)
}

fn write_all(index: &Path, entries: &[Value]) -> Result<()> {
    let tmp = index.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        let mut buf = String::new();
        // oldest first, so appends keep "last line wins" semantics
        for e in entries.iter().rev() {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        f.write_all(buf.as_bytes())?;
        f.sync_all()?;
    }
    mare_shared::paths::rename_retry(&tmp, index)?;
    Ok(())
}

/// Number of raw lines vs live entries — compaction is worthwhile when the ratio is high.
pub fn needs_compaction(index: &Path) -> bool {
    let raw = read_raw(index).len();
    raw > 200 && raw > read(index).len() * 3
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
    if let Some(cwd) = header.get("cwd") {
        m.insert("cwd".into(), cwd.clone());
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
    let mut entries: Vec<Value> = session_files(root).iter().filter_map(|p| entry_for_file(p)).collect();
    entries.sort_by(|a, b| {
        let ua = a.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        let ub = b.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        ub.partial_cmp(&ua).unwrap_or(std::cmp::Ordering::Equal)
    });
    let r = write_all(index, &entries);
    let _ = lock.unlock();
    r.map(|_| Some(entries.len()))
}

/// Case-insensitive substring search in one session file's message texts (streamed line by
/// line; used for `/resume search`, one file at a time so it can be cancelled).
pub fn file_contains(path: &Path, query: &str) -> bool {
    use std::io::BufRead;
    let Ok(f) = File::open(path) else { return false };
    let q = query.to_lowercase();
    std::io::BufReader::new(f).lines().map_while(Result::ok).any(|l| l.to_lowercase().contains(&q))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
