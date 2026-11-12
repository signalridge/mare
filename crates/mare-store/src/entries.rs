//! Readers: strict and lenient reads of a session's entries (stat-checked variants), the
//! header alone, and `mare doctor`'s strict scan.

use super::*;
use crate::validate::{blank, complete_lines, scan_file};

/// Strict parse of the complete lines (end frozen when the read starts; an unterminated final
/// entry is still being written or torn and never counts — Codex frozen tail): any line that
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
/// show the skipped count, and a fork copies only the `intact` prefix (SPEC §3.6 part four).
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

/// `mare doctor`'s full strict scan of one session file (SPEC §3.6 part four): every complete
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
    stable_read(path, || {
        crate::format::check_file_header(path)?;
        parse_lines(path)
    })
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
