//! UTF-16 text marked by a byte order mark: detection for `mare.fs.sniff` and a strict
//! streaming decode to UTF-8 for `mare.fs.read_window`.

use std::io::{self, BufRead, Read};

use encoding_rs::{DecoderResult, Encoding, UTF_16BE, UTF_16LE};
use sha2::{Digest, Sha256};

use super::error::{FsFailure, FsResult};
use super::read::{ReadWindowOpts, ReadWindowResult, sniff_kind, window_lines};

/// The UTF-16 encoding named by `head`'s byte order mark. `FF FE 00 00` is UTF-32LE, not
/// UTF-16LE text, and stays binary.
fn utf16_bom(head: &[u8]) -> Option<&'static Encoding> {
    if head.starts_with(b"\xff\xfe\0\0") {
        None
    } else if head.starts_with(b"\xff\xfe") {
        Some(UTF_16LE)
    } else if head.starts_with(b"\xfe\xff") {
        Some(UTF_16BE)
    } else {
        None
    }
}

fn name(encoding: &'static Encoding) -> &'static str {
    if encoding == UTF_16LE { "utf-16le" } else { "utf-16be" }
}

pub(super) struct Sniff {
    pub binary: bool,
    pub kind: &'static str,
    /// Set for text in an encoding other than UTF-8.
    pub encoding: Option<&'static str>,
}

/// Classify a file by its first bytes: a known binary format, any NUL byte, or (for UTF-16
/// text) a NUL character, is binary.
pub(super) fn sniff(head: &[u8]) -> Sniff {
    if let Some(encoding) = utf16_bom(head) {
        let mut decoder = encoding.new_decoder_with_bom_removal();
        let mut text = String::with_capacity(decoder.max_utf8_buffer_length(head.len()).unwrap_or(head.len() * 3));
        // `last = false`: the head may end inside a character.
        let _ = decoder.decode_to_string(head, &mut text, false);
        if !text.contains('\0') {
            let kind = if encoding == UTF_16LE { "UTF-16LE text" } else { "UTF-16BE text" };
            return Sniff { binary: false, kind, encoding: Some(name(encoding)) };
        }
        return Sniff { binary: true, kind: "binary data", encoding: None };
    }
    let kind = sniff_kind(head);
    let binary = kind.is_some() || head.contains(&0);
    Sniff { binary, kind: kind.unwrap_or(if binary { "binary data" } else { "text" }), encoding: None }
}

/// `read_window` of a UTF-16 file: the lines are its text decoded to UTF-8 (without the BOM),
/// while `size`, `hash` and `max_bytes` stay over the raw bytes, so version checks still
/// match. `Ok(Err(r))` hands `r` back when it does not start with a UTF-16 BOM.
pub(super) fn read_utf16_window<R: BufRead>(
    mut r: R,
    opts: ReadWindowOpts,
    shown: &str,
) -> FsResult<Result<ReadWindowResult, R>> {
    let Some(encoding) = utf16_bom(r.fill_buf()?) else {
        return Ok(Err(r));
    };
    let mut decoded = Utf16Reader {
        inner: r,
        decoder: encoding.new_decoder_with_bom_removal(),
        hasher: Sha256::new(),
        raw_size: 0,
        max_bytes: opts.max_bytes,
        out: Vec::new(),
        pos: 0,
        done: false,
        failure: None,
        shown,
    };
    let res = window_lines(
        io::BufReader::with_capacity(64 * 1024, &mut decoded),
        ReadWindowOpts { max_bytes: None, ..opts },
        shown,
    );
    if let Some(failure) = decoded.failure.take() {
        return Err(failure);
    }
    let mut res = res?;
    res.size = decoded.raw_size;
    res.hash = hex::encode(decoded.hasher.finalize());
    res.encoding = name(encoding);
    Ok(Ok(res))
}

/// Strict UTF-16 to UTF-8 decoding that hashes and counts the raw bytes it reads. A refusal
/// (`too_large`, `not_text`) is kept in `failure` and surfaces as an I/O error to the reader.
struct Utf16Reader<'a, R> {
    inner: R,
    decoder: encoding_rs::Decoder,
    hasher: Sha256,
    raw_size: u64,
    max_bytes: Option<u64>,
    out: Vec<u8>,
    pos: usize,
    done: bool,
    failure: Option<FsFailure>,
    shown: &'a str,
}

impl<R: Read> Utf16Reader<'_, R> {
    fn fail(&mut self, failure: FsFailure) -> io::Error {
        let err = io::Error::other(failure.to_string());
        self.failure = Some(failure);
        err
    }
}

impl<R: Read> Read for Utf16Reader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos < self.out.len() {
                let n = buf.len().min(self.out.len() - self.pos);
                buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.done || self.failure.is_some() {
                return Ok(0);
            }
            let mut raw = [0u8; 16 * 1024];
            let n = loop {
                match self.inner.read(&mut raw) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    other => break other?,
                }
            };
            self.raw_size += n as u64;
            self.hasher.update(&raw[..n]);
            if let Some(max) = self.max_bytes
                && self.raw_size > max
            {
                let shown = self.shown;
                return Err(self.fail(FsFailure::too_large(format!(
                    "cannot read {shown}: the content exceeds the {max}-byte limit (too_large)"
                ))));
            }
            let last = n == 0;
            let cap = self.decoder.max_utf8_buffer_length_without_replacement(n).unwrap_or(n * 3 + 16);
            self.out.clear();
            self.out.resize(cap, 0);
            let (result, _, written) = self.decoder.decode_to_utf8_without_replacement(&raw[..n], &mut self.out, last);
            self.out.truncate(written);
            self.pos = 0;
            if let DecoderResult::Malformed(..) = result {
                let shown = self.shown;
                return Err(
                    self.fail(FsFailure::not_text(format!("cannot read {shown}: invalid UTF-16 text (not_text)")))
                );
            }
            self.done = last;
        }
    }
}
