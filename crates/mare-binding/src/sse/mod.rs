//! Incremental `text/event-stream` decoder (WHATWG HTML, "Interpreting an event stream").
//!
//! Backed by `sse-stream` 0.3 (`SseByteStream` and `Sse`). On top of the upstream decoder, mare adds:
//! - caps on one line and on the bytes one event accumulates ([`Caps`], 16 MiB each by default):
//!   upstream's 64 KiB only bounds retained scratch space, not an event in flight, and the idle
//!   watchdog can't end a stream whose endless line keeps sending bytes;
//! - an `on_comment` callback (heartbeats feed the idle watchdog);
//! - [`dispatch`]: the spec's last-event-ID buffer and "a block without data dispatches nothing"
//!   on top of the raw blocks the parser returns.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes};
use futures_util::stream::FusedStream;
use futures_util::{Stream, TryStream};
pub use sse_stream::Sse;

const BOM_HEADER: &[u8] = b"\xEF\xBB\xBF";

#[cfg(test)]
thread_local! {
    /// Test seam: bytes handed to the line-end scans on this thread. The linear-time regression
    /// test counts this instead of timing the decoder, so machine load can't flip it.
    static SCANNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count `n` bytes given to a line-end scan (test builds only).
#[inline]
fn note_scanned(n: usize) {
    #[cfg(test)]
    SCANNED.with(|c| c.set(c.get() + n as u64));
    #[cfg(not(test))]
    let _ = n;
}

/// A terminal decoding error: after it the stream ends.
#[derive(Debug)]
pub enum Error {
    /// the underlying byte stream failed
    Body(Box<dyn std::error::Error + Send + Sync>),
    /// invalid UTF-8 in a recognized field value
    Utf8Parse(std::str::Utf8Error),
    LineTooLong(usize),
    EventTooLarge(usize),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Body(e) => write!(f, "body error: {e}"),
            Self::Utf8Parse(e) => write!(f, "utf8 parse error: {e}"),
            Self::LineTooLong(n) => write!(f, "an SSE line is longer than {n} bytes"),
            Self::EventTooLarge(n) => write!(f, "an SSE event is larger than {n} bytes"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Body(e) => Some(&**e),
            Self::Utf8Parse(e) => Some(e),
            _ => None,
        }
    }
}

impl From<sse_stream::Error> for Error {
    fn from(err: sse_stream::Error) -> Self {
        match err {
            sse_stream::Error::Body(e) => match e.downcast::<PreScanError>() {
                Ok(pre) => match *pre {
                    PreScanError::Body(inner) => Self::Body(inner),
                    PreScanError::Cap(cap) => cap,
                },
                Err(other) => Self::Body(other),
            },
            sse_stream::Error::Utf8Parse(e) => Self::Utf8Parse(e),
            other => Self::Body(Box::new(other)),
        }
    }
}

/// Size caps (mare).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// bytes in one line, without its line ending
    pub line: usize,
    /// bytes in one event's lines (comments excluded) up to the blank line that ends it
    pub event: usize,
}

pub const DEFAULT_CAP: usize = 16 * 1024 * 1024;

impl Default for Caps {
    fn default() -> Self {
        Self { line: DEFAULT_CAP, event: DEFAULT_CAP }
    }
}

/// Counts line and event sizes and notifies `on_comment` ahead of `sse_stream::SseByteStream`,
/// with the same line endings (CR, LF, CRLF, also split across chunks); linear in the input.
#[derive(Default)]
struct CapCounter {
    caps: Caps,
    line: usize,
    event: usize,
    after_cr: bool,
    comment: bool,
    bom_len: u8,
    bom_done: bool,
}

impl CapCounter {
    /// `Err((offset, error))`: the bytes before `offset` are within the caps.
    fn scan(&mut self, b: &[u8], on_comment: &mut dyn FnMut(&[u8])) -> Result<(), (usize, Error)> {
        let mut pos = 0;
        if !self.bom_done {
            while pos < b.len() && (self.bom_len as usize) < BOM_HEADER.len() {
                if b[pos] == BOM_HEADER[self.bom_len as usize] {
                    self.bom_len += 1;
                    pos += 1;
                } else {
                    let matched = self.bom_len as usize;
                    self.bom_done = true;
                    if matched > 0 {
                        if self.line + matched > self.caps.line {
                            return Err((0, Error::LineTooLong(self.caps.line)));
                        }
                        if self.event + matched > self.caps.event {
                            return Err((0, Error::EventTooLarge(self.caps.event)));
                        }
                        self.line += matched;
                        self.event += matched;
                        self.comment = false;
                    }
                    break;
                }
            }
            if (self.bom_len as usize) == BOM_HEADER.len() {
                self.bom_done = true;
            }
            if !self.bom_done {
                return Ok(());
            }
        }
        while pos < b.len() {
            if std::mem::take(&mut self.after_cr) && b[pos] == b'\n' {
                pos += 1;
                continue;
            }
            let at_line_start = self.line == 0;
            if at_line_start {
                self.comment = b[pos] == b':';
            }
            note_scanned(b.len() - pos);
            let end = memchr::memchr2(b'\n', b'\r', &b[pos..]);
            let n = end.unwrap_or(b.len() - pos);
            if self.line + n > self.caps.line {
                return Err((pos, Error::LineTooLong(self.caps.line)));
            }
            if !self.comment {
                if self.event + n > self.caps.event {
                    return Err((pos, Error::EventTooLarge(self.caps.event)));
                }
                self.event += n;
            }
            self.line += n;
            let Some(i) = end else { break };
            if self.comment {
                on_comment(if at_line_start { &b[pos + 1..pos + i] } else { b"" });
            } else if self.line == 0 {
                self.event = 0; // a blank line ends the event
            }
            self.line = 0;
            self.after_cr = b[pos + i] == b'\r';
            pos += i + 1;
        }
        Ok(())
    }
}

/// Called with each comment line's text (heartbeats feed the idle watchdog).
pub type OnComment = Box<dyn FnMut(&[u8]) + Send>;

#[derive(Debug)]
enum PreScanError {
    Body(Box<dyn std::error::Error + Send + Sync>),
    Cap(Error),
}

impl std::fmt::Display for PreScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Body(e) => std::fmt::Display::fmt(e, f),
            Self::Cap(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for PreScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Body(e) => Some(&**e),
            Self::Cap(e) => Some(e),
        }
    }
}

struct PreScanStream<S> {
    stream: S,
    caps: CapCounter,
    /// An over-cap error, returned once the input prefix before it has been parsed.
    over_cap: Option<Error>,
    on_comment: OnComment,
}

impl<S> Stream for PreScanStream<S>
where
    S: TryStream + Unpin,
    S::Ok: Buf,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Bytes, PreScanError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if let Some(err) = this.over_cap.take() {
            return Poll::Ready(Some(Err(PreScanError::Cap(err))));
        }
        match ready!(Pin::new(&mut this.stream).try_poll_next(cx)) {
            Some(Ok(mut data)) => {
                // One contiguous buffer (zero-copy for `Bytes`), so the caps can look ahead.
                let mut data = data.copy_to_bytes(data.remaining());
                if let Err((at, err)) = this.caps.scan(&data, &mut *this.on_comment) {
                    if at == 0 {
                        return Poll::Ready(Some(Err(PreScanError::Cap(err))));
                    }
                    data.truncate(at);
                    this.over_cap = Some(err);
                }
                Poll::Ready(Some(Ok(data)))
            }
            Some(Err(err)) => Poll::Ready(Some(Err(PreScanError::Body(Box::new(err))))),
            None => Poll::Ready(None),
        }
    }
}

/// Raw SSE blocks decoded from a stream of byte buffers (`sse_stream::SseByteStream` plus mare's
/// caps and comment callback). Input buffers may hold several events or pieces of one. A decoding
/// error (events completed before it come first) or a body error is returned once, then the stream
/// ends; EOF discards an unfinished final block.
pub struct Blocks<S>
where
    S: TryStream + Unpin,
    S::Ok: Buf,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    inner: sse_stream::SseByteStream<PreScanStream<S>>,
}

impl<S> Blocks<S>
where
    S: TryStream + Unpin,
    S::Ok: Buf,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    pub fn new(stream: S, caps: Caps, on_comment: OnComment) -> Self {
        let pre = PreScanStream { stream, caps: CapCounter { caps, ..Default::default() }, over_cap: None, on_comment };
        Self { inner: sse_stream::SseByteStream::new(pre) }
    }

    pub fn is_terminated(&self) -> bool {
        self.inner.is_terminated()
    }
}

impl<S> Stream for Blocks<S>
where
    S: TryStream + Unpin,
    S::Ok: Buf,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Sse, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(Pin::new(&mut self.inner).poll_next(cx)) {
            None => Poll::Ready(None),
            Some(Ok(event)) => Poll::Ready(Some(Ok(event))),
            Some(Err(err)) => Poll::Ready(Some(Err(err.into()))),
        }
    }
}

/// A dispatched event (WHATWG "dispatch the event").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// `message` when the block had no (or an empty) `event:` field
    pub event: String,
    pub data: String,
    /// the last event ID buffer: the latest `id:` of this or an earlier block
    pub id: String,
}

/// Apply one raw block to the last event ID buffer and turn it into an event, unless it has no
/// data (then nothing is dispatched; its `id:` still counts).
pub fn dispatch(last_id: &mut String, block: Sse) -> Option<Event> {
    if let Some(id) = block.id {
        *last_id = id;
    }
    let data = block.data?;
    let event = block.event.filter(|e| !e.is_empty()).unwrap_or_else(|| "message".to_string());
    Some(Event { event, data, id: last_id.clone() })
}

#[cfg(test)]
mod tests;
