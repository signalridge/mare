//! Framing: one JSON-RPC 2.0 message per line, UTF-8, at most [`MAX_MESSAGE_BYTES`] long.
//!
//! Neither side skips what it cannot read. A launcher that prints a banner, a truncated line or
//! an oversized message ends the connection, because nothing after it can be trusted to line up.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::protocol::{MAX_MESSAGE_BYTES, RpcError};

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("not an exec protocol message: {0:?}")]
    NotProtocol(String),
    #[error("a message is longer than {MAX_MESSAGE_BYTES} bytes")]
    TooLong,
    #[error("the stream ended inside a message")]
    Truncated,
}

#[derive(Debug)]
pub enum Message {
    Request { id: u64, method: String, params: Value },
    Notification { method: String, params: Value },
    Response { id: u64, result: Result<Value, RpcError> },
}

#[derive(Deserialize)]
struct Envelope {
    jsonrpc: String,
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    result: Option<Value>,
    error: Option<RpcError>,
}

fn decode(line: &[u8]) -> Result<Message, CodecError> {
    let not_protocol = || CodecError::NotProtocol(excerpt(line));
    let e: Envelope = serde_json::from_slice(line).map_err(|_| not_protocol())?;
    if e.jsonrpc != "2.0" {
        return Err(not_protocol());
    }
    match e {
        Envelope { id: Some(id), method: Some(method), params, result: None, error: None, .. } => {
            Ok(Message::Request { id, method, params })
        }
        Envelope { id: None, method: Some(method), params, result: None, error: None, .. } => {
            Ok(Message::Notification { method, params })
        }
        Envelope { id: Some(id), method: None, result: Some(result), error: None, .. } => {
            Ok(Message::Response { id, result: Ok(result) })
        }
        Envelope { id: Some(id), method: None, result: None, error: Some(error), .. } => {
            Ok(Message::Response { id, result: Err(error) })
        }
        _ => Err(not_protocol()),
    }
}

/// The start of what the other side sent instead of a message, short enough for an error.
fn excerpt(bytes: &[u8]) -> String {
    const SHOWN: usize = 200;
    let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(SHOWN)]);
    shown.trim_end().to_owned()
}

/// Reads messages from a byte stream. Dropping an unfinished [`Self::next`] loses nothing.
pub struct MessageReader<R> {
    inner: BufReader<R>,
    line: Vec<u8>,
}

impl<R: AsyncRead + Unpin> MessageReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner: BufReader::with_capacity(64 * 1024, inner), line: Vec::new() }
    }

    /// The next message, or `None` when the stream ended between two messages.
    pub async fn next(&mut self) -> Result<Option<Message>, CodecError> {
        loop {
            let chunk = self.inner.fill_buf().await?;
            if chunk.is_empty() {
                return if self.line.is_empty() { Ok(None) } else { Err(CodecError::Truncated) };
            }
            // Decided on the first byte: a prompt waiting for an answer never ends its line.
            if self.line.is_empty() && chunk[0] != b'{' {
                return Err(CodecError::NotProtocol(excerpt(chunk)));
            }
            let end = chunk.iter().position(|&b| b == b'\n');
            let taken = end.unwrap_or(chunk.len());
            if self.line.len() + taken > MAX_MESSAGE_BYTES {
                return Err(CodecError::TooLong);
            }
            self.line.extend_from_slice(&chunk[..taken]);
            self.inner.consume(end.map_or(taken, |at| at + 1));
            if end.is_some() {
                return decode(&std::mem::take(&mut self.line)).map(Some);
            }
        }
    }
}

#[derive(Serialize)]
struct Out<'a, T> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a RpcError>,
}

/// One line for the wire, newline included. `None`: it is over the message limit, which the
/// other side would answer by disconnecting.
fn encode<T: Serialize>(out: &Out<'_, T>) -> Option<Vec<u8>> {
    let mut line = serde_json::to_vec(out).expect("protocol types serialize to JSON");
    if line.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    line.push(b'\n');
    Some(line)
}

pub fn encode_request<T: Serialize>(id: u64, method: &str, params: T) -> Option<Vec<u8>> {
    let (method, params) = (Some(method), Some(params));
    encode(&Out { jsonrpc: "2.0", id: Some(id), method, params, result: None, error: None })
}

pub fn encode_notification<T: Serialize>(method: &str, params: T) -> Option<Vec<u8>> {
    let (method, params) = (Some(method), Some(params));
    encode(&Out { jsonrpc: "2.0", id: None, method, params, result: None, error: None })
}

pub fn encode_response<T: Serialize>(id: u64, result: Result<T, &RpcError>) -> Option<Vec<u8>> {
    let (result, error) = match result {
        Ok(result) => (Some(result), None),
        Err(error) => (None, Some(error)),
    };
    encode(&Out { jsonrpc: "2.0", id: Some(id), method: None, params: None, result, error })
}

#[cfg(test)]
#[path = "codec_tests.rs"]
mod tests;
