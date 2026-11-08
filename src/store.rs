//! Session storage: append-only JSONL. Every entry is one JSON object per line.
//! The tree structure (id / parent) is interpreted by the `session` plugin; the store
//! only guarantees durable appends and tolerant reads.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

pub struct SessionFile {
    path: PathBuf,
    file: File,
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
        Ok(SessionFile { path: path.to_path_buf(), file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one entry and fsync, so a crash right after (e.g. mid model request or
    /// mid side-effecting tool call) never loses it; `-c` resumes from there.
    pub fn append(&mut self, entry: &Value) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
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
    std::fs::rename(&tmp, path)?;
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
            f.append(e).unwrap();
        }
        drop(f);
        // torn trailing write is tolerated
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"type\":\"mess").unwrap();
        let back = read_entries(&p).unwrap();
        assert_eq!(back, entries);
        assert_eq!(read_header(&p).unwrap()["id"], "s1");
        // reopen and append continues the same file
        let mut f = SessionFile::open(&p).unwrap();
        f.append(&json!({"type":"leaf","target":"m1"})).unwrap();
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
