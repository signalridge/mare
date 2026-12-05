//! A session's files: lock, attachments, snapshots, sub-agent sessions; deleting them all;
//! listing the sessions of a directory; the per-cwd directory name.

use super::*;

/// Every file of a session: the session file, its lock file, attachments, snapshots, and sub-agent sessions (delete).
pub fn session_files(path: &Path) -> Vec<PathBuf> {
    let mut out = single_session_files(path);
    out.extend(child_session_files(path));
    out
}

fn single_session_files(path: &Path) -> Vec<PathBuf> {
    let plain = crate::compression::plain_path(path);
    let mut out = if crate::compression::is_session_path(path) {
        vec![plain.clone(), crate::compression::compressed_path(&plain)]
    } else {
        vec![path.to_path_buf()]
    };
    out.push(lock_path(&plain));
    out.push(crate::lock::rollback_path(&plain));
    out.push(crate::lock::commit_path(&plain));
    out.extend(crate::compression::session_temp_files(&plain));
    // directories that belong to the session: pasted images and the file snapshot journal
    // (`<id>.attachments`, as compaction's image offload names it; `<id>.jsonl.snapshots`)
    let base = plain.with_extension("");
    for d in [
        PathBuf::from(format!("{}.attachments", base.display())),
        PathBuf::from(format!("{}.snapshots", plain.display())),
    ] {
        if d.is_dir() {
            out.push(d);
        }
    }
    out
}

fn agents_dir_for(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("agents")) {
        return parent.parent().map(Path::to_path_buf);
    }
    Some(parent.join("agents"))
}

fn is_valid_session_header(path: &Path) -> bool {
    read_reopen_header(path).is_some_and(|h| {
        h.get("type").and_then(Value::as_str) == Some("session")
            && h.get("session_id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
    })
}

fn check_deletable_header(path: &Path) -> Result<()> {
    if let Err(e) = crate::format::check_file_header(path)
        && !e.to_string().contains(UNSUPPORTED_VERSION)
    {
        return Err(e);
    }
    Ok(())
}

/// The owned sub-agent descendant sessions of a session (`<dir>/agents/<run_id>/*.jsonl{,.gz}`
/// reachable transitively via `parent_session_id`). Only matching session files and their own
/// artifacts are included; other files in a run directory and user-created forks in the parent
/// directory are left untouched.
fn child_session_files(path: &Path) -> Vec<PathBuf> {
    let Some(root_id) =
        read_reopen_header(path).and_then(|h| h.get("session_id").and_then(Value::as_str).map(str::to_string))
    else {
        return vec![];
    };
    if root_id.is_empty() {
        return vec![];
    }
    let Some(agents) = agents_dir_for(path) else { return vec![] };
    if !std::fs::symlink_metadata(&agents).is_ok_and(|m| m.file_type().is_dir()) {
        return vec![];
    }
    let mut grouped: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = std::collections::BTreeMap::new();
    for run in std::fs::read_dir(&agents).into_iter().flatten().flatten() {
        // Never traverse a symlink supplied in the agents directory.
        if !run.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for f in std::fs::read_dir(run.path()).into_iter().flatten().flatten() {
            if !f.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let path = f.path();
            if crate::compression::is_session_path(&path) {
                grouped.entry(crate::compression::plain_path(&path)).or_default().push(path);
            }
        }
    }

    struct ChildEntry {
        rep: PathBuf,
        session_id: String,
        parent_session_id: String,
    }
    let mut entries = Vec::new();
    for (plain, paths) in grouped {
        let rep = crate::compression::resolve_existing_path(&plain).unwrap_or_else(|| paths[0].clone());
        let Some(h) = read_reopen_header(&rep) else { continue };
        if h.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let Some(sid) = h.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(pid) = h.get("parent_session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        entries.push(ChildEntry { rep, session_id: sid.to_string(), parent_session_id: pid.to_string() });
    }

    let mut out = vec![];
    let mut queue = std::collections::VecDeque::from([root_id.clone()]);
    let mut visited = std::collections::HashSet::from([root_id]);
    while let Some(parent_id) = queue.pop_front() {
        for entry in &entries {
            if entry.parent_session_id == parent_id && visited.insert(entry.session_id.clone()) {
                out.extend(single_session_files(&entry.rep));
                queue.push_back(entry.session_id.clone());
            }
        }
    }
    out
}

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_CHILD_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Delete a session and everything that belongs to it ([`session_files`]: lock,
/// attachments, snapshot journal, sub-agent sessions), holding its lock meanwhile:
/// a session open in another process ([`LOCKED`]) or in this one
/// ([`OPEN_HERE`]: close it first) is refused and left alone. Missing pieces are fine; any other
/// failure is reported (with what could not be removed) after trying the rest. The session index
/// is the caller's (a tombstone line, never a rebuild).
pub fn delete_session(path: &Path) -> Result<()> {
    if !crate::compression::is_session_path(path) {
        if !path.exists() {
            anyhow::bail!("{NOT_FOUND}: {}", path.display());
        }
        anyhow::bail!("not a session file: {}", path.display());
    }
    let plain = crate::compression::plain_path(path);
    let gz = crate::compression::compressed_path(&plain);
    if !plain.exists() && !gz.exists() {
        anyhow::bail!("{NOT_FOUND}: {}", path.display());
    }
    let guard = lock_session(&plain)?;
    let surviving: Vec<PathBuf> = [plain.clone(), gz].into_iter().filter(|p| p.exists()).collect();
    if surviving.is_empty() {
        let lock = lock_path(&plain);
        drop(guard);
        let _ = std::fs::remove_file(&lock);
        anyhow::bail!("{NOT_FOUND}: {}", path.display());
    }
    let primary = crate::compression::resolve_existing_path(&plain).unwrap_or_else(|| surviving[0].clone());
    if !is_valid_session_header(&primary) {
        anyhow::bail!("not a session file: {}", primary.display());
    }
    for rep in &surviving {
        check_deletable_header(rep)?;
    }
    // A child can outlive the active parent session. Hold every child lock before
    // removing anything so deletion cannot unlink a transcript still being written.
    let mut children = child_session_files(&primary);
    children.sort();
    #[cfg(test)]
    if let Some(hook) = AFTER_CHILD_SNAPSHOT.with(|h| h.borrow_mut().take()) {
        hook();
    }
    let child_plains: std::collections::BTreeSet<PathBuf> = children
        .iter()
        .filter(|p| crate::compression::is_session_path(p) && p.is_file())
        .map(|p| crate::compression::plain_path(p))
        .collect();
    let mut child_guards = Vec::with_capacity(child_plains.len());
    for child_plain in &child_plains {
        child_guards.push(lock_session(child_plain)?);
        let child_gz = crate::compression::compressed_path(child_plain);
        for rep in [child_plain, &child_gz] {
            if rep.is_file() {
                check_deletable_header(rep)?;
            }
        }
    }
    // Never delete from a later enumeration: only files whose child writers were
    // locked above belong to this deletion. The parent lock excludes conforming
    // child creators; this check also detects an uncoordinated change so far.
    let mut current = child_session_files(&primary);
    current.sort();
    if current != children {
        anyhow::bail!("child sessions changed while acquiring deletion locks; retry");
    }
    let lock = lock_path(&plain);
    let mut failed = vec![];
    let mut files = single_session_files(&plain);
    files.extend(children);
    let mut seen = std::collections::HashSet::new();
    for f in files {
        if f == lock || !seen.insert(f.clone()) {
            continue;
        }
        let r = if f.is_dir() { std::fs::remove_dir_all(&f) } else { std::fs::remove_file(&f) };
        if let Err(e) = r
            && e.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(format!("{} ({e})", f.display()));
        }
    }
    drop(child_guards);
    drop(guard);
    let _ = std::fs::remove_file(&lock);
    let mut removed_agents_dir = false;
    if let Some(agents) = agents_dir_for(&plain)
        && std::fs::symlink_metadata(&agents).is_ok_and(|m| m.file_type().is_dir())
    {
        for run in std::fs::read_dir(&agents).into_iter().flatten().flatten() {
            let _ = std::fs::remove_dir(run.path()); // only empty run directories
        }
        if std::fs::remove_dir(&agents).is_ok() {
            removed_agents_dir = true;
        }
    }
    if plain.parent().is_none_or(|p| p.as_os_str().is_empty() || p.exists()) {
        sync_dir(&plain)?;
    } else if let Some(agents) = agents_dir_for(&plain) {
        if !removed_agents_dir && agents.exists() {
            sync_dir(&agents.join("dir-sync-marker"))?;
        } else {
            sync_dir(&agents)?;
        }
    }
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
    list_sessions_with_unsupported(dir).0
}

/// List sessions and report files whose well-formed session headers use an unsupported version.
pub fn list_sessions_with_unsupported(dir: &Path) -> (Vec<SessionInfo>, Vec<String>) {
    let mut out = Vec::new();
    let mut unsupported = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (out, unsupported);
    };
    for e in rd.flatten() {
        let p = e.path();
        if !crate::compression::is_session_path(&p) || crate::compression::should_skip_compressed_sibling(&p) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let header = read_header(&p);
        if header
            .as_ref()
            .is_some_and(|h| crate::format::check_header(h).is_err_and(|e| e.to_string().contains(UNSUPPORTED_VERSION)))
        {
            unsupported.push(p.to_string_lossy().into_owned());
            continue;
        }
        out.push(SessionInfo {
            header,
            path: p,
            modified: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            size: meta.len(),
        });
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.modified));
    unsupported.sort();
    (out, unsupported)
}

/// Append a stat-only path fingerprint (without opening the file) for directory listing invalidation.
pub(crate) fn write_meta_stamp(out: &mut String, path: &Path) {
    use std::fmt::Write;
    let Ok(meta) = std::fs::metadata(path) else {
        let _ = write!(out, "missing");
        return;
    };
    let mtime_ns =
        meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = write!(
            out,
            "{}:{mtime_ns}:{}:{}:{}:{}",
            meta.len(),
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        );
    }
    #[cfg(not(unix))]
    {
        let _ = write!(out, "{}:{mtime_ns}", meta.len());
    }
}

/// Stat-only fingerprint covering the open session index and the session directories queried by
/// `session.list`. Returns `None` when the index for `root` is not open in this process so
/// unindexed/degraded states fall back to direct scans.
pub fn list_stamp(root: &Path, dirs: &[PathBuf]) -> Option<String> {
    use std::fmt::Write;
    let idx_stamp = crate::index::peek_open_stamp(root)?;
    let mut out = String::with_capacity(idx_stamp.len() + dirs.len() * 256);
    out.push_str(&idx_stamp);
    for dir in dirs {
        let _ = write!(out, "|dir:{}=", dir.to_string_lossy());
        write_meta_stamp(&mut out, dir);
        let Ok(rd) = std::fs::read_dir(dir) else {
            out.push_str("|unreadable");
            continue;
        };
        let mut entries: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                crate::compression::is_session_path(&p).then(|| (e.file_name().to_string_lossy().into_owned(), p))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, p) in entries {
            let _ = write!(out, "|{name}=");
            write_meta_stamp(&mut out, &p);
        }
    }
    Some(out)
}

/// Directory name for a cwd: `--Users-me-project--`.
pub fn cwd_slug(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let s = s.trim_start_matches('/');
    let slug: String = s.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '_' { c } else { '-' }).collect();
    format!("--{slug}--")
}
