//! Readers: strict and lenient reads of a session's entries (stat-checked variants), the
//! header alone, and `mare doctor`'s strict scan.

use super::*;
use crate::validate::{blank, complete_lines, scan_file};

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_BOUND_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_BOUND_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Strict parse of the complete lines (end frozen when the read starts; an unterminated final
/// entry is still being written or torn and never counts): any line that
/// does not parse is [`CORRUPT`]. Streams the file.
pub(crate) fn parse_lines(path: &Path) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    complete_lines(path, 0, |n, line| {
        if blank(line) {
            return Ok(());
        }
        match parse_line(line) {
            Some(v) => out.push(v),
            None => anyhow::bail!("{CORRUPT}: line {n} of {} does not parse", path.display()),
        }
        Ok(())
    })?;
    Ok(out)
}

/// Read-only view of a damaged file: every parseable entry, plus how many lines were skipped and
/// how many entries come before the first bad line (`intact`). Never silently lenient: callers
/// show the skipped count, and a fork copies only the `intact` prefix.
pub fn read_entries_lenient(path: &Path) -> Result<(Vec<Value>, usize, usize)> {
    crate::format::check_file_header(path)?;
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut intact = None;
    complete_lines(path, 0, |_, line| {
        if blank(line) {
            return Ok(());
        }
        match parse_line(line) {
            Some(v) => out.push(v),
            None => {
                skipped += 1;
                intact.get_or_insert(out.len());
            }
        }
        Ok(())
    })?;
    let intact = intact.unwrap_or(out.len());
    Ok((out, skipped, intact))
}

/// Read all entries, strictly (an unterminated final entry is ignored; any other bad line is
/// [`CORRUPT`]). Read-only and lock-free: never rewrites the file; unsupported versions
/// are rejected.
pub fn read_entries(path: &Path) -> Result<Vec<Value>> {
    crate::format::check_file_header(path)?;
    parse_lines(path)
}

/// `mare doctor`'s full strict scan of one session file: every complete
/// line must parse ([`CORRUPT`] otherwise); returns the bytes of a torn final write (an entry
/// without its '\n', cut by the next writer before it appends), 0 when the file ends cleanly.
/// Read-only, lock-free, streamed (no whole-file buffer).
pub fn check_file(path: &Path) -> Result<u64> {
    crate::format::check_file_header(path)?;
    let (complete, end) = scan_file(path, 0)?;
    Ok(end - complete)
}

/// [`read_entries`] with a stat before and after ([`stable_read`]): `false` when the file still
/// changed on the re-read — mark a read-only view "unstable", never fork from it.
pub fn read_entries_stable(path: &Path) -> Result<(Vec<Value>, bool)> {
    let resolved = crate::compression::resolve_read_path(path);
    stable_read(resolved.as_ref(), || {
        crate::format::check_file_header(resolved.as_ref())?;
        parse_lines(resolved.as_ref())
    })
}

/// [`read_entries_lenient`] with a stat before and after: `(entries, skipped, intact, stable)`.
pub fn read_entries_lenient_stable(path: &Path) -> Result<(Vec<Value>, usize, usize, bool)> {
    let resolved = crate::compression::resolve_read_path(path);
    let ((e, s, i), stable) = stable_read(resolved.as_ref(), || read_entries_lenient(resolved.as_ref()))?;
    Ok((e, s, i, stable))
}

/// Read a complete read-only view through one handle, refusing a changing source.
pub fn read_entries_bound(path: &Path, lenient: bool) -> Result<(Vec<Value>, usize)> {
    let resolved = crate::compression::resolve_read_path(path);
    let path = resolved.as_ref();
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let before = crate::stable::stamp_file(&file)?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_BOUND_READ.with(|h| h.borrow_mut().take()) {
        hook();
    }
    let mut entries = Vec::new();
    let mut skipped = 0;
    crate::validate::complete_lines_for_path(&mut file, path, 0, |n, line| {
        if n == 1 {
            let header = parse_line(line).ok_or_else(|| anyhow::anyhow!("{CORRUPT}: invalid session header"))?;
            crate::format::check_header(&header)?;
            entries.push(header);
        } else if !blank(line) {
            if let Some(value) = parse_line(line) {
                entries.push(value);
            } else if lenient {
                skipped += 1;
            } else {
                anyhow::bail!("{CORRUPT}: line {n} of {} does not parse", path.display());
            }
        }
        Ok(())
    })?;
    #[cfg(test)]
    if let Some(hook) = AFTER_BOUND_READ.with(|h| h.borrow_mut().take()) {
        hook();
    }
    if entries.is_empty() {
        anyhow::bail!("{CORRUPT}: missing complete session header");
    }
    if crate::stable::stamp_file(&file)? != before
        || crate::stable::stamp(path).ok() != Some(before)
        || crate::stable::forced_unstable(path)
    {
        anyhow::bail!("session file {} changed while it was read; try again", path.display());
    }
    Ok((entries, skipped))
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static READ_HEADER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn reset_read_header_calls() {
    READ_HEADER_CALLS.with(|c| c.set(0));
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn read_header_calls() -> usize {
    READ_HEADER_CALLS.with(std::cell::Cell::get)
}

fn read_header_bounded(path: &Path, max_bytes: usize) -> Option<Value> {
    #[cfg(any(test, feature = "test-support"))]
    READ_HEADER_CALLS.with(|c| c.set(c.get() + 1));
    let resolved = crate::compression::resolve_read_path(path);
    let mut f = File::open(resolved.as_ref()).ok()?;
    let line = crate::compression::read_header_from_file_bounded(
        &mut f,
        crate::compression::is_compressed_path(resolved.as_ref()),
        max_bytes,
    )
    .ok()?;
    serde_json::from_str(&line).ok()
}

/// Read only the first entry (session header) cheaply.
pub fn read_header(path: &Path) -> Option<Value> {
    read_header_bounded(path, crate::compression::MAX_HEADER_LINE_BYTES)
}

/// Read the first entry (session header) up to the reopen header limit (8 MiB).
pub fn read_reopen_header(path: &Path) -> Option<Value> {
    read_header_bounded(path, crate::compression::MAX_REOPEN_HEADER_LINE_BYTES)
}

/// Read and strictly validate only the first complete line (session header) without parsing body records.
pub fn read_checked_header(path: &Path) -> Result<Value> {
    #[cfg(any(test, feature = "test-support"))]
    READ_HEADER_CALLS.with(|c| c.set(c.get() + 1));
    let resolved = crate::compression::resolve_read_path(path);
    let path = resolved.as_ref();
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    crate::format::read_checked_header_held(&mut file, path)
}

fn ensure_compressed_commit_boundary(path: &Path) -> Result<bool> {
    if crate::lock::read_committed_prefix(path)?.is_some() {
        return Ok(true);
    }
    if !path.exists() || crate::compression::plain_path(path).exists() {
        return Ok(false);
    }
    let _lock = crate::lock::lock_session(path)
        .with_context(|| format!("session has no durable fork boundary: {}", path.display()))?;
    if crate::lock::read_committed_prefix(path)?.is_some() {
        return Ok(true);
    }
    if crate::compression::plain_path(path).exists() {
        return Ok(false);
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("opening {}", path.display())),
    };
    crate::format::check_file_header_held(&mut file, path)?;
    let (complete_len, _) = crate::validate::scan_file_held(&mut file, path, 0)?;
    crate::lock::sync_dir(path)?;
    crate::lock::write_committed_prefix(path, &file, complete_len)?;
    Ok(true)
}

enum ForkAttempt {
    Retry,
    Done(Vec<Value>),
}

fn read_compressed_fork_attempt(path: &Path, attempt: usize) -> Result<ForkAttempt> {
    if !ensure_compressed_commit_boundary(path)? {
        if crate::compression::resolve_existing_path(path).is_none() {
            File::open(path).with_context(|| format!("opening {}", path.display()))?;
        }
        return Ok(ForkAttempt::Retry);
    }
    let Some(point) = crate::lock::read_committed_prefix(path)? else {
        return Ok(ForkAttempt::Retry);
    };
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if crate::compression::resolve_existing_path(path).is_none() {
                return Err(err).with_context(|| format!("opening {}", path.display()));
            }
            return Ok(ForkAttempt::Retry);
        }
        Err(err) => return Err(err).with_context(|| format!("opening {}", path.display())),
    };
    let before = crate::stable::fork_stamp_file(&file)?;
    if !commit_point_matches(path, &file, point)? {
        return Ok(ForkAttempt::Retry);
    }
    #[cfg(test)]
    FORK_READ_HOOK.with(|h| {
        if let Some(hook) = h.borrow_mut().as_mut() {
            hook(attempt);
        }
    });
    let mut entries = Vec::new();
    let mut offset = 0u64;
    let mut boundary_ok = false;
    let (complete_bytes, _) = crate::compression::stream_gzip_lines_held(&mut file, path, before.len, |n, line| {
        let in_prefix = offset < point.len;
        offset += line.len() as u64 + 1;
        if offset == point.len {
            boundary_ok = true;
        }
        if n == 1 {
            let header = parse_line(line)
                .ok_or_else(|| anyhow::anyhow!("{CORRUPT}: line 1 of {} does not parse", path.display()))?;
            crate::format::check_header(&header).with_context(|| format!("session header in {}", path.display()))?;
            if in_prefix {
                entries.push(header);
            }
        } else if !blank(line) {
            let value = parse_line(line)
                .ok_or_else(|| anyhow::anyhow!("{CORRUPT}: line {n} of {} does not parse", path.display()))?;
            if in_prefix {
                entries.push(value);
            }
        }
        Ok(())
    })?;
    let stable = crate::stable::fork_stamp_file(&file).ok() == Some(before)
        && crate::stable::fork_stamp(path).ok() == Some(before)
        && crate::lock::read_committed_prefix(path).ok().flatten() == Some(point)
        && commit_point_matches(path, &file, point).unwrap_or(false)
        && !crate::stable::forced_unstable(path);
    if !stable && attempt + 1 < crate::stable::STABLE_READ_TRIES {
        return Ok(ForkAttempt::Retry);
    }
    if point.len == 0 || !boundary_ok || point.len > complete_bytes {
        anyhow::bail!("{CORRUPT}: durable fork boundary is not a complete line in {}", path.display());
    }
    Ok(ForkAttempt::Done(entries))
}

fn read_plain_fork_attempt(path: &Path, attempt: usize) -> Result<ForkAttempt> {
    use std::io::Read;

    if crate::lock::read_committed_prefix(path)?.is_none() {
        // Upgrade an older journal once under its writer lock. New writers publish this marker
        // before returning from open, so lock-free readers never infer a boundary from file size.
        // A lock error must not hide complete corrupt lines in an older journal.
        read_entries_bound(path, false)?;
        let _writer = crate::SessionFile::open_existing(path, None)
            .with_context(|| format!("session has no durable fork boundary: {}", path.display()))?;
    }

    let Some(point) = crate::lock::read_committed_prefix(path)? else {
        return Ok(ForkAttempt::Retry);
    };
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(ForkAttempt::Retry),
        Err(err) => return Err(err).with_context(|| format!("opening {}", path.display())),
    };
    let before = crate::stable::fork_stamp_file(&file)?;
    if !commit_point_matches(path, &file, point)? || point.len > before.len {
        return Ok(ForkAttempt::Retry);
    }
    #[cfg(test)]
    FORK_READ_HOOK.with(|h| {
        if let Some(hook) = h.borrow_mut().as_mut() {
            hook(attempt);
        }
    });
    let mut bytes = Vec::new();
    let durable_len = point.len as usize;
    // Validate every complete line in this observation, including bytes beyond the
    // durable boundary. Those bytes cannot be copied, but corruption there still
    // makes the source damaged.
    (&mut file).take(before.len).read_to_end(&mut bytes)?;
    let stable = crate::stable::fork_stamp_file(&file).ok() == Some(before)
        && crate::stable::fork_stamp(path).ok() == Some(before)
        && crate::lock::read_committed_prefix(path).ok().flatten() == Some(point)
        && commit_point_matches(path, &file, point).unwrap_or(false)
        && !crate::stable::forced_unstable(path);
    if !stable && attempt + 1 < crate::stable::STABLE_READ_TRIES {
        return Ok(ForkAttempt::Retry);
    }
    if bytes.get(durable_len.wrapping_sub(1)) != Some(&b'\n') {
        anyhow::bail!("{CORRUPT}: durable fork boundary is not a complete line in {}", path.display());
    }
    let mut entries = Vec::new();
    let mut offset = 0;
    for (i, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        if line.last() != Some(&b'\n') {
            break;
        }
        let in_prefix = offset < durable_len;
        offset += line.len();
        let line = &line[..line.len() - 1];
        if i > 0 && blank(line) {
            continue;
        }
        let value = parse_line(line)
            .ok_or_else(|| anyhow::anyhow!("{CORRUPT}: line {} of {} does not parse", i + 1, path.display()))?;
        if i == 0 {
            crate::format::check_header(&value).with_context(|| format!("session header in {}", path.display()))?;
        }
        // Only the fsynced prefix may become fork history.
        if in_prefix {
            entries.push(value);
        }
    }
    Ok(ForkAttempt::Done(entries))
}

fn resolve_fork_read_path(path: &Path) -> Result<std::borrow::Cow<'_, Path>> {
    if crate::compression::is_session_path(path) {
        let caller_non_regular = std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_file());
        if !caller_non_regular {
            let plain = crate::compression::plain_path(path);
            let gz = crate::compression::compressed_path(&plain);
            let plain_is_file = std::fs::symlink_metadata(&plain).is_ok_and(|m| m.file_type().is_file());
            let gz_is_file = std::fs::symlink_metadata(&gz).is_ok_and(|m| m.file_type().is_file());
            if plain_is_file && gz_is_file {
                if let Some(point) = crate::lock::read_committed_prefix(&plain)? {
                    let point_id = (point.dev, point.ino);
                    let plain_matches = crate::compression::open_regular_readonly(&plain)
                        .and_then(|f| crate::lock::file_id(&f))
                        .is_ok_and(|id| id == point_id);
                    if plain_matches {
                        return Ok(std::borrow::Cow::Owned(plain));
                    }
                    let gz_matches = crate::compression::open_regular_readonly(&gz)
                        .and_then(|f| crate::lock::file_id(&f))
                        .is_ok_and(|id| id == point_id);
                    if gz_matches {
                        return Ok(std::borrow::Cow::Owned(gz));
                    }
                }
                return Ok(std::borrow::Cow::Owned(plain));
            }
        }
    }
    Ok(crate::compression::resolve_read_path(path))
}

/// Observe a fork source from its last fsynced prefix. Each attempt reads one
/// open file description at its initial size, validating complete lines even past
/// the durable offset, but returns only the fsynced prefix. A legacy journal
/// without a watermark is initialized once under its writer lock. If the path,
/// lock generation, or metadata changes, retry once; on a second change retain
/// that attempt's initial prefix. Complete
/// bad lines are never skipped, and the expected session identity must match.
pub fn read_fork_snapshot(path: &Path, expected_id: Option<&str>) -> Result<Vec<Value>> {
    let mut last_path = path.to_path_buf();
    for attempt in 0..crate::stable::STABLE_READ_TRIES {
        let resolved = resolve_fork_read_path(path)?;
        let current = resolved.as_ref();
        last_path = current.to_path_buf();
        let outcome = if crate::compression::is_compressed_path(current) {
            read_compressed_fork_attempt(current, attempt)?
        } else {
            read_plain_fork_attempt(current, attempt)?
        };
        if let ForkAttempt::Done(entries) = outcome {
            let header = entries.first().ok_or_else(|| {
                anyhow::anyhow!("{CORRUPT}: missing complete session header in {}", current.display())
            })?;
            if header
                .get("session_id")
                .and_then(Value::as_str)
                .is_none_or(|id| expected_id.is_some_and(|expected| id != expected))
            {
                anyhow::bail!("session source id mismatch in {}", current.display());
            }
            return Ok(entries);
        }
    }
    anyhow::bail!("session durable fork boundary no longer matches {}", last_path.display())
}

fn commit_point_matches(path: &Path, file: &File, point: crate::lock::CommittedPrefix) -> Result<bool> {
    if crate::lock::rollback_pending(path)? {
        return Ok(false);
    }
    let lock = crate::lock::lock_stamp(path)?;
    Ok(crate::lock::commit_point_matches_handles(file, point, lock)?)
}

#[cfg(test)]
type ForkReadHook = Box<dyn FnMut(usize)>;

#[cfg(test)]
thread_local! {
    static FORK_READ_HOOK: std::cell::RefCell<Option<ForkReadHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod fork_snapshot_tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn write(path: &Path, id: &str, value: &str) {
        let bytes =
            format!("{{\"type\":\"session\",\"version\":3,\"session_id\":\"{id}\"}}\n{{\"value\":\"{value}\"}}\n");
        std::fs::write(path, bytes).unwrap();
        // Windows requires a write-capable handle for FlushFileBuffers; a read-only
        // handle happens to work with fsync on Unix, which hid this fixture bug there.
        let file = OpenOptions::new().read(true).write(true).open(path).unwrap();
        file.sync_data().unwrap();
        crate::lock::write_committed_prefix(path, &file, file.metadata().unwrap().len()).unwrap();
    }

    #[test]
    fn retries_a_replaced_source_and_checks_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let replacement = dir.path().join("replacement");
        write(&path, "s", "old");
        write(&replacement, "s", "new");
        let p = path.clone();
        FORK_READ_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |attempt| {
                if attempt == 0 {
                    std::fs::rename(&replacement, &p).unwrap();
                    let file = OpenOptions::new().read(true).write(true).open(&p).unwrap();
                    file.sync_data().unwrap();
                    crate::lock::write_committed_prefix(&p, &file, file.metadata().unwrap().len()).unwrap();
                }
            }))
        });
        let result = read_fork_snapshot(&path, Some("s")).unwrap();
        FORK_READ_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(result[1]["value"], "new");
        assert_eq!(read_fork_snapshot(&path, None).unwrap()[0]["session_id"], "s");
        assert!(read_fork_snapshot(&path, Some("other")).unwrap_err().to_string().contains("id mismatch"));
    }

    #[test]
    fn fork_ignores_run_end_until_its_journal_sync_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut writer = crate::SessionFile::open(&path).unwrap();
        writer.append(&json!({"type":"session","version":3,"session_id":"s"}), true).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let fork_path = path.clone();
        crate::session_file::BEFORE_ROLLBACK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let entries =
                    std::thread::spawn(move || read_fork_snapshot(&fork_path, Some("s")).unwrap()).join().unwrap();
                tx.send(entries).unwrap();
            }));
        });
        crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(
            writer.append(&json!({"type":"custom","kind":"agent/run-end","data":{"run_id":"failed"}}), true,).is_err()
        );

        let observed_during_failure = rx.recv().unwrap();
        let is_run_end = |entry: &Value| {
            crate::record::core::<crate::record::Custom>(entry).is_some_and(|record| record.is_run_end())
        };
        assert!(!observed_during_failure.iter().any(is_run_end));
        assert!(!read_fork_snapshot(&path, Some("s")).unwrap().iter().any(is_run_end));

        writer.append(&json!({"type":"custom","kind":"agent/run-end","data":{"run_id":"successful"}}), true).unwrap();
        let forked = read_fork_snapshot(&path, Some("s")).unwrap();
        assert!(forked.iter().any(|entry| entry["data"]["run_id"] == "successful"));
    }

    #[test]
    fn validates_complete_lines_beyond_the_durable_prefix_without_copying_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut writer = crate::SessionFile::open(&path).unwrap();
        writer.append(&json!({"type":"session","version":3,"session_id":"s"}), true).unwrap();
        writer.append(&json!({"type":"name","name":"unsynced"}), false).unwrap();
        assert_eq!(read_fork_snapshot(&path, Some("s")).unwrap().len(), 1);
        let mut external = OpenOptions::new().append(true).open(&path).unwrap();
        write!(external, "torn").unwrap();
        assert_eq!(read_fork_snapshot(&path, Some("s")).unwrap().len(), 1);
        writeln!(external, " bad line").unwrap();
        let err = read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(err.contains(CORRUPT) && err.contains(path.to_str().unwrap()), "{err}");
    }

    #[test]
    fn a_locked_legacy_source_requires_a_watermark_and_still_reports_damage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{\"type\":\"session\",\"version\":3,\"session_id\":\"s\"}\n").unwrap();
        let _lock = crate::lock::lock_session(&path).unwrap();
        let err = read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(err.contains("no durable fork boundary"), "{err}");
        writeln!(OpenOptions::new().append(true).open(&path).unwrap(), "invalid json").unwrap();
        let err = read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(err.contains(CORRUPT), "{err}");
    }

    #[test]
    fn changing_twice_uses_second_attempt_initial_size_and_rejects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        write(&path, "s", "old");
        let p = path.clone();
        FORK_READ_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |attempt| {
                writeln!(OpenOptions::new().append(true).open(&p).unwrap(), "{{\"attempt\":{attempt}}}").unwrap();
                let file = OpenOptions::new().read(true).write(true).open(&p).unwrap();
                file.sync_data().unwrap();
                crate::lock::write_committed_prefix(&p, &file, file.metadata().unwrap().len()).unwrap();
            }))
        });
        let result = read_fork_snapshot(&path, Some("s")).unwrap();
        FORK_READ_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(result.len(), 3);
        assert_eq!(result[2]["attempt"], 0);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "bad").unwrap();
        file.sync_data().unwrap();
        crate::lock::write_committed_prefix(&path, &file, file.metadata().unwrap().len()).unwrap();
        let err = read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(err.contains(CORRUPT) && err.contains(path.to_str().unwrap()));
    }

    #[test]
    fn fork_snapshot_retries_across_concurrent_compression_and_materialization() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("2026-01-01T00-00-00_trans.jsonl");
        let gz = crate::compression::compressed_path(&plain);
        let ten_days = std::time::Duration::from_secs(10 * 24 * 60 * 60);

        let mut writer = crate::SessionFile::create_new(&plain).unwrap();
        writer.append(&json!({"type":"session","version":3,"session_id":"trans"}), true).unwrap();
        writer.append(&json!({"type":"message","entry_id":"m1"}), true).unwrap();
        writer.append(&json!({"type":"message","entry_id":"m2"}), false).unwrap();
        drop(writer);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&plain)
            .unwrap()
            .set_modified(std::time::SystemTime::now().checked_sub(ten_days).unwrap())
            .unwrap();

        // 1. Plain -> compressed during read_fork_snapshot retry.
        let p_compress = plain.clone();
        FORK_READ_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |attempt| {
                if attempt == 0 {
                    assert_eq!(
                        crate::compression::compress_file_if_cold(&p_compress, crate::compression::DEFAULT_MIN_AGE)
                            .unwrap(),
                        crate::compression::CompressionOutcome::Compressed
                    );
                }
            }))
        });
        let after_compress = read_fork_snapshot(&plain, Some("trans")).unwrap();
        FORK_READ_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(after_compress.len(), 2, "must succeed across compression without leaking uncommitted m2");
        assert!(gz.is_file() && !plain.exists());

        // 2. Compressed -> materialized during read_fork_snapshot retry.
        let gz_materialize = gz.clone();
        FORK_READ_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |attempt| {
                if attempt == 0 {
                    let w = crate::SessionFile::open_existing(&gz_materialize, None).unwrap();
                    drop(w);
                }
            }))
        });
        let after_materialize = read_fork_snapshot(&gz, Some("trans")).unwrap();
        FORK_READ_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(after_materialize.len(), 2, "must succeed across materialization without leaking uncommitted m2");
        assert!(plain.is_file() && !gz.exists());
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn read_reopen_header_reads_70kib_plain_and_gzip_while_checked_header_stays_64kib() {
        let dir = tempfile::tempdir().unwrap();
        let header = json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "legacy-reopen-70k",
            "cwd": dir.path(),
            "meta": { "blob": "m".repeat(70 * 1024) },
        });
        let content = format!("{header}\n");

        let plain = dir.path().join("legacy-70k.jsonl");
        std::fs::write(&plain, &content).unwrap();
        assert!(read_header(&plain).is_none(), "read_header must remain capped at 64 KiB");
        assert!(read_checked_header(&plain).is_err(), "read_checked_header must remain capped at 64 KiB");
        let reopened = read_reopen_header(&plain).expect("read_reopen_header must read valid 70 KiB plain header");
        assert_eq!(reopened["session_id"], "legacy-reopen-70k");
        assert_eq!(reopened["cwd"], dir.path().to_string_lossy().as_ref());

        let gz = dir.path().join("legacy-70k-gz.jsonl.gz");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content.as_bytes()).unwrap();
            std::fs::write(&gz, enc.finish().unwrap()).unwrap();
        }
        assert!(read_header(&gz).is_none(), "gzip read_header must remain capped at 64 KiB");
        assert!(read_checked_header(&gz).is_err(), "gzip read_checked_header must remain capped at 64 KiB");
        let reopened_gz = read_reopen_header(&gz).expect("read_reopen_header must read valid 70 KiB gzip header");
        assert_eq!(reopened_gz["session_id"], "legacy-reopen-70k");
        assert_eq!(reopened_gz["cwd"], dir.path().to_string_lossy().as_ref());

        let over_8mib = dir.path().join("over-8mib.jsonl");
        {
            let mut f = File::create(&over_8mib).unwrap();
            f.write_all(b"{\"type\":\"session\",\"version\":3,\"pad\":\"").unwrap();
            f.write_all(&vec![b'z'; crate::compression::MAX_REOPEN_HEADER_LINE_BYTES]).unwrap();
            f.write_all(b"\"}\n").unwrap();
        }
        assert!(read_reopen_header(&over_8mib).is_none(), "read_reopen_header must still reject >8 MiB headers");
    }
}
