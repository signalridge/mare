//! Session storage: append-only JSONL. Every entry is one JSON object per line.
//! The tree structure (id / parent) is interpreted by the `session` plugin; the store
//! only guarantees durable appends and tolerant reads.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

pub mod index;
pub mod reverse;

/// Error marker for a session file locked by another process (SPEC §3.6: one writer per
/// session). Frontends offer "fork into a new session" or "read-only view".
pub const LOCKED: &str = "session locked by another process";

/// An exclusive lock on a session file, shared by every handle this process opens on it (the
/// OS lock is per open file; a second open in the same process must not conflict with the
/// first). Cross-platform: `File::try_lock` (flock / LockFileEx).
struct LockGuard {
    _file: File,
}

fn lock_session(path: &Path) -> Result<std::sync::Arc<LockGuard>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, Weak};
    static LOCKS: Mutex<Option<HashMap<PathBuf, Weak<LockGuard>>>> = Mutex::new(None);
    let key = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut g = LOCKS.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(l) = map.get(&key).and_then(Weak::upgrade) {
        return Ok(l);
    }
    let f = OpenOptions::new().read(true).open(path)?;
    match f.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!("{LOCKED}: {}", path.display()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let l = Arc::new(LockGuard { _file: f });
    map.retain(|_, w| w.strong_count() > 0);
    map.insert(key, Arc::downgrade(&l));
    Ok(l)
}

/// Tests that fork child processes and tests that assert on flock state must not overlap: a
/// forked child holds copies of every fd (close-on-exec only closes them at exec).
#[cfg(test)]
pub(crate) static FORK_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct SessionFile {
    path: PathBuf,
    file: File,
    _lock: std::sync::Arc<LockGuard>,
    /// written but not yet fsynced (group commit)
    dirty: bool,
}

impl SessionFile {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening session {}", path.display()))?;
        let lock = lock_session(path)?;
        // Repair a torn final write so the next append starts on a fresh line.
        let len = file.metadata()?.len();
        if len > 0 {
            use std::io::{Read, Seek, SeekFrom};
            let mut last = [0u8; 1];
            file.seek(SeekFrom::Start(len - 1))?;
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        Ok(Self { path: path.to_path_buf(), file, _lock: lock, dirty: false })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one entry (one write per line). With `sync`, fsync now — used for entries that
    /// must survive a crash right after (the user message before a model request, an
    /// assistant message carrying tool calls before the tools run); `-c` resumes from there.
    /// Without `sync` the file is marked dirty and fsynced by the caller's flusher (group
    /// commit, ~50ms; SPEC §6.7).
    pub fn append(&mut self, entry: &Value, sync: bool) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        if sync {
            self.file.sync_data()?;
            self.dirty = false;
        } else {
            self.dirty = true;
        }
        Ok(())
    }

    /// fsync pending writes (group commit flush). Returns whether anything was flushed.
    pub fn flush(&mut self) -> Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.file.sync_data()?;
        self.dirty = false;
        Ok(true)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
}

/// Current session format version (written in the header by the session plugin).
pub const CURRENT_VERSION: u64 = 2;

type Migration = fn(&mut Vec<Value>);

/// Migration chain: `MIGRATIONS[i]` upgrades version `i + 1` to `i + 2`.
const MIGRATIONS: &[Migration] = &[
    // v1 → v2: same entry layout; the header gains an explicit version.
    |_entries| {},
];

fn header_version(entries: &[Value]) -> u64 {
    entries
        .first()
        .filter(|h| h.get("type").and_then(|t| t.as_str()) == Some("session"))
        .and_then(|h| h.get("version").and_then(|v| v.as_u64()))
        .unwrap_or(1)
}

fn parse_lines(path: &Path) -> Result<Vec<Value>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut out = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            out.push(v);
        }
    }
    Ok(out)
}

/// Upgrade an old session file in place: back it up as `<file>.v<old>.bak`, run the chain,
/// rewrite atomically (temp file + rename). Returns the version found.
pub fn migrate(path: &Path) -> Result<u64> {
    // fast path: only the header line decides whether anything needs migrating, so resuming a
    // current-version session never parses its whole history
    if let Some(h) = read_header(path) {
        let v = header_version(std::slice::from_ref(&h));
        if v >= CURRENT_VERSION {
            return Ok(v);
        }
    }
    let mut entries = parse_lines(path)?;
    let from = header_version(&entries);
    if from >= CURRENT_VERSION {
        return Ok(from);
    }
    let backup = path.with_extension(format!("jsonl.v{from}.bak"));
    std::fs::copy(path, &backup).with_context(|| format!("backing up {}", path.display()))?;
    for m in &MIGRATIONS[(from as usize - 1).min(MIGRATIONS.len())..] {
        m(&mut entries);
    }
    if let Some(h) = entries.first_mut().filter(|h| h.get("type").and_then(|t| t.as_str()) == Some("session")) {
        h["version"] = Value::from(CURRENT_VERSION);
    }
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut f = File::create(&tmp)?;
        for e in &entries {
            let mut line = serde_json::to_string(e)?;
            line.push('\n');
            f.write_all(line.as_bytes())?;
        }
        f.sync_all()?;
    }
    mare_shared::paths::rename_retry(&tmp, path)?;
    Ok(from)
}

/// Read all entries (migrating old formats first); malformed lines (e.g. a torn final
/// write) are skipped.
pub fn read_entries(path: &Path) -> Result<Vec<Value>> {
    let _ = migrate(path)?;
    parse_lines(path)
}

/// Read only the first entry (session header) cheaply.
pub fn read_header(path: &Path) -> Option<Value> {
    let f = File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(f).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub header: Option<Value>,
    pub modified: std::time::SystemTime,
    pub size: u64,
}

/// List `*.jsonl` sessions in a directory, newest first.
pub fn list_sessions(dir: &Path) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        out.push(SessionInfo {
            header: read_header(&p),
            path: p,
            modified: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            size: meta.len(),
        });
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.modified));
    out
}

/// Directory name for a cwd, pi-style: `--Users-me-project--`.
pub fn cwd_slug(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let s = s.trim_start_matches('/');
    let slug: String = s.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '_' { c } else { '-' }).collect();
    format!("--{slug}--")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_lock_is_exclusive_across_handles() {
        // a child forked by another test inherits our fds until it execs, keeping the flock alive
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let a = SessionFile::open(&p).unwrap();
        // a second handle in the same process shares the lock
        let b = SessionFile::open(&p).unwrap();
        drop((a, b));
        // another holder (stands in for another process): opening fails with LOCKED
        let other = std::fs::File::open(&p).unwrap();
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

    #[test]
    fn migrates_v1_with_backup() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.jsonl");
        std::fs::write(&p, "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"m\"}\n").unwrap();
        let back = read_entries(&p).unwrap();
        assert_eq!(back[0]["version"], CURRENT_VERSION);
        assert_eq!(back.len(), 2);
        assert!(dir.path().join("old.jsonl.v1.bak").exists());
        assert_eq!(migrate(&p).unwrap(), CURRENT_VERSION);
    }

    #[test]
    fn slug() {
        assert_eq!(cwd_slug(Path::new("/Users/me/my proj")), "--Users-me-my-proj--");
    }
}

#[cfg(test)]
mod migrate_fast_path {
    #[test]
    fn current_version_is_not_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        // header says current version; the rest isn't even JSON — must not be read
        let mut body = format!("{{\"type\":\"session\",\"version\":{}}}\n", super::CURRENT_VERSION);
        body.push_str("not json at all\n");
        std::fs::write(&p, &body).unwrap();
        assert_eq!(super::migrate(&p).unwrap(), super::CURRENT_VERSION);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "file untouched");
    }
}
