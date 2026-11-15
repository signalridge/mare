//! File reading and binary sniffing helpers for `mare.fs`.

use std::path::Path;

/// A binary format recognized by its magic number.
pub(super) fn sniff_kind(head: &[u8]) -> Option<&'static str> {
    const MAGIC: &[(&[u8], &str)] = &[
        (b"\x89PNG", "PNG image"),
        (b"\xff\xd8\xff", "JPEG image"),
        (b"GIF8", "GIF image"),
        (b"%PDF", "PDF document"),
        (b"PK\x03\x04", "zip archive"),
        (b"\x1f\x8b", "gzip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O executable"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary"),
        (b"MZ", "Windows executable"),
        (b"\0asm", "WebAssembly module"),
        (b"SQLite format 3\0", "SQLite database"),
        (b"(\xb5/\xfd", "zstd archive"),
    ];
    MAGIC.iter().find(|(m, _)| head.starts_with(m)).map(|(_, k)| *k)
}

/// Read a whole file, refusing one larger than `max` bytes — checked by the size first, and again
/// while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_capped(path: &Path, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let Some(max) = max else { return std::fs::read(path) };
    let too_large = |what: String| {
        std::io::Error::other(format!("cannot read {shown}: {what} exceeds the {max}-byte limit (too_large)"))
    };
    let f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    if size > max {
        return Err(too_large(format!("{size} bytes")));
    }
    let mut buf = Vec::with_capacity(size as usize);
    f.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(too_large("the content".into()));
    }
    Ok(buf)
}

/// Stream `path` line by line, keeping lines `offset..offset+limit` (1-based, without their line
/// breaks — like `str::lines`), counting all lines and hashing the whole content.
pub(super) fn read_window(
    path: &Path,
    offset: usize,
    limit: usize,
    shown: &str,
) -> std::io::Result<(Vec<String>, usize, u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::BufRead;
    let f = std::fs::File::open(path)?;
    let mut r = std::io::BufReader::with_capacity(64 * 1024, f);
    let (mut hasher, mut size, mut total) = (Sha256::new(), 0u64, 0usize);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = r.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf);
        size += n as u64;
        total += 1;
        // a multi-byte UTF-8 character never contains a 0x0A byte, so lines validate on their own
        let body = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let text = std::str::from_utf8(body).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot read {shown}: invalid UTF-8 text (not_text)"),
            )
        })?;
        if total >= offset && total - offset < limit {
            lines.push(text.to_string());
        }
    }
    Ok((lines, total, size, hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}
