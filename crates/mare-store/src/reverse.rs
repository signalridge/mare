//! Reading session files from the end (reverse chunked JSONL scanner, Apache-2.0).
//!
//! Resuming a long session only needs the entries from the latest compaction onward (plus the
//! messages it keeps), so we scan backwards in fixed-size chunks and stop early instead of
//! parsing the whole file.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;
use serde_json::Value;

const CHUNK: usize = 64 * 1024;

/// Error returned by [`ReverseLines`] when `max_scan_bytes` is reached before completing a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimitExceeded {
    pub limit: u64,
}

impl std::fmt::Display for ScanLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reverse line scan exceeded {} byte limit", self.limit)
    }
}

impl std::error::Error for ScanLimitExceeded {}

/// Yields complete lines from the end of a file towards the start.
pub struct ReverseLines {
    file: File,
    pos: u64,
    start_pos: u64,
    file_len: u64,
    max_scan_bytes: Option<u64>,
    /// Segments of a line that started before the current chunk, stored tail-first.
    carry_segments: Vec<Vec<u8>>,
    pending: Vec<(u64, Vec<u8>)>,
    done: bool,
}

fn assemble_carried_line(head: &[u8], carry_segments: &mut Vec<Vec<u8>>) -> Option<Vec<u8>> {
    if head.is_empty() {
        if carry_segments.is_empty() {
            return None;
        }
        if carry_segments.len() == 1 {
            let seg = carry_segments.pop()?;
            return (!seg.is_empty()).then_some(seg);
        }
    }
    let carry_len: usize = carry_segments.iter().map(Vec::len).sum();
    let total_len = head.len() + carry_len;
    if total_len == 0 {
        carry_segments.clear();
        return None;
    }
    let mut line = Vec::with_capacity(total_len);
    line.extend_from_slice(head);
    for seg in carry_segments.drain(..).rev() {
        line.extend_from_slice(&seg);
    }
    Some(line)
}

impl ReverseLines {
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_file(File::open(path)?)
    }

    pub fn open_at(path: &Path, end_offset: u64) -> Result<Self> {
        Self::from_file_at(File::open(path)?, Some(end_offset))
    }

    fn from_file(file: File) -> Result<Self> {
        Self::from_file_at(file, None)
    }

    fn from_file_at(file: File, end_offset: Option<u64>) -> Result<Self> {
        let file_len = file.metadata()?.len();
        let pos = end_offset.map_or(file_len, |end| end.min(file_len));
        Ok(Self {
            file,
            pos,
            start_pos: pos,
            file_len,
            max_scan_bytes: None,
            carry_segments: Vec::new(),
            pending: Vec::new(),
            done: false,
        })
    }

    /// Stop reading additional chunks once `bytes_read()` reaches `max_bytes`.
    pub fn with_max_scan_bytes(mut self, max_bytes: u64) -> Self {
        self.max_scan_bytes = Some(max_bytes);
        self
    }

    /// Total length of the opened file when scanning began.
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Total bytes read backwards from the initial offset so far.
    pub fn bytes_read(&self) -> u64 {
        self.start_pos.saturating_sub(self.pos)
    }

    /// Byte offset of the start of the region not yet returned.
    pub fn position(&self) -> u64 {
        self.pos
    }

    fn fill(&mut self) -> Result<()> {
        while self.pending.is_empty() && !self.done {
            if self.pos == 0 {
                self.done = true;
                if let Some(line) = assemble_carried_line(&[], &mut self.carry_segments) {
                    self.pending.push((0, line));
                }
                break;
            }
            if let Some(limit) = self.max_scan_bytes
                && self.bytes_read() >= limit
            {
                return Err(ScanLimitExceeded { limit }.into());
            }
            let start = self.pos.saturating_sub(CHUNK as u64);
            let len = (self.pos - start) as usize;
            let mut buf = vec![0u8; len];
            self.file.seek(SeekFrom::Start(start))?;
            self.file.read_exact(&mut buf)?;
            self.pos = start;

            let Some(first_nl) = buf.iter().position(|&b| b == b'\n') else {
                // No newline in this chunk: push the whole chunk once without re-scanning carry.
                self.carry_segments.push(buf);
                continue;
            };
            let last_nl = buf.iter().rposition(|&b| b == b'\n').unwrap_or(first_nl);
            if last_nl > first_nl {
                let mut rel = first_nl + 1;
                for p in buf[first_nl + 1..last_nl].split(|&b| b == b'\n') {
                    let line_start = start + rel as u64;
                    rel += p.len() + 1;
                    if !p.is_empty() {
                        self.pending.push((line_start, p.to_vec()));
                    }
                }
            }
            if let Some(line) = assemble_carried_line(&buf[last_nl + 1..], &mut self.carry_segments) {
                self.pending.push((start + last_nl as u64 + 1, line));
            }
            if first_nl > 0 {
                self.carry_segments.push(buf[..first_nl].to_vec());
            }
        }
        Ok(())
    }

    /// Return the next line backwards along with its starting byte offset in the file.
    pub fn next_with_offset(&mut self) -> Option<Result<(u64, Vec<u8>)>> {
        if self.pending.is_empty()
            && let Err(e) = self.fill()
        {
            self.done = true;
            self.pending.clear();
            return Some(Err(e));
        }
        self.pending.pop().map(Ok)
    }
}

/// Items are `Err` when a read fails: an I/O error is never
/// mistaken for the start of the file, which would return a cut-short tail marked complete.
/// After an error the iterator ends.
impl Iterator for ReverseLines {
    type Item = Result<Vec<u8>>;
    fn next(&mut self) -> Option<Result<Vec<u8>>> {
        self.next_with_offset().map(|r| r.map(|(_, line)| line))
    }
}

/// Result of a tail read.
pub struct Tail {
    /// entries in file order
    pub entries: Vec<Value>,
    /// true when the read stopped before the start of the file
    pub partial: bool,
    /// false when the file still changed on the re-read ([`crate::STABLE_READ_TRIES`]) (a writer
    /// appending or rolling back a batch): show as "being written", never fork from it
    pub stable: bool,
}

/// Read backwards until the most recent `compaction` entry *and* the message it keeps from
/// (`first_kept_entry_id`) have been seen. Without a compaction the whole file is read.
///
/// Lock-free and frozen: the end offset is taken
/// once at the start, and an entry after the last '\n' (still being written, or torn) never
/// counts. Strict like [`crate::read_entries`]: any complete line that does not parse within the
/// region read is [`crate::CORRUPT`].
pub fn read_from_compaction(path: &Path) -> Result<Tail> {
    let resolved = crate::compression::resolve_read_path(path);
    let (mut tail, stable) = crate::stable_read(resolved.as_ref(), || read_from_compaction_once(resolved.as_ref()))?;
    tail.stable = stable;
    Ok(tail)
}

fn read_from_compaction_once(path: &Path) -> Result<Tail> {
    crate::format::check_file_header(path)?;
    if crate::compression::is_compressed_path(path) {
        return tail_from_gzip(path);
    }
    tail_from_lines(ReverseLines::open(path)?, path)
}

#[cfg(test)]
thread_local! {
    static LAST_GZIP_TAIL_PEAK_RETAINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(serde::Deserialize)]
struct GzipRecordTag<'a> {
    #[serde(rename = "type", borrow)]
    ty: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct GzipEntryId<'a> {
    #[serde(borrow)]
    entry_id: Option<std::borrow::Cow<'a, str>>,
}

fn find_gzip_kept_line(file: &mut File, end: u64, comp_line: usize, need: &str) -> Result<Option<usize>> {
    use std::io::BufRead;
    file.seek(SeekFrom::Start(0))?;
    let mut r = std::io::BufReader::with_capacity(CHUNK, flate2::read::GzDecoder::new(file.take(end)));
    let mut line = Vec::new();
    let mut line_no = 0usize;
    let mut found = None;
    loop {
        line.clear();
        let n = r.read_until(b'\n', &mut line)?;
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        line_no += 1;
        if line_no >= comp_line {
            break;
        }
        let raw = &line[..n - 1];
        if !raw.iter().all(|b| b.is_ascii_whitespace())
            && let Ok(meta) = serde_json::from_slice::<GzipEntryId>(raw)
            && meta.entry_id.as_deref() == Some(need)
        {
            found = Some(line_no);
        }
    }
    Ok(found)
}

fn tail_from_gzip(path: &Path) -> Result<Tail> {
    let mut file = File::open(path)?;
    let end = file.metadata()?.len();

    // Pass 1: find the latest compaction boundary without retaining pre-compaction lines.
    let mut first_non_blank: Option<usize> = None;
    let mut last_compaction: Option<(usize, Option<String>)> = None;
    crate::compression::stream_gzip_lines_held(&mut file, path, end, |line_no, line| {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(());
        }
        first_non_blank.get_or_insert(line_no);
        if let Ok(tag) = serde_json::from_slice::<GzipRecordTag>(line)
            && tag.ty.as_deref() == Some(crate::record::CoreRecordType::Compaction.as_str())
            && let Some(v) = crate::parse_line(line)
            && crate::record::CoreRecordType::of(&v) == Some(crate::record::CoreRecordType::Compaction)
        {
            let need = crate::record::core::<crate::record::Compaction>(&v).and_then(|c| c.first_kept_entry_id);
            last_compaction = Some((line_no, need));
        }
        Ok(())
    })?;

    let (start_line, stopped) = match last_compaction {
        None => (1usize, false),
        Some((comp_line, None)) => (comp_line, true),
        Some((comp_line, Some(need))) => match find_gzip_kept_line(&mut file, end, comp_line, &need)? {
            Some(found) => (found, true),
            None => (1usize, false),
        },
    };

    // Pass 2: parse and retain only lines from `start_line` onward.
    let mut entries: Vec<Value> = Vec::new();
    crate::compression::stream_gzip_lines_held(&mut file, path, end, |line_no, line| {
        if line_no < start_line || line.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(());
        }
        let Some(v) = crate::parse_line(line) else {
            anyhow::bail!("{}: a line of {} does not parse or fails its checksum", crate::CORRUPT, path.display());
        };
        entries.push(v);
        Ok(())
    })?;
    #[cfg(test)]
    LAST_GZIP_TAIL_PEAK_RETAINED.with(|c| c.set(entries.len()));

    let partial = stopped && first_non_blank.is_some_and(|first| first < start_line);
    Ok(Tail { entries, partial, stable: true })
}

/// Read the header and reverse tail from the same already-open file handle.
pub(crate) fn read_from_compaction_held(file: &mut File, path: &Path) -> Result<(Tail, Value)> {
    use std::io::BufRead;
    file.seek(SeekFrom::Start(0))?;
    let mut header_line = String::new();
    std::io::BufReader::new(&mut *file).read_line(&mut header_line)?;
    if !header_line.ends_with('\n') {
        anyhow::bail!("{}: missing complete session header", crate::CORRUPT);
    }
    let header: Value = serde_json::from_str(&header_line)?;
    crate::format::check_header(&header)?;
    let tail = tail_from_lines(ReverseLines::from_file(file.try_clone()?)?, path)?;
    Ok((tail, header))
}

fn tail_from_lines(mut lines: ReverseLines, path: &Path) -> Result<Tail> {
    // drop an unterminated final entry: back the frozen end up to just after the last '\n'
    lines.pos = complete_end(&mut lines.file, lines.pos)?;
    // partial = earlier records exist that were not returned: either unread bytes before the
    // current chunk, or lines already buffered from the chunk (a file smaller than one chunk
    // is read in one go, so position() is 0 even though the scan stopped early)
    collect_compaction_tail(lines, path, |l| l.position() > 0 || !l.pending.is_empty())
}

fn collect_compaction_tail<I>(mut rev_lines: I, path: &Path, has_earlier: impl FnOnce(&I) -> bool) -> Result<Tail>
where
    I: Iterator<Item = Result<Vec<u8>>>,
{
    let mut out: Vec<Value> = Vec::new();
    let mut need: Option<String> = None;
    let mut found_compaction = false;
    let mut stopped = false;
    for raw in rev_lines.by_ref() {
        let raw = raw?;
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Some(v) = crate::parse_line(&raw) else {
            anyhow::bail!("{}: a line of {} does not parse or fails its checksum", crate::CORRUPT, path.display());
        };
        let is_compaction = crate::record::CoreRecordType::of(&v) == Some(crate::record::CoreRecordType::Compaction);
        let id = crate::record::entry_id(&v).map(str::to_string);
        if !found_compaction && is_compaction {
            found_compaction = true;
            need = crate::record::core::<crate::record::Compaction>(&v).and_then(|c| c.first_kept_entry_id);
            out.push(v);
            if need.is_none() {
                stopped = true;
                break;
            }
            continue;
        }
        out.push(v);
        if found_compaction && need.is_some() && id == need {
            stopped = true;
            break;
        }
    }
    let partial = stopped && has_earlier(&rev_lines);
    out.reverse();
    Ok(Tail { entries: out, partial, stable: true })
}

/// Offset just after the last '\n' at or before `end` (0 when there is none).
fn complete_end(file: &mut File, end: u64) -> Result<u64> {
    let mut pos = end;
    let mut buf = vec![0u8; 4096];
    while pos > 0 {
        let start = pos.saturating_sub(buf.len() as u64);
        let n = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..n])?;
        if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        pos = start;
    }
    Ok(0)
}

/// The last `n` parseable entries (file order). Lenient — index previews only, never used to
/// load a session for writing.
pub fn read_tail(path: &Path, n: usize) -> Result<Vec<Value>> {
    let resolved = crate::compression::resolve_read_path(path);
    let path = resolved.as_ref();
    crate::format::check_file_header(path)?;
    if n == 0 {
        return Ok(Vec::new());
    }
    if crate::compression::is_compressed_path(path) {
        let mut ring = std::collections::VecDeque::with_capacity(n);
        let mut file = File::open(path)?;
        let end = file.metadata()?.len();
        crate::compression::stream_gzip_lines_held(&mut file, path, end, |_, line| {
            if let Some(v) = crate::parse_line(line) {
                if ring.len() == n {
                    ring.pop_front();
                }
                ring.push_back(v);
            }
            Ok(())
        })?;
        return Ok(ring.into_iter().collect());
    }
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let end = complete_end(&mut file, file_len)?;
    let mut out = Vec::with_capacity(n);
    for raw in ReverseLines::from_file_at(file, Some(end))? {
        if let Some(v) = crate::parse_line(&raw?) {
            out.push(v);
            if out.len() >= n {
                break;
            }
        }
    }
    out.reverse();
    Ok(out)
}

/// The first `n` parseable entries. Lenient — index previews only.
#[cfg(any(test, feature = "test-support"))]
pub fn read_head(path: &Path, n: usize, max_bytes: usize) -> Result<Vec<Value>> {
    let resolved = crate::compression::resolve_read_path(path);
    let path = resolved.as_ref();
    crate::format::check_file_header(path)?;
    use std::io::BufRead;
    let f = File::open(path)?;
    let mut r: Box<dyn BufRead> = if crate::compression::is_compressed_path(path) {
        Box::new(std::io::BufReader::new(flate2::read::GzDecoder::new(f)))
    } else {
        Box::new(std::io::BufReader::new(f))
    };
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut line = String::new();
    while out.len() < n && used < max_bytes {
        line.clear();
        let k = r.read_line(&mut line)?;
        if k == 0 {
            break;
        }
        used += k;
        if let Some(v) = crate::parse_line(line.trim_end_matches(['\n', '\r']).as_bytes()) {
            out.push(v);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn stops_at_compaction_and_first_kept() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
        writeln!(f, "{}", json!({"type":"session","session_id":"s","version":3})).unwrap();
        // lots of old history (> one chunk)
        for i in 0..3000 {
            writeln!(f, "{}", json!({"type":"message","entry_id":format!("m{i}"),"message":{"pad":"x".repeat(40)}}))
                .unwrap();
        }
        writeln!(f, "{}", json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"m2990"})).unwrap();
        writeln!(f, "{}", json!({"type":"message","entry_id":"n1"})).unwrap();
        drop(f);
        let t = read_from_compaction(&p).unwrap();
        assert!(t.partial);
        let ids: Vec<&str> = t.entries.iter().filter_map(|e| e["entry_id"].as_str()).collect();
        assert_eq!(ids.first(), Some(&"m2990"));
        assert_eq!(ids.last(), Some(&"n1"));
        assert_eq!(t.entries.len(), 10 + 1 + 1);
        assert_eq!(read_tail(&p, 2).unwrap()[1]["entry_id"], "n1");
        assert_eq!(read_head(&p, 2, 1 << 20).unwrap()[0]["type"], "session");
    }

    /// A read failing mid-scan (here: the file cut short under the frozen end) is an error, never
    /// a short tail that looks complete.
    #[test]
    fn an_io_error_mid_scan_is_an_error_not_the_start_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
        for i in 0..4000 {
            writeln!(f, "{}", json!({"type":"message","entry_id":format!("m{i}"),"pad":"x".repeat(40)})).unwrap();
        }
        drop(f);
        let mut lines = ReverseLines::open(&p).unwrap();
        assert!(lines.next().unwrap().is_ok(), "the first chunk reads");
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(100).unwrap();
        let rest: Vec<_> = lines.collect();
        assert!(rest.iter().any(|r| r.is_err()), "the failed read is reported");
        assert!(rest.last().unwrap().is_err(), "and ends the scan");
    }

    #[test]
    fn multi_chunk_lines_around_64kib_boundaries_and_256kib_record() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("long.jsonl");

        let header = json!({"type":"session","session_id":"s-long","version":3}).to_string();
        // Place newlines before, exactly on, and after a 64 KiB boundary, plus a >256 KiB record.
        let line_before =
            json!({"type":"message","entry_id":"m-before","message":{"pad":"a".repeat(CHUNK - header.len() - 70)}})
                .to_string();
        assert!(header.len() + 1 + line_before.len() + 1 < CHUNK);
        let pad_to_exact = CHUNK - ((header.len() + 1 + line_before.len() + 1) % CHUNK);
        let line_on =
            json!({"type":"message","entry_id":"m-on","message":{"pad":"b".repeat(pad_to_exact.saturating_sub(60))}})
                .to_string();
        let mut expected_lines = vec![header.clone(), line_before, line_on];

        // Pad until a newline falls right on CHUNK boundary and right after CHUNK+1.
        let mut prefix_len: usize = expected_lines.iter().map(|l| l.len() + 1).sum();
        let rem = prefix_len % CHUNK;
        let to_boundary = if rem == 0 { 0 } else { CHUNK - rem };
        let prefix_exact = "{\"type\":\"message\",\"entry_id\":\"m-exact\",\"pad\":\"";
        let suffix = "\"}";
        let exact_overhead = prefix_exact.len() + suffix.len() + 1;
        let exact_filler_len = if to_boundary >= exact_overhead { to_boundary } else { to_boundary + CHUNK };
        let exact_line = format!("{prefix_exact}{}{suffix}", "c".repeat(exact_filler_len - exact_overhead));
        assert_eq!((prefix_len + exact_line.len() + 1) % CHUNK, 0);
        prefix_len += exact_line.len() + 1;
        expected_lines.push(exact_line);

        let prefix_after = "{\"type\":\"message\",\"entry_id\":\"m-after\",\"pad\":\"";
        let after_overhead = prefix_after.len() + suffix.len() + 1;
        let after_line = format!("{prefix_after}{}{suffix}", "d".repeat(CHUNK + 1 - after_overhead));
        assert_eq!((prefix_len + after_line.len() + 1) % CHUNK, 1);
        expected_lines.push(after_line);

        let huge_kept = json!({
            "type": "message",
            "entry_id": "m-huge",
            "message": { "role": "user", "content": "e".repeat(280 * 1024) }
        })
        .to_string();
        assert!(huge_kept.len() > 256 * 1024);
        expected_lines.push(huge_kept);

        let compaction = json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"m-huge"}).to_string();
        expected_lines.push(compaction);

        let huge_tail = json!({
            "type": "message",
            "entry_id": "m-tail",
            "message": { "role": "assistant", "content": "f".repeat(260 * 1024) }
        })
        .to_string();
        assert!(huge_tail.len() > 256 * 1024);
        expected_lines.push(huge_tail);

        {
            let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
            for l in &expected_lines {
                writeln!(f, "{l}").unwrap();
            }
        }

        let got_rev: Vec<String> =
            ReverseLines::open(&p).unwrap().map(|r| String::from_utf8(r.unwrap()).unwrap()).collect();
        let want_rev: Vec<String> = expected_lines.iter().cloned().rev().collect();
        assert_eq!(got_rev, want_rev);

        let tail = read_from_compaction(&p).unwrap();
        assert!(tail.partial);
        let ids: Vec<&str> = tail.entries.iter().filter_map(|e| e["entry_id"].as_str()).collect();
        assert_eq!(ids, vec!["m-huge", "c1", "m-tail"]);
    }

    #[test]
    fn multi_chunk_corrupt_line_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("corrupt.jsonl");
        {
            let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
            writeln!(f, "{}", json!({"type":"session","session_id":"s-bad","version":3})).unwrap();
            writeln!(f, "{}", json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"m1"})).unwrap();
            writeln!(f, "{{\"broken\": \"{}\"", "x".repeat(270 * 1024)).unwrap();
        }
        let err = read_from_compaction(&p).err().expect("corrupt multi-chunk line must fail");
        assert!(err.to_string().contains(crate::CORRUPT), "{err}");
    }

    #[test]
    fn open_at_and_scan_limit_report_exact_offsets_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("offsets.jsonl");
        let lines = vec!["first-line".to_string(), "b".repeat(80 * 1024), "last-line".to_string()];
        {
            let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
            for line in &lines {
                writeln!(f, "{line}").unwrap();
            }
        }

        let mut reader = ReverseLines::open(&p).unwrap();
        let (off3, l3) = reader.next_with_offset().unwrap().unwrap();
        assert_eq!(String::from_utf8(l3).unwrap(), lines[2]);
        let (off2, l2) = reader.next_with_offset().unwrap().unwrap();
        assert_eq!(String::from_utf8(l2).unwrap(), lines[1]);

        let mut paged = ReverseLines::open_at(&p, off2).unwrap();
        let (off1, l1) = paged.next_with_offset().unwrap().unwrap();
        assert_eq!(off1, 0);
        assert_eq!(String::from_utf8(l1).unwrap(), lines[0]);
        assert!(paged.next_with_offset().is_none());
        assert!(off3 > off2);

        let mut limited = ReverseLines::open(&p).unwrap().with_max_scan_bytes(64 * 1024);
        let first = limited.next_with_offset().unwrap().unwrap();
        assert_eq!(String::from_utf8(first.1).unwrap(), lines[2]);
        let second = limited.next_with_offset().unwrap().expect_err("80 KiB record should hit 64 KiB scan limit");
        assert!(second.downcast_ref::<ScanLimitExceeded>().is_some(), "{second}");
    }

    #[test]
    fn read_tail_matches_plain_and_compressed_on_unterminated_tail_and_zero_limit() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("s.jsonl");
        let gz = dir.path().join("s.jsonl.gz");
        let content = concat!(
            "{\"type\":\"session\",\"version\":3,\"session_id\":\"s\"}\n",
            "{\"type\":\"message\",\"entry_id\":\"m1\"}\n",
            "{\"type\":\"message\",\"entry_id\":\"torn\"}"
        );
        std::fs::write(&plain, content).unwrap();
        {
            let mut enc = flate2::write::GzEncoder::new(File::create(&gz).unwrap(), flate2::Compression::default());
            enc.write_all(content.as_bytes()).unwrap();
            enc.finish().unwrap();
        }

        assert!(read_tail(&plain, 0).unwrap().is_empty(), "limit 0 must return empty on plain");
        assert!(read_tail(&gz, 0).unwrap().is_empty(), "limit 0 must return empty on compressed");
        assert_eq!(read_tail(&plain, 2).unwrap(), read_tail(&gz, 2).unwrap());
        let tail = read_tail(&plain, 2).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[1]["entry_id"], "m1");
    }

    #[test]
    fn tail_from_gzip_bounds_retained_lines_when_compacted() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("compacted.jsonl.gz");
        {
            let mut enc = flate2::write::GzEncoder::new(File::create(&gz).unwrap(), flate2::Compression::default());
            writeln!(enc, "{}", json!({"type":"session","version":3,"session_id":"cmp"})).unwrap();
            for i in 0..400 {
                writeln!(
                    enc,
                    "{}",
                    json!({"type":"message","entry_id":format!("old-{i}"),"message":{"pad":"x".repeat(256)}})
                )
                .unwrap();
            }
            writeln!(enc, "{{\"broken pre-compaction line").unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"kept-1"})).unwrap();
            writeln!(enc, "{}", json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"kept-1"})).unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"latest"})).unwrap();
            enc.finish().unwrap();
        }

        LAST_GZIP_TAIL_PEAK_RETAINED.with(|c| c.set(0));
        let tail = read_from_compaction(&gz).unwrap();
        assert!(tail.partial);
        let ids: Vec<_> = tail.entries.iter().filter_map(|e| e["entry_id"].as_str()).collect();
        assert_eq!(ids, vec!["kept-1", "c1", "latest"]);
        let peak = LAST_GZIP_TAIL_PEAK_RETAINED.with(std::cell::Cell::get);
        assert!(peak <= 3, "pre-compaction lines must not be retained in memory: peak={peak}");
    }

    #[test]
    fn tail_from_gzip_handles_multiple_compactions_none_first_kept_and_missing_id() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Multiple compactions: latest compaction with None first_kept_entry_id stops at c2.
        let gz_none = dir.path().join("multi.jsonl.gz");
        {
            let mut enc =
                flate2::write::GzEncoder::new(File::create(&gz_none).unwrap(), flate2::Compression::default());
            writeln!(enc, "{}", json!({"type":"session","version":3,"session_id":"m"})).unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"m1"})).unwrap();
            writeln!(enc, "{}", json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"m1"})).unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"m2"})).unwrap();
            writeln!(enc, "{}", json!({"type":"compaction","entry_id":"c2"})).unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"m3"})).unwrap();
            enc.finish().unwrap();
        }
        let t1 = read_from_compaction(&gz_none).unwrap();
        assert!(t1.partial);
        let ids1: Vec<_> = t1.entries.iter().filter_map(|e| e["entry_id"].as_str()).collect();
        assert_eq!(ids1, vec!["c2", "m3"]);

        // 2. Missing first_kept_entry_id falls back to returning full history with partial = false.
        let gz_missing = dir.path().join("missing.jsonl.gz");
        {
            let mut enc =
                flate2::write::GzEncoder::new(File::create(&gz_missing).unwrap(), flate2::Compression::default());
            writeln!(enc, "{}", json!({"type":"session","version":3,"session_id":"m"})).unwrap();
            writeln!(enc, "{}", json!({"type":"message","entry_id":"m1"})).unwrap();
            writeln!(enc, "{}", json!({"type":"compaction","entry_id":"c1","first_kept_entry_id":"does-not-exist"}))
                .unwrap();
            enc.finish().unwrap();
        }
        let t2 = read_from_compaction(&gz_missing).unwrap();
        assert!(!t2.partial);
        assert_eq!(t2.entries.len(), 3);
    }
}
