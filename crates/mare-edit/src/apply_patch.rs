//! Codex `apply_patch` format: parser, fuzzy context seeking and application.
//!
//! ```text
//! *** Begin Patch
//! *** Add File: path
//! +line
//! *** Update File: path
//! *** Move to: new/path
//! @@ optional context line
//!  context
//! -old
//! +new
//! *** End of File
//! *** Delete File: path
//! *** End Patch
//! ```

use std::path::{Path, PathBuf};

use thiserror::Error;

const BEGIN_PATCH: &str = "*** Begin Patch";
const END_PATCH: &str = "*** End Patch";
const ADD_FILE: &str = "*** Add File: ";
const DELETE_FILE: &str = "*** Delete File: ";
const UPDATE_FILE: &str = "*** Update File: ";
const MOVE_TO: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const CONTEXT_MARKER: &str = "@@ ";
const EMPTY_CONTEXT_MARKER: &str = "@@";

#[derive(Debug, Error)]
pub enum PatchError {
    #[error("invalid patch: {0}")]
    Invalid(String),
    #[error("invalid hunk at line {line}: {message}")]
    InvalidHunk { message: String, line: usize },
    #[error("{0}")]
    Apply(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateChunk {
    /// A line (usually a function/class header) to seek to before matching `old_lines`.
    pub context: Option<String>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    pub is_end_of_file: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Hunk {
    Add { path: PathBuf, contents: String },
    Delete { path: PathBuf },
    Update { path: PathBuf, move_to: Option<PathBuf>, chunks: Vec<UpdateChunk> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Add,
    Delete,
    Update,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileChange {
    pub path: PathBuf,
    pub move_to: Option<PathBuf>,
    pub kind: ChangeKind,
    pub old: Option<String>,
    pub new: Option<String>,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn check_boundaries<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], PatchError> {
    let strict = |ls: &'a [&'a str]| -> Result<&'a [&'a str], PatchError> {
        let first = ls.first().map(|l| l.trim());
        let last = ls.last().map(|l| l.trim());
        match (first, last) {
            (Some(f), Some(l)) if f == BEGIN_PATCH && l == END_PATCH && ls.len() >= 2 => Ok(ls),
            (Some(f), _) if f != BEGIN_PATCH => {
                Err(PatchError::Invalid("the first line of the patch must be '*** Begin Patch'".into()))
            }
            _ => Err(PatchError::Invalid("the last line of the patch must be '*** End Patch'".into())),
        }
    };
    match strict(lines) {
        Ok(l) => Ok(l),
        Err(e) => {
            // Lenient: the model wrapped the patch in a heredoc (`<<'EOF' ... EOF`).
            if lines.len() >= 4 {
                let first = lines[0].trim();
                let last = lines[lines.len() - 1].trim();
                if (first == "<<EOF" || first == "<<'EOF'" || first == "<<\"EOF\"") && last.ends_with("EOF") {
                    return strict(&lines[1..lines.len() - 1]);
                }
            }
            Err(e)
        }
    }
}

pub fn parse_patch(text: &str) -> Result<Vec<Hunk>, PatchError> {
    let all: Vec<&str> = text.trim().lines().collect();
    let lines = check_boundaries(&all)?;
    // offset of `lines` within `all` for error line numbers
    let base = if lines.len() != all.len() { 1 } else { 0 };
    let body = &lines[1..lines.len() - 1];
    let mut hunks = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let line_no = base + i + 2;
        let line = body[i].trim_end();
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        let line = line.trim_start();
        if let Some(path) = line.strip_prefix(ADD_FILE) {
            let mut contents = String::new();
            i += 1;
            while i < body.len() {
                if let Some(rest) = body[i].strip_prefix('+') {
                    contents.push_str(rest);
                    contents.push('\n');
                    i += 1;
                } else {
                    break;
                }
            }
            hunks.push(Hunk::Add { path: PathBuf::from(path.trim()), contents });
        } else if let Some(path) = line.strip_prefix(DELETE_FILE) {
            hunks.push(Hunk::Delete { path: PathBuf::from(path.trim()) });
            i += 1;
        } else if let Some(path) = line.strip_prefix(UPDATE_FILE) {
            let path = PathBuf::from(path.trim());
            i += 1;
            let mut move_to = None;
            if i < body.len()
                && let Some(dest) = body[i].trim_start().strip_prefix(MOVE_TO)
            {
                move_to = Some(PathBuf::from(dest.trim()));
                i += 1;
            }
            let mut chunks = Vec::new();
            while i < body.len() {
                let l = body[i];
                if l.trim().is_empty() {
                    // skip blank lines separating chunks (and directly after the header)
                    i += 1;
                    continue;
                }
                if l.starts_with("***") && l.trim_end() != EOF_MARKER {
                    break;
                }
                let (chunk, used) = parse_chunk(&body[i..], base + i + 2, chunks.is_empty())?;
                chunks.push(chunk);
                i += used;
            }
            if chunks.is_empty() {
                return Err(PatchError::InvalidHunk {
                    message: format!("update hunk for '{}' is empty", path.display()),
                    line: line_no,
                });
            }
            hunks.push(Hunk::Update { path, move_to, chunks });
        } else {
            return Err(PatchError::InvalidHunk {
                message: format!(
                    "'{line}' is not a valid hunk header. Valid headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
                ),
                line: line_no,
            });
        }
    }
    Ok(hunks)
}

fn parse_chunk(
    lines: &[&str],
    line_no: usize,
    allow_missing_context: bool,
) -> Result<(UpdateChunk, usize), PatchError> {
    let mut i = 0;
    let context = if lines[0].trim_end() == EMPTY_CONTEXT_MARKER {
        i = 1;
        None
    } else if let Some(ctx) = lines[0].strip_prefix(CONTEXT_MARKER) {
        i = 1;
        Some(ctx.to_string())
    } else {
        if !allow_missing_context {
            return Err(PatchError::InvalidHunk {
                message: format!("expected '@@' context marker, got: '{}'", lines[0]),
                line: line_no,
            });
        }
        None
    };
    let mut chunk = UpdateChunk { context, old_lines: vec![], new_lines: vec![], is_end_of_file: false };
    let mut changed = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.trim_end() == EOF_MARKER {
            if changed == 0 {
                return Err(PatchError::InvalidHunk { message: "update chunk has no lines".into(), line: line_no + i });
            }
            chunk.is_end_of_file = true;
            i += 1;
            break;
        }
        if changed > 0 && (l.starts_with("@@") || l.starts_with("***")) {
            break;
        }
        if l.starts_with("***") {
            break;
        }
        match l.chars().next() {
            None => {
                chunk.old_lines.push(String::new());
                chunk.new_lines.push(String::new());
            }
            Some(' ') => {
                chunk.old_lines.push(l[1..].to_string());
                chunk.new_lines.push(l[1..].to_string());
            }
            Some('+') => chunk.new_lines.push(l[1..].to_string()),
            Some('-') => chunk.old_lines.push(l[1..].to_string()),
            _ => {
                if changed == 0 {
                    return Err(PatchError::InvalidHunk {
                        message: format!(
                            "unexpected line in update hunk: '{l}'. Every line must start with ' ' (context), '+' or '-'"
                        ),
                        line: line_no + i,
                    });
                }
                break;
            }
        }
        changed += 1;
        i += 1;
    }
    if changed == 0 {
        return Err(PatchError::InvalidHunk { message: "update chunk has no lines".into(), line: line_no + i });
    }
    // Trailing blank context lines (often an artifact of trailing newlines) are harmless but drop
    // pure-empty trailing pairs to improve matching.
    Ok((chunk, i))
}

// ---------------------------------------------------------------------------
// Seeking
// ---------------------------------------------------------------------------

fn normalise_eq(a: &str, b: &str) -> bool {
    a.trim().chars().map(crate::norm_char).eq(b.trim().chars().map(crate::norm_char))
}

/// Find `pattern` in `lines` at or after `start`, with decreasing strictness:
/// exact, trailing-whitespace-insensitive, trim-insensitive, then unicode-punctuation-normalized.
/// With `eof`, match only at the end of the file.
#[cfg(any(test, feature = "test-support"))]
pub fn seek_sequence(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    seek_sequence_impl(lines, pattern, start, eof)
}

fn seek_sequence_impl<S: AsRef<str>>(lines: &[S], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let last = lines.len() - pattern.len();
    let search_start = if eof { last.max(start) } else { start };
    type Eq = dyn Fn(&str, &str) -> bool;
    let passes: [&Eq; 4] =
        [&|a, b| a == b, &|a, b| a.trim_end() == b.trim_end(), &|a, b| a.trim() == b.trim(), &normalise_eq];
    for eq in passes {
        for i in search_start..=last {
            if pattern.iter().enumerate().all(|(k, p)| eq(lines[i + k].as_ref(), p)) {
                return Some(i);
            }
        }
    }
    // an `*** End of File` hunk only matches at the end — never falls back to mid-file
    None
}

// ---------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------

fn resolve(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Normalize path components using the deepest existing canonical directory ancestor for any
/// existing prefix and lexical normalization for missing tail components, without following a
/// final leaf symlink.
fn normalize_entry_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let Some(name) = abs.file_name().map(std::ffi::OsStr::to_os_string) else {
        return dunce::canonicalize(&abs).unwrap_or(abs);
    };
    let parent = abs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    if let Ok(canon_parent) = dunce::canonicalize(parent) {
        return canon_parent.join(name);
    }
    let mut base = PathBuf::new();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = Some(parent);
    while let Some(p) = cur {
        if let Ok(canon) = dunce::canonicalize(p) {
            base = canon;
            break;
        }
        if let Some(seg) = p.file_name() {
            tail.push(seg.to_os_string());
        } else {
            base = p.to_path_buf();
            break;
        }
        cur = p.parent();
    }
    for seg in tail.into_iter().rev() {
        match seg.to_str() {
            Some(".") => {}
            Some("..") => {
                base.pop();
            }
            _ => base.push(seg),
        }
    }
    // Re-apply lexical normalization on the full parent if needed.
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.join(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct EntryId(u64, u64);

fn entry_id_from_path(path: &Path, follow_symlinks: bool) -> std::io::Result<Option<EntryId>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = if follow_symlinks { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
        match meta {
            Ok(m) => Ok(Some(EntryId(m.dev(), m.ino()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            GetFileInformationByHandle,
        };
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if !follow_symlinks {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        let file = match std::fs::OpenOptions::new().read(true).custom_flags(flags).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some(EntryId(
            info.dwVolumeSerialNumber as u64,
            ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        )))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = if follow_symlinks { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
        match meta {
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn real_entry_id(path: &Path) -> std::io::Result<Option<EntryId>> {
    entry_id_from_path(path, false)
}

fn target_entry_id(path: &Path) -> std::io::Result<Option<EntryId>> {
    entry_id_from_path(path, true)
}

fn dir_entry_names(dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        out.push(entry?.file_name());
    }
    Ok(out)
}

fn view_key(path: &Path) -> PathBuf {
    let norm = normalize_entry_path(path);
    let (Some(parent), Some(name)) = (norm.parent(), norm.file_name()) else {
        return norm;
    };
    let Ok(Some(id)) = real_entry_id(&norm) else {
        return norm;
    };
    let Ok(names) = dir_entry_names(parent) else {
        return norm;
    };
    if names.iter().any(|n| n.as_os_str() == name) {
        return norm;
    }
    // Case-alias lookup: if a unique entry in `parent` shares `id`, map to its stored spelling.
    let mut matched = names.into_iter().filter(|n| real_entry_id(&parent.join(n)).ok().flatten() == Some(id));
    if let (Some(stored), None) = (matched.next(), matched.next()) {
        return parent.join(stored);
    }
    norm
}

fn compute_replacements<S: AsRef<str>>(
    original: &[S],
    path: &Path,
    chunks: &[UpdateChunk],
) -> Result<Vec<(usize, usize, Vec<String>)>, PatchError> {
    let mut reps = Vec::new();
    let mut line_index = 0;
    for chunk in chunks {
        if let Some(ctx) = &chunk.context {
            match seek_sequence_impl(original, std::slice::from_ref(ctx), line_index, false) {
                Some(idx) => line_index = idx + 1,
                None => {
                    return Err(PatchError::Apply(format!("failed to find context '{ctx}' in {}", path.display())));
                }
            }
        }
        if chunk.old_lines.is_empty() {
            // pure addition: at the end, or just before a trailing empty line
            let at = if original.last().is_some_and(|s| s.as_ref().is_empty()) {
                original.len() - 1
            } else {
                original.len()
            };
            reps.push((at, 0, chunk.new_lines.clone()));
            continue;
        }
        let mut pattern: &[String] = &chunk.old_lines;
        let mut new_slice: &[String] = &chunk.new_lines;
        let mut found = seek_sequence_impl(original, pattern, line_index, chunk.is_end_of_file);
        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence_impl(original, pattern, line_index, chunk.is_end_of_file);
        }
        match found {
            Some(idx) => {
                reps.push((idx, pattern.len(), new_slice.to_vec()));
                line_index = idx + pattern.len();
            }
            None => {
                return Err(PatchError::Apply(format!(
                    "failed to find expected lines in {}:\n{}",
                    path.display(),
                    chunk.old_lines.join("\n")
                )));
            }
        }
    }
    reps.sort_by_key(|r| r.0);
    Ok(reps)
}

fn derive_update(original: &str, path: &Path, chunks: &[UpdateChunk]) -> Result<String, PatchError> {
    use std::borrow::Cow;
    // a UTF-8 BOM is not part of the first line: match without it, put it back
    let (bom, original) = match original.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", original),
    };
    // every line keeps its own ending (mixed LF/CRLF files stay mixed);
    // new lines take the ending of the line they replace (or the line before an insertion)
    let def: &'static str = crate::line_ending_at(original, 0);
    let mut lines: Vec<Cow<'_, str>> = Vec::new();
    let mut ends: Vec<&'static str> = Vec::new();
    for seg in original.split_inclusive('\n') {
        match seg.strip_suffix("\r\n") {
            Some(body) => {
                lines.push(Cow::Borrowed(body));
                ends.push("\r\n");
            }
            None => match seg.strip_suffix('\n') {
                Some(body) => {
                    lines.push(Cow::Borrowed(body));
                    ends.push("\n");
                }
                None => {
                    lines.push(Cow::Borrowed(seg));
                    ends.push("");
                }
            },
        }
    }
    let reps = compute_replacements(&lines, path, chunks)?;
    for (start, old_len, new) in reps.iter().rev() {
        let end = (*start + *old_len).min(lines.len());
        let pick = |e: &'static str| if e.is_empty() { def } else { e };
        // context lines are part of the range: lines equal at the start / end of the old and new
        // slices keep their own endings; the changed middle takes the ending of its first old line
        // (or of the line before an insertion)
        let old = &lines[*start..end];
        let pre = old.iter().zip(new.iter()).take_while(|(a, b)| a.as_ref() == b.as_str()).count();
        let post =
            old[pre..].iter().rev().zip(new[pre..].iter().rev()).take_while(|(a, b)| a.as_ref() == b.as_str()).count();
        let mid_end = if *start + pre < end {
            pick(ends[*start + pre])
        } else if *start + pre > 0 {
            pick(ends[*start + pre - 1])
        } else {
            ends.first().copied().map(pick).unwrap_or(def)
        };
        let new_ends: Vec<&'static str> = (0..new.len())
            .map(|k| {
                if k < pre {
                    ends[*start + k]
                } else if k >= new.len() - post {
                    ends[end - (new.len() - k)]
                } else {
                    mid_end
                }
            })
            .collect();
        // inserting after an unterminated last line: that line needs a line break now
        if *old_len == 0 && *start > 0 && *start == lines.len() && ends[*start - 1].is_empty() {
            ends[*start - 1] = def;
        }
        lines.splice(*start..end, new.iter().map(|s| Cow::Owned(s.clone())));
        ends.splice(*start..end, new_ends);
        // Any non-final line touched by the hunk that became internal needs a separator.
        let last_idx = ends.len().saturating_sub(1);
        let fix_start = start.saturating_sub(1);
        let fix_end = (*start + new.len()).min(last_idx);
        for e in ends.get_mut(fix_start..fix_end).into_iter().flatten() {
            if e.is_empty() {
                *e = def;
            }
        }
    }
    let mut s = String::from(bom);
    for (i, (l, e)) in lines.iter().zip(&ends).enumerate() {
        s.push_str(l);
        if i + 1 < lines.len() && e.is_empty() {
            s.push_str(def);
        } else {
            s.push_str(e);
        }
    }
    Ok(s)
}

/// Default maximum file size read by `apply_patch` (matches `tools.edit_max_bytes`, 10 MiB).
pub const DEFAULT_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Read a regular UTF-8 file up to `max_bytes`, returning `Ok(None)` when absent (`NotFound`).
pub fn read_file_bounded(path: &Path, what: &str, max_bytes: u64) -> Result<Option<String>, PatchError> {
    use std::io::Read;
    let map_io = |source: std::io::Error| PatchError::Io {
        context: format!("failed to read file to {what} {}", path.display()),
        source,
    };
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(map_io(e)),
    };
    if !meta.is_file() {
        return Err(PatchError::Io {
            context: format!("cannot {what} {}: not a regular file", path.display()),
            source: std::io::Error::other("not a regular file"),
        });
    }
    if meta.len() > max_bytes {
        return Err(PatchError::Io {
            context: format!(
                "cannot {what} {}: {} bytes exceeds {}-byte limit (too_large)",
                path.display(),
                meta.len(),
                max_bytes
            ),
            source: std::io::Error::other("file too large"),
        });
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(map_io(e)),
    };
    let fmeta = file.metadata().map_err(map_io)?;
    if !fmeta.is_file() {
        return Err(PatchError::Io {
            context: format!("cannot {what} {}: not a regular file", path.display()),
            source: std::io::Error::other("not a regular file"),
        });
    }
    let mut buf = Vec::with_capacity(fmeta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf).map_err(map_io)?;
    if buf.len() as u64 > max_bytes {
        return Err(PatchError::Io {
            context: format!("cannot {what} {}: content exceeds {}-byte limit (too_large)", path.display(), max_bytes),
            source: std::io::Error::other("file too large"),
        });
    }
    String::from_utf8(buf).map(Some).map_err(|_| PatchError::Io {
        // a non-UTF-8 text file is a typed refusal, not an I/O mystery
        context: format!("cannot {what} {}: invalid UTF-8 text (not_text)", path.display()),
        source: std::io::Error::from(std::io::ErrorKind::InvalidData),
    })
}

/// Dry-run: parse the patch and compute every file's old/new contents without writing.
///
/// Hunks apply in order against an in-memory view of the files,
/// so a later hunk sees the effect of an earlier one on the same path.
#[cfg(test)]
pub fn compute_changes(text: &str, cwd: &Path) -> Result<Vec<FileChange>, PatchError> {
    compute_changes_with_max_bytes(text, cwd, DEFAULT_FILE_MAX_BYTES)
}

/// Dry-run with an explicit per-file maximum read size (`max_bytes`).
pub fn compute_changes_with_max_bytes(text: &str, cwd: &Path, max_bytes: u64) -> Result<Vec<FileChange>, PatchError> {
    compute_changes_with_reader(text, cwd, |path, what| read_file_bounded(path, what, max_bytes))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ContentKey {
    Target(EntryId),
    Path(PathBuf),
}

fn disk_content_key(abs: &Path, abs_key: &Path) -> ContentKey {
    match target_entry_id(abs) {
        Ok(Some(id)) => ContentKey::Target(id),
        _ => ContentKey::Path(abs_key.to_path_buf()),
    }
}

fn read_existing<F>(
    entries: &mut std::collections::HashMap<PathBuf, Option<ContentKey>>,
    contents: &mut std::collections::HashMap<ContentKey, String>,
    abs: &Path,
    abs_key: &Path,
    what: &str,
    default_ck: ContentKey,
    read_file: &mut F,
) -> Result<(String, ContentKey), PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    let not_found = || PatchError::Io {
        context: format!("failed to read file to {what} {}", abs.display()),
        source: std::io::Error::from(std::io::ErrorKind::NotFound),
    };
    let ck = match entries.get(abs_key) {
        Some(Some(ck)) => ck.clone(),
        Some(None) => return Err(not_found()),
        None => default_ck,
    };
    let text = match contents.get(&ck) {
        Some(s) => s.clone(),
        None => {
            let s = read_file(abs, what)?.ok_or_else(not_found)?;
            contents.insert(ck.clone(), s.clone());
            s
        }
    };
    entries.entry(abs_key.to_path_buf()).or_insert_with(|| Some(ck.clone()));
    Ok((text, ck))
}

/// Dry-run with a caller-supplied file reader callback so policy resolution, symlink checks, and
/// bounded reads execute through a single unified read entrypoint.
///
/// `read_file(abs_path, what)` returns `Ok(Some(text))` for an existing readable file, `Ok(None)`
/// when the file does not exist (`NotFound`), or `Err(PatchError)` to abort planning.
pub fn compute_changes_with_reader<F>(text: &str, cwd: &Path, read_file: F) -> Result<Vec<FileChange>, PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    compute_changes_with_reader_inner(text, cwd, true, None, read_file)
}

/// Pure dry-run that never inspects the local filesystem (for remote targets).
/// `content_key` maps each resolved entry path to its canonical target path so symlinks
/// reaching the same file share one buffered content slot instead of losing earlier edits.
pub fn compute_changes_virtual<F>(
    text: &str,
    cwd: &Path,
    content_key: &(dyn Fn(&Path) -> PathBuf + Sync),
    read_file: F,
) -> Result<Vec<FileChange>, PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    compute_changes_with_reader_inner(text, cwd, false, Some(content_key), read_file)
}

fn compute_changes_with_reader_inner<F>(
    text: &str,
    cwd: &Path,
    use_local_fs: bool,
    content_key: Option<&(dyn Fn(&Path) -> PathBuf + Sync)>,
    mut read_file: F,
) -> Result<Vec<FileChange>, PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    let hunks = parse_patch(text)?;
    if hunks.is_empty() {
        return Err(PatchError::Invalid("patch contains no file operations".into()));
    }
    let key_of = |p: &Path| {
        if use_local_fs { view_key(p) } else { normalize_entry_path(p) }
    };
    let ck_of = |p: &Path, k: &Path| {
        if use_local_fs {
            disk_content_key(p, k)
        } else if let Some(f) = content_key {
            ContentKey::Path(f(p))
        } else {
            ContentKey::Path(k.to_path_buf())
        }
    };
    // normalized entry key -> content identity (None = deleted/moved away by an earlier hunk)
    let mut entries: std::collections::HashMap<PathBuf, Option<ContentKey>> = std::collections::HashMap::new();
    // live buffered contents keyed by target file identity (or normalized path when created/unidentified)
    let mut contents: std::collections::HashMap<ContentKey, String> = std::collections::HashMap::new();
    let mut out = Vec::new();
    for h in hunks {
        match h {
            Hunk::Add { path, contents: new_contents } => {
                let abs = resolve(cwd, &path);
                let key = key_of(&abs);
                let (old, ck) = match entries.get(&key) {
                    Some(Some(ck)) => (contents.get(ck).cloned(), ck.clone()),
                    Some(None) => (None, ContentKey::Path(key.clone())),
                    None => {
                        let ck = ck_of(&abs, &key);
                        let old = match contents.get(&ck) {
                            Some(v) => Some(v.clone()),
                            None => read_file(&abs, "overwrite")?,
                        };
                        (old, ck)
                    }
                };
                contents.insert(ck.clone(), new_contents.clone());
                entries.insert(key, Some(ck));
                out.push(FileChange { path: abs, move_to: None, kind: ChangeKind::Add, old, new: Some(new_contents) });
            }
            Hunk::Delete { path } => {
                let abs = resolve(cwd, &path);
                let key = key_of(&abs);
                let (old, _) = read_existing(
                    &mut entries,
                    &mut contents,
                    &abs,
                    &key,
                    "delete",
                    ck_of(&abs, &key),
                    &mut read_file,
                )?;
                entries.insert(key, None);
                out.push(FileChange { path: abs, move_to: None, kind: ChangeKind::Delete, old: Some(old), new: None });
            }
            Hunk::Update { path, move_to, chunks } => {
                let abs = resolve(cwd, &path);
                let abs_key = key_of(&abs);
                let (old, src_ck) = read_existing(
                    &mut entries,
                    &mut contents,
                    &abs,
                    &abs_key,
                    "update",
                    ck_of(&abs, &abs_key),
                    &mut read_file,
                )?;
                let new = derive_update(&old, &path, &chunks)?;
                let dest = move_to.map(|m| resolve(cwd, &m));
                match &dest {
                    Some(d) => {
                        let dest_key = key_of(d);
                        if dest_key != abs_key {
                            entries.insert(abs_key, None);
                            let dest_ck = match entries.get(&dest_key) {
                                Some(Some(ck)) => ck.clone(),
                                Some(None) => ContentKey::Path(dest_key.clone()),
                                None => ck_of(d, &dest_key),
                            };
                            contents.insert(dest_ck.clone(), new.clone());
                            entries.insert(dest_key, Some(dest_ck));
                        } else {
                            contents.insert(src_ck, new.clone());
                        }
                    }
                    None => {
                        contents.insert(src_ck, new.clone());
                    }
                }
                out.push(FileChange {
                    path: abs,
                    move_to: dest,
                    kind: ChangeKind::Update,
                    old: Some(old),
                    new: Some(new),
                });
            }
        }
    }
    Ok(out)
}

/// Summary of changes: `A path`, `M path`, `D path`.
pub fn summarize(changes: &[FileChange]) -> String {
    let mut out = String::from("Success. Updated the following files:\n");
    for c in changes {
        let (tag, p) = match c.kind {
            ChangeKind::Add => ("A", &c.path),
            ChangeKind::Delete => ("D", &c.path),
            ChangeKind::Update => ("M", c.move_to.as_ref().unwrap_or(&c.path)),
        };
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{tag} {}\n", p.display()));
    }
    out
}

#[cfg(test)]
#[path = "apply_patch_tests.rs"]
mod tests;
