//! HTTP cassette recorder (debug/test builds only): with `MARE_RECORD_CASSETTE=<path>` set, every
//! `mare.http.request` exchange is appended to that cassette as it completes.
//!
//! The format is opencode `packages/http-recorder` cassette v1 (MIT, anomalyco/opencode@367d24b;
//! the test-side reader is `crates/mare-cli/tests/common/cassette.rs`) with our optional
//! `response.chunks` (each body piece as received, with its time from the response headers) and
//! `response.end` (`close` | `reset` | `truncate`). The response stream is tee'd, not buffered:
//! the caller sees every piece as it arrives, exactly as without the recorder.
//!
//! Redaction follows opencode `src/redaction/redactor.ts` and `secrets.ts`: request headers are an
//! allowlist (content-type, accept, anthropic-version, anthropic-beta, openai-beta), response
//! headers keep content-type only, URL userinfo and credential-like query parameters are replaced,
//! and bodies go through mare's own redaction (`mare_shared::redact`: credential-named JSON and
//! form fields, token shapes in text). A body that redaction changed keeps no raw `chunks` (they
//! would hold the original bytes, possibly split mid-secret). The whole cassette is then scanned
//! for secrets (known key shapes, JWTs and the value of every credential-like environment
//! variable) before it is written: a hit refuses the write and leaves the existing file untouched. `MARE_RECORD_PHASE=<label>` tags interactions
//! with a session phase (`metadata.phases`, one label per interaction).

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Instant;

use base64::Engine as _;
use bytes::Bytes;
use futures_util::Stream;
use serde_json::{Value, json};

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

const REQUEST_HEADERS: &[&str] = &["content-type", "accept", "anthropic-version", "anthropic-beta", "openai-beta"];
const SECRET_QUERY: &[&str] =
    &["key", "api_key", "api-key", "apikey", "token", "access_token", "signature", "sig", "code"];
const REDACTED: &str = "[REDACTED]";

/// The cassette path, when recording is on.
fn target() -> Option<std::path::PathBuf> {
    if !cfg!(any(debug_assertions, test)) {
        return None;
    }
    std::env::var_os("MARE_RECORD_CASSETTE").filter(|v| !v.is_empty()).map(Into::into)
}

/// What was sent, captured before the response arrives.
pub(crate) struct RequestSnapshot {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

/// A snapshot of the request when recording is on.
pub(crate) fn snapshot(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Option<RequestSnapshot> {
    target()?;
    Some(RequestSnapshot {
        method: method.to_string(),
        url: url.to_string(),
        headers: headers.to_vec(),
        body: body.map(<[u8]>::to_vec),
    })
}

/// `inner` with every piece passed through and recorded; the interaction is written when the
/// stream ends, fails, or is dropped (a caller that stops reading: `truncate`).
pub(crate) fn tee(req: RequestSnapshot, status: u16, headers: &[(String, String)], inner: ByteStream) -> ByteStream {
    let content_type = headers.iter().find(|(k, _)| k == "content-type").map(|(_, v)| v.clone());
    Box::pin(Tee { inner, req: Some(req), status, content_type, start: Instant::now(), chunks: Vec::new(), end: None })
}

struct Tee {
    inner: ByteStream,
    req: Option<RequestSnapshot>,
    status: u16,
    content_type: Option<String>,
    start: Instant,
    chunks: Vec<(u64, Bytes)>,
    end: Option<&'static str>,
}

impl Stream for Tee {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.inner.as_mut().poll_next(cx);
        match &next {
            Poll::Ready(Some(Ok(b))) => {
                let t = self.start.elapsed().as_millis() as u64;
                let b = b.clone();
                self.chunks.push((t, b));
            }
            Poll::Ready(Some(Err(_))) => {
                self.end = Some("reset");
                self.finish();
            }
            Poll::Ready(None) => {
                self.end.get_or_insert("close");
                self.finish();
            }
            Poll::Pending => {}
        }
        next
    }
}

impl Drop for Tee {
    fn drop(&mut self) {
        if self.req.is_some() {
            self.end = Some("truncate");
            self.finish();
        }
    }
}

impl Tee {
    fn finish(&mut self) {
        let Some(req) = self.req.take() else { return };
        let Some(path) = target() else { return };
        let phase = std::env::var("MARE_RECORD_PHASE").ok().filter(|p| !p.is_empty());
        let written = interaction(&req, self.status, self.content_type.as_deref(), &self.chunks, self.end)
            .and_then(|it| append(&path, it, phase));
        if let Err(e) = written {
            eprintln!("mare: cassette {} not written: {e}", path.display());
        }
    }
}

fn interaction(
    req: &RequestSnapshot,
    status: u16,
    content_type: Option<&str>,
    chunks: &[(u64, Bytes)],
    end: Option<&str>,
) -> Result<Value, String> {
    let mut headers = serde_json::Map::new();
    for (k, v) in &req.headers {
        let k = k.to_ascii_lowercase();
        if REQUEST_HEADERS.contains(&k.as_str()) {
            headers.insert(k, Value::String(v.clone()));
        }
    }
    let body = req.body.as_deref().map(|b| redact_body(b).0).unwrap_or_default();
    let all: Vec<u8> = chunks.iter().flat_map(|(_, b)| b.iter().copied()).collect();
    let mut response = json!({ "status": status, "headers": {} });
    if let Some(ct) = content_type {
        response["headers"]["content-type"] = Value::String(ct.to_string());
    }
    let mut redacted = false;
    match String::from_utf8(all) {
        Ok(text) => {
            let (body, changed) = redact_body(text.as_bytes());
            redacted = changed;
            response["body"] = Value::String(body);
        }
        Err(e) => {
            // not UTF-8 (binary, or text cut mid-character): stored as base64, where the write-time
            // scan cannot see a secret — its text form is checked first, and a credential refuses it
            let lossy = String::from_utf8_lossy(e.as_bytes()).into_owned();
            if redact_body(lossy.as_bytes()).1 || !find_secrets(&lossy).is_empty() {
                return Err("refused: a response body that is not UTF-8 holds a credential".into());
            }
            response["body"] = Value::String(base64::engine::general_purpose::STANDARD.encode(e.as_bytes()));
            response["bodyEncoding"] = Value::String("base64".into());
        }
    }
    // the raw pieces would carry what redaction removed from the body
    if chunks.len() > 1 && !redacted {
        response["chunks"] = Value::Array(
            chunks
                .iter()
                .map(|(t, b)| match std::str::from_utf8(b) {
                    Ok(s) => json!({ "t_ms": t, "text": s }),
                    Err(_) => json!({ "t_ms": t, "b64": base64::engine::general_purpose::STANDARD.encode(b) }),
                })
                .collect(),
        );
    }
    if let Some(end) = end.filter(|e| *e != "close") {
        response["end"] = Value::String(end.to_string());
    }
    Ok(json!({
        "transport": "http",
        "request": { "method": req.method, "url": redact_url(&req.url), "headers": headers, "body": body },
        "response": response,
    }))
}

fn redact_url(url: &str) -> String {
    let Ok(mut u) = url::Url::parse(url) else { return mare_shared::redact::redact_str(url) };
    if !u.username().is_empty() || u.password().is_some() {
        let _ = u.set_username(REDACTED);
        let _ = u.set_password(None);
    }
    if u.query().is_some() {
        let pairs: Vec<(String, String)> = u
            .query_pairs()
            .map(|(k, v)| {
                let secret = SECRET_QUERY.contains(&k.to_ascii_lowercase().as_str())
                    || k.to_ascii_lowercase().starts_with("x-amz-");
                (k.into_owned(), if secret { REDACTED.to_string() } else { v.into_owned() })
            })
            .collect();
        u.query_pairs_mut().clear().extend_pairs(pairs);
    }
    u.to_string()
}

/// A body with credentials removed (`mare_shared::redact`): a JSON body's credential-named fields and
/// token shapes in its strings; in any other text (a form included: `refresh_token=…`) credential
/// `key=value` pairs and token shapes.
/// Returns the body unchanged (formatting kept) when nothing was redacted, and whether anything was.
fn redact_body(body: &[u8]) -> (String, bool) {
    use mare_shared::redact::{redact_json, redact_str};
    let text = String::from_utf8_lossy(body).into_owned();
    if let Ok(v) = serde_json::from_str::<Value>(&text)
        && (v.is_object() || v.is_array())
    {
        let r = redact_json(&v);
        return if r == v { (text, false) } else { (r.to_string(), true) };
    }
    let r = redact_str(&text);
    let changed = r != text;
    (r, changed)
}

/// Secrets left in `text`: known key shapes and credential-like environment values
/// (opencode `src/redaction/secrets.ts`).
pub(crate) fn find_secrets(text: &str) -> Vec<String> {
    static PATTERNS: std::sync::OnceLock<Vec<(regex::Regex, &str)>> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            (r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{12,}", "bearer token"),
            (r"\bsk-(?:ant-)?[A-Za-z0-9_-]{16,}", "sk- key"),
            (r"\bAIza[0-9A-Za-z_-]{30,}", "Google API key"),
            (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "AWS access key"),
            (r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}", "JWT"),
            (r"\bgh[pousr]_[A-Za-z0-9]{30,}", "GitHub token"),
            (r"-----BEGIN [A-Z ]*PRIVATE KEY-----", "private key"),
        ]
        .into_iter()
        .map(|(p, what)| (regex::Regex::new(p).unwrap(), what))
        .collect()
    });
    let mut hits: Vec<String> =
        patterns.iter().filter(|(re, _)| re.is_match(text)).map(|(_, what)| (*what).to_string()).collect();
    for (k, v) in std::env::vars() {
        let ku = k.to_ascii_uppercase();
        let credential = ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"].iter().any(|w| ku.contains(w));
        if credential && v.len() >= 8 && text.contains(&v) {
            hits.push(format!("value of ${k}"));
        }
    }
    hits
}

static WRITE: Mutex<()> = Mutex::new(());

/// Append one interaction (and its phase label) to the cassette at `path`, refusing a write that
/// would contain a secret. Written to a sibling temporary file, then renamed over the cassette.
fn append(path: &std::path::Path, interaction: Value, phase: Option<String>) -> Result<(), String> {
    let _w = WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cassette = match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<Value>(&raw).map_err(|e| format!("existing cassette is not JSON: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let recorded_at = jiff::Timestamp::now().to_string();
            json!({ "version": 1, "metadata": { "name": name, "recordedAt": recorded_at, "source": "mare-record" }, "interactions": [] })
        }
        Err(e) => return Err(e.to_string()),
    };
    let interactions = cassette["interactions"].as_array_mut().ok_or("cassette has no interactions array")?;
    interactions.push(interaction);
    let n = interactions.len();
    if let Some(phase) = phase {
        let phases = cassette["metadata"]
            .as_object_mut()
            .ok_or("cassette metadata is not an object")?
            .entry("phases")
            .or_insert_with(|| Value::Array(Vec::new()));
        let phases = phases.as_array_mut().ok_or("metadata.phases is not an array")?;
        // interactions recorded without a phase before this one keep an empty label
        phases.resize(n - 1, Value::String(String::new()));
        phases.push(Value::String(phase));
    }
    let text = serde_json::to_string_pretty(&cassette).map_err(|e| e.to_string())? + "\n";
    let hits = find_secrets(&text);
    if !hits.is_empty() {
        return Err(format!("refused: it would contain a secret ({})", hits.join(", ")));
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// opencode http-recorder test/redaction: credentials in headers, query and JSON fields never
    /// reach the cassette, and a secret that survives redaction refuses the write.
    #[test]
    fn redaction_and_secret_scan_keep_credentials_out_of_the_cassette() {
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://user:pw@api.example.com/v1/chat?key=AIzaSyA0123456789012345678901234567890&model=m".into(),
            headers: vec![
                ("Authorization".into(), "Bearer sk-live-0123456789abcdef".into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            body: Some(br#"{"model":"m","api_key":"secret-value-1234"}"#.to_vec()),
        };
        let it = interaction(&req, 200, Some("text/event-stream"), &[(0, Bytes::from_static(b"data: hi\n\n"))], None)
            .unwrap();
        let text = it.to_string();
        assert!(
            !text.contains("sk-live")
                && !text.contains("secret-value")
                && !text.contains("AIza")
                && !text.contains(":pw@"),
            "{text}"
        );
        assert_eq!(it["request"]["headers"], json!({ "content-type": "application/json" }));
        assert!(text.contains("model=m"), "non-secret query parameters stay: {text}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "{\"version\":1,\"metadata\":{},\"interactions\":[]}\n").unwrap();
        let leaked =
            json!({ "transport": "http", "response": { "status": 200, "body": "token sk-ant-0123456789abcdefghij" } });
        let err = append(&path, leaked, None).unwrap_err();
        assert!(err.contains("secret"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"version\":1,\"metadata\":{},\"interactions\":[]}\n",
            "the existing cassette is untouched"
        );
    }

    /// terra review #1 (Codex login oauth diagnostics.rs:90, client_tests.rs:128): an OAuth refresh
    /// is a form (provider-openai auth.lua:164); its refresh_token never reaches the cassette.
    #[test]
    fn an_oauth_refresh_form_is_written_without_its_token() {
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://auth.example.com/oauth/token".into(),
            headers: vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())],
            body: Some(
                b"grant_type=refresh_token&refresh_token=rt-mock-refresh-0123456789&client_id=app_mock".to_vec(),
            ),
        };
        let it = interaction(&req, 429, Some("application/json"), &[(0, Bytes::from_static(b"{}"))], None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        append(&path, it, None).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("rt-mock-refresh"), "{written}");
        assert!(written.contains("grant_type=refresh_token") && written.contains("client_id=app_mock"), "{written}");
    }

    /// terra review #2: a token response that arrives in several pieces is written redacted and
    /// without its raw pieces (they hold the original bytes, here a JWT split across two of them).
    #[test]
    fn a_multi_chunk_oauth_response_keeps_no_raw_chunks() {
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://auth.example.com/oauth/token".into(),
            headers: vec![],
            body: None,
        };
        let chunks = [
            (0, Bytes::from_static(br#"{"access_token":"eyJhbGciOiJub25lIn0.eyJzdWIi"#)),
            (
                3,
                Bytes::from_static(
                    br#"OiJtb2NrIn0.c2lnbmF0dXJlMDEy","refresh_token":"rt-mock-0123456789","expires_in":3600}"#,
                ),
            ),
        ];
        let it = interaction(&req, 200, Some("application/json"), &chunks, None).unwrap();
        assert!(it["response"].get("chunks").is_none(), "{it}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        append(&path, it, None).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("eyJhbGci") && !written.contains("rt-mock-0123456789"), "{written}");
        assert!(written.contains("expires_in"), "{written}");
    }

    /// Audit report-20261118-0936 #1: a token response cut mid-character (not UTF-8, so stored as
    /// base64) with a JWT split across two pieces is refused, not written.
    #[test]
    fn a_non_utf8_body_holding_a_token_is_refused() {
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://auth.example.com/oauth/token".into(),
            headers: vec![],
            body: None,
        };
        let chunks = [
            (0, Bytes::from_static(br#"{"access_token":"eyJhbGciOiJub25lIn0.eyJzdWIi"#)),
            (3, Bytes::from_static(b"OiJtb2NrIn0.c2lnbmF0dXJlMDEy\",\"note\":\"\xe4\xb8")),
        ];
        let err = interaction(&req, 200, Some("application/json"), &chunks, None).unwrap_err();
        assert!(err.contains("refused"), "{err}");
        let plain = [(0, Bytes::from_static(b"\x89PNG\r\n\x1a\n\x00\x00"))];
        let it = interaction(&req, 200, Some("image/png"), &plain, None).unwrap();
        assert_eq!(it["response"]["bodyEncoding"], "base64", "a binary body without a credential is kept: {it}");
    }
}
