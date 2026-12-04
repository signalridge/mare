//! Background cold compression of inactive session JSONL logs (`.jsonl` -> `.jsonl.gz`).
//!
//! Design invariants:
//! - Lossless compression only; never deletes session data.
//! - Compresses plain `.jsonl` files untouched for at least `min_age` (default 7 days).
//! - Throttles sweeps with a private run marker (`compression.lock`, default 6 h interval) and
//!   cleans up stale temp files.
//! - Runs at most `max_concurrent_jobs` (default 2) compression jobs concurrently.
//! - Encodes to a private temp file in the same directory, verifies byte-for-byte decompression
//!   integrity, acquires the session lock, rechecks source file metadata, atomically publishes
//!   without clobbering, syncs the parent directory, and only then removes the original `.jsonl`.
//! - Opening a compressed session for writing transparently materializes it back to `.jsonl`
//!   under the session lock.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

/// Default age threshold before a cold session log is eligible for compression (7 days).
pub const DEFAULT_MIN_AGE_DAYS: u64 = 7;
/// Default age threshold as a [`Duration`] (7 days).
pub const DEFAULT_MIN_AGE: Duration = Duration::from_secs(DEFAULT_MIN_AGE_DAYS * 24 * 60 * 60);
/// Minimum interval between background sweeps across processes (6 hours).
pub const RUN_MARKER_STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
/// Age after which orphaned temporary compression files are cleaned up (6 hours).
pub const TEMP_FILE_STALE_AFTER: Duration = RUN_MARKER_STALE_AFTER;
/// Maximum concurrent compression jobs during one sweep.
pub const MAX_CONCURRENT_JOBS: usize = 2;

/// Suffix added to compressed session logs.
pub const COMPRESSED_SUFFIX: &str = ".gz";
const RUN_MARKER_FILE_NAME: &str = "compression.lock";
pub(crate) const COMPRESS_TEMP_PREFIX: &str = ".mare-compress-";
pub(crate) const DECOMPRESS_TEMP_PREFIX: &str = ".mare-decompress-";
pub(crate) const TEMP_SUFFIX: &str = ".tmp";
const IO_BUF_SIZE: usize = 64 * 1024;

fn session_temp_tag(plain_path: &Path) -> String {
    let name = plain_path.file_name().and_then(OsStr::to_str).unwrap_or("");
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}-")
}

pub(crate) fn session_temp_prefix(base: &str, plain_path: &Path) -> String {
    format!("{base}{}", session_temp_tag(plain_path))
}

/// Session-scoped temp files left behind by interrupted compression or materialization.
pub(crate) fn session_temp_files(plain_path: &Path) -> Vec<PathBuf> {
    let parent = plain_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let c_prefix = session_temp_prefix(COMPRESS_TEMP_PREFIX, plain_path);
    let d_prefix = session_temp_prefix(DECOMPRESS_TEMP_PREFIX, plain_path);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.file_name().and_then(OsStr::to_str).is_some_and(|name| {
            name.ends_with(TEMP_SUFFIX) && (name.starts_with(&c_prefix) || name.starts_with(&d_prefix))
        }) {
            out.push(path);
        }
    }
    out
}

#[cfg(test)]
type PathHook = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs after encoding and setting metadata on the temp `.jsonl.gz`, right before verification.
    pub(crate) static BEFORE_VERIFY: std::cell::RefCell<Option<PathHook>> = const { std::cell::RefCell::new(None) };
    /// Runs after acquiring the session lock and verifying, right before publishing `.jsonl.gz`.
    pub(crate) static BEFORE_PUBLISH: std::cell::RefCell<Option<PathHook>> = const { std::cell::RefCell::new(None) };
}

/// Configuration for a cold-log compression sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionConfig {
    /// Minimum time since last modification before a plain `.jsonl` file is compressed.
    pub min_age: Duration,
    /// Minimum interval between sweeps enforced via the run marker.
    pub run_interval: Duration,
    /// Maximum concurrent compression jobs (clamped to at least 1).
    pub max_concurrent_jobs: usize,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            min_age: DEFAULT_MIN_AGE,
            run_interval: RUN_MARKER_STALE_AFTER,
            max_concurrent_jobs: MAX_CONCURRENT_JOBS,
        }
    }
}

/// Outcome of attempting to compress one session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionOutcome {
    Compressed,
    SkippedNotCold,
    SkippedBusy,
    SkippedChanged,
    SkippedAlreadyCompressed,
    SkippedInvalid,
}

/// Summary of a cold-log compression sweep.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CompressionStats {
    pub scanned: usize,
    pub compressed: usize,
    pub skipped_not_cold: usize,
    pub skipped_busy: usize,
    pub skipped_changed: usize,
    pub skipped_already_compressed: usize,
    pub skipped_invalid: usize,
    pub failed: usize,
    pub skipped_throttled: bool,
}

/// True when `path` ends with `.jsonl.gz`.
pub fn is_compressed_path(path: &Path) -> bool {
    path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.ends_with(".jsonl.gz"))
}

/// True when `path` ends with `.jsonl`.
pub fn is_plain_session_path(path: &Path) -> bool {
    path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.ends_with(".jsonl"))
}

/// True when `path` is either a plain `.jsonl` or compressed `.jsonl.gz` session file.
pub fn is_session_path(path: &Path) -> bool {
    is_plain_session_path(path) || is_compressed_path(path)
}

/// Returns the canonical plain `.jsonl` path for either a `.jsonl` or `.jsonl.gz` path.
/// Non-`.jsonl.gz` paths are returned unchanged.
pub fn plain_path(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return path.to_path_buf();
    };
    let Some(plain_name) = name.strip_suffix(COMPRESSED_SUFFIX).filter(|p| p.ends_with(".jsonl")) else {
        return path.to_path_buf();
    };
    path.with_file_name(plain_name)
}

/// Returns the compressed `.jsonl.gz` path for a plain or compressed session path.
pub fn compressed_path(path: &Path) -> PathBuf {
    if is_compressed_path(path) {
        return path.to_path_buf();
    }
    let mut os = path.as_os_str().to_os_string();
    os.push(COMPRESSED_SUFFIX);
    PathBuf::from(os)
}

/// True when `path` is a `.jsonl.gz` file shadowed by an existing plain `.jsonl` sibling.
pub fn should_skip_compressed_sibling(path: &Path) -> bool {
    is_compressed_path(path) && plain_path(path).exists()
}

/// Resolves an existing on-disk path for a session, preferring plain `.jsonl` over `.jsonl.gz`.
pub fn resolve_existing_path(path: &Path) -> Option<PathBuf> {
    if is_session_path(path) {
        let plain = plain_path(path);
        if plain.is_file() {
            return Some(plain);
        }
        let gz = compressed_path(&plain);
        if gz.is_file() {
            return Some(gz);
        }
        return None;
    }
    path.is_file().then(|| path.to_path_buf())
}

/// For read paths: use `path` directly when present (preserving symlink/FIFO checks and test
/// fixtures), falling back to the sibling representation only when `path` is `NotFound`.
pub(crate) fn resolve_read_path(path: &Path) -> Cow<'_, Path> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Cow::Borrowed(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            resolve_existing_path(path).map_or(Cow::Borrowed(path), Cow::Owned)
        }
        Err(_) => Cow::Borrowed(path),
    }
}

pub(crate) const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REOPEN_HEADER_LINE_BYTES: usize = crate::bounded::MAX_BYTES as usize;

/// Read the first line (session header) from an open handle up to `max_bytes`, transparently
/// gunzipping `.jsonl.gz`.
pub(crate) fn read_header_from_file_bounded(file: &mut File, is_gzip: bool, max_bytes: usize) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    let limit = (max_bytes.saturating_add(1)) as u64;
    if is_gzip {
        let decoder = GzDecoder::new(file.take(crate::bounded::MAX_BYTES));
        BufReader::new(decoder.take(limit)).read_until(b'\n', &mut buf)?;
    } else {
        BufReader::new(file.take(limit)).read_until(b'\n', &mut buf)?;
    }
    if buf.len() > max_bytes {
        let message = if max_bytes == MAX_HEADER_LINE_BYTES {
            "session header exceeds 64 KiB limit".to_string()
        } else {
            format!("session header exceeds {max_bytes} byte limit")
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Read the first line (session header) from an open handle, transparently gunzipping `.jsonl.gz`.
#[cfg(test)]
pub(crate) fn read_header_from_file(file: &mut File, is_gzip: bool) -> io::Result<String> {
    read_header_from_file_bounded(file, is_gzip, MAX_HEADER_LINE_BYTES)
}

/// Stream complete `\n`-terminated lines from a gzip-compressed session file handle up to `end`
/// compressed bytes, verifying the gzip trailer on EOF. Returns `(complete_bytes, total_bytes)`
/// in the decompressed stream.
pub(crate) fn stream_gzip_lines_held(
    file: &mut File,
    path: &Path,
    end: u64,
    mut f: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<(u64, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut r = BufReader::with_capacity(IO_BUF_SIZE, GzDecoder::new(file.take(end)));
    let mut line = Vec::new();
    let (mut complete, mut total, mut line_no) = (0u64, 0u64, 0usize);
    loop {
        line.clear();
        let n = r
            .read_until(b'\n', &mut line)
            .with_context(|| format!("{}: failed to decompress {}", crate::CORRUPT, path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if line.last() != Some(&b'\n') {
            // Confirm gzip trailer integrity by reading to EOF before stopping on a torn tail.
            let mut trailer = [0u8; 16];
            let extra = r
                .read(&mut trailer)
                .with_context(|| format!("{}: failed to decompress {}", crate::CORRUPT, path.display()))?;
            if extra != 0 {
                anyhow::bail!("{}: unexpected trailing data in {}", crate::CORRUPT, path.display());
            }
            break;
        }
        line_no += 1;
        f(line_no, &line[..n - 1])?;
        complete += n as u64;
    }
    Ok((complete, total))
}

/// Materialize a compressed `.jsonl.gz` session back to plain `.jsonl` for writing.
///
/// Must be called while holding the session's exclusive lock on `plain_path`.
/// Validates the decompressed header and every complete line before publishing; a corrupt or
/// unsupported `.jsonl.gz` is left byte-for-byte untouched and returns an error.
pub(crate) fn materialize_for_write(plain_path: &Path, gz_path: &Path) -> Result<()> {
    if plain_path.exists() {
        return Ok(());
    }
    let parent = plain_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    crate::lock::private_dir(parent)?;

    let input = open_regular_readonly(gz_path).with_context(|| format!("opening {}", gz_path.display()))?;
    let source_modified = input.metadata()?.modified().ok();
    let lock_stamp = crate::lock::lock_stamp(plain_path)?;
    let committed = crate::lock::read_committed_prefix(plain_path)?;

    let prefix = session_temp_prefix(DECOMPRESS_TEMP_PREFIX, plain_path);
    let mut temp = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(TEMP_SUFFIX)
        .make_in(parent, mare_shared::private::create_new)
        .with_context(|| format!("creating decompression temp file in {}", parent.display()))?;

    {
        let mut decoder = GzDecoder::new(&input);
        let mut writer = BufWriter::with_capacity(IO_BUF_SIZE, temp.as_file_mut());
        io::copy(&mut decoder, &mut writer)
            .with_context(|| format!("{}: failed to decompress {}", crate::CORRUPT, gz_path.display()))?;
        writer.flush()?;
    }

    // Validate the decompressed journal before publishing: corrupt or unsupported files stay untouched.
    crate::format::check_file_header_held(temp.as_file_mut(), plain_path)?;
    let (complete_len, _) = crate::validate::scan_file_held(temp.as_file_mut(), plain_path, 0)?;
    let preserved_commit = if let Some(point) = committed {
        if !crate::lock::commit_point_matches_handles(&input, point, lock_stamp)? || point.len > complete_len {
            anyhow::bail!("session durable fork boundary no longer matches {}", gz_path.display());
        }
        if point.len > 0 {
            let mut last = [0u8; 1];
            temp.as_file_mut().seek(SeekFrom::Start(point.len - 1))?;
            temp.as_file_mut().read_exact(&mut last)?;
            if last[0] != b'\n' {
                anyhow::bail!(
                    "{}: durable fork boundary is not a complete line in {}",
                    crate::CORRUPT,
                    gz_path.display()
                );
            }
        }
        Some(point.len)
    } else {
        None
    };

    if let Some(modified) = source_modified {
        let _ = temp.as_file().set_modified(modified);
    }
    temp.as_file().sync_all()?;
    let materialized_handle = temp.as_file().try_clone()?;

    persist_temp_noclobber(temp, plain_path)?;
    crate::lock::sync_dir(plain_path)?;
    if let Some(committed_len) = preserved_commit {
        crate::lock::write_committed_prefix(plain_path, &materialized_handle, committed_len)?;
    }
    drop(materialized_handle);
    drop(input);

    match std::fs::remove_file(gz_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    crate::lock::sync_dir(plain_path)?;
    Ok(())
}

/// Sweep a sessions root directory and compress cold inactive `.jsonl` files into `.jsonl.gz`.
///
/// Safe to invoke from a background thread at startup:
/// - Does nothing if `root` does not exist yet.
/// - Respects the run marker (`compression.lock`, default 6 h interval).
/// - Cleans up stale temporary files older than [`TEMP_FILE_STALE_AFTER`].
/// - Runs up to `config.max_concurrent_jobs` jobs concurrently.
/// - Never deletes session data.
pub fn compress_cold_sessions(root: &Path, config: CompressionConfig) -> Result<CompressionStats> {
    if !std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_dir()) {
        return Ok(CompressionStats::default());
    }

    let Some(marker) = CompressionRunMarker::try_claim(root, config.run_interval)? else {
        return Ok(CompressionStats { skipped_throttled: true, ..Default::default() });
    };

    cleanup_stale_temps(root, TEMP_FILE_STALE_AFTER);

    let candidates = collect_plain_candidates(root);
    let mut stats = CompressionStats { scanned: candidates.len(), ..Default::default() };

    if !candidates.is_empty() {
        let jobs = config.max_concurrent_jobs.max(1).min(candidates.len());
        let next = AtomicUsize::new(0);
        let outcomes: Vec<Vec<Result<CompressionOutcome>>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(jobs);
            for _ in 0..jobs {
                handles.push(scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= candidates.len() {
                            break;
                        }
                        local.push(compress_file_if_cold(&candidates[idx], config.min_age));
                    }
                    local
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });

        for batch in outcomes {
            for res in batch {
                match res {
                    Ok(CompressionOutcome::Compressed) => stats.compressed += 1,
                    Ok(CompressionOutcome::SkippedNotCold) => stats.skipped_not_cold += 1,
                    Ok(CompressionOutcome::SkippedBusy) => stats.skipped_busy += 1,
                    Ok(CompressionOutcome::SkippedChanged) => stats.skipped_changed += 1,
                    Ok(CompressionOutcome::SkippedAlreadyCompressed) => stats.skipped_already_compressed += 1,
                    Ok(CompressionOutcome::SkippedInvalid) => stats.skipped_invalid += 1,
                    Err(_) => stats.failed += 1,
                }
            }
        }
    }

    marker.persist();
    Ok(stats)
}

/// Compress a single plain `.jsonl` session file if it is cold, inactive, valid, and unchanged.
pub fn compress_file_if_cold(path: &Path, min_age: Duration) -> Result<CompressionOutcome> {
    if !is_plain_session_path(path) {
        return Ok(CompressionOutcome::SkippedInvalid);
    }

    let Some(before) = cold_file_state(path, min_age)? else {
        return Ok(CompressionOutcome::SkippedNotCold);
    };
    if before.len == 0 {
        return Ok(CompressionOutcome::SkippedInvalid);
    }

    let gz_path = compressed_path(path);
    if std::fs::symlink_metadata(&gz_path).is_ok() {
        return Ok(CompressionOutcome::SkippedAlreadyCompressed);
    }

    if crate::lock::session_is_busy(path)? || crate::lock::rollback_pending(path)? {
        return Ok(CompressionOutcome::SkippedBusy);
    }

    let mut input = match open_regular_readonly(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(CompressionOutcome::SkippedChanged),
        Err(err) => return Err(err.into()),
    };

    // Never compress corrupt or unsupported-version files: leave them untouched for inspection/repair.
    if crate::format::check_file_header_held(&mut input, path).is_err() {
        return Ok(CompressionOutcome::SkippedInvalid);
    }
    let Ok((complete_len, _)) = crate::validate::scan_file_held(&mut input, path, 0) else {
        return Ok(CompressionOutcome::SkippedInvalid);
    };
    if !same_file_state(path, &before)? {
        return Ok(CompressionOutcome::SkippedChanged);
    }

    let parent = gz_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let prefix = session_temp_prefix(COMPRESS_TEMP_PREFIX, path);
    let mut temp = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(TEMP_SUFFIX)
        .make_in(parent, mare_shared::private::create_new)
        .with_context(|| format!("creating compression temp file in {}", parent.display()))?;

    input.seek(SeekFrom::Start(0))?;
    {
        let mut limited = (&mut input).take(before.len);
        let mut encoder =
            GzEncoder::new(BufWriter::with_capacity(IO_BUF_SIZE, temp.as_file_mut()), Compression::default());
        let copied = io::copy(&mut limited, &mut encoder)?;
        let mut writer = encoder.finish()?;
        writer.flush()?;
        if copied != before.len {
            return Ok(CompressionOutcome::SkippedChanged);
        }
    }

    if !same_file_state(path, &before)? {
        return Ok(CompressionOutcome::SkippedChanged);
    }

    let _ = temp.as_file().set_modified(before.modified);

    #[cfg(test)]
    if let Some(hook) = BEFORE_VERIFY.with(|slot| slot.borrow_mut().take()) {
        hook(temp.path());
    }

    // Reopen by path after setting metadata and verify lossless byte-for-byte identity.
    verify_gzip_matches_source(temp.path(), &mut input, before.len)?;
    temp.as_file().sync_all()?;
    drop(input);

    let lock_before = crate::lock::lock_stamp(path)?;

    // Coordinate with live writers only for the final recheck, publish, and unlink.
    let _lock = match crate::lock::lock_session(path) {
        Ok(guard) => guard,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains(crate::LOCKED) || msg.contains(crate::OPEN_HERE) {
                return Ok(CompressionOutcome::SkippedBusy);
            }
            return Err(err);
        }
    };

    if _lock.revision()? % 2 != 0 || crate::lock::rollback_pending(path)? {
        return Ok(CompressionOutcome::SkippedBusy);
    }

    #[cfg(test)]
    if let Some(hook) = BEFORE_PUBLISH.with(|slot| slot.borrow_mut().take()) {
        hook(path);
    }

    if !same_file_state(path, &before)? {
        return Ok(CompressionOutcome::SkippedChanged);
    }

    let committed_len = match crate::lock::read_committed_prefix(path) {
        Ok(Some(point)) => {
            let lock_matches = (point.lock_dev, point.lock_ino, point.revision) == lock_before;
            if (point.dev, point.ino) != (before.dev, before.ino) || !lock_matches || point.len > complete_len {
                return Ok(CompressionOutcome::SkippedInvalid);
            }
            if point.len > 0 {
                let mut check = open_regular_readonly(path)?;
                let mut last = [0u8; 1];
                check.seek(SeekFrom::Start(point.len - 1))?;
                check.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    return Ok(CompressionOutcome::SkippedInvalid);
                }
            }
            point.len
        }
        Ok(None) => complete_len,
        Err(_) => return Ok(CompressionOutcome::SkippedInvalid),
    };

    match temp.persist_noclobber(&gz_path) {
        Ok(_) => {}
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(CompressionOutcome::SkippedAlreadyCompressed);
        }
        Err(err) => return Err(err.error.into()),
    }
    crate::lock::sync_dir(&gz_path)?;

    if !same_file_state(path, &before)? {
        let _ = std::fs::remove_file(&gz_path);
        let _ = crate::lock::sync_dir(&gz_path);
        return Ok(CompressionOutcome::SkippedChanged);
    }

    let gz_file = open_regular_readonly(&gz_path)?;
    if let Err(err) = crate::lock::write_committed_prefix(&gz_path, &gz_file, committed_len) {
        let should_remove_gz = match (crate::lock::file_id(&gz_file), crate::lock::read_committed_prefix(path)) {
            (Ok(gz_id), Ok(committed_now)) => committed_now.is_none_or(|point| (point.dev, point.ino) != gz_id),
            _ => false,
        };
        drop(gz_file);
        if should_remove_gz {
            let _ = std::fs::remove_file(&gz_path);
            let _ = crate::lock::sync_dir(&gz_path);
        }
        return Err(err.into());
    }
    drop(gz_file);
    std::fs::remove_file(path)?;
    crate::lock::sync_dir(path)?;
    Ok(CompressionOutcome::Compressed)
}

#[derive(Debug)]
struct FileState {
    len: u64,
    modified: SystemTime,
    dev: u64,
    ino: u64,
    permissions: Permissions,
    #[cfg(unix)]
    change_time: (i64, i64),
}

fn is_cold(modified: SystemTime, min_age: Duration) -> bool {
    SystemTime::now().duration_since(modified).ok().is_some_and(|age| age >= min_age)
}

fn cold_file_state(path: &Path, min_age: Duration) -> io::Result<Option<FileState>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(None);
    }
    let modified = meta.modified()?;
    if !is_cold(modified, min_age) {
        return Ok(None);
    }
    let (dev, ino) = crate::lock::path_id(path)?;
    Ok(Some(FileState {
        len: meta.len(),
        modified,
        dev,
        ino,
        permissions: meta.permissions(),
        #[cfg(unix)]
        change_time: {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec())
        },
    }))
}

fn same_file_state(path: &Path, expected: &FileState) -> io::Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.ctime(), meta.ctime_nsec()) != expected.change_time {
            return Ok(false);
        }
    }
    let (dev, ino) = match crate::lock::path_id(path) {
        Ok(id) => id,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    Ok((dev, ino) == (expected.dev, expected.ino)
        && meta.len() == expected.len
        && meta.modified()? == expected.modified
        && meta.permissions() == expected.permissions)
}

pub(crate) fn open_regular_readonly(path: &Path) -> io::Result<File> {
    let mut opts = File::options();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "session path is not a regular file"));
    }
    Ok(file)
}

fn verify_gzip_matches_source(gz_path: &Path, source: &mut File, expected_len: u64) -> Result<()> {
    source.seek(SeekFrom::Start(0))?;
    let gz_file = open_regular_readonly(gz_path).with_context(|| format!("reopening {}", gz_path.display()))?;
    let mut decoder = GzDecoder::new(BufReader::with_capacity(IO_BUF_SIZE, gz_file));
    let mut src_reader = BufReader::with_capacity(IO_BUF_SIZE, source.take(expected_len));

    let mut dec_buf = vec![0u8; IO_BUF_SIZE];
    let mut src_buf = vec![0u8; IO_BUF_SIZE];
    let mut total = 0u64;

    loop {
        let n =
            decoder.read(&mut dec_buf).with_context(|| format!("verifying compressed stream {}", gz_path.display()))?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64).ok_or_else(|| anyhow::anyhow!("decompressed length overflow"))?;
        if total > expected_len {
            anyhow::bail!("verified gzip stream exceeded expected length for {}", gz_path.display());
        }
        src_reader
            .read_exact(&mut src_buf[..n])
            .with_context(|| format!("reading source during verification for {}", gz_path.display()))?;
        if dec_buf[..n] != src_buf[..n] {
            anyhow::bail!("verified gzip stream content mismatch for {}", gz_path.display());
        }
    }

    if total != expected_len {
        anyhow::bail!(
            "verified gzip stream length mismatch for {}: got {total}, expected {expected_len}",
            gz_path.display()
        );
    }
    Ok(())
}

fn persist_temp_noclobber(temp: tempfile::NamedTempFile, destination: &Path) -> io::Result<()> {
    match std::fs::hard_link(temp.path(), destination) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(_) => {}
    }
    match temp.persist_noclobber(destination) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.error),
    }
}

struct CompressionRunMarker {
    path: PathBuf,
    remove_on_drop: bool,
}

impl CompressionRunMarker {
    fn try_claim(root: &Path, stale_after: Duration) -> io::Result<Option<Self>> {
        let path = root.join(RUN_MARKER_FILE_NAME);
        match create_run_marker(&path) {
            Ok(()) => return Ok(Some(Self { path, remove_on_drop: true })),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }

        let stale = std::fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= stale_after);
        if !stale {
            return Ok(None);
        }

        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        match create_run_marker(&path) {
            Ok(()) => Ok(Some(Self { path, remove_on_drop: true })),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn persist(mut self) {
        if let Ok(file) = File::options().write(true).open(&self.path) {
            let _ = file.set_modified(SystemTime::now());
        }
        self.remove_on_drop = false;
    }
}

impl Drop for CompressionRunMarker {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn create_run_marker(path: &Path) -> io::Result<()> {
    let mut file = mare_shared::private::create_new(path)?;
    writeln!(file, "pid={}", std::process::id())?;
    file.sync_all()?;
    Ok(())
}

/// Visit every session leaf directory under `root`: `<slug>` and
/// `<slug>/agents/<run_id>`, without following symlinks.
pub(crate) fn visit_session_dirs(root: &Path, mut visit: impl FnMut(&Path)) {
    for slug in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !slug.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = slug.path();
        visit(&dir);
        let agents = dir.join("agents");
        if std::fs::symlink_metadata(&agents).is_ok_and(|m| m.file_type().is_dir()) {
            for run in std::fs::read_dir(&agents).into_iter().flatten().flatten() {
                if run.file_type().is_ok_and(|t| t.is_dir()) {
                    visit(&run.path());
                }
            }
        }
    }
}

fn collect_plain_candidates(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    visit_session_dirs(root, |dir| {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_file()) && is_plain_session_path(&path) {
                out.push(path);
            }
        }
    });
    out
}

fn cleanup_stale_temps(root: &Path, stale_after: Duration) {
    visit_session_dirs(root, |dir| {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let is_temp = path.file_name().and_then(OsStr::to_str).is_some_and(|name| {
                (name.starts_with(COMPRESS_TEMP_PREFIX) || name.starts_with(DECOMPRESS_TEMP_PREFIX))
                    && name.ends_with(TEMP_SUFFIX)
            });
            if !is_temp {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age >= stale_after);
            if stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_header_from_file_rejects_oversized_plain_and_gzip_headers_without_newline() {
        let dir = tempfile::tempdir().unwrap();

        // Plain `.jsonl` with > 64 KiB and no newline.
        let plain = dir.path().join("oversized.jsonl");
        std::fs::write(&plain, vec![b'a'; 256 * 1024]).unwrap();
        let mut f = File::open(&plain).unwrap();
        let err = read_header_from_file(&mut f, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("64 KiB"), "{err}");
        assert!(crate::read_checked_header(&plain).is_err());
        assert!(crate::read_header(&plain).is_none());

        // Compressed `.jsonl.gz` bomb (2 MiB of 'a' without newline) stops at the 64 KiB cap.
        let gz = dir.path().join("oversized.jsonl.gz");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..32 {
                enc.write_all(&chunk).unwrap();
            }
            std::fs::write(&gz, enc.finish().unwrap()).unwrap();
        }
        let mut gzf = File::open(&gz).unwrap();
        let gz_err = read_header_from_file(&mut gzf, true).unwrap_err();
        assert_eq!(gz_err.kind(), io::ErrorKind::InvalidData);
        assert!(gz_err.to_string().contains("64 KiB"), "{gz_err}");
        assert!(crate::read_checked_header(&gz).is_err());
        assert!(crate::read_header(&gz).is_none());
    }

    #[test]
    fn read_header_from_file_accepts_exact_64kib_and_rejects_64kib_plus_one() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{{\"type\":\"session\",\"version\":{},\"pad\":\"", crate::CURRENT_VERSION);
        let suffix = "\"}\n";
        let exact_pad_len = MAX_HEADER_LINE_BYTES - prefix.len() - suffix.len();
        let exact_line = format!("{prefix}{}{suffix}", "x".repeat(exact_pad_len));
        assert_eq!(exact_line.len(), MAX_HEADER_LINE_BYTES);

        let too_long_line = format!("{prefix}{}{suffix}", "x".repeat(exact_pad_len + 1));
        assert_eq!(too_long_line.len(), MAX_HEADER_LINE_BYTES + 1);

        let plain_ok = dir.path().join("exact.jsonl");
        std::fs::write(&plain_ok, &exact_line).unwrap();
        assert_eq!(read_header_from_file(&mut File::open(&plain_ok).unwrap(), false).unwrap(), exact_line);
        assert!(crate::read_checked_header(&plain_ok).is_ok());

        let gz_ok = dir.path().join("exact.jsonl.gz");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(exact_line.as_bytes()).unwrap();
            std::fs::write(&gz_ok, enc.finish().unwrap()).unwrap();
        }
        assert_eq!(read_header_from_file(&mut File::open(&gz_ok).unwrap(), true).unwrap(), exact_line);
        assert!(crate::read_checked_header(&gz_ok).is_ok());

        let plain_bad = dir.path().join("over1.jsonl");
        std::fs::write(&plain_bad, &too_long_line).unwrap();
        assert_eq!(
            read_header_from_file(&mut File::open(&plain_bad).unwrap(), false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let gz_bad = dir.path().join("over1.jsonl.gz");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(too_long_line.as_bytes()).unwrap();
            std::fs::write(&gz_bad, enc.finish().unwrap()).unwrap();
        }
        assert_eq!(
            read_header_from_file(&mut File::open(&gz_bad).unwrap(), true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn append_batch_rejects_oversized_header_without_writing_and_allows_exact_64kib() {
        let dir = tempfile::tempdir().unwrap();

        let over_path = dir.path().join("over-70k.jsonl");
        let mut writer = crate::SessionFile::create_new(&over_path).unwrap();
        let err = writer
            .append_batch(
                &[
                    serde_json::json!({
                        "type": "session",
                        "version": crate::CURRENT_VERSION,
                        "session_id": "s-over",
                        "meta": { "blob": "x".repeat(70 * 1024) },
                    }),
                    serde_json::json!({ "type": "state", "state": "running", "created_at_ms": 1 }),
                ],
                true,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains(crate::INVALID_RECORD) && err.contains("65536"), "{err}");
        assert_eq!(std::fs::metadata(&over_path).unwrap().len(), 0, "rejected header must write zero bytes");
        drop(writer);
        assert!(crate::read_checked_header(&over_path).is_err());
        assert!(crate::SessionFile::open_existing(&over_path, None).is_err());

        // Exact 64 KiB boundary (including trailing '\n') succeeds for both write and read_checked_header.
        let exact_path = dir.path().join("exact-64k.jsonl");
        let base_header = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "s-exact",
            "pad": "",
        });
        let base_len = serde_json::to_string(&base_header).unwrap().len() + 1;
        let pad_len = MAX_HEADER_LINE_BYTES - base_len;
        let exact_header = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "s-exact",
            "pad": "p".repeat(pad_len),
        });
        assert_eq!(serde_json::to_string(&exact_header).unwrap().len() + 1, MAX_HEADER_LINE_BYTES);

        let mut ok_writer = crate::SessionFile::create_new(&exact_path).unwrap();
        ok_writer
            .append_batch(
                &[exact_header, serde_json::json!({ "type": "state", "state": "running", "created_at_ms": 2 })],
                true,
            )
            .unwrap();
        drop(ok_writer);
        assert_eq!(crate::read_checked_header(&exact_path).unwrap()["session_id"], "s-exact");
        assert!(crate::SessionFile::open_existing(&exact_path, None).is_ok());

        // Exact + 1 byte fails before writing any bytes.
        let over1_path = dir.path().join("over-64k-plus-1.jsonl");
        let over1_header = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "s-over1",
            "pad": "p".repeat(pad_len + 1),
        });
        assert_eq!(serde_json::to_string(&over1_header).unwrap().len() + 1, MAX_HEADER_LINE_BYTES + 1);
        let mut over1_writer = crate::SessionFile::create_new(&over1_path).unwrap();
        assert!(over1_writer.append_batch(&[over1_header], true).is_err());
        assert_eq!(std::fs::metadata(&over1_path).unwrap().len(), 0);
    }

    #[test]
    fn existing_oversized_header_under_8mib_remains_reopenable_while_checked_header_stays_64kib() {
        let dir = tempfile::tempdir().unwrap();

        let header = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "legacy-70k",
            "meta": { "blob": "m".repeat(70 * 1024) },
        });
        let msg = serde_json::json!({
            "type": "message",
            "entry_id": "m1",
            "message": { "role": "user", "content": "kept" },
        });
        let content = format!("{header}\n{msg}\n");

        // 1. Pre-existing plain `.jsonl` with 70 KiB header.
        let plain = dir.path().join("legacy-70k.jsonl");
        std::fs::write(&plain, &content).unwrap();
        assert!(crate::read_checked_header(&plain).is_err(), "discovery header read must remain capped at 64 KiB");
        assert!(crate::read_header(&plain).is_none(), "untrusted read_header must remain capped at 64 KiB");
        assert_eq!(crate::check_file(&plain).unwrap(), 0);
        assert_eq!(crate::read_fork_snapshot(&plain, Some("legacy-70k")).unwrap().len(), 2);

        let mut reopened = crate::SessionFile::open_existing(&plain, None).unwrap();
        reopened.append(&serde_json::json!({"type": "name", "name": "reopened"}), true).unwrap();
        drop(reopened);
        assert_eq!(crate::read_entries(&plain).unwrap().len(), 3);

        // 2. Pre-existing compressed `.jsonl.gz` with 70 KiB header.
        let gz_plain = dir.path().join("legacy-70k-gz.jsonl");
        let gz = compressed_path(&gz_plain);
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content.as_bytes()).unwrap();
            std::fs::write(&gz, enc.finish().unwrap()).unwrap();
        }
        assert!(crate::read_checked_header(&gz).is_err(), "gzip discovery header read must stay capped at 64 KiB");
        assert!(crate::read_header(&gz).is_none(), "gzip read_header must stay capped at 64 KiB");
        assert_eq!(crate::read_fork_snapshot(&gz, Some("legacy-70k")).unwrap().len(), 2);

        let mut reopened_gz = crate::SessionFile::open_existing(&gz, None).unwrap();
        reopened_gz.append(&serde_json::json!({"type": "name", "name": "reopened-gz"}), true).unwrap();
        drop(reopened_gz);
        assert_eq!(crate::read_entries(&gz_plain).unwrap().len(), 3);

        // 3. Reopen path remains strictly bounded at MAX_REOPEN_HEADER_LINE_BYTES (8 MiB).
        let over_8mib = dir.path().join("over-8mib.jsonl");
        {
            let mut f = File::create(&over_8mib).unwrap();
            f.write_all(b"{\"type\":\"session\",\"version\":3,\"pad\":\"").unwrap();
            f.write_all(&vec![b'z'; MAX_REOPEN_HEADER_LINE_BYTES]).unwrap();
            f.write_all(b"\"}\n").unwrap();
        }
        assert!(crate::SessionFile::open_existing(&over_8mib, None).is_err());
    }

    #[test]
    fn check_header_rejects_malformed_run_id_and_allows_absent_or_nonempty_string() {
        let dir = tempfile::tempdir().unwrap();
        for (idx, bad) in [
            serde_json::json!(42),
            serde_json::json!(false),
            serde_json::json!(""),
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!({ "nested": "run" }),
        ]
        .into_iter()
        .enumerate()
        {
            let header = serde_json::json!({
                "type": "session",
                "version": crate::CURRENT_VERSION,
                "session_id": format!("bad-{idx}"),
                "run_id": bad,
            });
            assert!(crate::check_header(&header).is_err(), "malformed run_id must fail: {header}");
            let path = dir.path().join(format!("bad-{idx}.jsonl"));
            std::fs::write(&path, format!("{header}\n")).unwrap();
            assert!(crate::read_checked_header(&path).is_err(), "read_checked_header must reject {header}");
        }

        for good in [
            serde_json::json!({ "type": "session", "version": crate::CURRENT_VERSION, "session_id": "absent" }),
            serde_json::json!({
                "type": "session",
                "version": crate::CURRENT_VERSION,
                "session_id": "present",
                "run_id": "run-ok"
            }),
        ] {
            assert!(crate::check_header(&good).is_ok(), "valid header must pass: {good}");
        }
    }
}
