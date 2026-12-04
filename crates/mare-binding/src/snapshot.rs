//! File snapshot journal: before a tool writes, removes or renames a file, core saves its
//! original content, so `/rewind` can put files back to how they were before a turn — whatever
//! edit tool did the writing (replacing the edit tools must not lose the snapshots), with or
//! without git.
//!
//! Layout under the configured directory (the session plugin puts it next to the session file):
//! `index.jsonl` (one record per line, 0600) and `blobs/<sha256>` (original contents, 0600,
//! written atomically). Records: `{"turn": id}` starts a turn; `{"turn", "call", "path",
//! "before": sha|null}` is the first touch of a path in that turn (`null` = didn't exist);
//! `{"turn", "path", "after": sha|null}` is the content a write left behind (to detect later
//! outside edits). A size cap trims the backups of the oldest turns first; a trimmed backup is
//! reported as missing, never guessed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mlua::{Lua, Table, Value};
use serde_json::{Value as J, json};
use sha2::{Digest, Sha256};

use mare_shared::lua::rt_err;

/// Default cap for stored backups (bytes); `configure{cap_bytes}` changes it.
pub const DEFAULT_CAP: u64 = 64 * 1024 * 1024;
/// Files larger than this are not backed up (recorded as missing; `/rewind` says so).
const MAX_FILE: u64 = 16 * 1024 * 1024;
/// Index records kept: past this, the oldest turns' records go (their backups were trimmed
/// first anyway) so the index and every scan of it stay bounded.
const MAX_RECORDS: usize = 20_000;

struct Journal {
    dir: PathBuf,
    cap: u64,
    max_records: usize,
    turn: Option<String>,
    /// per logical turn: first-touch set and shell marker, shared by the parent and every
    /// subagent that writes under that turn (a subagent's writes may land in an older turn)
    state: HashMap<String, TurnState>,
    /// total size of `blobs/`, counted once and then kept up to date (not rescanned per capture)
    blob_bytes: Option<u64>,
    /// total lines in `index.jsonl`, counted once and kept up to date (for zero-blob retention)
    record_count: Option<usize>,
}

#[derive(Default)]
struct TurnState {
    /// paths already captured in this turn (only the first touch matters)
    seen: HashSet<PathBuf>,
    /// whether a shell command has already been recorded for this turn
    shell: bool,
}

impl Journal {
    fn new(dir: PathBuf, cap: u64) -> Self {
        // temp files of a blob write cut short by a crash (each write uses a fresh name)
        let blobs = dir.join("blobs");
        for e in std::fs::read_dir(&blobs).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with(".tmp") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        Self {
            dir,
            cap,
            max_records: MAX_RECORDS,
            turn: None,
            state: HashMap::new(),
            blob_bytes: None,
            record_count: None,
        }
    }
}

/// Per-session snapshot journal handle, stored in the session's Lua `app_data`.
#[derive(Clone, Default)]
pub struct SnapshotJournal(Arc<Mutex<Option<Journal>>>, Option<String>);

/// Snapshot target captured on the Lua thread for async/blocking file operations.
#[derive(Clone)]
pub struct SnapshotCapture {
    journal: SnapshotJournal,
    call: Option<String>,
    /// Per-path `(journal_dir, turn)` recorded during `capture()` so `after()` always writes to
    /// the exact same turn even if another thread advances `j.turn` mid-write.
    captured: Arc<Mutex<std::collections::HashMap<PathBuf, (PathBuf, String)>>>,
}

/// Return (initializing if absent) the snapshot journal handle owned by `lua`'s session/runtime.
pub fn handle(lua: &Lua) -> SnapshotJournal {
    if let Some(j) = lua.app_data_ref::<SnapshotJournal>() {
        return j.clone();
    }
    let j = SnapshotJournal::default();
    lua.set_app_data(j.clone());
    j
}

impl SnapshotJournal {
    /// The turn this handle records into: a subagent's originating turn, else the journal's
    /// current turn.
    fn turn(&self, j: &Journal) -> Option<String> {
        self.1.clone().or_else(|| j.turn.clone())
    }

    /// A handle for a subagent started now: its writes stay in the turn that started it, however
    /// far the parent's journal advances. A nested subagent shares the outermost originating turn.
    pub fn pinned_to_current(&self) -> Self {
        if let Some(turn) = &self.1 {
            return Self(self.0.clone(), Some(turn.clone()));
        }
        let turn = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|j| j.turn.clone());
        match turn {
            Some(turn) => Self(self.0.clone(), Some(turn)),
            None => self.clone(),
        }
    }

    fn configure(&self, dir: Option<PathBuf>, cap: u64) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *g = dir.map(|d| Journal::new(d, cap));
    }

    fn begin_turn(&self, id: String) -> std::io::Result<bool> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = g.as_mut() else { return Ok(false) };
        j.turn = Some(id.clone());
        j.state.entry(id.clone()).or_default();
        append_journal_record(j, &json!({ "turn": id }))?;
        maybe_cap_records(j);
        Ok(true)
    }

    /// Record that the active turn ran a shell command (whose file changes cannot be snapshotted).
    pub fn mark_shell(&self) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = g.as_mut() else { return };
        let Some(turn) = self.turn(j) else { return };
        let state = j.state.entry(turn.clone()).or_default();
        if state.shell {
            return;
        }
        state.shell = true;
        if let Err(e) = append_journal_record(j, &json!({ "turn": turn, "shell": true })) {
            tracing::warn!("snapshot journal: shell record not written: {e}");
        }
        maybe_cap_records(j);
    }

    fn dir(&self) -> Option<PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|j| j.dir.clone())
    }

    fn has_turn(&self) -> bool {
        self.1.is_some() || self.0.lock().map(|g| g.as_ref().is_some_and(|j| j.turn.is_some())).unwrap_or(false)
    }

    /// Before a tool touches `path`: save its original content once per turn. Never fails the
    /// write (a snapshot problem is recorded as a missing backup, which `/rewind` reports).
    pub fn capture(&self, path: &Path, call: Option<&str>) {
        let _ = self.capture_with_dir(path, call);
    }

    fn capture_with_dir(&self, path: &Path, call: Option<&str>) -> Option<(PathBuf, String)> {
        // mare's own files (spill output, sessions, packages) aren't user changes
        if path.starts_with(mare_shared::paths::state_dir()) || path.starts_with(mare_shared::paths::data_dir()) {
            return None;
        }
        let (dir, turn) = {
            let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let j = g.as_mut()?;
            // a subagent's handle pins its originating turn; never read the parent's current turn.
            // The first-touch set is per turn, so the parent and every subagent in that turn share it.
            let turn = self.turn(j)?;
            let first = j.state.entry(turn.clone()).or_default().seen.insert(path.to_path_buf());
            let dir = j.dir.clone();
            if !first {
                return Some((dir, turn));
            }
            (dir, turn)
        };
        // Inspect, open safely, stream-hash, and persist the backup blob OFF the journal mutex.
        let (before, mode, added_bytes) = capture_before_bounded(&dir, path);
        let rec = match before {
            Some(b) => json!({ "turn": turn, "call": call, "path": path, "before": b, "mode": mode }),
            None => json!({ "turn": turn, "call": call, "path": path, "missing": true }),
        };
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = g.as_mut() else { return Some((dir, turn)) };
        if j.dir != dir {
            return Some((dir, turn));
        }
        if added_bytes > 0
            && let Some(t) = j.blob_bytes.as_mut()
        {
            *t += added_bytes;
        }
        if let Err(e) = append_journal_record(j, &rec) {
            // the write goes ahead; /rewind will report the file as having no snapshot
            tracing::warn!("snapshot journal: record for {} not written: {e}", path.display());
        }
        trim(j);
        Some((dir, turn))
    }

    /// After a successful write: what it left behind (to tell later outside edits apart).
    pub fn after(&self, path: &Path) {
        let (dir, turn) = {
            let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let Some(j) = g.as_ref() else { return };
            let Some(turn) = self.turn(j) else { return };
            (j.dir.clone(), turn)
        };
        self.write_after_unlocked(&dir, &turn, path);
    }

    fn after_in_turn(&self, path: &Path, captured_dir: &Path, turn: &str) {
        {
            let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let Some(j) = g.as_ref() else { return };
            if j.dir != captured_dir {
                return;
            }
        }
        self.write_after_unlocked(captured_dir, turn, path);
    }

    /// What a successful write left behind, also stored as a blob when `<= MAX_FILE` and
    /// unlinked: inspects/hashes via a checked regular handle and bounded streaming outside the
    /// journal mutex, then records the index entry under the lock.
    fn write_after_unlocked(&self, dir: &Path, turn: &str, path: &Path) {
        let (after, unreadable, added_bytes) = capture_after_bounded(dir, path);
        let mut rec = json!({ "turn": turn, "path": path, "after": after });
        if unreadable {
            rec["unavailable"] = J::Bool(true);
        }
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = g.as_mut() else { return };
        if j.dir != dir {
            return;
        }
        if added_bytes > 0
            && let Some(total) = j.blob_bytes.as_mut()
        {
            *total += added_bytes;
        }
        if let Err(e) = append_journal_record(j, &rec) {
            tracing::warn!("snapshot journal: record for {} not written: {e}", path.display());
        }
        trim(j);
    }
}

impl SnapshotCapture {
    pub fn capture(&self, path: &Path) {
        if let Some(target) = self.journal.capture_with_dir(path, self.call.as_deref()) {
            self.captured.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), target);
        }
    }

    pub fn after(&self, path: &Path) {
        let target = self.captured.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        if let Some((dir, turn)) = target {
            self.journal.after_in_turn(path, &dir, &turn);
        }
    }
}

fn append(dir: &Path, rec: &J) -> std::io::Result<()> {
    mare_shared::private::create_dir_all(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    let mut f = mare_shared::private::open(&mut options, &dir.join("index.jsonl"))?;
    f.write_all((rec.to_string() + "\n").as_bytes())?;
    f.sync_data()
}

fn append_journal_record(j: &mut Journal, rec: &J) -> std::io::Result<()> {
    let base = *j.record_count.get_or_insert_with(|| read_index(&j.dir).len());
    append(&j.dir, rec)?;
    j.record_count = Some(base + 1);
    Ok(())
}

struct StagedTempBlob {
    file: Option<std::fs::File>,
    path: PathBuf,
    armed: bool,
}

impl Drop for StagedTempBlob {
    fn drop(&mut self) {
        drop(self.file.take());
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn open_checked_regular(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let link_meta = std::fs::symlink_metadata(path)?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let fmeta = f.metadata()?;
        if fmeta.file_type().is_symlink()
            || !fmeta.is_file()
            || (fmeta.dev(), fmeta.ino()) != (link_meta.dev(), link_meta.ino())
        {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "file identity changed on open"));
        }
        Ok((f, fmeta))
    }
    #[cfg(not(unix))]
    {
        let f = mare_shared::paths::open_regular_nonblocking(path, &path.to_string_lossy())?;
        let fmeta = f.metadata()?;
        if fmeta.file_type().is_symlink() || !fmeta.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
        }
        Ok((f, fmeta))
    }
}

fn meta_is_hardlinked(m: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.is_file() && m.nlink() > 1
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        false
    }
}

fn meta_mode(m: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.is_file().then(|| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

enum BoundedStream {
    Ok { hash: String, new_blob_bytes: u64 },
    OverLimit,
    Io,
}

fn stream_hash_and_maybe_put_blob(mut file: std::fs::File, blobs_dir: Option<&Path>) -> BoundedStream {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut stage = if let Some(blobs) = blobs_dir {
        if mare_shared::private::create_dir_all(blobs).is_err() {
            return BoundedStream::Io;
        }
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = blobs.join(format!(".blob.{}.{seq}.tmp", std::process::id()));
        let tmp_file = match mare_shared::private::create_new(&tmp_path) {
            Ok(f) => f,
            Err(_) => return BoundedStream::Io,
        };
        Some(StagedTempBlob { file: Some(tmp_file), path: tmp_path, armed: true })
    } else {
        None
    };

    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let Some(next_total) = total.checked_add(n as u64) else {
                    return BoundedStream::OverLimit;
                };
                if next_total > MAX_FILE {
                    return BoundedStream::OverLimit;
                }
                total = next_total;
                hasher.update(&buf[..n]);
                if let Some(ref mut staged) = stage
                    && let Some(ref mut tf) = staged.file
                    && tf.write_all(&buf[..n]).is_err()
                {
                    return BoundedStream::Io;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return BoundedStream::Io,
        }
    }

    let hash = hex::encode(hasher.finalize());
    let mut new_blob_bytes = 0u64;
    if let (Some(blobs), Some(mut staged)) = (blobs_dir, stage) {
        let target = blobs.join(&hash);
        if !target.exists() {
            if let Some(tf) = staged.file.as_mut()
                && tf.flush().and_then(|()| tf.sync_all()).is_err()
            {
                return BoundedStream::Io;
            }
            drop(staged.file.take());
            if mare_shared::paths::rename_retry(&staged.path, &target).is_err() {
                return BoundedStream::Io;
            }
            staged.armed = false;
            new_blob_bytes = total;
        } else {
            drop(staged.file.take());
        }
    }
    BoundedStream::Ok { hash, new_blob_bytes }
}

fn capture_before_bounded(dir: &Path, path: &Path) -> (Option<J>, Option<u32>, u64) {
    let (file, meta) = match open_checked_regular(path) {
        Ok(ok) => ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Some(J::Null), None, 0),
        Err(_) => return (None, None, 0),
    };
    let mode = meta_mode(&meta);
    if meta.len() > MAX_FILE || meta_is_hardlinked(&meta) {
        return (None, mode, 0);
    }
    let blobs = dir.join("blobs");
    match stream_hash_and_maybe_put_blob(file, Some(&blobs)) {
        BoundedStream::Ok { hash, new_blob_bytes } => (Some(J::String(hash)), mode, new_blob_bytes),
        BoundedStream::OverLimit | BoundedStream::Io => (None, mode, 0),
    }
}

fn capture_after_bounded(dir: &Path, path: &Path) -> (J, bool, u64) {
    let (file, meta) = match open_checked_regular(path) {
        Ok(ok) => ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (J::Null, false, 0),
        Err(_) => return (J::Null, true, 0),
    };
    if meta.len() > MAX_FILE {
        return (J::Null, true, 0);
    }
    let blobs = dir.join("blobs");
    let store = (!meta_is_hardlinked(&meta)).then_some(blobs.as_path());
    match stream_hash_and_maybe_put_blob(file, store) {
        BoundedStream::Ok { hash, new_blob_bytes } => (J::String(hash), false, new_blob_bytes),
        BoundedStream::OverLimit | BoundedStream::Io => (J::Null, true, 0),
    }
}

#[derive(PartialEq, Eq)]
enum CurrentState {
    Value(J),
    Unavailable,
}

fn hash_regular_bounded_for_restore(path: &Path) -> CurrentState {
    let (file, meta) = match open_checked_regular(path) {
        Ok(ok) => ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CurrentState::Value(J::Null),
        Err(_) => return CurrentState::Unavailable,
    };
    if meta.len() > MAX_FILE {
        return CurrentState::Unavailable;
    }
    match stream_hash_and_maybe_put_blob(file, None) {
        BoundedStream::Ok { hash, .. } => CurrentState::Value(J::String(hash)),
        BoundedStream::OverLimit | BoundedStream::Io => CurrentState::Unavailable,
    }
}

fn read_index(dir: &Path) -> Vec<J> {
    std::fs::read_to_string(dir.join("index.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// A plain file we may back up and restore: not a symlink, not hard-linked (restoring through a
/// hard link would modify another path as well).
fn linked(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => true,
        #[cfg(unix)]
        Ok(m) => {
            use std::os::unix::fs::MetadataExt;
            m.is_file() && m.nlink() > 1
        }
        #[cfg(not(unix))]
        Ok(_) => false,
        Err(_) => false,
    }
}

/// Capture for an active tool context, or arm an explicitly requested host capture.
/// The execution context's call id takes precedence over the explicit fallback.
pub fn capture_context(lua: &Lua, fallback_call: Option<&str>) -> Option<SnapshotCapture> {
    let ctx = mare_shared::exec_ctx::current(lua);
    if ctx.is_none() && fallback_call.is_none() {
        return None;
    }
    let journal = handle(lua);
    if fallback_call.is_none() && !journal.has_turn() {
        return None;
    }
    let call = ctx
        .and_then(|ctx| ctx.get::<Option<String>>("tool_call_id").ok().flatten())
        .or_else(|| fallback_call.map(str::to_owned));
    Some(SnapshotCapture { journal, call, captured: Arc::new(Mutex::new(std::collections::HashMap::new())) })
}

/// Over the cap: delete the backups of the oldest turns (records stay; restores report them as
/// missing). Blobs still referenced by a newer turn are kept.
fn trim(j: &mut Journal) {
    let blobs = j.dir.join("blobs");
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let total = *j.blob_bytes.get_or_insert_with(|| {
        std::fs::read_dir(&blobs).into_iter().flatten().flatten().map(|e| size(&e.path())).sum()
    });
    if total <= j.cap {
        maybe_cap_records(j);
        return;
    }
    let idx = read_index(&j.dir);
    let order = turn_order(&idx);
    // What a rewind or `/diff` can still need: every turn's backup and its final result per
    // path. Intermediate results are superseded, so recycle their blobs before trimming whole
    // turns (otherwise repeated edits of one file grow the journal past its cap).
    let mut keep: HashSet<String> = HashSet::new();
    let mut last_after: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(p) = r["path"].as_str() else { continue };
        if let Some(b) = r["before"].as_str() {
            keep.insert(b.to_string());
        }
        if r.get("after").is_some() {
            last_after.insert((t.to_string(), p.to_string()), r["after"].as_str().map(str::to_string));
        }
    }
    keep.extend(last_after.values().flatten().cloned());
    let mut total = 0u64;
    for e in std::fs::read_dir(&blobs).into_iter().flatten().flatten() {
        let p = e.path();
        let s = size(&p);
        if !keep.contains(&e.file_name().to_string_lossy().into_owned()) && std::fs::remove_file(&p).is_ok() {
            continue;
        }
        total += s;
    }
    j.blob_bytes = Some(total);
    if total <= j.cap {
        let kept = cap_records_with_limit(&j.dir, &idx, &order, &mut j.state, j.max_records);
        j.record_count = Some(kept);
        return;
    }
    let mut by_turn: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(i) = order.iter().position(|x| x == t) else { continue };
        if let Some(b) = r["before"].as_str() {
            by_turn.entry(i).or_default().push(b.to_string());
        }
    }
    for ((t, _), h) in last_after {
        if let Some(h) = h
            && let Some(i) = order.iter().position(|x| x == &t)
        {
            by_turn.entry(i).or_default().push(h);
        }
    }
    let newest = order.len().saturating_sub(1);
    let keep_newest: HashSet<String> = by_turn.get(&newest).cloned().unwrap_or_default().into_iter().collect();
    for (i, hashes) in &by_turn {
        if total <= j.cap || *i == newest {
            break;
        }
        // blobs still used by a later turn stay
        let later: HashSet<&String> = by_turn.range(i + 1..).flat_map(|(_, v)| v).collect();
        for h in hashes {
            if later.contains(h) || keep_newest.contains(h) {
                continue;
            }
            let p = blobs.join(h);
            let s = size(&p);
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(s);
            }
        }
    }
    j.blob_bytes = Some(total);
    let kept = cap_records_with_limit(&j.dir, &idx, &order, &mut j.state, j.max_records);
    j.record_count = Some(kept);
}

fn maybe_cap_records(j: &mut Journal) {
    let count = *j.record_count.get_or_insert_with(|| read_index(&j.dir).len());
    if count <= j.max_records {
        return;
    }
    let idx = read_index(&j.dir);
    let order = turn_order(&idx);
    let kept = cap_records_with_limit(&j.dir, &idx, &order, &mut j.state, j.max_records);
    j.record_count = Some(kept);
}

/// Over [`MAX_RECORDS`]: rewrite the index without the oldest turns (atomically), down to half.
#[cfg(test)]
fn cap_records(dir: &Path, idx: &[J], order: &[String], state: &mut HashMap<String, TurnState>) -> usize {
    cap_records_with_limit(dir, idx, order, state, MAX_RECORDS)
}

fn cap_records_with_limit(
    dir: &Path,
    idx: &[J],
    order: &[String],
    state: &mut HashMap<String, TurnState>,
    max_records: usize,
) -> usize {
    if idx.len() <= max_records {
        return idx.len();
    }
    let mut per_turn: std::collections::HashMap<&str, usize> = Default::default();
    for r in idx {
        if let Some(t) = r["turn"].as_str() {
            *per_turn.entry(t).or_default() += 1;
        }
    }
    let (mut n, mut drop) = (idx.len(), HashSet::new());
    for t in order {
        if n <= max_records / 2 || drop.len() + 1 >= order.len() {
            break;
        }
        n -= per_turn.get(t.as_str()).copied().unwrap_or(0);
        drop.insert(t.as_str());
    }
    let mut buf = String::new();
    let mut kept = 0usize;
    for r in idx.iter().filter(|r| !r["turn"].as_str().is_some_and(|t| drop.contains(t))) {
        buf.push_str(&r.to_string());
        buf.push('\n');
        kept += 1;
    }
    // the dropped turns' first-touch/shell state goes with their records
    state.retain(|t, _| !drop.contains(t.as_str()));
    if let Err(e) = mare_shared::paths::write_atomic(
        &dir.join("index.jsonl"),
        buf.as_bytes(),
        mare_shared::paths::WriteMode::Private,
    ) {
        tracing::warn!("snapshot journal: index not trimmed: {e}");
    }
    kept
}

fn turn_order(idx: &[J]) -> Vec<String> {
    let mut order: Vec<String> = vec![];
    let mut seen: HashSet<&str> = HashSet::new();
    for r in idx {
        if r.get("path").is_none()
            && let Some(t) = r["turn"].as_str()
            && seen.insert(t)
        {
            order.push(t.to_string());
        }
    }
    order
}

struct TurnRecord {
    turn: String,
    shell: bool,
    files: Vec<(String, J)>,
}

/// Per turn (oldest first): each turn's `shell` flag and every file's state before and after that turn.
fn turns(dir: &Path) -> Vec<TurnRecord> {
    let idx = read_index(dir);
    let order = turn_order(&idx);
    let mut out: Vec<TurnRecord> =
        order.iter().map(|t| TurnRecord { turn: t.clone(), shell: false, files: vec![] }).collect();
    // turn -> slot, (turn, path) -> file: one pass, no linear searches
    let slot_of: std::collections::HashMap<String, usize> =
        order.iter().cloned().enumerate().map(|(i, t)| (t, i)).collect();
    let mut file_of: std::collections::HashMap<(usize, String), usize> = Default::default();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(&si) = slot_of.get(t) else { continue };
        if r.get("shell").and_then(J::as_bool) == Some(true) {
            out[si].shell = true;
        }
        let Some(p) = r["path"].as_str() else { continue };
        let files = &mut out[si].files;
        let fi = *file_of.entry((si, p.to_string())).or_insert_with(|| {
            files.push((p.to_string(), json!({})));
            files.len() - 1
        });
        let entry = &mut files[fi];
        let e = entry.1.as_object_mut().unwrap();
        if r.get("before").is_some() || r.get("missing").is_some() {
            e.entry("before").or_insert(r.get("before").cloned().unwrap_or(J::Null));
            if let Some(m) = r.get("mode").filter(|m| !m.is_null()) {
                e.entry("mode").or_insert(m.clone());
            }
            if r.get("missing").is_some() {
                e.insert("missing".into(), J::Bool(true));
            }
        }
        if let Some(a) = r.get("after") {
            // every completed write fully replaces the path's result state: a delete followed
            // by a recreate in the same turn must end as content, not as `deleted`
            e.insert("after".into(), a.clone());
            e.remove("deleted");
            e.remove("unavailable");
            if a.is_null() {
                // a null `after` is a deletion, unless the result existed but could not be read
                let key =
                    if r.get("unavailable").and_then(J::as_bool) == Some(true) { "unavailable" } else { "deleted" };
                e.insert(key.into(), J::Bool(true));
            }
        }
    }
    out
}

#[derive(Default, Debug)]
struct Outcome {
    restored: Vec<String>,
    conflicts: Vec<String>,
    missing: Vec<String>,
    refused: Vec<String>,
    /// a write from a turn outside the rewind range happened after this path was already
    /// written by a selected turn: the changes cannot be undone independently
    interleaved: Vec<String>,
    failed: Vec<(String, String)>,
}

/// Put every file touched in `from` or a later turn back to its content before `from`.
/// `force` restores files changed outside mare since; otherwise they're listed as conflicts and
/// left alone. Paths that are links now are refused.
fn restore(dir: &Path, from: &str, force: bool) -> Result<Outcome, String> {
    let idx = read_index(dir);
    let order = turn_order(&idx);
    let Some(start) = order.iter().position(|t| t == from) else {
        return Err(format!("no snapshots for turn {from}"));
    };
    let selected: HashSet<&str> = order[start..].iter().map(String::as_str).collect();
    // The index is append-only, so its records are in real operation order. A subagent's writes
    // are attributed to the turn that started it even when they happen after later turns: the
    // content before the earliest selected turn is the first `before` in operation order (not the
    // first selected turn's `before`), and the current-content check uses the last `after`.
    struct Plan {
        before: J,
        missing: bool,
        mode: Option<u32>,
        first: bool,
        last_after: Option<J>,
        last_unavailable: bool,
        interleaved: bool,
        seen_selected: bool,
    }
    let mut plan: BTreeMap<String, Plan> = BTreeMap::new();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(p) = r["path"].as_str() else { continue };
        if !selected.contains(t) {
            // a completed write attributed to a turn before `from`, but happening after a
            // selected turn already wrote the file: neither change can be undone alone
            if r.get("after").is_some()
                && let Some(slot) = plan.get_mut(p)
                && slot.seen_selected
            {
                slot.interleaved = true;
            }
            continue;
        }
        let slot = plan.entry(p.to_string()).or_insert_with(|| Plan {
            before: J::Null,
            missing: false,
            mode: None,
            first: false,
            last_after: None,
            last_unavailable: false,
            interleaved: false,
            seen_selected: false,
        });
        slot.seen_selected = true;
        if !slot.first && (r.get("before").is_some() || r.get("missing").is_some()) {
            slot.before = r.get("before").cloned().unwrap_or(J::Null);
            slot.missing = r.get("missing").is_some();
            slot.mode = r.get("mode").and_then(J::as_u64).map(|m| m as u32);
            slot.first = true;
        }
        if let Some(a) = r.get("after") {
            slot.last_after = Some(a.clone());
            slot.last_unavailable = r.get("unavailable").and_then(J::as_bool) == Some(true);
        }
    }
    let mut out = Outcome::default();
    struct RestoreEntry {
        raw_path: String,
        path: PathBuf,
        before: J,
        mode: Option<u32>,
        #[cfg(unix)]
        pinned_parent: Option<VerifiedParent>,
        #[cfg(not(unix))]
        _marker: (),
    }
    let mut to_apply: Vec<RestoreEntry> = Vec::with_capacity(plan.len());
    #[cfg(unix)]
    const MAX_PINNED_FDS: usize = 256;
    // Phase 1: preflight every path without mutating disk. If `!force` and any file was
    // modified outside mare, return all detected conflicts without touching other files.
    for (p, Plan { before, missing, mode, last_after, last_unavailable, interleaved, .. }) in plan {
        let path = PathBuf::from(&p);
        if missing {
            out.missing.push(p);
            continue;
        }
        if interleaved {
            out.interleaved.push(p);
            continue;
        }
        // never through a link — neither the file nor any directory above it that the user (or
        // the model, running as the user) could have created; a planted link would make mare,
        // which isn't sandboxed, write outside the sandbox
        if linked(&path) || user_linked_ancestor(&path) {
            out.refused.push(p);
            continue;
        }
        if !force {
            let current = hash_regular_bounded_for_restore(&path);
            let conflict = match (last_after.as_ref(), &current) {
                (Some(_), _) if last_unavailable => true,
                (Some(a), CurrentState::Value(v)) => a != v,
                (Some(_), CurrentState::Unavailable) => true,
                (None, _) => false,
            };
            if conflict {
                out.conflicts.push(p);
                continue;
            }
        }
        #[cfg(unix)]
        let pinned_parent = if to_apply.len() < MAX_PINNED_FDS {
            let parent = parent_dir_of(&path);
            match open_verified_parent_dir(parent, false) {
                Ok(Some(vp)) => Some(vp),
                Ok(None) => None,
                Err(RestoreError::Refused) => {
                    out.refused.push(p);
                    continue;
                }
                Err(RestoreError::Io(e)) => {
                    out.failed.push((p, e.to_string()));
                    continue;
                }
            }
        } else {
            None
        };
        to_apply.push(RestoreEntry {
            raw_path: p,
            path,
            before,
            mode,
            #[cfg(unix)]
            pinned_parent,
            #[cfg(not(unix))]
            _marker: (),
        });
    }
    if !force && !out.conflicts.is_empty() {
        return Ok(out);
    }
    #[cfg(test)]
    tests::run_before_restore_phase2_hook();
    // Phase 2: apply file restores / removals pinned to verified parent handles.
    for entry in to_apply {
        let RestoreEntry {
            raw_path: p,
            path,
            before,
            mode,
            #[cfg(unix)]
            pinned_parent,
            ..
        } = entry;
        let r: Result<(), RestoreOutcomeErr> = match &before {
            J::Null => remove_file_anchored(
                &path,
                #[cfg(unix)]
                pinned_parent,
            ),
            J::String(h) => match read_verified_backup_blob(&dir.join("blobs").join(h), h) {
                Ok(bytes) => restore_file_anchored(
                    &path,
                    &bytes,
                    mode,
                    #[cfg(unix)]
                    pinned_parent,
                ),
                Err(()) => {
                    out.missing.push(p);
                    continue;
                }
            },
            _ => Err(RestoreOutcomeErr::Failed("bad record".into())),
        };
        match r {
            Ok(()) => out.restored.push(p),
            Err(RestoreOutcomeErr::Missing) => out.missing.push(p),
            Err(RestoreOutcomeErr::Refused) => out.refused.push(p),
            Err(RestoreOutcomeErr::Failed(e)) => out.failed.push((p, e)),
        }
    }
    Ok(out)
}

#[cfg_attr(not(unix), allow(dead_code))]
enum RestoreOutcomeErr {
    Missing,
    Refused,
    Failed(String),
}

fn read_verified_backup_blob(blob_path: &Path, expected_hash: &str) -> Result<Vec<u8>, ()> {
    let (f, meta) = open_checked_regular(blob_path).map_err(|_| ())?;
    if meta.len() > MAX_FILE {
        return Err(());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    f.take(MAX_FILE + 1).read_to_end(&mut bytes).map_err(|_| ())?;
    if bytes.len() as u64 > MAX_FILE || crate::hash::sha256_hex(&bytes) != expected_hash {
        return Err(());
    }
    Ok(bytes)
}

#[cfg(unix)]
struct VerifiedParent {
    fd: std::os::fd::OwnedFd,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
enum RestoreError {
    Refused,
    Io(std::io::Error),
}

#[cfg(unix)]
impl From<std::io::Error> for RestoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[cfg(unix)]
fn parent_dir_of(path: &Path) -> &Path {
    path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

#[cfg(unix)]
fn verify_parent_identity(vp: &VerifiedParent, expected: &Path) -> Result<(), RestoreError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(vp.fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let meta = std::fs::symlink_metadata(expected)?;
    if meta.file_type().is_symlink() {
        return Err(RestoreError::Refused);
    }
    if !meta.is_dir()
        || (st.st_dev as u64, st.st_ino as u64) != (meta.dev(), meta.ino())
        || (vp.dev, vp.ino) != (meta.dev(), meta.ino())
    {
        return Err(RestoreError::Refused);
    }
    Ok(())
}

#[cfg(unix)]
fn open_verified_parent_dir(dir: &Path, create_missing: bool) -> Result<Option<VerifiedParent>, RestoreError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let cs = |p: &std::ffi::OsStr| CString::new(p.as_bytes()).map_err(std::io::Error::other);
    let openat_flags = |dir_fd: i32, name: &std::ffi::OsStr, flags: i32| -> std::io::Result<OwnedFd> {
        let c = cs(name)?;
        let fd = unsafe { libc::openat(dir_fd, c.as_ptr(), flags | libc::O_CLOEXEC, 0) };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
    };

    let mut cur: OwnedFd = if dir.has_root() {
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC).open("/")?.into()
    } else {
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC).open(".")?.into()
    };
    let current_uid = unsafe { libc::getuid() };

    for comp in dir.components() {
        match comp {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => {
                return Err(RestoreError::Refused);
            }
            std::path::Component::Normal(name) => {
                let c = cs(name)?;
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::fstatat(cur.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
                if rc == 0 {
                    if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                        // Allow only root-owned system links (e.g., macOS /var, /tmp) when non-root;
                        // refuse any symlink owned by current user or any non-root user.
                        if st.st_uid == current_uid || st.st_uid != 0 {
                            return Err(RestoreError::Refused);
                        }
                        cur = openat_flags(cur.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY)?;
                    } else {
                        cur =
                            openat_flags(cur.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
                    }
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::NotFound {
                        if !create_missing {
                            return Ok(None);
                        }
                        let mk = unsafe { libc::mkdirat(cur.as_raw_fd(), c.as_ptr(), 0o755) };
                        if mk != 0 {
                            let mk_err = std::io::Error::last_os_error();
                            if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                                return Err(mk_err.into());
                            }
                        }
                        cur =
                            openat_flags(cur.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                                .map_err(|e| {
                                    if e.raw_os_error() == Some(libc::ELOOP) {
                                        RestoreError::Refused
                                    } else {
                                        RestoreError::Io(e)
                                    }
                                })?;
                    } else {
                        return Err(err.into());
                    }
                }
            }
        }
    }

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(cur.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(Some(VerifiedParent { fd: cur, dev: st.st_dev as u64, ino: st.st_ino as u64 }))
}

fn remove_file_anchored(
    path: &Path,
    #[cfg(unix)] pinned_parent: Option<VerifiedParent>,
) -> Result<(), RestoreOutcomeErr> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let parent_path = parent_dir_of(path);
        let vp = match pinned_parent {
            Some(vp) => {
                verify_parent_identity(&vp, parent_path).map_err(|e| match e {
                    RestoreError::Refused => RestoreOutcomeErr::Refused,
                    RestoreError::Io(io) => RestoreOutcomeErr::Failed(io.to_string()),
                })?;
                vp
            }
            None => match open_verified_parent_dir(parent_path, false) {
                Ok(Some(vp)) => vp,
                Ok(None) => return Ok(()),
                Err(RestoreError::Refused) => return Err(RestoreOutcomeErr::Refused),
                Err(RestoreError::Io(io)) => return Err(RestoreOutcomeErr::Failed(io.to_string())),
            },
        };
        let Some(name) = path.file_name() else {
            return Err(RestoreOutcomeErr::Failed("missing file name".into()));
        };
        let c_name = CString::new(name.as_bytes()).map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstatat(vp.fd.as_raw_fd(), c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return if err.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(RestoreOutcomeErr::Failed(err.to_string()))
            };
        }
        let fmt = st.st_mode & libc::S_IFMT;
        if fmt == libc::S_IFLNK || (fmt == libc::S_IFREG && st.st_nlink > 1) {
            return Err(RestoreOutcomeErr::Refused);
        }
        if unsafe { libc::unlinkat(vp.fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(RestoreOutcomeErr::Failed(err.to_string()));
            }
        }
        let _ = unsafe { libc::fsync(vp.fd.as_raw_fd()) };
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if linked(path) || user_linked_ancestor(path) {
            return Err(RestoreOutcomeErr::Refused);
        }
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(RestoreOutcomeErr::Failed(e.to_string())),
            _ => Ok(()),
        }
    }
}

fn restore_file_anchored(
    path: &Path,
    bytes: &[u8],
    recorded_mode: Option<u32>,
    #[cfg(unix)] pinned_parent: Option<VerifiedParent>,
) -> Result<(), RestoreOutcomeErr> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let parent_path = parent_dir_of(path);
        let vp = match pinned_parent {
            Some(vp) => {
                verify_parent_identity(&vp, parent_path).map_err(|e| match e {
                    RestoreError::Refused => RestoreOutcomeErr::Refused,
                    RestoreError::Io(io) => RestoreOutcomeErr::Failed(io.to_string()),
                })?;
                vp
            }
            None => match open_verified_parent_dir(parent_path, true) {
                Ok(Some(vp)) => vp,
                Ok(None) => return Err(RestoreOutcomeErr::Missing),
                Err(RestoreError::Refused) => return Err(RestoreOutcomeErr::Refused),
                Err(RestoreError::Io(io)) => return Err(RestoreOutcomeErr::Failed(io.to_string())),
            },
        };
        let Some(name) = path.file_name() else {
            return Err(RestoreOutcomeErr::Failed("missing file name".into()));
        };
        let c_name = CString::new(name.as_bytes()).map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))?;
        let dir_fd = vp.fd.as_raw_fd();

        let inspect_leaf = || -> Result<Option<u32>, RestoreOutcomeErr> {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
            if rc == 0 {
                let fmt = st.st_mode & libc::S_IFMT;
                if fmt == libc::S_IFLNK || (fmt == libc::S_IFREG && st.st_nlink > 1) {
                    return Err(RestoreOutcomeErr::Refused);
                }
                #[allow(clippy::unnecessary_cast)]
                Ok(Some((st.st_mode as u32) & 0o7777))
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(RestoreOutcomeErr::Failed(err.to_string()))
                }
            }
        };

        let existing_mode = inspect_leaf()?;
        let name_str = name.to_string_lossy();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_name = format!(".{name_str}.mare-rewind.{}.{seq}.tmp", std::process::id());
        let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))?;
        let fd = unsafe {
            libc::openat(
                dir_fd,
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(RestoreOutcomeErr::Failed(std::io::Error::last_os_error().to_string()));
        }
        struct DirTmpGuard<'a> {
            dir_fd: i32,
            c_tmp: &'a CString,
            active: bool,
        }
        impl Drop for DirTmpGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    unsafe { libc::unlinkat(self.dir_fd, self.c_tmp.as_ptr(), 0) };
                }
            }
        }
        let mut tmp_guard = DirTmpGuard { dir_fd, c_tmp: &c_tmp, active: true };
        let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        f.write_all(bytes).map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))?;
        if let Some(m) = existing_mode.or(recorded_mode).map(|m| m & 0o7777) {
            // Apply mode directly to the staged fd before publishing (`fchmod`, never pathname chmod).
            if unsafe { libc::fchmod(f.as_raw_fd(), m as libc::mode_t) } != 0 {
                return Err(RestoreOutcomeErr::Failed(std::io::Error::last_os_error().to_string()));
            }
        }
        f.sync_all().map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))?;
        drop(f);
        let _ = inspect_leaf()?;
        if unsafe { libc::renameat(dir_fd, c_tmp.as_ptr(), dir_fd, c_name.as_ptr()) } != 0 {
            return Err(RestoreOutcomeErr::Failed(std::io::Error::last_os_error().to_string()));
        }
        tmp_guard.active = false;
        let _ = unsafe { libc::fsync(dir_fd) };
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if linked(path) || user_linked_ancestor(path) {
            return Err(RestoreOutcomeErr::Refused);
        }
        restore_file_atomic(path, bytes, recorded_mode).map_err(|e| RestoreOutcomeErr::Failed(e.to_string()))
    }
}

/// Is any existing directory above `path` a symlink the current user owns (and so could have
/// planted)? Root-owned system links (macOS `/var`, `/tmp`) are fine. Windows: any link.
fn user_linked_ancestor(path: &Path) -> bool {
    let mut a = path.parent();
    while let Some(dir) = a {
        if let Ok(m) = std::fs::symlink_metadata(dir)
            && m.file_type().is_symlink()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // SAFETY: getuid has no preconditions
                if m.uid() == unsafe { libc::getuid() } {
                    return true;
                }
            }
            #[cfg(not(unix))]
            return true;
        }
        a = dir.parent();
    }
    false
}

/// Create missing directories one level at a time, refusing to go through a link (never follow
/// links on the restore path).
#[cfg(not(unix))]
fn create_dirs_nofollow(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "a directory on the path is a link"));
        }
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "not a directory")),
        Err(_) => {}
    }
    if let Some(parent) = dir.parent() {
        create_dirs_nofollow(parent)?;
    }
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "a directory on the path is a link"))
            } else {
                Ok(())
            }
        }
        r => r,
    }
}

/// Restore `bytes` to `path` on non-Unix: a random-named temp file next to it, created exclusively,
/// fsynced, given the original (or recorded) mode, renamed over the target.
#[cfg(not(unix))]
fn restore_file_atomic(path: &Path, bytes: &[u8], recorded_mode: Option<u32>) -> std::io::Result<()> {
    let parent = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    create_dirs_nofollow(parent)?;
    let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("f");
    let prefix = format!(".{name}.mare-rewind.");
    let staged = mare_shared::paths::stage_sibling_file(parent, &prefix, ".tmp", |tmp| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        o.open(tmp)
    })?;
    let (mut f, mut tmp) = staged.into_parts();
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    match mode {
        Some(m) => {
            let _ = std::fs::set_permissions(&tmp, m);
        }
        None => {
            let _ = recorded_mode;
        }
    }
    mare_shared::paths::rename_retry(&tmp, path)?;
    tmp.disable_cleanup(true);
    Ok(())
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    use mare_shared::lua::reg;
    let _ = handle(lua);
    let t = lua.create_table()?;
    // configure{dir, cap_bytes?} — where the journal lives (nil dir: off)
    reg::set_sync_fn(lua, &t, "mare.snapshot", "configure", |lua, opts: Option<Table>| {
        crate::exec_ctx::refuse_deny_read(lua, "snapshot.configure")?;
        let dir = opts.as_ref().and_then(|o| o.get::<Option<String>>("dir").ok().flatten());
        let cap = opts.as_ref().and_then(|o| o.get::<Option<u64>>("cap_bytes").ok().flatten()).unwrap_or(DEFAULT_CAP);
        handle(lua).configure(dir.map(PathBuf::from), cap);
        Ok(())
    })?;
    // begin_turn(id): later captures belong to this turn
    reg::set_sync_fn(lua, &t, "mare.snapshot", "begin_turn", |lua, id: String| {
        crate::exec_ctx::refuse_deny_read(lua, "snapshot.begin_turn")?;
        handle(lua).begin_turn(id).map_err(rt_err)
    })?;
    // mark_shell(): record that the active turn ran a shell command
    reg::set_sync_fn(lua, &t, "mare.snapshot", "mark_shell", |lua, ()| {
        crate::exec_ctx::refuse_deny_read(lua, "snapshot.mark_shell")?;
        handle(lua).mark_shell();
        Ok(())
    })?;
    // turns() -> { {turn, files = {{path, before?, after?, missing?}}} } oldest first
    reg::set_sync_fn(lua, &t, "mare.snapshot", "turns", |lua, ()| {
        crate::exec_ctx::refuse_deny_read(lua, "snapshot.turns")?;
        let Some(dir) = handle(lua).dir() else { return Ok(Value::Nil) };
        let list: Vec<J> = turns(&dir)
            .into_iter()
            .map(|t| {
                let files: Vec<J> = t
                    .files
                    .into_iter()
                    .map(|(p, mut e)| {
                        e["path"] = J::String(p);
                        e
                    })
                    .collect();
                json!({ "turn": t.turn, "shell": t.shell, "files": files })
            })
            .collect();
        mare_shared::lua::json_to_lua(lua, &J::Array(list))
    })?;
    // before(hash) -> original content of a backup (nil when trimmed)
    reg::set_sync_fn(lua, &t, "mare.snapshot", "content", |lua, h: String| {
        crate::exec_ctx::refuse_deny_read(lua, "snapshot.content")?;
        let Some(dir) = handle(lua).dir() else { return Ok(None) };
        if h.contains('/') || h.contains('.') {
            return Ok(None);
        }
        std::fs::read(dir.join("blobs").join(h)).ok().map(|b| lua.create_string(b)).transpose()
    })?;
    // restore(turn, {force}) -> {restored, conflicts, missing, refused, failed}
    reg::set_async_fn(lua, &t, "mare.snapshot", "restore", |lua, (turn, opts): (String, Option<Table>)| {
        let allowed = crate::exec_ctx::refuse_deny_read(&lua, "snapshot.restore");
        let force = opts.and_then(|o| o.get::<Option<bool>>("force").ok().flatten()).unwrap_or(false);
        let dir = handle(&lua).dir();
        async move {
            allowed?;
            let Some(dir) = dir else {
                return Err(mlua::Error::runtime("no snapshot journal for this session"));
            };
            let out = tokio::task::spawn_blocking(move || restore(&dir, &turn, force))
                .await
                .map_err(rt_err)?
                .map_err(mlua::Error::runtime)?;
            let failed: Vec<J> = out.failed.into_iter().map(|(p, e)| json!({ "path": p, "error": e })).collect();
            mare_shared::lua::json_to_lua(
                &lua,
                &json!({
                    "restored": out.restored,
                    "conflicts": out.conflicts,
                    "missing": out.missing,
                    "refused": out.refused,
                    "interleaved": out.interleaved,
                    "failed": failed,
                }),
            )
        }
    })?;
    mare.set("snapshot", t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static BEFORE_PHASE2_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub(super) fn run_before_restore_phase2_hook() {
        let hook = BEFORE_PHASE2_HOOK.with(|c| c.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn setup(journal: &SnapshotJournal, dir: &Path, cap: u64) {
        journal.configure(Some(dir.to_path_buf()), cap);
    }
    fn begin(journal: &SnapshotJournal, id: &str) {
        assert!(journal.begin_turn(id.into()).unwrap());
    }

    #[test]
    fn explicit_capture_tracks_a_turn_started_before_the_write() {
        let lua = Lua::new();
        let tmp = tempfile::tempdir().unwrap();
        let journal_dir = tmp.path().join("journal");
        let path = tmp.path().join("file.txt");
        std::fs::write(&path, "before").unwrap();
        let journal = handle(&lua);
        setup(&journal, &journal_dir, DEFAULT_CAP);

        let capture = capture_context(&lua, Some("rpc.fs.write"))
            .expect("explicit capture remains available before a turn starts");
        begin(&journal, "turn");
        capture.capture(&path);
        let records = read_index(&journal_dir);
        assert_eq!(records.last().unwrap()["call"], "rpc.fs.write");
        assert_eq!(records.last().unwrap()["path"], path.to_string_lossy().as_ref());
    }

    #[test]
    fn restores_before_a_turn_refuses_links_reports_conflicts_and_trims() {
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        let created = tmp.path().join("new.txt");
        std::fs::write(&f, "v1").unwrap();
        setup(&journal, &j, DEFAULT_CAP);
        begin(&journal, "t1");
        journal.capture(&f, Some("c1"));
        std::fs::write(&f, "v2").unwrap();
        journal.after(&f);
        journal.capture(&created, Some("c2"));
        std::fs::write(&created, "new").unwrap();
        journal.after(&created);
        begin(&journal, "t2");
        journal.capture(&f, Some("c3"));
        std::fs::write(&f, "v3").unwrap();
        journal.after(&f);
        // back to before t2: only a.txt (v2)
        let o = restore(&j, "t2", false).unwrap();
        assert_eq!(o.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
        // outside edit since: a conflict, preflight writes nothing so neither file is changed
        std::fs::write(&f, "edited outside").unwrap();
        let o = restore(&j, "t1", false).unwrap();
        assert_eq!(o.conflicts, vec![f.to_string_lossy().to_string()]);
        assert!(o.restored.is_empty(), "conflict preflight must not restore other files: {o:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "edited outside");
        assert!(created.exists(), "conflict preflight must not delete other files before confirmation");
        // forced: back to before t1 — the created file is removed
        let o = restore(&j, "t1", true).unwrap();
        assert!(o.conflicts.is_empty());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(!created.exists());
        // a path that is a symlink now is refused, never written through
        #[cfg(unix)]
        {
            let target = tmp.path().join("elsewhere");
            std::fs::write(&target, "keep").unwrap();
            std::fs::remove_file(&f).unwrap();
            std::os::unix::fs::symlink(&target, &f).unwrap();
            let o = restore(&j, "t1", true).unwrap();
            assert!(o.refused.contains(&f.to_string_lossy().to_string()));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            std::fs::remove_file(&f).unwrap();
        }
        // over the cap: the oldest turn's backups go first and are reported missing
        let j2 = tmp.path().join("journal2");
        let g = tmp.path().join("g.bin");
        setup(&journal, &j2, 10);
        for (i, body) in ["0123456789abcdef", "fedcba9876543210", "zz"].iter().enumerate() {
            std::fs::write(&g, body).unwrap();
            begin(&journal, &format!("u{i}"));
            journal.capture(&g, None);
            std::fs::write(&g, format!("{body}!")).unwrap();
            journal.after(&g);
        }
        let o = restore(&j2, "u0", true).unwrap();
        assert_eq!(o.missing, vec![g.to_string_lossy().to_string()], "trimmed backup reported, not guessed");
    }

    /// The journal stays bounded and tidy: stale blob temp files from a crash are removed when
    /// it is configured, the blob total is kept up to date without rescanning, the index drops
    /// the oldest turns past its cap, and a restore that can't finish leaves no temp file.
    #[test]
    fn journal_cleans_up_caps_its_index_and_restores_leave_no_temp_files() {
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        std::fs::create_dir_all(j.join("blobs")).unwrap();
        std::fs::write(j.join("blobs/.abc.123.tmp"), "half").unwrap();
        setup(&journal, &j, DEFAULT_CAP);
        assert!(!j.join("blobs/.abc.123.tmp").exists(), "crash leftovers removed");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "12345").unwrap();
        begin(&journal, "t1");
        journal.capture(&f, None);
        trim(journal.0.lock().unwrap().as_mut().unwrap());
        assert_eq!(journal.0.lock().unwrap().as_ref().unwrap().blob_bytes, Some(5));
        // the index cap: the oldest turns' records go, the newest stay
        let mut idx = vec![];
        for t in 0..(MAX_RECORDS / 4 + 1) {
            idx.push(json!({ "turn": format!("t{t}") }));
            for k in 0..3 {
                idx.push(json!({ "turn": format!("t{t}"), "path": format!("/f{k}"), "before": null }));
            }
        }
        let order = turn_order(&idx);
        let mut state = HashMap::new();
        cap_records(&j, &idx, &order, &mut state);
        let kept = read_index(&j);
        assert!(kept.len() <= MAX_RECORDS / 2 + 4, "{}", kept.len());
        assert_eq!(kept.last().unwrap()["turn"], format!("t{}", MAX_RECORDS / 4));
        // a restore whose rename fails (the target is a directory now) cleans its temp file up
        let target = tmp.path().join("d");
        std::fs::create_dir_all(target.join("inner")).unwrap();
        assert!(
            restore_file_anchored(
                &target,
                b"x",
                None,
                #[cfg(unix)]
                None
            )
            .is_err()
        );
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("mare-rewind"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A planted link must never make the (unsandboxed) restore write elsewhere: a parent
    /// directory replaced by a user-owned symlink is refused, a deleted file comes back with its
    /// recorded mode, and a damaged backup is reported instead of written.
    #[cfg(unix)]
    #[test]
    fn restore_refuses_planted_parent_links_keeps_modes_and_checks_backups() {
        use std::os::unix::fs::PermissionsExt;
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let ws = tmp.path().join("ws");
        let sub = ws.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let f = sub.join("a.sh");
        std::fs::write(&f, "v1").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o750)).unwrap();
        let j = tmp.path().join("journal");
        setup(&journal, &j, DEFAULT_CAP);
        begin(&journal, "t1");
        journal.capture(&f, Some("c1"));
        std::fs::remove_file(&f).unwrap();
        journal.after(&f);
        // the model swaps the directory for a link pointing outside the workspace
        std::fs::remove_dir(&sub).unwrap();
        std::os::unix::fs::symlink(&outside, &sub).unwrap();
        let o = restore(&j, "t1", true).unwrap();
        assert_eq!(o.refused.len(), 1, "{o:?}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none(), "nothing written through the link");
        // with the real directory back, the deleted file returns with its recorded mode
        std::fs::remove_file(&sub).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let o = restore(&j, "t1", true).unwrap();
        assert_eq!(o.restored.len(), 1, "{o:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o750);
        // a damaged backup is reported, never written back
        for e in std::fs::read_dir(j.join("blobs")).unwrap().flatten() {
            std::fs::write(e.path(), "tampered").unwrap();
        }
        std::fs::remove_file(&f).unwrap();
        let o = restore(&j, "t1", true).unwrap();
        assert_eq!(o.missing.len(), 1, "{o:?}");
        assert!(!f.exists());
    }

    #[test]
    fn journals_are_isolated_per_lua_session() {
        let tmp = tempfile::tempdir().unwrap();
        let j1_dir = tmp.path().join("j1");
        let j2_dir = tmp.path().join("j2");
        let f1 = tmp.path().join("f1.txt");
        let f2 = tmp.path().join("f2.txt");
        std::fs::write(&f1, "s1-v1").unwrap();
        std::fs::write(&f2, "s2-v1").unwrap();

        let lua1 = Lua::new();
        let lua2 = Lua::new();
        let h1 = handle(&lua1);
        let h2 = handle(&lua2);
        h1.configure(Some(j1_dir.clone()), DEFAULT_CAP);
        h2.configure(Some(j2_dir.clone()), DEFAULT_CAP);

        h1.begin_turn("t-a".into()).unwrap();
        h2.begin_turn("t-b".into()).unwrap();
        h1.capture(&f1, Some("c1"));
        h2.capture(&f2, Some("c2"));

        // Disabling session 2's journal does not affect session 1.
        h2.configure(None, DEFAULT_CAP);
        assert_eq!(h1.dir().as_deref(), Some(j1_dir.as_path()));
        assert_eq!(h2.dir(), None);

        let t1 = turns(&j1_dir);
        let t2 = turns(&j2_dir);
        assert_eq!(t1.len(), 1);
        assert_eq!(t1[0].turn, "t-a");
        assert!(!t1[0].shell);
        assert_eq!(t1[0].files.len(), 1);
        assert_eq!(t1[0].files[0].0, f1.to_string_lossy());
        assert_eq!(t2.len(), 1);
        assert_eq!(t2[0].turn, "t-b");
        assert!(!t2[0].shell);
        assert_eq!(t2[0].files.len(), 1);
        assert_eq!(t2[0].files[0].0, f2.to_string_lossy());
    }

    #[test]
    fn capture_pins_after_to_same_turn_when_new_turn_starts_mid_write() {
        let lua = Lua::new();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("seen.txt");
        let g = tmp.path().join("first.txt");
        std::fs::write(&f, "f-v1").unwrap();
        std::fs::write(&g, "g-v1").unwrap();
        let journal = handle(&lua);
        setup(&journal, &j, DEFAULT_CAP);

        // Cover both paths crossing `begin_turn("t2")` mid-write:
        // - `g`: first touch in t1 (records `before`), `after()` lands after `t2` begins
        // - `f`: already in `seen` during t1 (early return), second write's `after()` lands after `t2` begins
        begin(&journal, "t1");
        let c1 = capture_context(&lua, Some("c1")).unwrap();
        c1.capture(&f);
        std::fs::write(&f, "f-v2").unwrap();
        c1.after(&f);

        let c2 = capture_context(&lua, Some("c2")).unwrap();
        c2.capture(&f);
        std::fs::write(&f, "f-v3").unwrap();
        let c3 = capture_context(&lua, Some("c3")).unwrap();
        c3.capture(&g);
        std::fs::write(&g, "g-v2").unwrap();
        begin(&journal, "t2");
        c2.after(&f);
        c3.after(&g);

        // Both files and their `after` records must stay pinned to t1; t2 has no file entries
        // (so neither `/diff` nor `/rewind t2` sees them in t2).
        let recorded = turns(&j);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].turn, "t1");
        assert_eq!(recorded[0].files.len(), 2);
        assert_eq!(recorded[0].files[0].0, f.to_string_lossy());
        assert_eq!(recorded[0].files[0].1["before"], J::String(crate::hash::sha256_hex(b"f-v1")));
        assert_eq!(recorded[0].files[0].1["after"], J::String(crate::hash::sha256_hex(b"f-v3")));
        assert_eq!(recorded[0].files[1].0, g.to_string_lossy());
        assert_eq!(recorded[0].files[1].1["before"], J::String(crate::hash::sha256_hex(b"g-v1")));
        assert_eq!(recorded[0].files[1].1["after"], J::String(crate::hash::sha256_hex(b"g-v2")));
        assert_eq!(recorded[1].turn, "t2");
        assert!(recorded[1].files.is_empty(), "t2 must not receive t1's after records: {:?}", recorded[1].files);

        let o2 = restore(&j, "t2", false).unwrap();
        assert!(o2.restored.is_empty(), "{o2:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "f-v3");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "g-v2");

        let o1 = restore(&j, "t1", false).unwrap();
        assert!(o1.conflicts.is_empty(), "{o1:?}");
        assert_eq!(o1.restored.len(), 2);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "f-v1");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "g-v1");
    }

    /// A background subagent shares the parent's journal; its writes are recorded under the
    /// parent turn that started it, even after the parent has moved on to later turns.
    #[test]
    fn child_writes_stay_in_the_turn_that_started_it() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        let g = tmp.path().join("b.txt");
        std::fs::write(&f, "a-v1").unwrap();
        std::fs::write(&g, "b-v1").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        // the subagent starts during t1 and shares the parent's journal, pinned to t1
        let child = parent.pinned_to_current();
        let child_lua = Lua::new();
        child_lua.set_app_data(child);
        // the parent moves on before the background subagent writes
        begin(&parent, "t2");

        for (path, body) in [(&f, "a-v2"), (&g, "b-v2")] {
            let cap = capture_context(&child_lua, Some("child-call")).unwrap();
            cap.capture(path);
            std::fs::write(path, body).unwrap();
            cap.after(path);
        }
        // the parent's own write in its later turn is recorded there, not in the pinned turn
        let parent_cap = capture_context(&parent_lua, Some("parent-call")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "a-v3").unwrap();
        parent_cap.after(&f);

        let recorded = turns(&j);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].turn, "t1");
        assert_eq!(recorded[0].files.len(), 2, "{:?}", recorded[0].files);
        assert_eq!(recorded[0].files[0].0, f.to_string_lossy());
        assert_eq!(recorded[0].files[0].1["before"], J::String(crate::hash::sha256_hex(b"a-v1")));
        assert_eq!(recorded[0].files[0].1["after"], J::String(crate::hash::sha256_hex(b"a-v2")));
        assert_eq!(recorded[0].files[1].1["before"], J::String(crate::hash::sha256_hex(b"b-v1")));
        assert_eq!(recorded[0].files[1].1["after"], J::String(crate::hash::sha256_hex(b"b-v2")));
        assert_eq!(recorded[1].turn, "t2");
        assert_eq!(recorded[1].files.len(), 1, "t2 holds only the parent's own write: {:?}", recorded[1].files);
        assert_eq!(recorded[1].files[0].0, f.to_string_lossy());
        assert_eq!(recorded[1].files[0].1["before"], J::String(crate::hash::sha256_hex(b"a-v2")));

        // rewinding t2 undoes only the parent's own write there; rewinding t1 undoes both
        // subagent writes
        let o2 = restore(&j, "t2", false).unwrap();
        assert_eq!(o2.restored, vec![f.to_string_lossy().to_string()], "{o2:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "a-v2");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "b-v2");
        // t1's rewind must not be blocked by the later turn: force restores the originals
        let o1 = restore(&j, "t1", true).unwrap();
        assert!(o1.conflicts.is_empty(), "{o1:?}");
        assert_eq!(o1.restored.len(), 2);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "a-v1");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "b-v1");
    }

    /// A subagent's writes can land in its starting turn *after* a later parent turn already
    /// wrote the file. The turn order then differs from the operation order: restoring must use
    /// the first `before` and the last `after` in operation order, not in turn order.
    #[test]
    fn restore_uses_operation_order_when_a_subagent_writes_under_an_earlier_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "A").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        // the subagent starts in t1 and will write later, still attributed to t1
        let child_lua = Lua::new();
        child_lua.set_app_data(parent.pinned_to_current());

        // t2 runs first and changes A -> B
        begin(&parent, "t2");
        let parent_cap = capture_context(&parent_lua, Some("parent-call")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "B").unwrap();
        parent_cap.after(&f);

        // then the background subagent changes B -> C, recorded under t1
        let child_cap = capture_context(&child_lua, Some("child-call")).unwrap();
        child_cap.capture(&f);
        std::fs::write(&f, "C").unwrap();
        child_cap.after(&f);

        // t1's entry holds the subagent's own write (B -> C); t2's holds A -> B
        let recorded = turns(&j);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].turn, "t1");
        assert_eq!(recorded[0].files[0].1["before"], J::String(crate::hash::sha256_hex(b"B")));
        assert_eq!(recorded[0].files[0].1["after"], J::String(crate::hash::sha256_hex(b"C")));
        assert_eq!(recorded[1].turn, "t2");
        assert_eq!(recorded[1].files[0].1["before"], J::String(crate::hash::sha256_hex(b"A")));
        assert_eq!(recorded[1].files[0].1["after"], J::String(crate::hash::sha256_hex(b"B")));

        // the first `before` in operation order is A and the last `after` is C (= what is on
        // disk): no false conflict, and rewinding t1 restores A, not B
        let o = restore(&j, "t1", false).unwrap();
        assert!(o.conflicts.is_empty(), "{o:?}");
        assert_eq!(o.restored, vec![f.to_string_lossy().to_string()]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "A");
    }

    /// A successful delete is a completed write: it is recorded as `after: null`, so rewinding
    /// a later turn sees the earlier-turn deletion as interleaved and leaves the file gone.
    #[test]
    fn deletion_is_a_completed_write_for_interleaved_rewinds() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "A").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        let child_lua = Lua::new();
        child_lua.set_app_data(parent.pinned_to_current());

        begin(&parent, "t2");
        let parent_cap = capture_context(&parent_lua, Some("parent-call")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "B").unwrap();
        parent_cap.after(&f);

        // the apply_patch delete path: capture, remove, then record the absent result
        let child_cap = capture_context(&child_lua, Some("delete-call")).unwrap();
        child_cap.capture(&f);
        std::fs::remove_file(&f).unwrap();
        child_cap.after(&f);
        let last = read_index(&j).into_iter().rfind(|r| r["turn"] == "t1").unwrap();
        assert!(last.get("after").is_some_and(J::is_null), "the delete must be recorded as a completed write: {last}");

        for force in [false, true] {
            let o = restore(&j, "t2", force).unwrap();
            assert!(o.conflicts.is_empty(), "not an outside edit: {o:?}");
            assert_eq!(o.interleaved, vec![f.to_string_lossy().to_string()], "force={force}: {o:?}");
            assert!(o.restored.is_empty(), "force={force}: {o:?}");
            assert!(!f.exists(), "force={force}: the subagent's delete must stay");
        }
        // rewinding t1 covers both turns and recreates the original
        let o = restore(&j, "t1", false).unwrap();
        assert!(o.conflicts.is_empty() && o.interleaved.is_empty(), "{o:?}");
        assert_eq!(o.restored, vec![f.to_string_lossy().to_string()]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "A");
    }

    /// The reverse: the later turn deletes, the earlier-turn subagent recreates. Rewinding the
    /// later turn cannot remove the recreated file it did not itself write.
    #[test]
    fn recreation_after_a_later_deletion_is_interleaved() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "A").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        let child_lua = Lua::new();
        child_lua.set_app_data(parent.pinned_to_current());

        begin(&parent, "t2");
        let parent_cap = capture_context(&parent_lua, Some("delete-call")).unwrap();
        parent_cap.capture(&f);
        std::fs::remove_file(&f).unwrap();
        parent_cap.after(&f);

        let child_cap = capture_context(&child_lua, Some("create-call")).unwrap();
        child_cap.capture(&f);
        std::fs::write(&f, "B").unwrap();
        child_cap.after(&f);

        for force in [false, true] {
            let o = restore(&j, "t2", force).unwrap();
            assert!(o.conflicts.is_empty(), "not an outside edit: {o:?}");
            assert_eq!(o.interleaved, vec![f.to_string_lossy().to_string()], "force={force}: {o:?}");
            assert!(o.restored.is_empty(), "force={force}: {o:?}");
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "B", "force={force}");
        }
        let o = restore(&j, "t1", false).unwrap();
        assert!(o.conflicts.is_empty() && o.interleaved.is_empty(), "{o:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "A");
    }

    /// Repeated edits of one file within a turn keep only the original and the latest result;
    /// intermediate result blobs are recycled, so the journal stays near its cap.
    #[test]
    fn repeated_writes_recycle_superseded_result_blobs() {
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        let body = |i: usize| format!("{i:0>1000}");
        std::fs::write(&f, body(0)).unwrap();
        setup(&journal, &j, 4096);
        begin(&journal, "t1");
        let lua = Lua::new();
        lua.set_app_data(journal.clone());
        for i in 0..22 {
            let cap = capture_context(&lua, Some("call")).unwrap();
            cap.capture(&f);
            std::fs::write(&f, body(i + 1)).unwrap();
            cap.after(&f);
        }
        let blobs: Vec<_> = std::fs::read_dir(j.join("blobs")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(blobs.len(), 2, "only the first backup and the last result stay: {blobs:?}");
        let total: u64 =
            std::fs::read_dir(j.join("blobs")).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();
        assert_eq!(total, 2000, "one backup plus one current result, not every intermediate");
        assert_eq!(journal.0.lock().unwrap().as_ref().unwrap().blob_bytes, Some(total));
    }

    /// Rewinding a later turn must not mistake an earlier-turn subagent write that happened
    /// afterwards for an outside edit, and must not overwrite it.
    #[test]
    fn rewinding_a_later_turn_reports_an_interleaved_earlier_subagent_write() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "A").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        let child_lua = Lua::new();
        child_lua.set_app_data(parent.pinned_to_current());

        begin(&parent, "t2");
        let parent_cap = capture_context(&parent_lua, Some("parent-call")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "B").unwrap();
        parent_cap.after(&f);

        let child_cap = capture_context(&child_lua, Some("child-call")).unwrap();
        child_cap.capture(&f);
        std::fs::write(&f, "C").unwrap();
        child_cap.after(&f);

        // the subagent's write belongs to t1, so rewinding only t2 cannot undo it alone
        for force in [false, true] {
            let o = restore(&j, "t2", force).unwrap();
            assert!(o.conflicts.is_empty(), "not an outside edit: {o:?}");
            assert_eq!(o.interleaved, vec![f.to_string_lossy().to_string()], "force={force}: {o:?}");
            assert!(o.restored.is_empty(), "force={force}: {o:?}");
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "C", "force={force}");
        }
        // rewinding t1 covers both turns and restores the original
        let o = restore(&j, "t1", false).unwrap();
        assert!(o.conflicts.is_empty() && o.interleaved.is_empty(), "{o:?}");
        assert_eq!(o.restored, vec![f.to_string_lossy().to_string()]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "A");
    }

    /// A turn's own result is backed up even when a later `before` for that version never
    /// happens (an older-turn subagent writes after a later turn), so `/diff` can show it.
    #[test]
    fn a_turns_result_is_backed_up_for_interleaved_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "A").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);

        begin(&parent, "t1");
        let child_lua = Lua::new();
        child_lua.set_app_data(parent.pinned_to_current());
        let parent_cap = capture_context(&parent_lua, Some("t1-write")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "B").unwrap();
        parent_cap.after(&f);

        begin(&parent, "t2");
        let parent_cap = capture_context(&parent_lua, Some("t2-write")).unwrap();
        parent_cap.capture(&f);
        std::fs::write(&f, "C").unwrap();
        parent_cap.after(&f);

        // t1 already backed the file up, so the subagent records no `before` for C
        let child_cap = capture_context(&child_lua, Some("child-write")).unwrap();
        child_cap.capture(&f);
        std::fs::write(&f, "D").unwrap();
        child_cap.after(&f);

        let idx = read_index(&j);
        let after_of = |turn: &str| {
            idx.iter()
                .rev()
                .find(|r| r["turn"] == turn && r["path"] == f.to_string_lossy().as_ref() && r.get("after").is_some())
                .and_then(|r| r["after"].as_str().map(str::to_string))
                .unwrap_or_else(|| panic!("no after record for {turn}: {idx:?}"))
        };
        // both interleaved results still have their content
        for (turn, body) in [("t2", b"C".as_slice()), ("t1", b"D".as_slice())] {
            let h = after_of(turn);
            assert_eq!(std::fs::read(j.join("blobs").join(&h)).unwrap(), body, "turn {turn}");
        }
    }

    /// The parent and every subagent writing under the same logical turn share one first-touch
    /// set and shell marker: the original content is backed up once and the shell flag once.
    #[test]
    fn one_turn_shares_first_touch_and_shell_state_across_parent_and_subagents() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, "v1").unwrap();
        let parent_lua = Lua::new();
        let parent = handle(&parent_lua);
        setup(&parent, &j, DEFAULT_CAP);
        begin(&parent, "t1");

        let child_a = parent.pinned_to_current();
        let child_b = parent.pinned_to_current();
        let (child_a_lua, child_b_lua) = (Lua::new(), Lua::new());
        child_a_lua.set_app_data(child_a.clone());
        child_b_lua.set_app_data(child_b.clone());

        for (lua, body) in [(&child_a_lua, "v2"), (&child_b_lua, "v3"), (&parent_lua, "v4")] {
            let cap = capture_context(lua, Some("call")).unwrap();
            cap.capture(&f);
            std::fs::write(&f, body).unwrap();
            cap.after(&f);
        }
        parent.mark_shell();
        child_a.mark_shell();
        parent.mark_shell();

        let idx = read_index(&j);
        let befores =
            idx.iter().filter(|r| r["path"] == f.to_string_lossy().as_ref() && r.get("before").is_some()).count();
        assert_eq!(befores, 1, "the turn backs up the original once: {idx:?}");
        let shells = idx.iter().filter(|r| r["shell"].as_bool() == Some(true)).count();
        assert_eq!(shells, 1, "the turn records its shell flag once: {idx:?}");
        let recorded = turns(&j);
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].shell);
        assert_eq!(recorded[0].files[0].1["before"], J::String(crate::hash::sha256_hex(b"v1")));
        assert_eq!(recorded[0].files[0].1["after"], J::String(crate::hash::sha256_hex(b"v4")));
        let o = restore(&j, "t1", false).unwrap();
        assert!(o.conflicts.is_empty(), "{o:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
    }

    /// Anchored `/rewind`: swapping a parent directory between Phase 1 conflict preflight and
    /// Phase 2 restore/removal is caught and refused via the pinned parent handle without writing
    /// or unlinking through a fake parent symlink, and `fchmod` applies mode on the staged fd.
    #[cfg(unix)]
    #[test]
    fn restore_pins_verified_parent_handle_across_phase1_phase2_and_preserves_preflight() {
        use std::os::unix::fs::PermissionsExt;

        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let outside = tmp.path().join("outside");
        let outside_victim = outside.join("victim.txt");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(&outside_victim, "do-not-touch").unwrap();

        let sub = tmp.path().join("ws/sub");
        std::fs::create_dir_all(&sub).unwrap();
        let target = sub.join("script.sh");
        let created_in_sub = sub.join("new_file.txt");
        std::fs::write(&target, "orig").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();

        setup(&journal, &j, DEFAULT_CAP);
        begin(&journal, "t1");
        journal.capture(&target, None);
        journal.capture(&created_in_sub, None);
        std::fs::write(&target, "edited").unwrap();
        std::fs::write(&created_in_sub, "new").unwrap();
        journal.after(&target);
        journal.after(&created_in_sub);

        // Swap `sub` -> symlink to `outside` BETWEEN Phase 1 and Phase 2.
        let sub_swap = sub.clone();
        let sub_moved = tmp.path().join("ws/sub_moved");
        let sub_moved_hook = sub_moved.clone();
        let outside_link = outside.clone();
        BEFORE_PHASE2_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&sub_swap, &sub_moved_hook).unwrap();
                std::os::unix::fs::symlink(&outside_link, &sub_swap).unwrap();
            }));
        });
        let o = restore(&j, "t1", true).unwrap();
        assert_eq!(o.refused.len(), 2, "swapped parent handle must refuse both restore and remove: {o:?}");
        assert!(o.restored.is_empty(), "{o:?}");
        assert!(outside_victim.exists(), "anchored removal/restore must never touch outside dir");
        assert!(!outside.join("script.sh").exists());
        assert_eq!(std::fs::read_to_string(&outside_victim).unwrap(), "do-not-touch");

        // Restore original dir and delete `target`; Phase 2 must recreate it with 0o750 mode via fchmod.
        std::fs::remove_file(&sub).unwrap();
        std::fs::rename(&sub_moved, &sub).unwrap();
        std::fs::remove_file(&target).unwrap();
        let o2 = restore(&j, "t1", true).unwrap();
        assert_eq!(o2.restored.len(), 2, "{o2:?}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "orig");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o750);
        assert!(!created_in_sub.exists());
    }

    /// Zero-blob turns enforce `max_records` independently of `blob_bytes`.
    #[test]
    fn cap_records_fires_during_zero_blob_turns() {
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        setup(&journal, &j, DEFAULT_CAP);
        {
            let mut g = journal.0.lock().unwrap();
            g.as_mut().unwrap().max_records = 12;
        }
        for i in 0..16 {
            begin(&journal, &format!("t{i}"));
        }
        let idx = read_index(&j);
        assert!(idx.len() <= 12, "zero-blob turns must trigger cap_records (got {} records)", idx.len());
        assert_eq!(idx.last().unwrap()["turn"], "t15");
    }

    /// After-image capture uses checked handles + bounded streaming cap (> MAX_FILE -> unavailable)
    /// without loading > MAX_FILE into memory.
    #[test]
    fn snapshot_capture_and_after_bound_large_files_with_streaming_hash() {
        let journal = SnapshotJournal::default();
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        setup(&journal, &j, DEFAULT_CAP);

        let big = tmp.path().join("big.bin");
        let small = tmp.path().join("small.txt");
        std::fs::write(&small, "v1").unwrap();
        begin(&journal, "t1");
        journal.capture(&small, None);
        // Tool writes > MAX_FILE (16 MiB + 1 byte) as the after-image.
        {
            let f = std::fs::File::create(&small).unwrap();
            f.set_len(MAX_FILE + 1).unwrap();
        }
        journal.after(&small);
        // Over-cap after-image records unavailable=true without OOM or full hash, and `!force` restore sees conflict.
        let t = turns(&j);
        assert_eq!(t[0].files[0].1["unavailable"], J::Bool(true));
        assert!(t[0].files[0].1["after"].is_null());
        let o_conflict = restore(&j, "t1", false).unwrap();
        assert_eq!(o_conflict.conflicts, vec![small.to_string_lossy().to_string()]);

        // Capture of an oversized pre-existing file stays marked missing without backing it up.
        {
            let f = std::fs::File::create(&big).unwrap();
            f.set_len(MAX_FILE + 1).unwrap();
        }
        begin(&journal, "t2");
        journal.capture(&big, None);
        let t2 = turns(&j);
        assert_eq!(t2[1].files[0].1["missing"], J::Bool(true));
    }
}
