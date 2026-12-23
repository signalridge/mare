//! A picture's pixel size from its file header, without decoding it: the draw path
//! reserves the picture's final rows from it while the preprocessing queue prepares the picture.
//!
//! All local `Source::Path` metadata, open, header parsing, and error sampling execute on bounded
//! background queues (`HEADER_QUEUE`, `HEADER_CHECK_QUEUE`) so the TUI render thread only performs
//! in-memory cache lookups and never touches the filesystem synchronously.

use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::image_queue::{Poll, TransientBackoff};
use crate::image::{
    FileStamp, MAX_FILE, RevalidateResult, Source, classify_open_error_is_deterministic, open_regular_or_injected,
    revalidate_path_single_handle, sample_hash_from_file, schedule_delayed_notify, schedule_delayed_notify_at,
    stamp_from_metadata_for_path,
};

/// Initial bytes read for non-JPEG headers (PNG/GIF/WebP/BMP fit easily inside 4 KiB).
pub const HEADER_INITIAL_BYTES: usize = 4096;
/// Hard byte cap for header probing (allows JPEG APP/EXIF segments before SOF without reading whole files).
pub const HEADER_MAX_BYTES: usize = 512 * 1024;
/// Minimum interval between background metadata/sample revalidations of an already-cached path.
const CHECK_COOLDOWN: Duration = Duration::from_millis(20);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SizeKey {
    Path(String),
    Bytes(usize, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeState {
    Found((u32, u32)),
    Invalid,
    BudgetExceeded,
}

#[derive(Clone, Copy, Debug)]
struct CachedSize {
    state: SizeState,
    stamp: Option<FileStamp>,
    err_sample: Option<u64>,
    seq: u64,
    verified_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderProbe {
    Found {
        dims: (u32, u32),
        stamp: Option<FileStamp>,
    },
    /// Deterministic invalid/unsupported header, non-regular file, missing, or oversized file.
    Invalid {
        stamp: Option<FileStamp>,
        err_sample: Option<u64>,
    },
    /// Metadata segments exceeded `HEADER_MAX_BYTES` before finding dimensions; allow background
    /// decode without permanently negative-caching.
    BudgetExceeded {
        stamp: Option<FileStamp>,
    },
    /// Retryable OS/filesystem error that must not be permanently cached as Invalid.
    Transient,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    Ready(Option<(u32, u32)>),
    BudgetExceeded,
    Pending,
}

type SizeCache = lru::LruCache<SizeKey, CachedSize>;

/// Sizes read so far (a live picture is drawn every frame until it's ready): 256 sources.
static SIZES: Mutex<Option<SizeCache>> = Mutex::new(None);
const SIZES_MAX: std::num::NonZeroUsize = std::num::NonZeroUsize::new(256).unwrap();

static TRANSIENT_BACKOFF: TransientBackoff<String> = TransientBackoff::new();

fn bytes_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = rustc_hash::FxHasher::default();
    bytes.hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParseOutcome {
    Found((u32, u32)),
    Invalid,
    BudgetExceeded,
    IoErr(ErrorKind),
}

struct BudgetReader<R> {
    inner: R,
    read: usize,
    limit: usize,
    hit_limit: bool,
}

impl<R: std::io::Read> BudgetReader<R> {
    fn new(inner: R, limit: usize) -> Self {
        Self { inner, read: 0, limit, hit_limit: false }
    }
}

impl<R: std::io::Read> std::io::Read for BudgetReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rem = self.limit.saturating_sub(self.read);
        if rem == 0 {
            self.hit_limit = true;
            return Ok(0);
        }
        let max = buf.len().min(rem);
        let n = self.inner.read(&mut buf[..max])?;
        self.read += n;
        Ok(n)
    }
}

fn read_exact_or_eof<R: std::io::Read>(r: &mut R, dst: &mut [u8]) -> Result<bool, ErrorKind> {
    let mut off = 0;
    while off < dst.len() {
        match r.read(&mut dst[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.kind()),
        }
    }
    Ok(true)
}

fn parse_png_ihdr(buf: &[u8]) -> Option<(u32, u32)> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if buf.len() < 29 || !buf.starts_with(SIG) {
        return None;
    }
    let ihdr_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if ihdr_len != 13 || &buf[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let h = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    let bit_depth = buf[24];
    let color_type = buf[25];
    let compression = buf[26];
    let filter = buf[27];
    let interlace = buf[28];
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if w == 0 || h == 0 || !valid_depth || compression != 0 || filter != 0 || interlace > 1 {
        return None;
    }
    Some((w, h))
}

fn parse_gif_lsd(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 10 || !(buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a")) {
        return None;
    }
    let w = u16::from_le_bytes([buf[6], buf[7]]) as u32;
    let h = u16::from_le_bytes([buf[8], buf[9]]) as u32;
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_bmp_dib(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 22 || !buf.starts_with(b"BM") {
        return None;
    }
    let dib_size = u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]);
    if dib_size == 12 {
        let w = u16::from_le_bytes([buf[18], buf[19]]) as u32;
        let h = u16::from_le_bytes([buf[20], buf[21]]) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }
    if dib_size >= 40 && buf.len() >= 26 {
        let w = i32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]);
        let h = i32::from_le_bytes([buf[22], buf[23], buf[24], buf[25]]);
        if w > 0 && h != 0 {
            return Some((w as u32, h.unsigned_abs()));
        }
    }
    None
}

fn parse_webp_header(buf: &[u8]) -> Option<(u32, u32)> {
    if buf.len() < 20 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return None;
    }
    match &buf[12..16] {
        b"VP8 " => {
            if buf.len() < 30 || (buf[20] & 1) != 0 || buf[23..26] != [0x9d, 0x01, 0x2a] {
                return None;
            }
            let w = (u16::from_le_bytes([buf[26], buf[27]]) & 0x3fff) as u32;
            let h = (u16::from_le_bytes([buf[28], buf[29]]) & 0x3fff) as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" => {
            if buf.len() < 25 || buf[20] != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes([buf[21], buf[22], buf[23], buf[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            Some((w, h))
        }
        b"VP8X" => {
            if buf.len() < 30 {
                return None;
            }
            let w = u32::from_le_bytes([buf[24], buf[25], buf[26], 0]) + 1;
            let h = u32::from_le_bytes([buf[27], buf[28], buf[29], 0]) + 1;
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg_sof<R: std::io::Read>(initial: &[u8], rest: &mut BudgetReader<R>) -> ParseOutcome {
    let mut one = [0u8; 1];
    let mut result = None;
    {
        let mut chain = std::io::Read::chain(&initial[2..], &mut *rest);
        loop {
            match read_exact_or_eof(&mut chain, &mut one) {
                Ok(false) => break,
                Ok(true) => {}
                Err(k) => {
                    result = Some(ParseOutcome::IoErr(k));
                    break;
                }
            }
            if one[0] != 0xff {
                result = Some(ParseOutcome::Invalid);
                break;
            }
            let mut marker = 0xff;
            while marker == 0xff {
                match read_exact_or_eof(&mut chain, &mut one) {
                    Ok(false) => break,
                    Ok(true) => marker = one[0],
                    Err(k) => {
                        result = Some(ParseOutcome::IoErr(k));
                        break;
                    }
                }
            }
            if result.is_some() || marker == 0xff {
                break;
            }
            // Standalone markers: TEM (0x01), RST0..7 (0xD0..=0xD7), SOI (0xD8).
            if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
                continue;
            }
            // EOI (0xD9), SOS (0xDA), or stuffed 0x00 before any SOF means no valid header precedes scan.
            if marker == 0x00 || marker == 0xd9 || marker == 0xda {
                result = Some(ParseOutcome::Invalid);
                break;
            }
            let mut len_bytes = [0u8; 2];
            match read_exact_or_eof(&mut chain, &mut len_bytes) {
                Ok(false) => break,
                Ok(true) => {}
                Err(k) => {
                    result = Some(ParseOutcome::IoErr(k));
                    break;
                }
            }
            let seg_len = u16::from_be_bytes(len_bytes) as usize;
            if seg_len < 2 {
                result = Some(ParseOutcome::Invalid);
                break;
            }
            let payload_len = seg_len - 2;
            let is_sof = matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf);
            if is_sof {
                if payload_len < 5 {
                    result = Some(ParseOutcome::Invalid);
                    break;
                }
                let mut sof = [0u8; 5];
                match read_exact_or_eof(&mut chain, &mut sof) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(k) => {
                        result = Some(ParseOutcome::IoErr(k));
                        break;
                    }
                }
                let h = u16::from_be_bytes([sof[1], sof[2]]) as u32;
                let w = u16::from_be_bytes([sof[3], sof[4]]) as u32;
                result = Some(if w > 0 && h > 0 {
                    ParseOutcome::Found((w, h))
                } else if h == 0 {
                    ParseOutcome::BudgetExceeded
                } else {
                    ParseOutcome::Invalid
                });
                break;
            }
            let mut rem = payload_len;
            let mut scratch = [0u8; 4096];
            while rem > 0 {
                let chunk = rem.min(scratch.len());
                match chain.read(&mut scratch[..chunk]) {
                    Ok(0) => break,
                    Ok(n) => rem -= n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        result = Some(ParseOutcome::IoErr(e.kind()));
                        break;
                    }
                }
            }
            if result.is_some() || rem > 0 {
                break;
            }
        }
    }
    if let Some(r) = result {
        return r;
    }
    if rest.hit_limit { ParseOutcome::BudgetExceeded } else { ParseOutcome::Invalid }
}

fn probe_reader_dimensions<R: std::io::Read>(reader: R, total_len: u64) -> (ParseOutcome, usize) {
    let mut limited = BudgetReader::new(reader, HEADER_MAX_BYTES);
    let initial_cap = (total_len as usize).clamp(32, HEADER_INITIAL_BYTES);
    let mut buf = Vec::with_capacity(initial_cap);
    let mut tmp = [0u8; HEADER_INITIAL_BYTES];
    let mut want = HEADER_INITIAL_BYTES;
    while want > 0 {
        match limited.read(&mut tmp[..want]) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                want -= n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return (ParseOutcome::IoErr(e.kind()), limited.read),
        }
    }

    if buf.starts_with(b"\x89PNG\r\n\x1a\n") {
        let out = parse_png_ihdr(&buf).map_or(ParseOutcome::Invalid, ParseOutcome::Found);
        return (out, limited.read);
    }
    if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
        let out = parse_gif_lsd(&buf).map_or(ParseOutcome::Invalid, ParseOutcome::Found);
        return (out, limited.read);
    }
    if buf.starts_with(b"BM") {
        let out = parse_bmp_dib(&buf).map_or(ParseOutcome::Invalid, ParseOutcome::Found);
        return (out, limited.read);
    }
    if buf.len() >= 12 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
        let out = parse_webp_header(&buf).map_or(ParseOutcome::Invalid, ParseOutcome::Found);
        return (out, limited.read);
    }
    if buf.len() >= 2 && buf[0] == 0xff && buf[1] == 0xd8 {
        let out = parse_jpeg_sof(&buf, &mut limited);
        return (out, limited.read);
    }

    let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format() else {
        return (ParseOutcome::Invalid, limited.read);
    };
    if let Ok(dims) = reader.into_dimensions() {
        return (ParseOutcome::Found(dims), limited.read);
    }
    let has_format =
        image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format().is_ok_and(|r| r.format().is_some());
    if !has_format {
        return (ParseOutcome::Invalid, limited.read);
    }
    if (buf.len() as u64) < total_len {
        let mut chunk = [0u8; 4096];
        loop {
            match limited.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return (ParseOutcome::IoErr(e.kind()), limited.read),
            }
        }
        if let Ok(r) = image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format()
            && let Ok(dims) = r.into_dimensions()
        {
            return (ParseOutcome::Found(dims), limited.read);
        }
        if (buf.len() as u64) < total_len {
            return (ParseOutcome::BudgetExceeded, limited.read);
        }
    }
    (ParseOutcome::Invalid, limited.read)
}

fn bytes_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    let key = SizeKey::Bytes(bytes.len(), bytes_hash(bytes));
    if let Some(entry) = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied()) {
        return match entry.state {
            SizeState::Found(dims) => Some(dims),
            SizeState::Invalid | SizeState::BudgetExceeded => None,
        };
    }
    let dims = match probe_reader_dimensions(std::io::Cursor::new(bytes), bytes.len() as u64).0 {
        ParseOutcome::Found(d) => Some(d),
        ParseOutcome::BudgetExceeded => {
            image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()
        }
        ParseOutcome::Invalid | ParseOutcome::IoErr(_) => None,
    }?;
    // Cache only valid dimensions for `Source::Bytes` so invalid buffers are never retained.
    SIZES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| lru::LruCache::new(SIZES_MAX)).put(
        key,
        CachedSize {
            state: SizeState::Found(dims),
            stamp: None,
            err_sample: None,
            seq: 0,
            verified_at: Instant::now(),
        },
    );
    Some(dims)
}

fn probe_path_dimensions(path: &str) -> HeaderProbe {
    #[cfg(test)]
    crate::image::tests::gate_meta(path);
    #[cfg(test)]
    crate::image::tests::gate_header(path);

    let mut file = match open_regular_or_injected(path) {
        Ok(f) => f,
        Err(e) => {
            return if classify_open_error_is_deterministic(&e) {
                HeaderProbe::Invalid { stamp: None, err_sample: None }
            } else {
                HeaderProbe::Transient
            };
        }
    };
    let Ok(meta) = file.metadata() else {
        return HeaderProbe::Transient;
    };
    let Some(stamp) = stamp_from_metadata_for_path(path, &meta) else {
        return HeaderProbe::Invalid { stamp: None, err_sample: None };
    };
    if stamp.len > MAX_FILE {
        return HeaderProbe::Invalid { stamp: Some(stamp), err_sample: None };
    }
    let (outcome, _) = probe_reader_dimensions(&mut file, stamp.len);
    match outcome {
        ParseOutcome::Found(dims) => HeaderProbe::Found { dims, stamp: Some(stamp) },
        ParseOutcome::BudgetExceeded => HeaderProbe::BudgetExceeded { stamp: Some(stamp) },
        ParseOutcome::IoErr(_) => HeaderProbe::Transient,
        ParseOutcome::Invalid => {
            // Compute the head/tail sample from the exact opened handle that failed probing to avoid
            // a TOCTOU window against concurrent overwrites.
            let _ = file.seek(SeekFrom::Start(0));
            let Some(err_sample) = sample_hash_from_file(&mut file, stamp.len) else {
                return HeaderProbe::Transient;
            };
            HeaderProbe::Invalid { stamp: Some(stamp), err_sample: Some(err_sample) }
        }
    }
}

#[derive(Clone, Copy)]
struct ProbedHeader {
    seq: u64,
    probe: HeaderProbe,
}

type HeaderCheckKey = (String, Option<FileStamp>, Option<u64>, u64, bool);

static HEADER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
fn next_seq() -> u64 {
    HEADER_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel)
}

static HEADER_QUEUE: LazyLock<super::image_queue::Queue<String, ProbedHeader>> = LazyLock::new(|| {
    super::image_queue::Queue::with_hooks(
        2,
        super::image_queue::DEFAULT_MAX_WAITING,
        |path: &String| ProbedHeader { seq: next_seq(), probe: probe_path_dimensions(path) },
        |path, res| {
            let entry = match res.probe {
                HeaderProbe::Found { dims, stamp } => CachedSize {
                    state: SizeState::Found(dims),
                    stamp,
                    err_sample: None,
                    seq: res.seq,
                    verified_at: Instant::now(),
                },
                HeaderProbe::BudgetExceeded { stamp } => CachedSize {
                    state: SizeState::BudgetExceeded,
                    stamp,
                    err_sample: None,
                    seq: res.seq,
                    verified_at: Instant::now(),
                },
                HeaderProbe::Invalid { stamp, err_sample } => CachedSize {
                    state: SizeState::Invalid,
                    stamp,
                    err_sample,
                    seq: res.seq,
                    verified_at: Instant::now(),
                },
                HeaderProbe::Transient => {
                    TRANSIENT_BACKOFF.record_failure(path.clone());
                    return;
                }
            };
            TRANSIENT_BACKOFF.clear(path);
            let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
            let cache = guard.get_or_insert_with(|| lru::LruCache::new(SIZES_MAX));
            let key = SizeKey::Path(path.clone());
            if cache.peek(&key).is_some_and(|existing| existing.seq > res.seq) {
                return;
            }
            cache.put(key, entry);
        },
        |path, res| {
            if matches!(res.probe, HeaderProbe::Transient) {
                if let Some((attempt, retry_at)) = TRANSIENT_BACKOFF.pending_deadline(path) {
                    schedule_delayed_notify_at(retry_at);
                    #[cfg(test)]
                    crate::image::tests::emit_path_event(
                        path,
                        crate::image::tests::TestEvent::HeaderTransient(attempt),
                    );
                    let _ = attempt;
                    return;
                }
                crate::image::notify_ready();
                #[cfg(test)]
                {
                    let attempt = TRANSIENT_BACKOFF.peek(path).map_or(0, |(n, _)| n);
                    crate::image::tests::emit_path_event(
                        path,
                        crate::image::tests::TestEvent::HeaderTransient(attempt),
                    );
                }
                return;
            }
            crate::image::notify_ready();
            #[cfg(test)]
            crate::image::tests::emit_path_event(path, crate::image::tests::TestEvent::HeaderDone);
        },
        |path| {
            crate::image::notify_ready();
            #[cfg(test)]
            crate::image::tests::emit_path_event(path, crate::image::tests::TestEvent::HeaderDropped);
            let _ = path;
        },
    )
});

static HEADER_CHECK_QUEUE: LazyLock<super::image_queue::Queue<HeaderCheckKey, RevalidateResult>> =
    LazyLock::new(|| {
        super::image_queue::Queue::with_hooks(
            1,
            super::image_queue::DEFAULT_MAX_WAITING,
            |(path, expected_stamp, expected_sample, _seq, check_sample): &HeaderCheckKey| {
                revalidate_path_single_handle(path, *expected_stamp, *expected_sample, *check_sample)
            },
            |(path, expected_stamp, _sample, expected_seq, _check_sample): &HeaderCheckKey, &outcome| match outcome {
                RevalidateResult::Changed => {
                    let mut popped = false;
                    let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cache) = guard.as_mut() {
                        let key = SizeKey::Path(path.clone());
                        if cache.peek(&key).is_some_and(|e| e.seq == *expected_seq) {
                            cache.pop(&key);
                            popped = true;
                        }
                    }
                    drop(guard);
                    if popped {
                        crate::image::invalidate_path_cache_if_stamp(path, *expected_stamp);
                        crate::image::changed();
                    }
                }
                RevalidateResult::Unchanged => {
                    let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cache) = guard.as_mut()
                        && let Some(entry) = cache.peek_mut(&SizeKey::Path(path.clone()))
                        && entry.seq == *expected_seq
                    {
                        entry.verified_at = Instant::now();
                    }
                }
                RevalidateResult::Transient => {}
            },
            |(path, _, _, _, was_invalid), &outcome| {
                match outcome {
                    RevalidateResult::Changed => crate::image::notify_ready(),
                    RevalidateResult::Unchanged if *was_invalid => crate::image::notify_ready(),
                    RevalidateResult::Transient if *was_invalid => schedule_delayed_notify(CHECK_COOLDOWN),
                    RevalidateResult::Unchanged | RevalidateResult::Transient => {}
                }
                #[cfg(test)]
                crate::image::tests::emit_path_event(path, crate::image::tests::TestEvent::HeaderRecheckDone(outcome));
                let _ = path;
            },
            |(path, _, _, _, _)| {
                crate::image::notify_ready();
                #[cfg(test)]
                crate::image::tests::emit_path_event(path, crate::image::tests::TestEvent::HeaderDropped);
                let _ = path;
            },
        )
    });

/// Backfill decoded pixel dimensions for a `BudgetExceeded` local image once full background decode
/// succeeds, keeping measurement passes consistent with rendered rows.
pub(crate) fn record_decoded_dimensions(path: &str, dims: (u32, u32), stamp: Option<FileStamp>) {
    let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(|| lru::LruCache::new(SIZES_MAX));
    let key = SizeKey::Path(path.to_string());
    if let Some(entry) = cache.peek_mut(&key) {
        if entry.state == SizeState::BudgetExceeded && entry.stamp == stamp {
            entry.state = SizeState::Found(dims);
            entry.verified_at = Instant::now();
        }
    } else {
        cache.put(
            key,
            CachedSize {
                state: SizeState::Found(dims),
                stamp,
                err_sample: None,
                seq: next_seq(),
                verified_at: Instant::now(),
            },
        );
    }
}

pub(crate) fn invalidate_path_if_stamp(path: &str, stale_stamp: Option<FileStamp>) {
    let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cache) = guard.as_mut() {
        let key = SizeKey::Path(path.to_string());
        if cache.peek(&key).is_some_and(|e| e.stamp == stale_stamp) {
            cache.pop(&key);
        }
    }
}

#[cfg(test)]
pub(crate) fn has_cached_header_stamp(path: &str, expected_stamp: Option<FileStamp>) -> bool {
    SIZES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|c| c.peek(&SizeKey::Path(path.to_string())))
        .is_some_and(|e| e.stamp == expected_stamp)
}

#[cfg(test)]
pub(crate) fn fail_next_header_spawn_for_test() {
    HEADER_QUEUE.fail_next_spawn();
}

#[cfg(test)]
pub(crate) fn wait_header_idle_for_test() {
    HEADER_QUEUE.wait_idle();
}

#[cfg(test)]
pub(crate) fn header_backoff_state(path: &str) -> Option<(u8, Duration)> {
    let (n, at) = TRANSIENT_BACKOFF.peek(&path.to_string())?;
    let rem = at.saturating_duration_since(Instant::now());
    (!rem.is_zero()).then_some((n, rem))
}

fn state_to_lookup(state: SizeState) -> Lookup {
    match state {
        SizeState::Found(dims) => Lookup::Ready(Some(dims)),
        SizeState::Invalid => Lookup::Ready(None),
        SizeState::BudgetExceeded => Lookup::BudgetExceeded,
    }
}

fn probe_to_lookup(probe: HeaderProbe, blocking_mode: bool) -> Lookup {
    match probe {
        HeaderProbe::Found { dims, .. } => Lookup::Ready(Some(dims)),
        HeaderProbe::BudgetExceeded { .. } => Lookup::BudgetExceeded,
        HeaderProbe::Invalid { .. } => Lookup::Ready(None),
        HeaderProbe::Transient => {
            if blocking_mode {
                crate::image::mark_replay_pending();
            }
            Lookup::Pending
        }
    }
}

/// Non-blocking header lookup for the TUI render path.
///
/// For local `Source::Path`, reads only the in-memory `SIZES` cache without touching the
/// filesystem on the caller thread. Cache misses and stale revalidations run on bounded
/// background workers; in `image::is_blocking()` replay mode, waits on the background worker
/// rather than performing direct file I/O on the caller thread.
pub(crate) fn lookup_nonblocking(src: &Source) -> Lookup {
    match src {
        Source::Resource(reference) => Lookup::Ready(Some((reference.width, reference.height))),
        Source::Bytes(b) => Lookup::Ready(bytes_dimensions(b)),
        Source::Path(p) => {
            let blocking_mode = crate::image::is_blocking();
            if let Some((_, retry_after)) = TRANSIENT_BACKOFF.pending_deadline(p) {
                // Keep retryable FS errors unsettled during backoff and ensure a timer will fire.
                if blocking_mode {
                    crate::image::mark_replay_pending();
                }
                schedule_delayed_notify_at(retry_after);
                return Lookup::Pending;
            }

            let key = SizeKey::Path(p.clone());
            let hit = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied());
            if let Some(entry) = hit {
                if entry.verified_at.elapsed() >= CHECK_COOLDOWN {
                    let is_invalid = entry.state == SizeState::Invalid;
                    let check_job =
                        HEADER_CHECK_QUEUE.submit((p.clone(), entry.stamp, entry.err_sample, entry.seq, is_invalid));
                    let poll_res = if blocking_mode {
                        match check_job.try_wait() {
                            Some(outcome) => Poll::Ready(outcome),
                            None => Poll::Dropped,
                        }
                    } else {
                        check_job.poll()
                    };
                    match poll_res {
                        Poll::Ready(RevalidateResult::Changed) => {
                            // `done` already invalidated the stale entry; re-read/probe below.
                        }
                        Poll::Pending | Poll::Ready(RevalidateResult::Transient) if is_invalid => {
                            if blocking_mode {
                                crate::image::mark_replay_pending();
                            }
                            return Lookup::Pending;
                        }
                        Poll::Dropped if is_invalid => {
                            if blocking_mode {
                                crate::image::mark_replay_pending();
                            }
                            schedule_delayed_notify(CHECK_COOLDOWN);
                            return Lookup::Pending;
                        }
                        _ => return state_to_lookup(entry.state),
                    }
                    if let Some(fresh) =
                        SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied())
                    {
                        return state_to_lookup(fresh.state);
                    }
                } else {
                    return state_to_lookup(entry.state);
                }
            }

            let job = HEADER_QUEUE.submit(p.clone());
            if blocking_mode {
                return match job.try_wait() {
                    Some(res) => probe_to_lookup(res.probe, true),
                    None => {
                        crate::image::mark_replay_pending();
                        schedule_delayed_notify(CHECK_COOLDOWN);
                        Lookup::Pending
                    }
                };
            }
            match job.poll() {
                Poll::Ready(res) => probe_to_lookup(res.probe, false),
                Poll::Dropped => {
                    schedule_delayed_notify(CHECK_COOLDOWN);
                    Lookup::Pending
                }
                Poll::Pending => Lookup::Pending,
            }
        }
    }
}

/// Width and height in pixels, or `None` when the header can't be read (missing file,
/// non-regular file, unknown or corrupt format, a file over the size cap). Runs local probing on
/// the bounded background queue (`HEADER_QUEUE`).
pub fn dimensions(src: &Source) -> Option<(u32, u32)> {
    match src {
        Source::Resource(reference) => Some((reference.width, reference.height)),
        Source::Bytes(b) => bytes_dimensions(b),
        Source::Path(p) => match HEADER_QUEUE.submit(p.clone()).try_wait()?.probe {
            HeaderProbe::Found { dims, .. } => Some(dims),
            HeaderProbe::BudgetExceeded { .. } | HeaderProbe::Invalid { .. } | HeaderProbe::Transient => None,
        },
    }
}

#[cfg(test)]
#[path = "image_header_tests.rs"]
mod tests;
