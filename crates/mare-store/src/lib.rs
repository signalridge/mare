//! Session storage: append-only JSONL. Every entry is one JSON object per line.
//! The tree structure (id / parent) is interpreted by the `session` plugin; the store
//! guarantees durable appends and *strict* reads (SPEC §3.6 part four):
//!
//! * a trailing entry without '\n' is a torn write: readers ignore it, the writer truncates it
//!   before its next append (dsh `storage.ts`);
//! * a '\n'-terminated line that does not parse is corruption: the file is never opened for
//!   writing, migrated or rewritten (pi_agent_rust refuses appends; we don't skip like pi);
//! * readers take no lock: they freeze the end offset when they start and read only complete
//!   lines up to it (Codex `reverse_jsonl_scanner.rs`), with a stat before and after;
//! * one writer, holding a non-blocking flock on the sibling `<session>.lock`, re-checked
//!   against the inode at that path after locking (dsh `lease.ts`); within one process a
//!   session is open at most once (an in-process registry).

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

/// Error marker for a second open of a session this process already has open (SPEC §3.6 part
/// four: in-process registry — the second open is refused, never interleaved).
pub const OPEN_HERE: &str = "session is already open in this process";

/// Error marker for a session file with a '\n'-terminated line that does not parse (SPEC
/// §3.6). The file is left byte-for-byte untouched.
pub const CORRUPT: &str = "session file is corrupt";

/// The lock file of a session: `<session>.jsonl.lock`. Separate from the session file so that
/// rewriting the session (migration: temp file + rename) never invalidates the lock.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

/// The OS lock on a session plus its entry in the in-process registry (removed on drop).
pub struct LockGuard {
    _file: File,
    key: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = OPEN.lock()
            && let Some(set) = g.as_mut()
        {
            set.remove(&self.key);
        }
    }
}

/// Sessions this process has open for writing (keyed by the canonical lock path).
static OPEN: std::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> = std::sync::Mutex::new(None);

/// Identity of an open file: device + inode on Unix; volume serial number + file index on
/// Windows (`GetFileInformationByHandle`; std's `MetadataExt::{volume_serial_number,
/// file_index}` are unstable). Taken from the handle, not the path, so the lock re-check
/// compares what we locked with what the path names now.
fn file_id(f: &File) -> std::io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata()?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid handle owned by `f`; `info` is a properly sized out parameter
        if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((info.dwVolumeSerialNumber as u64, ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        Ok((0, 0))
    }
}

/// The identity of the file at `path` as "dev:ino" (Windows: "volume:index"), for keys that must
/// not depend on how the path is spelled (symlinks, case-insensitive file systems; dsh fs uses
/// the file identity). None when the file doesn't exist.
pub fn file_identity(path: &Path) -> Option<String> {
    path_id(path).ok().map(|(d, i)| format!("{d}:{i}"))
}

/// [`file_id`] of the file currently at `path`.
fn path_id(path: &Path) -> std::io::Result<(u64, u64)> {
    file_id(&File::open(path)?)
}

#[cfg(test)]
thread_local! {
    /// test seam: runs between opening the lock file and locking it (to stage the race the
    /// inode re-check exists for)
    static BETWEEN_OPEN_AND_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Non-blocking exclusive flock on `lp`, then one check that the file at `lp` is still the one
/// locked (a lock names an inode, not a path: unlinked and recreated meanwhile → lock the new
/// one; dsh `lease.ts`). One retry: a lock file that keeps being replaced is an error.
fn lock_file(lp: &Path) -> Result<File> {
    for _ in 0..2 {
        let f = private_file(OpenOptions::new().create(true).truncate(false).read(true).write(true)).open(lp)?;
        #[cfg(test)]
        if let Some(hook) = BETWEEN_OPEN_AND_LOCK.with(|h| h.borrow_mut().take()) {
            hook();
        }
        match f.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!("{LOCKED}: {}", lp.display()),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        if path_id(lp).ok() == Some(file_id(&f)?) {
            return Ok(f);
        }
    }
    anyhow::bail!("{LOCKED}: lock file {} keeps changing", lp.display())
}

/// Session directories are private (SPEC §3.3.1): created 0700 on Unix (existing ones untouched;
/// `mare doctor --fix` tightens those).
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Session and lock files are created 0600 on Unix (SPEC §3.3.1).
fn private_file(o: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Take the session's lock for writing. Order for writers (SPEC §3.6): lock → read / validate →
/// migrate → write. A session this process already has open is refused ([`OPEN_HERE`]).
pub fn lock_session(path: &Path) -> Result<LockGuard> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let lp = lock_path(path);
    let key = dunce::canonicalize(path.parent().unwrap_or(Path::new(".")))
        .map(|d| d.join(lp.file_name().unwrap_or_default()))
        .unwrap_or_else(|_| lp.clone());
    let mut g = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let set = g.get_or_insert_with(Default::default);
    if set.contains(&key) {
        anyhow::bail!("{OPEN_HERE}: {}", path.display());
    }
    let f = lock_file(&lp)?;
    set.insert(key.clone());
    Ok(LockGuard { _file: f, key })
}

/// A resume checkpoint (SPEC §3.6 part four; Kimi minidb `generation-loader.ts` anchor): the
/// session file had its first `len` bytes validated, and had this modification time then.
/// An optimization, not an integrity check: it assumes only mare appends to session files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub len: u64,
    /// modification time when the checkpoint was taken (ns since the epoch): with an unchanged
    /// length it tells an in-place edit apart
    pub mtime_ns: u64,
}

/// What a `stat` says about a file: identity, length and modification time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_ns: u64,
}

/// [`FileStamp`] of the file at `path` now.
pub fn stamp(path: &Path) -> std::io::Result<FileStamp> {
    let f = File::open(path)?;
    let m = f.metadata()?;
    let (dev, ino) = file_id(&f)?;
    let mtime_ns =
        m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    Ok(FileStamp { dev, ino, len: m.len(), mtime_ns })
}

/// Reads per lock-free read: the read and one re-read when the file changed during it.
pub const STABLE_READ_TRIES: usize = 2;

/// Run a lock-free read with a `stat` (inode, length, mtime) before and after it (dsh
/// `readStableJsonlFile`; `storage.ts`: the length may only grow): if anything changed, the
/// result may include a batch the writer is rolling back — read once more. Returns the last
/// result and whether it was stable (unstable: refuse forks, mark read-only views).
pub fn stable_read<T>(path: &Path, mut read: impl FnMut() -> Result<T>) -> Result<(T, bool)> {
    let mut last = None;
    for _ in 0..STABLE_READ_TRIES {
        let before = stamp(path).with_context(|| format!("opening {}", path.display()))?;
        let v = read()?;
        let after = stamp(path).ok();
        if after == Some(before) && !forced_unstable(path) {
            return Ok((v, true));
        }
        last = Some(v);
    }
    Ok((last.expect("STABLE_READ_TRIES > 0"), false))
}

/// Test seam (debug builds only; release ignores it): `MARE_TEST_UNSTABLE_READ=<file name>`
/// makes every read of that file look like it changed mid-read, so "still being written" paths
/// are tested deterministically instead of racing a real writer.
fn forced_unstable(path: &Path) -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var_os("MARE_TEST_UNSTABLE_READ")
            .is_some_and(|n| !n.is_empty() && path.file_name() == Some(n.as_os_str()))
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = path;
        false
    }
}

/// How a writer's open validated the file (observable for tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenStats {
    /// byte offset the strict scan started from: the checkpoint length when the checkpoint
    /// matched, 0 for a full scan
    pub scanned_from: u64,
    /// a checkpoint was given but did not match (file changed outside mare)
    pub checkpoint_mismatch: bool,
    /// bytes of a torn final write found (truncated before the next append)
    pub torn_bytes: u64,
}

/// Tests that fork child processes and tests that assert on flock state must not overlap: a
/// forked child holds copies of every fd (close-on-exec only closes them at exec).
#[cfg(test)]
pub(crate) static FORK_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
thread_local! {
    /// test seam: the next fsync on this thread fails (per thread: tests run concurrently)
    pub(crate) static FAIL_NEXT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct SessionFile {
    path: PathBuf,
    file: File,
    _lock: LockGuard,
    /// written but not yet fsynced (made durable at the next semantic boundary / flush)
    dirty: bool,
    /// a failed write could not be rolled back: no further appends until reopened
    poisoned: bool,
    /// a torn final write starts here; cut before the next append (dsh `storage.ts`)
    torn_at: Option<u64>,
    /// bytes of complete lines (where a failed batch is truncated back to)
    len: u64,
    stats: OpenStats,
}

/// Parse one complete line; None when it isn't a JSON value.
pub(crate) fn parse_line(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(line).ok()
}

/// Strict validation of `data[start..]` (`start` is at a line boundary): every '\n'-terminated
/// line must parse; bytes after the last '\n' are a torn write. Uses `IgnoredAny`, so it costs
/// a fast scan, not a full decode. Returns the length up to and including the last '\n'.
fn scan_bytes(data: &[u8], start: usize, path: &Path) -> Result<u64> {
    use serde::de::IgnoredAny;
    let mut offset = start;
    let mut line_no = data[..start].iter().filter(|&&b| b == b'\n').count();
    while let Some(i) = data[offset..].iter().position(|&b| b == b'\n') {
        line_no += 1;
        let line = &data[offset..offset + i];
        let blank = line.iter().all(|b| b.is_ascii_whitespace());
        if !blank && serde_json::from_slice::<IgnoredAny>(line).is_err() {
            anyhow::bail!("{CORRUPT}: line {line_no} of {} does not parse", path.display());
        }
        offset += i + 1;
    }
    Ok(offset as u64)
}

/// One validation pass for [`SessionFile::open_with`]: from the checkpoint when its anchor holds
/// (reading only what follows it), otherwise the whole file. Returns (complete length, start of
/// a torn tail, stats).
fn validate(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<(u64, Option<u64>, OpenStats)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut stats = OpenStats::default();
    let now = stamp(path)?;
    if let Some(c) = checkpoint {
        let k = c.len;
        // the anchor: not shorter, and — at the same length — not modified since (an in-place
        // edit keeps the length but moves the mtime); growing is the normal case (appends)
        if k > 0 && now.len >= k && (now.len > k || now.mtime_ns == c.mtime_ns) {
            let mut f = File::open(path)?;
            let mut last = [0u8; 1];
            f.seek(SeekFrom::Start(k - 1))?;
            f.read_exact(&mut last)?;
            if last[0] == b'\n' {
                let mut rest = Vec::new();
                f.read_to_end(&mut rest)?;
                let complete = scan_bytes(&rest, 0, path)?;
                stats.scanned_from = k;
                let len = k + complete;
                let torn = (complete as usize) < rest.len();
                if torn {
                    stats.torn_bytes = rest.len() as u64 - complete;
                }
                return Ok((len, torn.then_some(len), stats));
            }
        }
        stats.checkpoint_mismatch = true;
    }
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let len = scan_bytes(&data, 0, path)?;
    let torn = (len as usize) < data.len();
    if torn {
        stats.torn_bytes = data.len() as u64 - len;
    }
    Ok((len, torn.then_some(len), stats))
}

impl SessionFile {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    /// Open a session for writing: lock first, then validate strictly, migrate an old format —
    /// all under the lock (SPEC §3.6). A corrupt file ([`CORRUPT`]), one locked elsewhere
    /// ([`LOCKED`]) or already open in this process ([`OPEN_HERE`]) is refused and left
    /// untouched; a torn final write is cut before the first append. With the session's last
    /// checkpoint (length + mtime), only the bytes after it are validated when it still holds;
    /// otherwise the whole file is, before anything can be written. The file is stat'ed before
    /// and after reading and read once more if it changed meanwhile.
    pub fn open_with(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<Self> {
        let lock = lock_session(path)?;
        let mut stats = OpenStats::default();
        let (mut len, mut torn_at) = (0u64, None);
        if path.exists() {
            let (v, stable) = stable_read(path, || validate(path, checkpoint))?;
            if !stable {
                anyhow::bail!("session file {} keeps changing while it is opened; try again", path.display());
            }
            (len, torn_at, stats) = v;
            if migrate(path)? {
                // rewritten whole (the strict parse dropped any torn tail); checkpoints of the
                // old bytes no longer apply
                len = std::fs::metadata(path)?.len();
                torn_at = None;
            }
        }
        let file = private_file(OpenOptions::new().create(true).read(true).append(true))
            .open(path)
            .with_context(|| format!("opening session {}", path.display()))?;
        Ok(Self { path: path.to_path_buf(), file, _lock: lock, dirty: false, poisoned: false, torn_at, len, stats })
    }

    /// How this open validated the file.
    pub fn stats(&self) -> OpenStats {
        self.stats
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A resume checkpoint of everything written so far (fsyncs pending writes first). `None`
    /// after a failed write that could not be rolled back, or when the file's length isn't what
    /// this handle wrote. The caller records it in the session index.
    pub fn checkpoint(&mut self) -> Result<Option<Checkpoint>> {
        if self.poisoned || self.torn_at.is_some() {
            return Ok(None);
        }
        self.flush()?;
        let st = stamp(&self.path)?;
        if st.len != self.len {
            return Ok(None); // something else touched the file: no anchor to vouch for
        }
        Ok(Some(Checkpoint { len: self.len, mtime_ns: st.mtime_ns }))
    }

    fn sync(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if FAIL_NEXT_SYNC.with(|f| f.replace(false)) {
            return Err(std::io::Error::other("injected fsync failure"));
        }
        self.file.sync_data()
    }

    /// Append one entry. See [`append_batch`](Self::append_batch).
    pub fn append(&mut self, entry: &Value, sync: bool) -> Result<()> {
        self.append_batch(std::slice::from_ref(entry), sync)
    }

    /// Append entries as one write. With `sync`, fsync now — the semantic boundaries of SPEC
    /// §3.6 (before a model call, before a side-effecting tool, at each step start); without, a
    /// plain O_APPEND write, marked dirty until the next sync / [`flush`](Self::flush). If the write
    /// or its fsync fails, the file is truncated back to its length before the batch (dsh
    /// `index.ts` appendLines) and the error returned; if even that fails, the file refuses
    /// further appends until reopened.
    pub fn append_batch(&mut self, entries: &[Value], sync: bool) -> Result<()> {
        if self.poisoned {
            anyhow::bail!("session file has a partial write that could not be rolled back; reopen it");
        }
        if let Some(at) = self.torn_at {
            // cut the half-written line of an earlier crash before anything lands after it
            self.file.set_len(at)?;
            self.sync()?;
            self.torn_at = None;
        }
        let mut buf = String::new();
        for e in entries {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        let before = self.len;
        let res = self.file.write_all(buf.as_bytes()).and_then(|_| if sync { self.sync() } else { Ok(()) });
        if let Err(e) = res {
            if self.file.set_len(before).and_then(|_| self.file.sync_data()).is_err() {
                self.poisoned = true;
            }
            return Err(e.into());
        }
        self.len += buf.len() as u64;
        if sync {
            self.dirty = false;
        } else if !entries.is_empty() {
            self.dirty = true;
        }
        Ok(())
    }

    /// fsync pending writes. Returns whether anything was flushed. On
    /// failure the writes stay in place and `dirty`, so the next flush retries them.
    pub fn flush(&mut self) -> Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.sync()?;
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

/// The file's bytes as of now (end offset frozen), cut after the last '\n': an unterminated
/// final entry is still being written or torn, and never counts (Codex frozen tail).
fn frozen_complete(path: &Path) -> Result<Vec<u8>> {
    let mut data = std::fs::read(path).with_context(|| format!("opening {}", path.display()))?;
    let end = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    data.truncate(end);
    Ok(data)
}

/// Strict parse of the complete lines: any line that does not parse is [`CORRUPT`].
fn parse_lines(path: &Path) -> Result<Vec<Value>> {
    let data = frozen_complete(path)?;
    let mut out = Vec::new();
    for (i, line) in data.split(|&b| b == b'\n').enumerate() {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match parse_line(line) {
            Some(v) => out.push(v),
            None => anyhow::bail!("{CORRUPT}: line {} of {} does not parse", i + 1, path.display()),
        }
    }
    Ok(out)
}

/// Read-only view of a damaged file: every parseable entry, plus how many lines were skipped and
/// how many entries come before the first bad line (`intact`). Never silently lenient: callers
/// show the skipped count, and a fork copies only the `intact` prefix (SPEC §3.6 part four).
pub fn read_entries_lenient(path: &Path) -> Result<(Vec<Value>, usize, usize)> {
    let data = frozen_complete(path)?;
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut intact = None;
    for line in data.split(|&b| b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match parse_line(line) {
            Some(v) => out.push(v),
            None => {
                skipped += 1;
                intact.get_or_insert(out.len());
            }
        }
    }
    let intact = intact.unwrap_or(out.len());
    Ok((out, skipped, intact))
}

/// `<session>.v<N>.bak`: the copy of a session kept by its last format migration (from version N).
fn backup_path(path: &Path, v: u64) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".v{v}.bak"));
    PathBuf::from(s)
}

/// The migration backups of a session (`<session>.v<N>.bak`).
fn backups(path: &Path) -> Vec<PathBuf> {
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
    out
}

fn migrate_entries(entries: &mut Vec<Value>) -> u64 {
    let from = header_version(entries);
    if from < CURRENT_VERSION {
        for m in &MIGRATIONS[(from as usize - 1).min(MIGRATIONS.len())..] {
            m(entries);
        }
        if let Some(h) = entries.first_mut().filter(|h| h.get("type").and_then(|t| t.as_str()) == Some("session")) {
            h["version"] = Value::from(CURRENT_VERSION);
        }
    }
    from
}

/// Upgrade an old-format session in place, for writers holding the lock (SPEC §3.6 part four):
/// keep the original as `<session>.v<N>.bak` (only the latest backup is kept), write the migrated
/// entries to a temp file, fsync, rename over the session, fsync the directory. Returns whether
/// the file was migrated. Read-only access never migrates (old formats upgrade in memory).
pub fn migrate(path: &Path) -> Result<bool> {
    // fast path: only a session header with an older version migrates
    match read_header(path) {
        Some(h)
            if h.get("type").and_then(Value::as_str) == Some("session")
                && header_version(std::slice::from_ref(&h)) < CURRENT_VERSION => {}
        _ => return Ok(false),
    }
    let mut entries = parse_lines(path)?;
    let from = migrate_entries(&mut entries);
    if from >= CURRENT_VERSION {
        return Ok(false);
    }
    for old in backups(path) {
        let _ = std::fs::remove_file(old);
    }
    std::fs::copy(path, backup_path(path, from)).with_context(|| format!("backing up {}", path.display()))?;
    let tmp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    let written = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        for e in &entries {
            let mut line = serde_json::to_string(e)?;
            line.push('\n');
            f.write_all(line.as_bytes())?;
        }
        f.sync_all()?;
        parse_lines(&tmp)?; // the replacement must read back before it replaces anything
        mare_shared::paths::replace_durable(&tmp, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    Ok(true)
}

/// Read all entries, strictly (an unterminated final entry is ignored; any other bad line is
/// [`CORRUPT`]). Read-only and lock-free: never migrates or rewrites the file — old formats
/// are upgraded in memory only.
pub fn read_entries(path: &Path) -> Result<Vec<Value>> {
    let mut e = parse_lines(path)?;
    migrate_entries(&mut e);
    Ok(e)
}

/// [`read_entries`] with a stat before and after ([`stable_read`]): `false` when the file still
/// changed on the re-read — mark a read-only view "unstable", never fork from it.
pub fn read_entries_stable(path: &Path) -> Result<(Vec<Value>, bool)> {
    let (mut e, stable) = stable_read(path, || parse_lines(path))?;
    migrate_entries(&mut e);
    Ok((e, stable))
}

/// [`read_entries_lenient`] with a stat before and after: `(entries, skipped, intact, stable)`.
pub fn read_entries_lenient_stable(path: &Path) -> Result<(Vec<Value>, usize, usize, bool)> {
    let ((e, s, i), stable) = stable_read(path, || read_entries_lenient(path))?;
    Ok((e, s, i, stable))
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
        let mut a = SessionFile::open(&p).unwrap();
        // a second open in the same process is refused (in-process registry), never interleaved
        let err = SessionFile::open(&p).err().expect("second open refused").to_string();
        assert!(err.contains(OPEN_HERE), "{err}");
        a.append(&json!({"type":"message","id":"a"}), true).unwrap();
        drop(a);
        // once closed, it can be opened again
        drop(SessionFile::open(&p).unwrap());
        // another holder (stands in for another process): opening fails with LOCKED
        let other = std::fs::File::open(lock_path(&p)).unwrap();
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

    const V1: &str = "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"m\"}\n";

    #[test]
    fn migration_keeps_a_backup_and_rewrites_the_session_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.jsonl");
        std::fs::write(&p, V1).unwrap();
        let mut f = SessionFile::open(&p).unwrap(); // writers migrate (under the lock)
        assert_eq!(f.path(), p.as_path(), "same file");
        f.append(&json!({"type":"message","id":"m2"}), true).unwrap();
        drop(f);
        assert_eq!(std::fs::read_to_string(dir.path().join("old.jsonl.v1.bak")).unwrap(), V1, "backup of the original");
        let back = read_entries(&p).unwrap();
        assert_eq!(back[0]["version"], CURRENT_VERSION);
        assert_eq!(back.len(), 3);
        assert_eq!(list_sessions(dir.path()).len(), 1, "the backup isn't a session");
        assert_eq!(session_files(&p).len(), 3, "session, lock and backup are deleted together");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp"))
        );
    }

    #[test]
    fn read_only_access_to_an_old_format_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.jsonl");
        std::fs::write(&p, V1).unwrap();
        let back = read_entries(&p).unwrap();
        assert_eq!(back[0]["version"], CURRENT_VERSION, "migrated in memory");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("old.jsonl")], "no file written");
    }

    const SESSION: &str = "{\"type\":\"session\",\"id\":\"s\",\"version\":2}\n";

    #[cfg(unix)]
    #[test]
    fn session_dirs_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("proj/s.jsonl");
        let mut f = SessionFile::open(&p).unwrap();
        f.append(&json!({"type":"session","id":"s","version":CURRENT_VERSION}), true).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("proj")), 0o700);
        assert_eq!(mode(&p), 0o600);
        assert_eq!(mode(&lock_path(&p)), 0o600);
    }

    #[test]
    fn lenient_read_reports_skipped_lines_and_the_intact_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        std::fs::write(&p, "{\"id\":\"a\"}\n{\"id\":\"b\"}\nnot json\n{\"id\":\"c\"}\n").unwrap();
        let (entries, skipped, intact) = read_entries_lenient(&p).unwrap();
        // the view shows everything readable and says how much was skipped; a fork copies only
        // what precedes the first bad line
        assert_eq!((entries.len(), skipped, intact), (3, 1, 2));
    }

    #[test]
    fn corrupt_middle_line_is_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let body = format!(
            "{SESSION}{{\"type\":\"message\",\"id\":\"m1\"}}\nnot json\n{{\"type\":\"message\",\"id\":\"m2\"}}\n"
        );
        std::fs::write(&p, &body).unwrap();
        let err = SessionFile::open(&p).err().expect("not opened writable").to_string();
        assert!(err.contains(CORRUPT) && err.contains("line 3"), "{err}");
        assert!(read_entries(&p).unwrap_err().to_string().contains(CORRUPT));
        assert!(reverse::read_from_compaction(&p).err().unwrap().to_string().contains(CORRUPT));
        // the read-only view still shows what parses, and says how much it skipped
        let (entries, skipped, _) = read_entries_lenient(&p).unwrap();
        assert_eq!((entries.len(), skipped), (3, 1));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "bytes unchanged");
    }

    #[test]
    fn torn_tail_is_ignored_by_readers_and_cut_before_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        // an unterminated final entry is torn even when it happens to parse
        for tail in ["{\"type\":\"mess", "{\"type\":\"message\",\"id\":\"half\"}"] {
            let body = format!("{SESSION}{{\"type\":\"message\",\"id\":\"m1\"}}\n{tail}");
            std::fs::write(&p, &body).unwrap();
            assert_eq!(read_entries(&p).unwrap().len(), 2, "torn final entry not counted");
            assert_eq!(reverse::read_from_compaction(&p).unwrap().entries.len(), 2);
            let mut f = SessionFile::open(&p).unwrap();
            assert_eq!(f.stats().torn_bytes, tail.len() as u64);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "opening alone changes nothing");
            f.append(&json!({"type":"message","id":"m2"}), true).unwrap();
            drop(f);
            let back = read_entries(&p).unwrap();
            assert_eq!(back.iter().map(|e| e["id"].as_str().unwrap()).collect::<Vec<_>>(), ["s", "m1", "m2"]);
        }
    }

    #[test]
    fn migration_under_the_lock_keeps_the_lock_valid() {
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.jsonl");
        std::fs::write(&p, "{\"type\":\"session\",\"id\":\"s\"}\n").unwrap();
        let f = SessionFile::open(&p).unwrap(); // migrates: temp file + rename over the session
        assert_eq!(read_header(&p).unwrap()["version"], CURRENT_VERSION);
        // the lock lives on <session>.lock, so the rename did not drop it
        let other = File::open(lock_path(&p)).unwrap();
        assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(f);
        other.try_lock().unwrap();
    }

    #[test]
    fn reads_never_modify_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("old.jsonl");
        // an old format, a torn tail: a writer would migrate and repair — readers must not
        let body = "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"m\"}\n{\"ty";
        std::fs::write(&p, body).unwrap();
        read_entries(&p).unwrap();
        read_entries_lenient(&p).unwrap();
        reverse::read_from_compaction(&p).unwrap();
        reverse::read_tail(&p, 5).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
        assert!(!dir.path().join("old.jsonl.v1.bak").exists(), "no migration backup from a read");
    }

    /// Child half of `one_writer_across_processes`: open the session, report, hold it a while.
    #[test]
    fn session_writer_child() {
        let Ok(path) = std::env::var("MARE_SESSION_CHILD") else { return };
        match SessionFile::open(Path::new(&path)) {
            Ok(mut f) => {
                f.append(&json!({"type":"message","id":std::process::id().to_string()}), true).unwrap();
                println!("RESULT writer");
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
            Err(e) if e.to_string().contains(LOCKED) => println!("RESULT locked"),
            Err(e) => println!("RESULT error {e}"),
        }
    }

    #[test]
    fn one_writer_across_processes() {
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var("MARE_SESSION_CHILD").is_ok() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        // an old-format file: whoever wins also migrates (rename) — the loser must still be refused
        std::fs::write(&p, "{\"type\":\"session\",\"id\":\"s\"}\n").unwrap();
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..2)
            .map(|_| {
                std::process::Command::new(&exe)
                    .args(["--exact", "tests::session_writer_child", "--test-threads=1", "--nocapture"])
                    .env("MARE_SESSION_CHILD", &p)
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let results: Vec<String> = children
            .into_iter()
            .map(|c| {
                let out = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap();
                out.lines().find_map(|l| l.split_once("RESULT ").map(|(_, r)| r.trim().to_string())).unwrap_or_default()
            })
            .collect();
        let writers = results.iter().filter(|r| *r == "writer").count();
        let locked = results.iter().filter(|r| *r == "locked").count();
        assert_eq!((writers, locked), (1, 1), "{results:?}");
        assert_eq!(read_entries(&p).unwrap().len(), 2, "exactly one writer appended");
    }

    /// Child half of `reader_freezes_the_end_and_skips_an_entry_still_being_written`: the
    /// writer, mid-way through writing an entry, finishes it when told to (stdin).
    #[test]
    fn half_written_child() {
        let Ok(path) = std::env::var("MARE_HALF_CHILD") else { return };
        let mut f = SessionFile::open(Path::new(&path)).unwrap();
        f.append_batch(&[json!({"type":"message","id":"m0"}), json!({"type":"message","id":"m1"})], true).unwrap();
        // an entry in flight: the first half reached the file, the rest hasn't yet
        let mut raw = OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(b"{\"type\":\"message\",").unwrap();
        println!("MARK half");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        raw.write_all(b"\"id\":\"m2\"}\n").unwrap();
        raw.sync_data().unwrap();
        println!("MARK done");
        line.clear();
        std::io::stdin().read_line(&mut line).unwrap();
        drop(f);
    }

    #[test]
    fn reader_freezes_the_end_and_skips_an_entry_still_being_written() {
        use std::io::BufRead;
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var("MARE_HALF_CHILD").is_ok() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::half_written_child", "--test-threads=1", "--nocapture"])
            .env("MARE_HALF_CHILD", &p)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut stdin = child.stdin.take().unwrap();
        let wait_for = |out: &mut std::io::BufReader<std::process::ChildStdout>, mark: &str| {
            let mut line = String::new();
            while out.read_line(&mut line).unwrap() > 0 {
                if line.contains(mark) {
                    return;
                }
                line.clear();
            }
            panic!("child ended before {mark}");
        };
        let ids = |v: Vec<Value>| v.iter().map(|e| e["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        wait_for(&mut out, "MARK half");
        let before = std::fs::read(&p).unwrap();
        // lock-free readers while the writer holds the lock: only complete entries count
        assert_eq!(ids(read_entries(&p).unwrap()), ["m0", "m1"]);
        assert_eq!(ids(reverse::read_from_compaction(&p).unwrap().entries), ["m0", "m1"]);
        assert_eq!(ids(read_entries_lenient(&p).unwrap().0), ["m0", "m1"]);
        assert_eq!(std::fs::read(&p).unwrap(), before, "readers never touch the file");
        // a reverse scan freezes its end when it starts: later appends are not seen
        let mut frozen = reverse::ReverseLines::open(&p).unwrap();
        writeln!(stdin, "finish").unwrap();
        wait_for(&mut out, "MARK done");
        assert!(frozen.all(|l| !String::from_utf8_lossy(&l).contains("m2")));
        assert_eq!(ids(read_entries(&p).unwrap()), ["m0", "m1", "m2"]);
        writeln!(stdin, "exit").unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn lock_is_retried_when_the_lock_file_was_replaced_before_locking() {
        let _serial = crate::FORK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let lp = lock_path(&p);
        std::fs::write(&lp, "").unwrap();
        // between our open and our flock, someone unlinks the lock file, recreates it and holds
        // the new one: our flock on the old inode succeeds, but the re-check must catch it
        let held = std::rc::Rc::new(std::cell::RefCell::new(None));
        let h2 = held.clone();
        let lp2 = lp.clone();
        BETWEEN_OPEN_AND_LOCK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&lp2).unwrap();
                let f = OpenOptions::new().create(true).truncate(false).write(true).open(&lp2).unwrap();
                f.try_lock().unwrap();
                *h2.borrow_mut() = Some(f);
            }));
        });
        let err = SessionFile::open(&p).err().expect("the live lock file is held").to_string();
        assert!(err.contains(LOCKED), "{err}");
        drop(held.borrow_mut().take());
        SessionFile::open(&p).unwrap();
    }

    #[test]
    fn failed_batch_is_truncated_back_to_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let mut f = SessionFile::open(&p).unwrap();
        f.append(&json!({"type":"session","id":"s","version":2}), true).unwrap();
        let before = std::fs::read(&p).unwrap();
        FAIL_NEXT_SYNC.with(|f| f.set(true));
        let batch = [json!({"type":"message","id":"a"}), json!({"type":"message","id":"b"})];
        assert!(f.append_batch(&batch, true).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), before, "the failed batch left nothing behind");
        // the writer's bookkeeping matches the file: retrying the batch gives a consistent file
        f.append_batch(&batch, true).unwrap();
        let c = f.checkpoint().unwrap().unwrap();
        drop(f);
        assert_eq!(read_entries(&p).unwrap().len(), 3);
        // a fresh full open agrees on the anchor
        assert_eq!(SessionFile::open(&p).unwrap().checkpoint().unwrap().unwrap(), c);
    }

    fn checkpointed(dir: &Path) -> (PathBuf, Checkpoint) {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("s.jsonl");
        std::fs::write(&p, SESSION).unwrap();
        let mut f = SessionFile::open(&p).unwrap();
        for i in 0..3 {
            f.append(&json!({"type":"message","id":format!("m{i}"),"text":"hello"}), false).unwrap();
        }
        let c = f.checkpoint().unwrap().unwrap();
        assert_eq!(c.len, std::fs::metadata(&p).unwrap().len());
        (p, c)
    }

    #[test]
    fn matching_checkpoint_validates_only_what_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let (p, c) = checkpointed(dir.path());
        // appended after the checkpoint (e.g. by a run that later crashed)
        OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"type\":\"leaf\"}\n").unwrap();
        let mut f = SessionFile::open_with(&p, Some(&c)).unwrap();
        // only length + mtime were compared: nothing before the checkpoint was read
        assert_eq!((f.stats().scanned_from, f.stats().checkpoint_mismatch), (c.len, false));
        let c2 = f.checkpoint().unwrap().unwrap();
        drop(f);
        assert_eq!(c2.len, std::fs::metadata(&p).unwrap().len());
    }

    #[test]
    fn checkpoint_mismatch_forces_a_full_scan_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        // edited outside mare, same length: the mtime moved → full scan (still valid JSON, so it
        // opens; content integrity of valid JSON is out of scope — SPEC §3.6 part four)
        let (p, c) = checkpointed(&dir.path().join("edit"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let body = std::fs::read_to_string(&p).unwrap().replacen("hello", "HELLO", 1);
        std::fs::write(&p, &body).unwrap();
        let f = SessionFile::open_with(&p, Some(&c)).unwrap();
        assert_eq!((f.stats().scanned_from, f.stats().checkpoint_mismatch), (0, true));
        drop(f);
        // shorter than the checkpoint, with a bad line in the old prefix: caught by the full scan
        let (p, c) = checkpointed(&dir.path().join("bad"));
        let body = std::fs::read_to_string(&p).unwrap().replacen("{\"type\":\"message\"", "{oops", 1);
        std::fs::write(&p, &body).unwrap();
        let err = SessionFile::open_with(&p, Some(&c)).err().unwrap().to_string();
        assert!(err.contains(CORRUPT), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "left untouched");
    }

    #[test]
    fn readers_retry_while_the_file_changes_and_report_instability() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        std::fs::write(&p, SESSION).unwrap();
        let grow =
            |p: &Path| OpenOptions::new().append(true).open(p).unwrap().write_all(b"{\"type\":\"leaf\"}\n").unwrap();
        // changed during the first read only (a batch landing): read again, then stable
        let mut calls = 0;
        let (_, stable) = stable_read(&p, || {
            calls += 1;
            if calls == 1 {
                grow(&p);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((calls, stable), (2, true));
        // shrinking during the read (a writer rolling back its failed batch) also re-reads
        let len = std::fs::metadata(&p).unwrap().len();
        let mut calls = 0;
        let (_, stable) = stable_read(&p, || {
            calls += 1;
            if calls == 1 {
                OpenOptions::new().write(true).open(&p).unwrap().set_len(len - 16).unwrap();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((calls, stable), (2, true));
        // changing on every try: give up after STABLE_READ_TRIES, marked unstable
        let mut calls = 0;
        let (_, stable) = stable_read(&p, || {
            calls += 1;
            grow(&p);
            Ok(())
        })
        .unwrap();
        assert_eq!((calls, stable), (STABLE_READ_TRIES, false));
        assert!(read_entries_stable(&p).unwrap().1, "quiet file: stable");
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
        assert!(!super::migrate(&p).unwrap());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "file untouched");
    }
}
