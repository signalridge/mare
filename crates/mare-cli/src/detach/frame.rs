//! The attach protocol (v1, between a worker and a relay of the same user; not mare RPC).
//!
//! A frame is a 4-byte big-endian payload length, a 1-byte type and the payload: a JSON object
//! for control frames (unknown fields are ignored), raw bytes for terminal data. A frame of an
//! unknown type is skipped, so either side can be newer.

use std::collections::BTreeMap;
use std::io;

use mare_binding::platform::self_pty::PtySize;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub(super) const VERSION: u32 = 1;
/// The largest payload. A longer one means the stream is not this protocol.
pub(super) const MAX_PAYLOAD: usize = 1 << 20;
const HEADER: usize = 5;

/// `hello` with this purpose takes the terminal.
pub(super) const PURPOSE_ATTACH: &str = "attach";
/// `hello` with this purpose asks for the worker's info snapshot without touching the terminal.
pub(super) const PURPOSE_QUERY: &str = "query";
/// `hello` with this purpose asks the worker to shut down gracefully (SIGTERM in the worker).
pub(super) const PURPOSE_STOP: &str = "stop";
/// `hello` with this purpose asks a `--bg` worker for its startup and initial-prompt status
/// without polluting [`Info`] (`mare bg list --json`).
pub(super) const PURPOSE_BG_STATUS: &str = "bg_status";

const HELLO: u8 = 0x01;
const INPUT: u8 = 0x02;
const RESIZE: u8 = 0x03;
const WELCOME: u8 = 0x81;
const OUTPUT: u8 = 0x82;
const INFO: u8 = 0x83;
const DETACHED: u8 = 0x84;
const EXIT: u8 = 0x85;
const REFUSED: u8 = 0x86;
const BG_STATUS: u8 = 0x87;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Size {
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) xpixel: u16,
    pub(super) ypixel: u16,
}

impl From<Size> for PtySize {
    fn from(s: Size) -> Self {
        Self { cols: s.cols, rows: s.rows, xpixel: s.xpixel, ypixel: s.ypixel }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Hello {
    pub(super) v: u32,
    pub(super) purpose: String,
    #[serde(flatten)]
    pub(super) size: Size,
    /// When another relay is already attached, detach it with `taken_over` and take the terminal.
    #[serde(default)]
    pub(super) takeover: bool,
    /// Allowlisted terminal-identity environment variables of the attaching client.
    /// `None` when omitted by an older relay (the worker keeps its current overlay/env).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) term_env: Option<BTreeMap<String, String>>,
    /// The attaching client's `SSH_AUTH_SOCK` path, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ssh_auth_sock: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Welcome {
    pub(super) v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    pub(super) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session_id: Option<String>,
    /// the worker's mare version
    pub(super) version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Info {
    #[serde(default)]
    pub(super) name: Option<String>,
    pub(super) pid: u32,
    pub(super) cwd: String,
    #[serde(default)]
    pub(super) session_id: Option<String>,
    #[serde(default)]
    pub(super) title: Option<String>,
    pub(super) status: String,
    pub(super) attached: bool,
    pub(super) started_at_ms: u64,
    pub(super) version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Detached {
    pub(super) reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Exit {
    pub(super) code: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Refused {
    pub(super) reason: String,
    /// the worker's mare version
    #[serde(default)]
    pub(super) version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BgStatus {
    #[serde(default)]
    pub(super) name: Option<String>,
    pub(super) pid: u32,
    pub(super) startup_ready: bool,
    pub(super) prompt_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) startup_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Frame {
    // relay to worker
    Hello(Hello),
    Input(Vec<u8>),
    Resize(Size),
    // worker to relay
    Welcome(Welcome),
    Output(Vec<u8>),
    Info(Info),
    BgStatus(BgStatus),
    Detached(Detached),
    Exit(Exit),
    Refused(Refused),
}

/// A data frame around borrowed bytes (at most [`MAX_PAYLOAD`]).
fn raw(kind: u8, payload: &[u8]) -> Vec<u8> {
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    let mut b = Vec::with_capacity(HEADER + payload.len());
    b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    b.push(kind);
    b.extend_from_slice(payload);
    b
}

pub(super) fn output(bytes: &[u8]) -> Vec<u8> {
    raw(OUTPUT, bytes)
}

pub(super) fn input(bytes: &[u8]) -> Vec<u8> {
    raw(INPUT, bytes)
}

impl Frame {
    pub(super) fn encode(&self) -> Vec<u8> {
        fn control(kind: u8, payload: &impl Serialize) -> Vec<u8> {
            raw(kind, &serde_json::to_vec(payload).expect("control payloads are plain JSON objects"))
        }
        match self {
            Self::Hello(p) => control(HELLO, p),
            Self::Input(b) => input(b),
            Self::Resize(p) => control(RESIZE, p),
            Self::Welcome(p) => control(WELCOME, p),
            Self::Output(b) => output(b),
            Self::Info(p) => control(INFO, p),
            Self::BgStatus(p) => control(BG_STATUS, p),
            Self::Detached(p) => control(DETACHED, p),
            Self::Exit(p) => control(EXIT, p),
            Self::Refused(p) => control(REFUSED, p),
        }
    }

    /// `None`: a type this version does not know.
    fn decode(kind: u8, payload: &[u8]) -> io::Result<Option<Self>> {
        fn control<T: DeserializeOwned>(payload: &[u8]) -> io::Result<T> {
            serde_json::from_slice(payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Ok(Some(match kind {
            HELLO => Self::Hello(control(payload)?),
            INPUT => Self::Input(payload.to_vec()),
            RESIZE => Self::Resize(control(payload)?),
            WELCOME => Self::Welcome(control(payload)?),
            OUTPUT => Self::Output(payload.to_vec()),
            INFO => Self::Info(control(payload)?),
            BG_STATUS => Self::BgStatus(control(payload)?),
            DETACHED => Self::Detached(control(payload)?),
            EXIT => Self::Exit(control(payload)?),
            REFUSED => Self::Refused(control(payload)?),
            _ => return Ok(None),
        }))
    }
}

/// Cuts a byte stream into frames.
#[derive(Default)]
pub(super) struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub(super) fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete frame of a known type; `None` until more bytes arrive. An error means
    /// the connection can't be used any more.
    pub(super) fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            let Some(header) = self.buf.first_chunk::<HEADER>() else { return Ok(None) };
            let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let kind = header[4];
            if len > MAX_PAYLOAD {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("a frame of {len} bytes is too long")));
            }
            if self.buf.len() < HEADER + len {
                return Ok(None);
            }
            let frame = Frame::decode(kind, &self.buf[HEADER..HEADER + len]);
            self.buf.drain(..HEADER + len);
            if let Some(frame) = frame? {
                return Ok(Some(frame));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_split_anywhere_and_unknown_types_are_skipped() {
        let size = Size { cols: 100, rows: 30, xpixel: 900, ypixel: 600 };
        let term_env = BTreeMap::from([("TERM".into(), "xterm-kitty".into())]);
        let frames = [
            Frame::Hello(Hello {
                v: VERSION,
                purpose: PURPOSE_ATTACH.into(),
                size,
                takeover: true,
                term_env: Some(term_env),
                ssh_auth_sock: Some("/tmp/ssh-1/agent.1".into()),
            }),
            Frame::Input(b"\x1b[A\x00\xff".to_vec()),
            Frame::Resize(size),
            Frame::Welcome(Welcome {
                v: VERSION,
                name: Some("proj-1a2b".into()),
                pid: 42,
                session_id: Some("sess-123".into()),
                version: "1.2.3".into(),
            }),
            Frame::Output(vec![0xe2, 0x94]),
            Frame::Info(Info {
                name: Some("proj-1a2b".into()),
                pid: 42,
                cwd: "/work".into(),
                session_id: Some("sess-123".into()),
                title: Some("Fix bug".into()),
                status: "working".into(),
                attached: true,
                started_at_ms: 1700000000000,
                version: "1.2.3".into(),
            }),
            Frame::BgStatus(BgStatus {
                name: Some("proj-1a2b".into()),
                pid: 42,
                startup_ready: true,
                prompt_started: false,
                startup_error: Some("unknown model: x".into()),
            }),
            Frame::Detached(Detached { reason: "taken_over".into() }),
            Frame::Exit(Exit { code: 130 }),
            Frame::Refused(Refused { reason: "attached".into(), version: "1.2.3".into() }),
        ];
        let mut stream = Vec::new();
        for f in &frames {
            stream.extend(raw(0x7f, b"from a newer version"));
            stream.extend(f.encode());
        }
        let mut decoder = Decoder::default();
        let mut got = Vec::new();
        for byte in stream {
            decoder.feed(&[byte]);
            while let Some(f) = decoder.next().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got, frames);
    }

    #[test]
    fn the_wire_form_is_length_type_payload_and_unknown_fields_are_ignored() {
        assert_eq!(input(b"ab"), b"\x00\x00\x00\x02\x02ab");
        assert_eq!(Frame::Exit(Exit { code: 3 }).encode(), b"\x00\x00\x00\x0a\x85{\"code\":3}");
        let mut decoder = Decoder::default();
        decoder.feed(&raw(
            HELLO,
            br#"{"v":1,"purpose":"attach","cols":80,"rows":24,"xpixel":0,"ypixel":0,"takeover":true,"future":1}"#,
        ));
        let size = Size { cols: 80, rows: 24, xpixel: 0, ypixel: 0 };
        assert_eq!(
            decoder.next().unwrap(),
            Some(Frame::Hello(Hello {
                v: 1,
                purpose: PURPOSE_ATTACH.into(),
                size,
                takeover: true,
                term_env: None,
                ssh_auth_sock: None,
            }))
        );
        // omitted takeover and P3 fields default cleanly for older relays
        decoder.feed(&raw(HELLO, br#"{"v":1,"purpose":"attach","cols":80,"rows":24}"#));
        assert_eq!(
            decoder.next().unwrap(),
            Some(Frame::Hello(Hello {
                v: 1,
                purpose: PURPOSE_ATTACH.into(),
                size,
                takeover: false,
                term_env: None,
                ssh_auth_sock: None,
            }))
        );
    }

    #[test]
    fn an_oversize_length_ends_the_stream_before_its_payload_arrives() {
        let mut decoder = Decoder::default();
        decoder.feed(&(MAX_PAYLOAD as u32 + 1).to_be_bytes());
        assert_eq!(decoder.next().unwrap(), None);
        decoder.feed(&[INPUT]);
        assert_eq!(decoder.next().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
