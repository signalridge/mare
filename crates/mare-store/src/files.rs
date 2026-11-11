//! A session's files: migration backups, attachments, sub-agent sessions; deleting them all;
//! listing the sessions of a directory; the per-cwd directory name.

use super::*;

/// `<session>.v<N>.bak`: the copy of a session kept by its last format migration (from version N).
pub(crate) fn backup_path(path: &Path, v: u64) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".v{v}.bak"));
    PathBuf::from(s)
}

/// The migration backups of a session (`<session>.v<N>.bak`).
pub(crate) fn backups(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return vec![];
    };
    let prefix = format!("{name}.v");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_prefix(&prefix)
                .and_then(|r| r.strip_suffix(".bak"))
                .is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path())
        .collect()
}

/// Every file of a session: the session file, its lock file and its migration backup (delete).
pub fn session_files(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf(), lock_path(path)];
    out.extend(backups(path));
    // directories that belong to the session: pasted images and the file snapshot journal
    // (`<id>.attachments`, as compaction's image offload names it; `<id>.jsonl.snapshots`)
    let base = path.with_extension("");
    for d in [
        PathBuf::from(format!("{}.attachments", base.display())),
        PathBuf::from(format!("{}.snapshots", path.display())),
    ] {
        if d.is_dir() {
            out.push(d);
        }
    }
    out.extend(child_session_files(path));
    out
}

/// The sub-agent sessions of a session (`<dir>/agents/<run_id>/*.jsonl` whose header names it
/// as `parent_session`, SPEC §5.12): a run directory that holds only this session's children
/// goes whole; otherwise its matching files and their locks.
fn child_session_files(path: &Path) -> Vec<PathBuf> {
    let Some(id) = read_header(path).and_then(|h| h.get("id").and_then(Value::as_str).map(str::to_string)) else {
        return vec![];
    };
    let Some(agents) = path.parent().map(|d| d.join("agents")) else { return vec![] };
    let mut out = vec![];
    for run in std::fs::read_dir(&agents).into_iter().flatten().flatten() {
        let run = run.path();
        if !run.is_dir() {
            continue;
        }
        let (mut mine, mut others) = (vec![], false);
        for f in std::fs::read_dir(&run).into_iter().flatten().flatten() {
            let f = f.path();
            if f.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let parent =
                read_header(&f).and_then(|h| h.get("parent_session").and_then(Value::as_str).map(str::to_string));
            if parent.as_deref() == Some(id.as_str()) {
                mine.push(f);
            } else {
                others = true;
            }
        }
        if mine.is_empty() {
            continue;
        }
        if others {
            for f in mine {
                out.push(lock_path(&f));
                out.push(f);
            }
        } else {
            out.push(run);
        }
    }
    out
}

/// Delete a session and everything that belongs to it ([`session_files`]: lock, migration
/// backup, attachments, snapshot journal, sub-agent sessions), holding its lock meanwhile (Codex
/// `delete_thread.rs`): a session open in another process ([`LOCKED`]) or in this one
/// ([`OPEN_HERE`]: close it first) is refused and left alone. Missing pieces are fine; any other
/// failure is reported (with what could not be removed) after trying the rest. The session index
/// is the caller's (a tombstone line, never a rebuild).
pub fn delete_session(path: &Path) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("{NOT_FOUND}: {}", path.display());
    }
    let guard = lock_session(path)?;
    let lock = lock_path(path);
    let mut failed = vec![];
    for f in session_files(path) {
        if f == lock {
            continue;
        }
        let r = if f.is_dir() { std::fs::remove_dir_all(&f) } else { std::fs::remove_file(&f) };
        if let Err(e) = r
            && e.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(format!("{} ({e})", f.display()));
        }
    }
    drop(guard);
    let _ = std::fs::remove_file(&lock);
    if let Some(agents) = path.parent().map(|d| d.join("agents")) {
        let _ = std::fs::remove_dir(agents); // only when it became empty
    }
    sync_dir(path);
    if !failed.is_empty() {
        anyhow::bail!("could not delete: {}", failed.join(", "));
    }
    Ok(())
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
