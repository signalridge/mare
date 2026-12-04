//! Session file version validation.

use super::*;

/// Current session format version (written in the header by the session plugin).
pub const CURRENT_VERSION: u64 = 3;

/// Reject unknown versions before interpreting any entries or writing to the file.
pub fn check_header(header: &Value) -> Result<()> {
    if header.get("type").and_then(Value::as_str) != Some("session") {
        anyhow::bail!("{CORRUPT}: missing session header");
    }
    let version = header.get("version");
    if version.and_then(Value::as_u64) != Some(CURRENT_VERSION) {
        anyhow::bail!(
            "{UNSUPPORTED_VERSION}: found {}, expected {CURRENT_VERSION}",
            version.map_or_else(|| "missing".to_string(), Value::to_string)
        );
    }
    if let Some(run_id) = header.get("run_id")
        && !run_id.as_str().is_some_and(|s| !s.is_empty())
    {
        anyhow::bail!("{CORRUPT}: invalid session header run_id");
    }
    Ok(())
}

/// Check the first complete line, including on checkpoint and reverse-read paths.
pub(crate) fn check_file_header(path: &Path) -> Result<()> {
    let resolved = crate::compression::resolve_read_path(path);
    check_file_header_held(&mut File::open(resolved.as_ref())?, resolved.as_ref())
}

pub(crate) fn check_file_header_held(file: &mut File, path: &Path) -> Result<()> {
    read_checked_header_held_bounded(file, path, crate::compression::MAX_REOPEN_HEADER_LINE_BYTES).map(|_| ())
}

pub(crate) fn read_checked_header_held(file: &mut File, path: &Path) -> Result<Value> {
    read_checked_header_held_bounded(file, path, crate::compression::MAX_HEADER_LINE_BYTES)
}

fn read_checked_header_held_bounded(file: &mut File, path: &Path, max_bytes: usize) -> Result<Value> {
    let is_gz = crate::compression::is_compressed_path(path);
    let line = crate::compression::read_header_from_file_bounded(file, is_gz, max_bytes).with_context(|| {
        if is_gz {
            format!("{CORRUPT}: invalid gzip session header in {}", path.display())
        } else {
            format!("reading session header in {}", path.display())
        }
    })?;
    if !line.ends_with('\n') {
        anyhow::bail!("{CORRUPT}: missing complete session header in {}", path.display());
    }
    let header: Value = serde_json::from_str(&line)
        .with_context(|| format!("{CORRUPT}: invalid session header in {}", path.display()))?;
    check_header(&header)?;
    Ok(header)
}
