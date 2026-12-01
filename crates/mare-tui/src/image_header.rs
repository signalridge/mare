//! A picture's pixel size from its file header, without decoding it: the draw path
//! reserves the picture's final rows from it while the preprocessing queue prepares the picture.
//!
//! Local `Source::Path` probing runs on a bounded background queue (`HEADER_QUEUE`) so the TUI
//! render path never performs synchronous file opens or reads, and every header read is capped at
//! [`HEADER_MAX_BYTES`] to avoid unbounded `read_to_end` on large JPEGs or malformed files.

use std::sync::{LazyLock, Mutex};

use super::image::{FileStamp, MAX_FILE, Source, path_sample_hash, source_stamp};

/// Initial bytes read for non-JPEG headers (PNG/GIF/WebP fit easily inside 4 KiB).
pub const HEADER_INITIAL_BYTES: usize = 4096;
/// Hard byte cap for header probing (allows JPEG APP/EXIF segments before SOF without reading whole files).
pub const HEADER_MAX_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SizeKey {
    Path(String, FileStamp),
    Bytes(usize, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedSize {
    dims: Option<(u32, u32)>,
    err_sample: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderProbe {
    Found((u32, u32)),
    /// Deterministic invalid/unsupported header, non-regular file, or oversized file.
    Invalid,
    /// Transient I/O error that must not be permanently cached.
    Transient,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    Ready(Option<(u32, u32)>),
    Pending,
}

type SizeCache = lru::LruCache<SizeKey, CachedSize>;

/// Sizes read so far (a live picture is drawn every frame until it's ready): 256 sources.
static SIZES: Mutex<Option<SizeCache>> = Mutex::new(None);
const SIZES_MAX: std::num::NonZeroUsize = std::num::NonZeroUsize::new(256).unwrap();

fn bytes_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = rustc_hash::FxHasher::default();
    bytes.hash(&mut h);
    h.finish()
}

fn bytes_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    let key = SizeKey::Bytes(bytes.len(), bytes_hash(bytes));
    if let Some(entry) = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied()) {
        return entry.dims;
    }
    let dims =
        image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
    // Cache only valid dimensions for `Source::Bytes` so invalid buffers are never retained.
    SIZES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(|| lru::LruCache::new(SIZES_MAX))
        .put(key, CachedSize { dims: Some(dims), err_sample: None });
    Some(dims)
}

fn probe_path_dimensions(path: &str) -> HeaderProbe {
    use std::io::Read as _;

    #[cfg(test)]
    super::image::tests::gate_header(path);

    let mut file = match mare_shared::paths::open_regular_nonblocking(std::path::Path::new(path), path) {
        Ok(f) => f,
        Err(e) => {
            return match e.kind() {
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => HeaderProbe::Transient,
                // Non-regular files, missing files, or permission denied are deterministic here.
                _ => HeaderProbe::Invalid,
            };
        }
    };
    let Ok(meta) = file.metadata() else {
        return HeaderProbe::Transient;
    };
    let len = meta.len();
    if len > MAX_FILE {
        return HeaderProbe::Invalid;
    }
    let mut buf = Vec::with_capacity(HEADER_INITIAL_BYTES.min(len as usize));
    if file.by_ref().take(HEADER_INITIAL_BYTES as u64).read_to_end(&mut buf).is_err() {
        return HeaderProbe::Transient;
    }
    let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format() else {
        return HeaderProbe::Invalid;
    };
    let format = reader.format();
    if let Ok(dims) = reader.into_dimensions() {
        return HeaderProbe::Found(dims);
    }
    // JPEG headers can carry large APP/EXIF segments before SOF; extend up to HEADER_MAX_BYTES.
    if format == Some(image::ImageFormat::Jpeg) && buf.len() < HEADER_MAX_BYTES && (buf.len() as u64) < len {
        let rem = (HEADER_MAX_BYTES - buf.len()) as u64;
        if file.take(rem).read_to_end(&mut buf).is_err() {
            return HeaderProbe::Transient;
        }
        if let Ok(r) = image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format()
            && let Ok(dims) = r.into_dimensions()
        {
            return HeaderProbe::Found(dims);
        }
    }
    HeaderProbe::Invalid
}

#[derive(Clone, Copy)]
struct ProbedHeader {
    probe: HeaderProbe,
    err_sample: Option<u64>,
}

static HEADER_QUEUE: LazyLock<super::image_queue::Queue<(String, FileStamp), ProbedHeader>> = LazyLock::new(|| {
    super::image_queue::Queue::new(
        2,
        |(path, _stamp): &(String, FileStamp)| {
            let probe = probe_path_dimensions(path);
            let err_sample = if probe == HeaderProbe::Invalid { path_sample_hash(path) } else { None };
            ProbedHeader { probe, err_sample }
        },
        |(path, stamp): &(String, FileStamp), res| {
            let entry = match res.probe {
                HeaderProbe::Found(dims) => CachedSize { dims: Some(dims), err_sample: None },
                HeaderProbe::Invalid => CachedSize { dims: None, err_sample: res.err_sample },
                HeaderProbe::Transient => {
                    super::image::notify_ready();
                    return;
                }
            };
            let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
            let cache = guard.get_or_insert_with(|| lru::LruCache::new(SIZES_MAX));
            let stale: Vec<SizeKey> = cache
                .iter()
                .filter_map(|(k, _)| match k {
                    SizeKey::Path(p, s) if p == path && s != stamp => Some(k.clone()),
                    _ => None,
                })
                .collect();
            for old in stale {
                cache.pop(&old);
            }
            cache.put(SizeKey::Path(path.clone(), *stamp), entry);
            drop(guard);
            super::image::notify_ready();
        },
    )
});

type HeaderSampleKey = (String, FileStamp, Option<u64>);

static HEADER_SAMPLE_QUEUE: LazyLock<super::image_queue::Queue<HeaderSampleKey, bool>> = LazyLock::new(|| {
    super::image_queue::Queue::new(
        1,
        |(path, _stamp, expected): &HeaderSampleKey| path_sample_hash(path) != *expected,
        |(path, stamp, _expected): &HeaderSampleKey, &changed| {
            if changed {
                let mut guard = SIZES.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cache) = guard.as_mut() {
                    cache.pop(&SizeKey::Path(path.clone(), *stamp));
                }
                drop(guard);
                super::image::notify_ready();
            }
        },
    )
});

/// Non-blocking header lookup for the TUI render path.
///
/// For local `Source::Path`, checks the in-memory `SIZES` cache without opening or reading files
/// on the caller thread (unless `image::is_blocking()` is active). On cache miss, queues bounded
/// background probing and returns `Lookup::Pending`.
pub(crate) fn lookup_nonblocking(src: &Source) -> Lookup {
    match src {
        Source::Resource(reference) => Lookup::Ready(Some((reference.width, reference.height))),
        Source::Bytes(b) => Lookup::Ready(bytes_dimensions(b)),
        Source::Path(p) => {
            let Some(stamp) = source_stamp(src) else {
                return Lookup::Ready(None);
            };
            if stamp.len > MAX_FILE {
                return Lookup::Ready(None);
            }
            let key = SizeKey::Path(p.clone(), stamp);
            let hit = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied());
            if let Some(entry) = hit {
                if entry.dims.is_none() {
                    if super::image::is_blocking() {
                        if entry.err_sample != path_sample_hash(p) {
                            SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(|c| c.pop(&key));
                        } else {
                            return Lookup::Ready(None);
                        }
                    } else {
                        let _ = HEADER_SAMPLE_QUEUE.submit((p.clone(), stamp, entry.err_sample));
                        return Lookup::Ready(None);
                    }
                } else {
                    return Lookup::Ready(entry.dims);
                }
            }
            if super::image::is_blocking() {
                return Lookup::Ready(probe_and_cache_path(p, stamp));
            }
            let job = HEADER_QUEUE.submit((p.clone(), stamp));
            match job.get() {
                Some(res) => match res.probe {
                    HeaderProbe::Found(dims) => Lookup::Ready(Some(dims)),
                    HeaderProbe::Invalid => Lookup::Ready(None),
                    HeaderProbe::Transient => Lookup::Pending,
                },
                None => Lookup::Pending,
            }
        }
    }
}

fn probe_and_cache_path(p: &str, stamp: FileStamp) -> Option<(u32, u32)> {
    let probe = probe_path_dimensions(p);
    let err_sample = if probe == HeaderProbe::Invalid { path_sample_hash(p) } else { None };
    match probe {
        HeaderProbe::Found(dims) => {
            SIZES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(|| lru::LruCache::new(SIZES_MAX))
                .put(SizeKey::Path(p.to_string(), stamp), CachedSize { dims: Some(dims), err_sample: None });
            Some(dims)
        }
        HeaderProbe::Invalid => {
            SIZES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(|| lru::LruCache::new(SIZES_MAX))
                .put(SizeKey::Path(p.to_string(), stamp), CachedSize { dims: None, err_sample });
            None
        }
        HeaderProbe::Transient => None,
    }
}

/// Width and height in pixels, or `None` when the header can't be read (missing file,
/// non-regular file, unknown or corrupt format, a file over the size cap). Only the first bytes
/// are read.
pub fn dimensions(src: &Source) -> Option<(u32, u32)> {
    match src {
        Source::Resource(reference) => Some((reference.width, reference.height)),
        Source::Bytes(b) => bytes_dimensions(b),
        Source::Path(p) => {
            let stamp = source_stamp(src)?;
            if stamp.len > MAX_FILE {
                return None;
            }
            let key = SizeKey::Path(p.clone(), stamp);
            let hit = SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(&key).copied());
            if let Some(entry) = hit {
                if entry.dims.is_some() || entry.err_sample == path_sample_hash(p) {
                    return entry.dims;
                }
                SIZES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(|c| c.pop(&key));
            }
            probe_and_cache_path(p, stamp)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_is_enough_and_garbage_has_no_size() {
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

        // Multi-megabyte fake JPEG with no SOF marker must hit HEADER_MAX_BYTES without failing OOM/slow read.
        let dir = tempfile::tempdir().unwrap();
        let fake_jpg = dir.path().join("huge.jpg");
        let mut data = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        data.resize(2 * 1024 * 1024, 0x00);
        std::fs::write(&fake_jpg, data).unwrap();
        let p = fake_jpg.to_string_lossy().into_owned();
        assert_eq!(probe_path_dimensions(&p), HeaderProbe::Invalid);
    }

    #[test]
    fn negative_header_cache_recovers_on_overwrite_and_never_caches_transient_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover.png");
        let path_s = path.to_string_lossy().into_owned();
        let src = Source::Path(path_s.clone());

        // 1. Corrupt non-image regular file -> None, then overwritten with valid PNG -> Some((4, 4)).
        std::fs::write(&path, b"not-an-image-yet").unwrap();
        assert_eq!(dimensions(&src), None);

        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(4, 4))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&path, png.into_inner()).unwrap();
        assert_eq!(dimensions(&src), Some((4, 4)));

        // 2. Same-length in-place overwrite with identical byte length must also recover via sample hash.
        let same_len_bad = vec![0x00u8; std::fs::metadata(&path).unwrap().len() as usize];
        let bad_path = dir.path().join("same-len.png");
        let bad_src = Source::Path(bad_path.to_string_lossy().into_owned());
        std::fs::write(&bad_path, &same_len_bad).unwrap();
        assert_eq!(dimensions(&bad_src), None);
        let mut png2 = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(5, 6))
            .write_to(&mut png2, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&bad_path, png2.into_inner()).unwrap();
        assert_eq!(dimensions(&bad_src), Some((5, 6)));
    }
}
