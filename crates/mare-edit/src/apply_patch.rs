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
    let search_start = if eof { last } else { start };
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryId(u64, u64);

fn entry_id(path: &Path) -> std::io::Result<Option<EntryId>> {
    #[cfg(test)]
    if let Some(id) = test_hooks::entry_id_override(path)? {
        return Ok(id);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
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
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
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
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn dir_entry_names(dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
    #[cfg(test)]
    if let Some(names) = test_hooks::read_dir_override(dir)? {
        return Ok(names);
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        out.push(entry?.file_name());
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MoveKind {
    SameEntry,
    CaseOnlyRename { real_dir: PathBuf },
    DistinctEntries,
}

fn canonical_dir(dir: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(dir)
}

fn classify_move(src: &Path, dest: &Path) -> Result<MoveKind, PatchError> {
    let map_err = |what: &str, path: &Path, source: std::io::Error| PatchError::Io {
        context: format!("failed to {what} {}", path.display()),
        source,
    };
    let Some(src_id) = entry_id(src).map_err(|e| map_err("inspect", src, e))? else {
        return Ok(MoveKind::DistinctEntries);
    };
    let Some(dest_id) = entry_id(dest).map_err(|e| map_err("inspect", dest, e))? else {
        return Ok(MoveKind::DistinctEntries);
    };
    if src_id != dest_id {
        return Ok(MoveKind::DistinctEntries);
    }
    let src_parent = src.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let dest_parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let real_src_dir = canonical_dir(src_parent).map_err(|e| map_err("canonicalize parent directory", src, e))?;
    let real_dest_dir = canonical_dir(dest_parent).map_err(|e| map_err("canonicalize parent directory", dest, e))?;
    if real_src_dir != real_dest_dir {
        let src_dir_id = entry_id(&real_src_dir).map_err(|e| map_err("inspect", &real_src_dir, e))?;
        let dest_dir_id = entry_id(&real_dest_dir).map_err(|e| map_err("inspect", &real_dest_dir, e))?;
        match (src_dir_id, dest_dir_id) {
            (Some(a), Some(b)) if a == b => {}
            _ => return Ok(MoveKind::DistinctEntries),
        }
    }
    let Some(src_name) = src.file_name() else {
        return Err(PatchError::Apply(format!("cannot inspect move source name {}", src.display())));
    };
    let Some(dest_name) = dest.file_name() else {
        return Err(PatchError::Apply(format!("cannot inspect move destination name {}", dest.display())));
    };
    if src_name == dest_name {
        return Ok(MoveKind::SameEntry);
    }
    let names = dir_entry_names(&real_src_dir).map_err(|source| PatchError::Io {
        context: format!("cannot verify directory entries for {} -> {}", src.display(), dest.display()),
        source,
    })?;
    let src_exact = names.iter().any(|n| n.as_os_str() == src_name);
    let dest_exact = names.iter().any(|n| n.as_os_str() == dest_name);
    if src_exact && dest_exact {
        return Ok(MoveKind::DistinctEntries);
    }
    // Disambiguate which member(s) in `real_src_dir` share `src_id` (case-aliased hardlinks vs single entry).
    let mut same_id: Vec<std::ffi::OsString> = Vec::new();
    for n in &names {
        let entry_path = real_src_dir.join(n);
        if entry_id(&entry_path).map_err(|e| map_err("inspect", &entry_path, e))? == Some(src_id) {
            same_id.push(n.clone());
        }
    }
    if same_id.len() == 1 {
        let only = &same_id[0];
        return if only.as_os_str() == dest_name {
            Ok(MoveKind::SameEntry)
        } else {
            Ok(MoveKind::CaseOnlyRename { real_dir: real_src_dir })
        };
    }
    if same_id.len() >= 2 {
        let resolve_member = |target: &std::ffi::OsStr| -> Option<usize> {
            if let Some(pos) = same_id.iter().position(|n| n.as_os_str() == target) {
                return Some(pos);
            }
            let target_lower = target.to_string_lossy().to_lowercase();
            let mut matches = same_id
                .iter()
                .enumerate()
                .filter(|(_, n)| n.to_string_lossy().to_lowercase() == target_lower)
                .map(|(idx, _)| idx);
            match (matches.next(), matches.next()) {
                (Some(idx), None) => Some(idx),
                _ => None,
            }
        };
        if let (Some(si), Some(di)) = (resolve_member(src_name), resolve_member(dest_name)) {
            if si != di {
                return Ok(MoveKind::DistinctEntries);
            }
            return if same_id[si].as_os_str() == dest_name {
                Ok(MoveKind::SameEntry)
            } else {
                Ok(MoveKind::CaseOnlyRename { real_dir: real_src_dir })
            };
        }
    }
    Err(PatchError::Apply(format!(
        "cannot tell whether {} and {} refer to the same directory entry",
        src.display(),
        dest.display()
    )))
}

fn view_key(path: &Path) -> PathBuf {
    let norm = normalize_entry_path(path);
    let (Some(parent), Some(name)) = (norm.parent(), norm.file_name()) else {
        return norm;
    };
    let Ok(Some(id)) = entry_id(&norm) else {
        return norm;
    };
    let Ok(names) = dir_entry_names(parent) else {
        return norm;
    };
    if names.iter().any(|n| n.as_os_str() == name) {
        return norm;
    }
    // Case-alias lookup: if a unique entry in `parent` shares `id`, map to its stored spelling.
    let mut matched = names.into_iter().filter(|n| entry_id(&parent.join(n)).ok().flatten() == Some(id));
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
pub fn compute_changes(text: &str, cwd: &Path) -> Result<Vec<FileChange>, PatchError> {
    compute_changes_with_max_bytes(text, cwd, DEFAULT_FILE_MAX_BYTES)
}

/// Dry-run with an explicit per-file maximum read size (`max_bytes`).
pub fn compute_changes_with_max_bytes(text: &str, cwd: &Path, max_bytes: u64) -> Result<Vec<FileChange>, PatchError> {
    compute_changes_with_reader(text, cwd, |path, what| read_file_bounded(path, what, max_bytes))
}

fn read_existing<F>(
    view: &std::collections::HashMap<PathBuf, Option<String>>,
    abs: &Path,
    abs_key: &Path,
    what: &str,
    read_file: &mut F,
) -> Result<String, PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    let not_found = || PatchError::Io {
        context: format!("failed to read file to {what} {}", abs.display()),
        source: std::io::Error::from(std::io::ErrorKind::NotFound),
    };
    match view.get(abs_key) {
        Some(Some(s)) => Ok(s.clone()),
        Some(None) => Err(not_found()),
        None => read_file(abs, what)?.ok_or_else(not_found),
    }
}

/// Dry-run with a caller-supplied file reader callback so policy resolution, symlink checks, and
/// bounded reads execute through a single unified read entrypoint.
///
/// `read_file(abs_path, what)` returns `Ok(Some(text))` for an existing readable file, `Ok(None)`
/// when the file does not exist (`NotFound`), or `Err(PatchError)` to abort planning.
pub fn compute_changes_with_reader<F>(text: &str, cwd: &Path, mut read_file: F) -> Result<Vec<FileChange>, PatchError>
where
    F: FnMut(&Path, &str) -> Result<Option<String>, PatchError>,
{
    let hunks = parse_patch(text)?;
    if hunks.is_empty() {
        return Err(PatchError::Invalid("patch contains no file operations".into()));
    }
    // normalized entry key -> current contents (None = deleted by an earlier hunk)
    let mut view: std::collections::HashMap<PathBuf, Option<String>> = std::collections::HashMap::new();
    let mut out = Vec::new();
    for h in hunks {
        match h {
            Hunk::Add { path, contents } => {
                let abs = resolve(cwd, &path);
                let key = view_key(&abs);
                let old = match view.get(&key) {
                    Some(v) => v.clone(),
                    None => read_file(&abs, "overwrite")?,
                };
                view.insert(key, Some(contents.clone()));
                out.push(FileChange { path: abs, move_to: None, kind: ChangeKind::Add, old, new: Some(contents) });
            }
            Hunk::Delete { path } => {
                let abs = resolve(cwd, &path);
                let key = view_key(&abs);
                let old = read_existing(&view, &abs, &key, "delete", &mut read_file)?;
                view.insert(key, None);
                out.push(FileChange { path: abs, move_to: None, kind: ChangeKind::Delete, old: Some(old), new: None });
            }
            Hunk::Update { path, move_to, chunks } => {
                let abs = resolve(cwd, &path);
                let abs_key = view_key(&abs);
                let old = read_existing(&view, &abs, &abs_key, "update", &mut read_file)?;
                let new = derive_update(&old, &path, &chunks)?;
                let dest = move_to.map(|m| resolve(cwd, &m));
                match &dest {
                    Some(d) => {
                        let dest_key = view_key(d);
                        if dest_key != abs_key {
                            view.insert(abs_key, None);
                            view.insert(dest_key, Some(new.clone()));
                        } else {
                            view.insert(abs_key, Some(new.clone()));
                        }
                    }
                    None => {
                        view.insert(abs_key, Some(new.clone()));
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

fn write(path: &Path, data: &str) -> Result<(), PatchError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| PatchError::Io {
            context: format!("failed to create parent directories for {}", path.display()),
            source,
        })?;
    }
    std::fs::write(path, data)
        .map_err(|source| PatchError::Io { context: format!("failed to write {}", path.display()), source })
}

fn rename_entry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(res) = test_hooks::rename_override(from, to) {
        return res;
    }
    std::fs::rename(from, to)
}

fn entry_exists(path: &Path) -> bool {
    entry_id(path).ok().flatten().is_some()
}

fn commit_case_only_rename(src: &Path, dest: &Path, real_dir: &Path) -> Result<(), PatchError> {
    let src_name =
        src.file_name().ok_or_else(|| PatchError::Apply(format!("invalid move source {}", src.display())))?;
    let dest_name =
        dest.file_name().ok_or_else(|| PatchError::Apply(format!("invalid move destination {}", dest.display())))?;
    // Operate inside `real_dir` so aliased/bind-mounted parent paths never cross mount boundaries.
    let src_in_dir = real_dir.join(src_name);
    let dest_in_dir = real_dir.join(dest_name);
    let io_err = |context: String, source: std::io::Error| PatchError::Io { context, source };
    rename_entry(&src_in_dir, &dest_in_dir).map_err(|source| {
        io_err(format!("failed to rename {} to {}", src_in_dir.display(), dest_in_dir.display()), source)
    })?;

    let check_listed = || -> Result<bool, PatchError> {
        let names = dir_entry_names(real_dir)
            .map_err(|source| io_err(format!("cannot verify renamed directory entry {}", dest.display()), source))?;
        Ok(names.iter().any(|n| n.as_os_str() == dest_name))
    };
    if check_listed()? {
        return Ok(());
    }

    // On POSIX case-insensitive directories (e.g. ext4 casefold), `rename(a, A)` onto the same
    // directory entry can succeed as a no-op keeping the old spelling. Hop through a free sibling
    // name in `real_dir`, restoring `src` if the second rename fails.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut tmp = None;
    for _ in 0..8 {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = real_dir.join(format!(".mare-case-{}-{n}", std::process::id()));
        if !entry_exists(&candidate) {
            tmp = Some(candidate);
            break;
        }
    }
    let tmp = tmp.ok_or_else(|| {
        PatchError::Apply(format!(
            "failed to allocate temporary name to rename {} to {}",
            src.display(),
            dest.display()
        ))
    })?;

    rename_entry(&src_in_dir, &tmp)
        .map_err(|source| io_err(format!("failed to rename {} to {}", src_in_dir.display(), tmp.display()), source))?;
    if let Err(source) = rename_entry(&tmp, &dest_in_dir) {
        let _ = rename_entry(&tmp, &src_in_dir);
        return Err(io_err(format!("failed to rename {} to {}", tmp.display(), dest_in_dir.display()), source));
    }
    if !check_listed()? {
        return Err(PatchError::Apply(format!(
            "directory entry spelling did not update to {} after rename",
            dest.display()
        )));
    }
    Ok(())
}

/// Compute all changes first (so a failing hunk writes nothing), then write them.
pub fn apply_patch(text: &str, cwd: &Path) -> Result<Vec<FileChange>, PatchError> {
    apply_patch_with_max_bytes(text, cwd, DEFAULT_FILE_MAX_BYTES)
}

/// Compute and apply all changes with an explicit per-file maximum read size (`max_bytes`).
pub fn apply_patch_with_max_bytes(text: &str, cwd: &Path, max_bytes: u64) -> Result<Vec<FileChange>, PatchError> {
    let changes = compute_changes_with_max_bytes(text, cwd, max_bytes)?;
    for c in &changes {
        match c.kind {
            ChangeKind::Add => write(&c.path, c.new.as_deref().unwrap_or_default())?,
            ChangeKind::Delete => std::fs::remove_file(&c.path).map_err(|source| PatchError::Io {
                context: format!("failed to delete {}", c.path.display()),
                source,
            })?,
            ChangeKind::Update => {
                let data = c.new.as_deref().unwrap_or_default();
                if let Some(dest) = &c.move_to {
                    match classify_move(&c.path, dest)? {
                        MoveKind::SameEntry => {
                            write(dest, data)?;
                        }
                        MoveKind::CaseOnlyRename { real_dir } => {
                            write(&c.path, data)?;
                            commit_case_only_rename(&c.path, dest, &real_dir)?;
                        }
                        MoveKind::DistinctEntries => {
                            write(dest, data)?;
                            std::fs::remove_file(&c.path).map_err(|source| PatchError::Io {
                                context: format!("failed to remove original {}", c.path.display()),
                                source,
                            })?;
                        }
                    }
                } else {
                    write(&c.path, data)?;
                }
            }
        }
    }
    Ok(changes)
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
mod test_hooks {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    type EntryIdFn = Box<dyn Fn(&Path) -> std::io::Result<Option<super::EntryId>>>;
    type ReadDirFn = Box<dyn Fn(&Path) -> std::io::Result<Option<Vec<OsString>>>>;
    type RenameFn = Box<dyn Fn(&Path, &Path) -> Option<std::io::Result<()>>>;

    #[derive(Default)]
    pub(super) struct Hooks {
        pub(super) entry_id: Option<EntryIdFn>,
        pub(super) read_dir: Option<ReadDirFn>,
        pub(super) rename: Option<RenameFn>,
    }

    thread_local! {
        static HOOKS: RefCell<Hooks> = RefCell::new(Hooks::default());
    }

    pub(super) struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOKS.with(|h| *h.borrow_mut() = Hooks::default());
        }
    }

    pub(super) fn install(hooks: Hooks) -> Reset {
        HOOKS.with(|h| *h.borrow_mut() = hooks);
        Reset
    }

    pub(super) fn entry_id_override(path: &Path) -> std::io::Result<Option<Option<super::EntryId>>> {
        HOOKS.with(|h| {
            let b = h.borrow();
            match &b.entry_id {
                Some(f) => f(path).map(Some),
                None => Ok(None),
            }
        })
    }

    pub(super) fn read_dir_override(dir: &Path) -> std::io::Result<Option<Vec<OsString>>> {
        HOOKS.with(|h| {
            let b = h.borrow();
            match &b.read_dir {
                Some(f) => f(dir),
                None => Ok(None),
            }
        })
    }

    pub(super) fn rename_override(from: &Path, to: &Path) -> Option<std::io::Result<()>> {
        HOOKS.with(|h| h.borrow().rename.as_ref().and_then(|f| f(from, to)))
    }

    #[allow(dead_code)]
    pub(super) fn same_dir(a: &Path, b: &Path) -> bool {
        dunce::canonicalize(a).ok() == dunce::canonicalize(b).ok()
    }

    #[allow(dead_code)]
    pub(super) fn normalize(p: &Path) -> PathBuf {
        super::normalize_entry_path(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn wrap(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    #[test]
    fn later_hunks_see_earlier_ones() {
        // Hunks apply one after another; two updates of one file must both land
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let p = wrap(
            "*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: a.txt\n@@\n-three\n+THREE\n\
             *** Add File: b.txt\n+x\n*** Update File: b.txt\n@@\n-x\n+y",
        );
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "ONE\ntwo\nTHREE\n");
        assert_eq!(fs::read_to_string(dir.path().join("b.txt")).unwrap(), "y\n");
    }

    #[test]
    fn blank_line_between_chunks_after_eof_marker() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a\nb\n").unwrap();
        let p = wrap("*** Update File: a.txt\n@@\n-b\n+B\n*** End of File\n\n@@\n+last");
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "a\nB\nlast\n");
    }

    #[test]
    fn parse_all_kinds() {
        let p = wrap(
            "*** Add File: a.txt\n+x\n+y\n*** Delete File: d.txt\n*** Update File: u.py\n*** Move to: v.py\n@@ def f():\n-    pass\n+    return 1",
        );
        let h = parse_patch(&p).unwrap();
        assert_eq!(h[0], Hunk::Add { path: "a.txt".into(), contents: "x\ny\n".into() });
        assert_eq!(h[1], Hunk::Delete { path: "d.txt".into() });
        assert_eq!(
            h[2],
            Hunk::Update {
                path: "u.py".into(),
                move_to: Some("v.py".into()),
                chunks: vec![UpdateChunk {
                    context: Some("def f():".into()),
                    old_lines: vec!["    pass".into()],
                    new_lines: vec!["    return 1".into()],
                    is_end_of_file: false
                }]
            }
        );
    }

    #[test]
    fn parse_errors() {
        assert!(matches!(parse_patch("bad"), Err(PatchError::Invalid(_))));
        assert!(matches!(parse_patch("*** Begin Patch\nbad"), Err(PatchError::Invalid(_))));
        assert!(matches!(parse_patch(&wrap("*** Frobnicate: x")), Err(PatchError::InvalidHunk { .. })));
        assert!(matches!(parse_patch(&wrap("*** Update File: x")), Err(PatchError::InvalidHunk { .. })));
    }

    #[test]
    fn heredoc_lenient() {
        let p = format!("<<'EOF'\n{}\nEOF", wrap("*** Add File: a\n+1"));
        assert_eq!(parse_patch(&p).unwrap().len(), 1);
    }

    #[test]
    fn add_update_delete_move() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(d.join("u.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(d.join("gone.txt"), "bye\n").unwrap();
        fs::write(d.join("m.txt"), "a\nb\n").unwrap();
        let p = wrap(
            "*** Add File: sub/new.txt\n+hello\n*** Update File: u.txt\n@@\n one\n-two\n+TWO\n three\n*** Delete File: gone.txt\n*** Update File: m.txt\n*** Move to: moved/m2.txt\n@@\n-a\n+A",
        );
        let ch = apply_patch(&p, d).unwrap();
        assert_eq!(fs::read_to_string(d.join("sub/new.txt")).unwrap(), "hello\n");
        assert_eq!(fs::read_to_string(d.join("u.txt")).unwrap(), "one\nTWO\nthree\n");
        assert!(!d.join("gone.txt").exists());
        assert!(!d.join("m.txt").exists());
        assert_eq!(fs::read_to_string(d.join("moved/m2.txt")).unwrap(), "A\nb\n");
        let s = summarize(&ch);
        assert!(s.contains("A ") && s.contains("M ") && s.contains("D "));
    }

    #[test]
    fn multiple_chunks_and_context() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.py");
        fs::write(&f, "def a():\n    x = 1\n\ndef b():\n    x = 1\n").unwrap();
        let p = wrap("*** Update File: f.py\n@@ def a():\n-    x = 1\n+    x = 2\n@@ def b():\n-    x = 1\n+    x = 3");
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "def a():\n    x = 2\n\ndef b():\n    x = 3\n");
    }

    #[test]
    fn bom_is_kept_and_ignored_for_matching() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f"), "\u{feff}a\r\nb\r\n").unwrap();
        let ch = compute_changes("*** Begin Patch\n*** Update File: f\n@@\n-a\n+A\n*** End Patch", dir.path()).unwrap();
        assert_eq!(ch[0].new.as_deref(), Some("\u{feff}A\r\nb\r\n"));
    }

    #[test]
    fn line_endings_preserved() {
        // CRLF stays CRLF (the patch itself is LF), LF files stay LF
        let dir = tempfile::tempdir().unwrap();
        let (w, u) = (dir.path().join("w.txt"), dir.path().join("u.txt"));
        fs::write(&w, "a\r\nb\r\nc\r\n").unwrap();
        fs::write(&u, "a\nb\nc\n").unwrap();
        let p = wrap("*** Update File: w.txt\n@@\n a\n-b\n+B\n*** Update File: u.txt\n@@\n a\n-b\n+B");
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&w).unwrap(), "a\r\nB\r\nc\r\n");
        assert_eq!(fs::read_to_string(&u).unwrap(), "a\nB\nc\n");
    }

    #[test]
    fn end_of_file_marker() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.txt");
        fs::write(&f, "x\ny\nx\n").unwrap();
        let p = wrap("*** Update File: f.txt\n@@\n-x\n+z\n*** End of File");
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "x\ny\nz\n");
    }

    #[test]
    fn fuzzy_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.txt");
        fs::write(&f, "  foo   \n\u{201C}q\u{201D}\n").unwrap();
        let p = wrap("*** Update File: f.txt\n@@\n-foo\n-\"q\"\n+bar");
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "bar\n");
    }

    #[test]
    fn missing_lines_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.txt");
        fs::write(&f, "a\n").unwrap();
        let p = wrap("*** Add File: n.txt\n+x\n*** Update File: f.txt\n@@\n-zzz\n+y");
        let e = apply_patch(&p, dir.path()).unwrap_err();
        assert!(e.to_string().contains("failed to find expected lines"));
        assert!(!dir.path().join("n.txt").exists());
    }

    /// an `*** End of File` hunk matches at the end only, never mid-file
    #[test]
    fn eof_hunks_match_only_at_the_end() {
        let lines: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(seek_sequence(&lines, &["a".to_string()], 0, true), None);
        assert_eq!(seek_sequence(&lines, &["c".to_string()], 0, true), Some(2));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "x\nend\nx\n").unwrap();
        let p = "*** Begin Patch\n*** Update File: f.txt\n@@\n-end\n+END\n*** End of File\n*** End Patch";
        assert!(compute_changes(p, dir.path()).is_err(), "the mid-file 'end' must not match an EOF hunk");
    }

    /// a pure addition goes before a trailing empty line
    #[test]
    fn pure_additions_go_before_a_trailing_empty_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\n\n").unwrap();
        let p = "*** Begin Patch\n*** Update File: f.txt\n@@\n+b\n*** End Patch";
        let ch = compute_changes(p, dir.path()).unwrap();
        assert_eq!(ch[0].new.as_deref(), Some("a\nb\n\n"));
    }

    /// mixed line endings: untouched lines keep theirs, new lines take the replaced line's;
    /// a file without a final newline gets one (CRLF files get CRLF)
    #[test]
    fn line_endings_follow_the_edited_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("m.txt"), "one\r\ntwo\nthree\r\n").unwrap();
        let p = "*** Begin Patch\n*** Update File: m.txt\n@@\n one\n-two\n+TWO\n+2b\n three\n*** End Patch";
        let ch = compute_changes(p, dir.path()).unwrap();
        assert_eq!(ch[0].new.as_deref(), Some("one\r\nTWO\n2b\nthree\r\n"));
        std::fs::write(dir.path().join("n.txt"), "a\nb").unwrap();
        std::fs::write(dir.path().join("w.txt"), "a\r\nb").unwrap();
        let p = |f: &str| format!("*** Begin Patch\n*** Update File: {f}\n@@\n a\n-b\n+B\n*** End Patch");
        assert_eq!(compute_changes(&p("n.txt"), dir.path()).unwrap()[0].new.as_deref(), Some("a\nB\n"));
        assert_eq!(compute_changes(&p("w.txt"), dir.path()).unwrap()[0].new.as_deref(), Some("a\r\nB\r\n"));
    }

    /// two sections for the same path chain in memory (the second sees the first's result)
    #[test]
    fn same_path_sections_chain() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\nb\nc\n").unwrap();
        let p =
            "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+A\n*** Update File: f.txt\n@@\n-c\n+C\n*** End Patch";
        let ch = compute_changes(p, dir.path()).unwrap();
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1].old.as_deref(), Some("A\nb\nc\n"));
        assert_eq!(ch[1].new.as_deref(), Some("A\nb\nC\n"));
    }

    /// a non-UTF-8 text file is a typed `not_text` refusal
    #[test]
    fn non_utf8_files_are_not_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("l.txt"), b"caf\xe9\n").unwrap();
        let p = "*** Begin Patch\n*** Update File: l.txt\n@@\n-x\n+y\n*** End Patch";
        let e = compute_changes(p, dir.path()).unwrap_err().to_string();
        assert!(e.contains("not_text"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_and_oversized_files_are_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.txt");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");
        let p_fifo = "*** Begin Patch\n*** Update File: pipe.txt\n@@\n-x\n+y\n*** End Patch";
        let err_fifo = compute_changes(p_fifo, dir.path()).unwrap_err().to_string();
        assert!(err_fifo.contains("not a regular file"), "{err_fifo}");

        let big = dir.path().join("big.txt");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(DEFAULT_FILE_MAX_BYTES + 1).unwrap();
        let p_big = "*** Begin Patch\n*** Update File: big.txt\n@@\n-x\n+y\n*** End Patch";
        let err_big = compute_changes(p_big, dir.path()).unwrap_err().to_string();
        assert!(err_big.contains("too_large"), "{err_big}");
    }

    #[test]
    fn invalid_hunks_and_missing_context_fail_with_structured_errors() {
        // Empty patch contains no file operations.
        let dir = tempfile::tempdir().unwrap();
        let err = compute_changes("*** Begin Patch\n\n*** End Patch", dir.path()).unwrap_err().to_string();
        assert!(err.contains("no file operations"), "{err}");

        // Second chunk missing @@ marker must error.
        let missing_at = wrap("*** Update File: a.txt\n@@\n-a\n+b\nbad_line");
        assert!(matches!(parse_patch(&missing_at), Err(PatchError::InvalidHunk { .. })));

        // Update chunk with no +/-/context lines must error.
        let empty_chunk = wrap("*** Update File: a.txt\n@@\n*** End Patch");
        assert!(matches!(parse_patch(&empty_chunk), Err(PatchError::InvalidHunk { .. })));
        let empty_eof = wrap("*** Update File: a.txt\n@@\n*** End of File");
        assert!(matches!(parse_patch(&empty_eof), Err(PatchError::InvalidHunk { .. })));

        // Unexpected prefix in first line of update chunk must error.
        let bad_prefix = wrap("*** Update File: a.txt\n@@\n?unexpected");
        assert!(matches!(parse_patch(&bad_prefix), Err(PatchError::InvalidHunk { .. })));

        // Empty blank line inside an update chunk counts as context line.
        fs::write(dir.path().join("blank.txt"), "a\n\nb\n").unwrap();
        let blank_ctx = wrap("*** Update File: blank.txt\n@@\n a\n\n-b\n+B");
        apply_patch(&blank_ctx, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("blank.txt")).unwrap(), "a\n\nB\n");

        // Missing @@ context target returns PatchError::Apply.
        let missing_ctx = wrap("*** Update File: blank.txt\n@@ fn nonexistent()\n-a\n+A");
        let err = apply_patch(&missing_ctx, dir.path()).unwrap_err().to_string();
        assert!(err.contains("failed to find context"), "{err}");

        // Deleting a file then updating it in the same patch fails with NotFound.
        let del_then_upd = wrap("*** Delete File: blank.txt\n*** Update File: blank.txt\n@@\n-a\n+A");
        assert!(compute_changes(&del_then_upd, dir.path()).is_err());

        // Overwriting an existing file via Add File after Delete File in the same patch works.
        let del_then_add = wrap("*** Delete File: blank.txt\n*** Add File: blank.txt\n+fresh");
        let ch = compute_changes(&del_then_add, dir.path()).unwrap();
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1].new.as_deref(), Some("fresh\n"));

        // seek_sequence handles empty pattern and oversized pattern cleanly.
        let lines = vec!["one".to_string(), "two".to_string()];
        assert_eq!(seek_sequence(&lines, &[], 1, false), Some(1));
        assert_eq!(seek_sequence(&lines, &["a".into(), "b".into(), "c".into()], 0, false), None);

        // Trailing empty line in pattern falls back cleanly when file has no extra blank line.
        fs::write(dir.path().join("tail.txt"), "first\nsecond\n").unwrap();
        let tail_patch = wrap("*** Update File: tail.txt\n@@\n-second\n+SECOND\n ");
        apply_patch(&tail_patch, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("tail.txt")).unwrap(), "first\nSECOND\n");
    }

    #[test]
    fn compute_changes_with_max_bytes_enforces_limit_per_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "alpha-01234567890123456789\n").unwrap(); // 27 bytes
        fs::write(dir.path().join("b.txt"), "bravo-01234567890123456789\n").unwrap(); // 27 bytes
        fs::write(dir.path().join("big.txt"), "0123456789".repeat(6) + "\n").unwrap(); // 61 bytes

        // Sum is 54 bytes (> 40), but each file is 27 bytes (<= 40), so dry-run succeeds.
        let both = wrap(
            "*** Update File: a.txt\n@@\n-alpha-01234567890123456789\n+ALPHA\n*** Update File: b.txt\n@@\n-bravo-01234567890123456789\n+BRAVO",
        );
        let changes = compute_changes_with_max_bytes(&both, dir.path(), 40).unwrap();
        assert_eq!(changes.len(), 2);

        // Single file > 40 bytes fails with too_large without mutating disk.
        let too_big = wrap("*** Update File: big.txt\n@@\n-0123456789\n+X");
        let err = compute_changes_with_max_bytes(&too_big, dir.path(), 40).unwrap_err().to_string();
        assert!(err.contains("(too_large)"), "{err}");
    }

    #[test]
    fn preserves_unterminated_eof_when_other_lines_are_edited_lf_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("lf.txt"), "a\nb").unwrap();
        fs::write(dir.path().join("crlf.txt"), "a\r\nb").unwrap();
        fs::write(dir.path().join("three.txt"), "a\nb\nc").unwrap();

        let p = wrap(
            "*** Update File: lf.txt\n@@\n-a\n+A\n b\n\
             *** Update File: crlf.txt\n@@\n-a\n+A\n b\n\
             *** Update File: three.txt\n@@\n-a\n+A",
        );
        apply_patch(&p, dir.path()).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("lf.txt")).unwrap(), "A\nb");
        assert_eq!(fs::read_to_string(dir.path().join("crlf.txt")).unwrap(), "A\r\nb");
        assert_eq!(fs::read_to_string(dir.path().join("three.txt")).unwrap(), "A\nb\nc");
    }

    #[test]
    fn equivalent_path_move_preserves_file_and_chains_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();

        let p = wrap(
            "*** Update File: a.txt\n*** Move to: ./a.txt\n@@\n-one\n+ONE\n\
             *** Update File: sub/../a.txt\n@@\n-two\n+TWO",
        );
        apply_patch(&p, d).unwrap();
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "ONE\nTWO\n");

        #[cfg(unix)]
        {
            fs::create_dir_all(d.join("real_dir")).unwrap();
            fs::write(d.join("real_dir/b.txt"), "before\n").unwrap();
            std::os::unix::fs::symlink(d.join("real_dir"), d.join("dir_link")).unwrap();
            let sym_p = wrap("*** Update File: dir_link/b.txt\n*** Move to: real_dir/b.txt\n@@\n-before\n+after");
            apply_patch(&sym_p, d).unwrap();
            assert_eq!(fs::read_to_string(d.join("real_dir/b.txt")).unwrap(), "after\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn distinct_hardlink_and_symlink_moves_remove_only_source_entry() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();

        // Hardlinks share an inode, so `remove_file` on `hl1.txt` unlinks only `hl1.txt`.
        fs::write(d.join("hl1.txt"), "before\n").unwrap();
        fs::hard_link(d.join("hl1.txt"), d.join("hl2.txt")).unwrap();
        let hl_p = wrap("*** Update File: hl1.txt\n*** Move to: hl2.txt\n@@\n-before\n+after");
        apply_patch(&hl_p, d).unwrap();
        assert!(!d.join("hl1.txt").exists(), "hardlink source entry must be removed");
        assert_eq!(fs::read_to_string(d.join("hl2.txt")).unwrap(), "after\n");

        // Symlink source pointing to target must remove the symlink and update target.
        fs::write(d.join("target.txt"), "before\n").unwrap();
        std::os::unix::fs::symlink("target.txt", d.join("link.txt")).unwrap();
        let sym_p = wrap("*** Update File: link.txt\n*** Move to: target.txt\n@@\n-before\n+after");
        apply_patch(&sym_p, d).unwrap();
        assert!(fs::symlink_metadata(d.join("link.txt")).is_err(), "symlink source must be removed");
        assert_eq!(fs::read_to_string(d.join("target.txt")).unwrap(), "after\n");
    }

    #[test]
    fn case_only_rename_emulated_handles_posix_noop_two_step_and_rollback() {
        use std::cell::Cell;
        use std::ffi::OsString;
        use std::rc::Rc;

        let dir = tempfile::tempdir().unwrap();
        let d = dunce::canonicalize(dir.path()).unwrap();
        let src = d.join("Readme.txt");
        let dst = d.join("README.txt");

        // Case 1: POSIX casefold no-op on first rename(Readme.txt -> README.txt), followed by
        // two-step temp-name hop succeeding.
        fs::write(&src, "before\n").unwrap();
        let r_flag = Rc::new(Cell::new(false));
        let r_flag_id = r_flag.clone();
        let r_flag_rd = r_flag.clone();
        let r_flag_rn = r_flag.clone();
        let d_id = d.clone();
        let d_rd = d.clone();
        let src_rn = src.clone();
        let dst_rn = dst.clone();
        let _reset = test_hooks::install(test_hooks::Hooks {
            entry_id: Some(Box::new(move |p| {
                let target = if p.file_name().is_some_and(|n| n == "README.txt") && !r_flag_id.get() {
                    d_id.join("Readme.txt")
                } else {
                    p.to_path_buf()
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    match std::fs::symlink_metadata(&target) {
                        Ok(m) => Ok(Some(EntryId(m.dev(), m.ino()))),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = target;
                    Ok(None)
                }
            })),
            read_dir: Some(Box::new(move |dir_p| {
                if dir_p != d_rd {
                    return Ok(None);
                }
                let mut names = Vec::new();
                for e in std::fs::read_dir(dir_p)? {
                    let n = e?.file_name();
                    if n == "Readme.txt" && r_flag_rd.get() {
                        names.push(OsString::from("README.txt"));
                    } else {
                        names.push(n);
                    }
                }
                Ok(Some(names))
            })),
            rename: Some(Box::new(move |from, to| {
                if from == src_rn && to == dst_rn {
                    // Simulate POSIX casefold no-op: return Ok(()) without changing spelling.
                    return Some(Ok(()));
                }
                if to == dst_rn && from != src_rn {
                    // Second hop from temp file -> README.txt updates spelling.
                    let res = std::fs::rename(from, to);
                    if res.is_ok() {
                        r_flag_rn.set(true);
                    }
                    return Some(res);
                }
                None
            })),
        });
        let patch = wrap("*** Update File: Readme.txt\n*** Move to: README.txt\n@@\n-before\n+after");
        apply_patch(&patch, &d).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "after\n");
        drop(_reset);

        // Case 2: Second-hop rename failure rolls temp file back to source spelling.
        let dir2 = tempfile::tempdir().unwrap();
        let d2 = dunce::canonicalize(dir2.path()).unwrap();
        let src2 = d2.join("Readme.txt");
        let dst2 = d2.join("README.txt");
        fs::write(&src2, "before\n").unwrap();
        let d2_id = d2.clone();
        let d2_rd = d2.clone();
        let src2_rn = src2.clone();
        let dst2_rn = dst2.clone();
        let _reset2 = test_hooks::install(test_hooks::Hooks {
            entry_id: Some(Box::new(move |p| {
                let target = if p.file_name().is_some_and(|n| n == "README.txt") {
                    d2_id.join("Readme.txt")
                } else {
                    p.to_path_buf()
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    match std::fs::symlink_metadata(&target) {
                        Ok(m) => Ok(Some(EntryId(m.dev(), m.ino()))),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = target;
                    Ok(None)
                }
            })),
            read_dir: Some(Box::new(move |dir_p| {
                if dir_p != d2_rd {
                    return Ok(None);
                }
                let mut names = Vec::new();
                for e in std::fs::read_dir(dir_p)? {
                    names.push(e?.file_name());
                }
                Ok(Some(names))
            })),
            rename: Some(Box::new(move |from, to| {
                if from == src2_rn && to == dst2_rn {
                    return Some(Ok(()));
                }
                if to == dst2_rn && from != src2_rn {
                    return Some(Err(std::io::Error::other("injected second rename failure")));
                }
                None
            })),
        });
        let err = apply_patch(&patch, &d2).unwrap_err().to_string();
        assert!(err.contains("injected second rename failure"), "{err}");
        assert_eq!(fs::read_to_string(&src2).unwrap(), "after\n", "source must be restored on rollback");
        drop(_reset2);

        // Case 3: Unreadable directory when entry IDs match refuses instead of deleting.
        let dir3 = tempfile::tempdir().unwrap();
        let d3 = dunce::canonicalize(dir3.path()).unwrap();
        let src3 = d3.join("Readme.txt");
        fs::write(&src3, "before\n").unwrap();
        let d3_id = d3.clone();
        let d3_rd = d3.clone();
        let _reset3 = test_hooks::install(test_hooks::Hooks {
            entry_id: Some(Box::new(move |p| {
                let target = if p.file_name().is_some_and(|n| n == "README.txt") {
                    d3_id.join("Readme.txt")
                } else {
                    p.to_path_buf()
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    match std::fs::symlink_metadata(&target) {
                        Ok(m) => Ok(Some(EntryId(m.dev(), m.ino()))),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = target;
                    Ok(None)
                }
            })),
            read_dir: Some(Box::new(move |dir_p| {
                if dir_p == d3_rd {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(None)
            })),
            rename: None,
        });
        let err3 = apply_patch(&patch, &d3).unwrap_err().to_string();
        assert!(err3.contains("cannot verify directory entries"), "{err3}");
        assert_eq!(fs::read_to_string(&src3).unwrap(), "before\n");
    }

    #[test]
    fn case_aliased_hardlink_moves_classify_as_distinct_entries() {
        let dir = tempfile::tempdir().unwrap();
        let d = dunce::canonicalize(dir.path()).unwrap();
        let foo = d.join("Foo.txt");
        let bar = d.join("Bar.txt");
        fs::write(&foo, "shared\n").unwrap();
        fs::hard_link(&foo, &bar).unwrap();

        let d_id = d.clone();
        let _reset = test_hooks::install(test_hooks::Hooks {
            entry_id: Some(Box::new(move |p| {
                // Emulate case-insensitive lookup inside `d`: `foo.txt` -> `Foo.txt`, `bar.txt` -> `Bar.txt`.
                let target = if p.parent() == Some(d_id.as_path()) {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if name.eq_ignore_ascii_case("foo.txt") {
                        d_id.join("Foo.txt")
                    } else if name.eq_ignore_ascii_case("bar.txt") {
                        d_id.join("Bar.txt")
                    } else {
                        p.to_path_buf()
                    }
                } else {
                    p.to_path_buf()
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    match std::fs::symlink_metadata(&target) {
                        Ok(m) => Ok(Some(EntryId(m.dev(), m.ino()))),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = target;
                    Ok(None)
                }
            })),
            read_dir: None,
            rename: None,
        });

        // Both `foo.txt -> Bar.txt` (!src_exact && dest_exact) and `Foo.txt -> bar.txt`
        // (src_exact && !dest_exact) refer to two distinct hardlink entries sharing `src_id`.
        assert_eq!(classify_move(&d.join("foo.txt"), &bar).unwrap(), MoveKind::DistinctEntries);
        assert_eq!(classify_move(&foo, &d.join("bar.txt")).unwrap(), MoveKind::DistinctEntries);
    }

    #[test]
    fn bind_mounted_parent_case_only_rename_preserves_file_and_avoids_exdev() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let mount_a = root.join("mount_a");
        let mount_b = root.join("mount_b");
        fs::create_dir_all(&mount_a).unwrap();
        fs::create_dir_all(&mount_b).unwrap();
        let src = mount_a.join("Readme.txt");
        let dest = mount_b.join("README.txt");
        fs::write(&src, "hello\n").unwrap();

        let ma = mount_a.clone();
        let mb = mount_b.clone();
        let ma_rn = mount_a.clone();
        let mb_rn = mount_b.clone();
        let dir_id = EntryId(99, 1000);
        let file_id = EntryId(99, 2000);
        let _reset = test_hooks::install(test_hooks::Hooks {
            entry_id: Some(Box::new(move |p| {
                if p == ma || p == mb {
                    return Ok(Some(dir_id));
                }
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if (p.parent() == Some(ma.as_path()) || p.parent() == Some(mb.as_path()))
                    && (name == "Readme.txt" || name == "README.txt")
                {
                    return Ok(Some(file_id));
                }
                Ok(None)
            })),
            read_dir: None,
            rename: Some(Box::new(move |from, to| {
                // Reject any cross-mount rename (`mount_a/...` -> `mount_b/...`) with EXDEV-style error.
                if from.parent() == Some(ma_rn.as_path()) && to.parent() == Some(mb_rn.as_path()) {
                    return Some(Err(std::io::Error::other("injected EXDEV cross-mount rename")));
                }
                None
            })),
        });

        assert_eq!(classify_move(&src, &dest).unwrap(), MoveKind::CaseOnlyRename { real_dir: mount_a.clone() });
        let patch = "*** Begin Patch\n*** Update File: mount_a/Readme.txt\n*** Move to: mount_b/README.txt\n@@\n-hello\n+updated\n*** End Patch\n";
        let changes = apply_patch(patch, &root).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(fs::read_to_string(mount_a.join("README.txt")).unwrap(), "updated\n");
    }
}
