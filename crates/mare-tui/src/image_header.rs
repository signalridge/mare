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
mod tests {
    use super::*;

    #[test]
    fn the_header_is_enough_and_garbage_has_no_size() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut img = image::RgbaImage::new(7, 3);
        img.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let mut png = png.into_inner();
        // the pixel data is broken (it wouldn't decode): the size is still known
        let n = png.len();
        for b in &mut png[n - 20..n - 12] {
            *b ^= 0xff;
        }
        let broken: Source = Source::Bytes(png.into());
        assert_eq!(dimensions(&broken), Some((7, 3)));
        assert!(
            image::load_from_memory(match &broken {
                Source::Bytes(b) => b,
                Source::Path(_) | Source::Resource(_) => unreachable!(),
            })
            .is_err()
        );
        assert_eq!(dimensions(&Source::Bytes(b"not a picture at all".to_vec().into())), None);
        assert_eq!(dimensions(&Source::Path("/no/such/picture.png".into())), None);
    }

    #[test]
    fn oversized_bytes_and_bounded_jpeg_header_probing_do_not_unboundedly_read() {
        let huge_bytes = vec![0u8; MAX_FILE as usize + 1];
        assert_eq!(dimensions(&Source::Bytes(huge_bytes.into())), None);

        // 1. Multi-megabyte fake JPEG with corrupt byte right after first APP0 must stop within HEADER_INITIAL_BYTES.
        let mut bad_jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        bad_jpg.resize(2 * 1024 * 1024, 0x00);
        let (out_bad, read_bad) = probe_reader_dimensions(std::io::Cursor::new(&bad_jpg), bad_jpg.len() as u64);
        assert_eq!(out_bad, ParseOutcome::Invalid);
        assert!(read_bad <= HEADER_INITIAL_BYTES, "corrupt JPEG read {read_bad} > {HEADER_INITIAL_BYTES}");

        // 2. Multi-megabyte chain of valid APP0 markers with no SOF must stop at HEADER_MAX_BYTES without reading 2 MiB.
        let mut chained = vec![0xff, 0xd8];
        while chained.len() < 2 * 1024 * 1024 {
            chained.extend_from_slice(&[0xff, 0xe0, 0xff, 0xff]);
            chained.resize(chained.len() + (0xffff - 2), 0x00);
        }
        let (out_chain, read_chain) = probe_reader_dimensions(std::io::Cursor::new(&chained), chained.len() as u64);
        assert_eq!(out_chain, ParseOutcome::BudgetExceeded);
        assert_eq!(read_chain, HEADER_MAX_BYTES, "reader must cap reads at HEADER_MAX_BYTES");
    }

    fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in chunk_type.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn large_png_extended_webp_and_large_appn_jpeg_succeed_within_header_budget() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();

        // 1. Valid 12x34 PNG with >4 KiB valid tEXt chunk (proper keyword\0value + IEEE CRC32) before IDAT.
        let mut base_png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(12, 34))
            .write_to(&mut base_png, image::ImageFormat::Png)
            .unwrap();
        let base_png = base_png.into_inner();
        let mut text_payload = b"Comment\0".to_vec();
        text_payload.resize(text_payload.len() + 16 * 1024, b'x');
        let crc = png_crc32(b"tEXt", &text_payload);
        let mut fat_png = base_png[..33].to_vec();
        fat_png.extend_from_slice(&(text_payload.len() as u32).to_be_bytes());
        fat_png.extend_from_slice(b"tEXt");
        fat_png.extend_from_slice(&text_payload);
        fat_png.extend_from_slice(&crc.to_be_bytes());
        fat_png.extend_from_slice(&base_png[33..]);
        let decoded_png = image::load_from_memory(&fat_png).expect("large-tEXt PNG must decode with image crate");
        assert_eq!((decoded_png.width(), decoded_png.height()), (12, 34));
        let (out_png, read_png) = probe_reader_dimensions(std::io::Cursor::new(&fat_png), fat_png.len() as u64);
        assert_eq!(out_png, ParseOutcome::Found((12, 34)));
        assert!(read_png <= HEADER_INITIAL_BYTES, "PNG IHDR should read <= 4 KiB, read {read_png}");

        // 2. Valid 160x120 extended WebP (VP8X) with real >4 KiB image chunk + trailing EXIF & XMP chunks.
        let mut rng: u32 = 0x1234_5678;
        let grad = image::RgbaImage::from_fn(160, 120, |_, _| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let [r, g, b, _] = rng.to_le_bytes();
            image::Rgba([r, g, b, 255])
        });
        let mut base_webp = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(grad).write_to(&mut base_webp, image::ImageFormat::WebP).unwrap();
        let base_webp = base_webp.into_inner();
        assert!(base_webp.len() > HEADER_INITIAL_BYTES, "gradient WebP chunk must place EXIF/XMP past 4 KiB");
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&0u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0x0c, 0, 0, 0]); // EXIF (0x08) | XMP (0x04)
        webp.extend_from_slice(&159u32.to_le_bytes()[..3]); // width - 1 = 159 -> 160
        webp.extend_from_slice(&119u32.to_le_bytes()[..3]); // height - 1 = 119 -> 120
        webp.extend_from_slice(&base_webp[12..]);
        if !webp.len().is_multiple_of(2) {
            webp.push(0);
        }
        let exif = b"II*\x00\x08\x00\x00\x00\x00\x00\x00\x00";
        webp.extend_from_slice(b"EXIF");
        webp.extend_from_slice(&(exif.len() as u32).to_le_bytes());
        webp.extend_from_slice(exif);
        let xmp = b"<?xpacket begin=''?><x:xmpmeta/><?xpacket end='r'?>";
        webp.extend_from_slice(b"XMP ");
        webp.extend_from_slice(&(xmp.len() as u32).to_le_bytes());
        webp.extend_from_slice(xmp);
        if !xmp.len().is_multiple_of(2) {
            webp.push(0);
        }
        let riff_len = (webp.len() - 8) as u32;
        webp[4..8].copy_from_slice(&riff_len.to_le_bytes());
        let decoded_webp = image::load_from_memory(&webp).expect("extended VP8X WebP must decode with image crate");
        assert_eq!((decoded_webp.width(), decoded_webp.height()), (160, 120));
        let (out_webp, read_webp) = probe_reader_dimensions(std::io::Cursor::new(&webp), webp.len() as u64);
        assert_eq!(out_webp, ParseOutcome::Found((160, 120)));
        assert!(read_webp <= HEADER_INITIAL_BYTES, "VP8X WebP should read <= 4 KiB, read {read_webp}");

        // 3. Valid 16x24 JPEG with >512 KiB of valid APP1 segments before SOF0 must yield BudgetExceeded
        // (not permanently negative-cached Invalid).
        let mut real_jpg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(16, 24))
            .write_to(&mut real_jpg, image::ImageFormat::Jpeg)
            .unwrap();
        let real_jpg = real_jpg.into_inner();
        let mut big_jpg = vec![0xff, 0xd8];
        for _ in 0..10 {
            let seg_payload = 60 * 1024usize;
            big_jpg.extend_from_slice(&[0xff, 0xe1]);
            big_jpg.extend_from_slice(&((seg_payload + 2) as u16).to_be_bytes());
            big_jpg.resize(big_jpg.len() + seg_payload, b'A');
        }
        big_jpg.extend_from_slice(&real_jpg[2..]);
        let decoded_jpg = image::load_from_memory(&big_jpg).expect("large APP1 JPEG must decode with image crate");
        assert_eq!((decoded_jpg.width(), decoded_jpg.height()), (16, 24));
        let (out_jpg, read_jpg) = probe_reader_dimensions(std::io::Cursor::new(&big_jpg), big_jpg.len() as u64);
        assert_eq!(out_jpg, ParseOutcome::BudgetExceeded);
        assert_eq!(read_jpg, HEADER_MAX_BYTES);

        let jpg_path = dir.path().join("big-exif.jpg");
        std::fs::write(&jpg_path, &big_jpg).unwrap();
        let jpg_s = jpg_path.to_string_lossy().into_owned();
        let jpg_src = Source::Path(jpg_s.clone());
        let jpg_rx = crate::image::tests::subscribe_path_events(&jpg_s);
        assert_eq!(lookup_nonblocking(&jpg_src), Lookup::Pending);
        jpg_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), Duration::from_secs(5));
        assert_eq!(lookup_nonblocking(&jpg_src), Lookup::BudgetExceeded);
    }

    #[test]
    fn negative_header_cache_recovers_on_overwrite_and_never_caches_transient_errors() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _wake_reset = crate::image::DelayedWakeResetGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let timeout = Duration::from_secs(5);

        // 1. Injected PermissionDenied flows through production classify_open_error_is_deterministic,
        //    enters backoff with explicit attempt/pending state checks, and recovers via delayed wake.
        let transient_path = dir.path().join("transient.png");
        let transient_s = transient_path.to_string_lossy().into_owned();
        let transient_src = Source::Path(transient_s.clone());
        let transient_rx = crate::image::tests::subscribe_path_events(&transient_s);
        let wake_rx = crate::image::tests::subscribe_delayed_wake();
        let mut png4 = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(4, 4))
            .write_to(&mut png4, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&transient_path, png4.into_inner()).unwrap();

        for expected_attempt in 1..=3u8 {
            crate::image::fail_next_open_with(&transient_s, ErrorKind::PermissionDenied);
            assert_eq!(lookup_nonblocking(&transient_src), Lookup::Pending);
            let ev =
                transient_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderTransient(_)), timeout);
            assert_eq!(ev, crate::image::tests::TestEvent::HeaderTransient(expected_attempt));
        }

        // Explicitly prove entry is in backoff state (attempt 3, remaining > 0) BEFORE retry fires.
        let (attempts, rem) = header_backoff_state(&transient_s).expect("must be in backoff after attempt 3");
        assert_eq!(attempts, 3);
        assert!(!rem.is_zero());
        assert_eq!(
            lookup_nonblocking(&transient_src),
            Lookup::Pending,
            "during backoff window lookup_nonblocking must remain Pending/unsettled, not Ready(None)"
        );

        // Wait for scheduled backoff wakeup, then re-probe clean disk file once.
        wake_rx.recv_timeout(timeout);
        assert!(header_backoff_state(&transient_s).is_none(), "backoff deadline must have expired on wake");
        assert_eq!(lookup_nonblocking(&transient_src), Lookup::Pending);
        transient_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
        assert_eq!(
            lookup_nonblocking(&transient_src),
            Lookup::Ready(Some((4, 4))),
            "transient header probe must recover after backoff"
        );

        // 2. Full FileStamp-identical overwrite (same len, modified, ino, ctime) recovers strictly via sample hash.
        let mut png2 = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(5, 6))
            .write_to(&mut png2, image::ImageFormat::Png)
            .unwrap();
        let png2 = png2.into_inner();
        let same_path = dir.path().join("same-full-stamp.png");
        let same_s = same_path.to_string_lossy().into_owned();
        let same_src = Source::Path(same_s.clone());
        let same_rx = crate::image::tests::subscribe_path_events(&same_s);
        let same_len_bad = vec![0x00u8; png2.len()];
        std::fs::write(&same_path, &same_len_bad).unwrap();
        let fixed_stamp = crate::image::source_stamp(&same_src).expect("initial file stamp");
        let _stamp_guard = crate::image::override_stamp_for_test(&same_s, fixed_stamp);

        assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
        same_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
        assert_eq!(lookup_nonblocking(&same_src), Lookup::Ready(None));
        let stamp_before = crate::image::source_stamp(&same_src).expect("before stamp");

        std::fs::write(&same_path, &png2).unwrap();
        let stamp_after = crate::image::source_stamp(&same_src).expect("after stamp");
        assert_eq!(stamp_before, stamp_after, "full FileStamp must stay identical to exercise sample hash");

        std::thread::sleep(CHECK_COOLDOWN + Duration::from_millis(5));
        assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
        same_rx.recv_until(
            |ev| matches!(ev, crate::image::tests::TestEvent::HeaderRecheckDone(RevalidateResult::Changed)),
            timeout,
        );
        assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
        same_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
        assert_eq!(
            lookup_nonblocking(&same_src),
            Lookup::Ready(Some((5, 6))),
            "full-stamp-identical overwrite must recover via single-handle sample hash"
        );
    }
}
