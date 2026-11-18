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
    let request_content_type = headers.get("content-type").and_then(Value::as_str);
    let body = req.body.as_deref().map(|b| redact_body(b, request_content_type).0).unwrap_or_default();
    let all: Vec<u8> = chunks.iter().flat_map(|(_, b)| b.iter().copied()).collect();
    let mut response = json!({ "status": status, "headers": {} });
    if let Some(ct) = content_type {
        response["headers"]["content-type"] = Value::String(ct.to_string());
    }
    let mut redacted = false;
    match String::from_utf8(all) {
        Ok(text) => {
            let (body, changed) = redact_body(text.as_bytes(), content_type);
            redacted = changed;
            response["body"] = Value::String(body);
        }
        Err(e) => {
            // not UTF-8 (binary, text cut mid-character, or UTF-16 text): stored as base64, where the
            // write-time scan cannot see a secret — its text form is checked first (what a BOM says
            // the text is, else lossy UTF-8), and a credential refuses it
            let bytes = e.as_bytes();
            let text = match encoding_rs::Encoding::for_bom(bytes) {
                Some((encoding, bom)) => encoding.decode_without_bom_handling(&bytes[bom..]).0.into_owned(),
                None => String::from_utf8_lossy(bytes).into_owned(),
            };
            let mut hits = vec![];
            decoded_secrets(&Value::String(text.clone()), 0, &mut hits);
            if redact_body(text.as_bytes(), content_type).1 {
                hits.push("a credential-named field".into());
            }
            if !hits.is_empty() {
                hits.sort();
                hits.dedup();
                return Err(format!(
                    "refused: a response body that is not UTF-8 holds a credential ({})",
                    hits.join(", ")
                ));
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

/// A body with credentials removed (`mare_shared::redact`): credential-named JSON and form fields,
/// and token shapes in strings or other text.
/// Returns the body unchanged (formatting kept) when nothing was redacted, and whether anything was.
fn redact_body(body: &[u8], content_type: Option<&str>) -> (String, bool) {
    use mare_shared::redact::{redact_json, redact_str, sensitive_form_key};
    let text = String::from_utf8_lossy(body).into_owned();
    if content_type.is_some_and(|ct| {
        ct.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")
    }) {
        let mut changed = false;
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in url::form_urlencoded::parse(body) {
            let redacted_key = redact_str(&key);
            let redacted_value = if sensitive_form_key(&key) || redacted_key != key.as_ref() {
                REDACTED.to_string()
            } else {
                redact_str(&value)
            };
            changed |= redacted_key != key.as_ref() || redacted_value != value.as_ref();
            form.append_pair(&redacted_key, &redacted_value);
        }
        if changed {
            return (form.finish(), true);
        }
    }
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
            // the shared redactor's rule (mare-shared redact.rs): spaces or tabs, never a line break
            (r"(?i:\bBearer)[ \t]+[A-Za-z0-9._~+/-]{16,}=*", "bearer token"),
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

/// How many decoding layers one string goes through (a form / percent layer, a string that is JSON
/// itself): the encodings the recorder writes and the ones its inputs carry, each a layer.
const DECODE_DEPTH: usize = 4;

/// One form-urlencoded component (no `&`): `+` is a space, `%XX` a byte.
fn form_decode(raw: &str) -> String {
    url::form_urlencoded::parse(format!("k={raw}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

/// Secrets in what `value` decodes to: every JSON string as it is (no JSON escapes); each form /
/// percent-decoded component that decoding changed (a form body re-encoded after a field was
/// redacted, or kept in the client's encoding; a re-encoded URL query; a value that is itself
/// encoded, as a whole URL in one query value), scanned again as a string; and a string that is
/// JSON itself (an object, an array or a string literal). The serialized cassette holds these only
/// in encoded form, where a known credential is not found verbatim.
fn decoded_secrets(value: &Value, depth: usize, hits: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            hits.extend(find_secrets(s));
            if depth >= DECODE_DEPTH {
                return;
            }
            // `&` and `=` alone decode nothing: the whole string was scanned already
            if s.contains(['%', '+']) {
                for pair in s.split('&') {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                    for raw in [key, value] {
                        let decoded = form_decode(raw);
                        if decoded != raw {
                            decoded_secrets(&Value::String(decoded), depth + 1, hits);
                        }
                    }
                }
            }
            if let Ok(inner @ (Value::Object(_) | Value::Array(_) | Value::String(_))) =
                serde_json::from_str::<Value>(s)
            {
                decoded_secrets(&inner, depth + 1, hits);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| decoded_secrets(item, depth, hits)),
        Value::Object(fields) => {
            for (key, item) in fields {
                hits.extend(find_secrets(key));
                decoded_secrets(item, depth, hits);
            }
        }
        _ => {}
    }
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
    // the new interaction's decoded values (the interactions already on disk were checked when they
    // were written)
    let mut hits = vec![];
    decoded_secrets(&interaction, 0, &mut hits);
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
    hits.extend(find_secrets(&text));
    hits.sort();
    hits.dedup();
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

    // Run env-sensitive tests in a fresh process, including under plain `cargo test`.
    fn run_isolated(test: &str, vars: &[(&str, &std::ffi::OsStr)]) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg(test)
            .arg("--nocapture")
            .env("MARE_COV_HTTP_RECORD_CHILD", test)
            .env_remove("MARE_RECORD_CASSETTE")
            .env_remove("MARE_RECORD_PHASE");
        for (key, value) in vars {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "child test {test} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "child did not run {test}");
    }

    #[test]
    fn append_creates_a_cassette_and_pads_missing_phases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.json");
        append(&path, json!({ "id": 1 }), None).unwrap();
        append(&path, json!({ "id": 2 }), Some("start".into())).unwrap();
        append(&path, json!({ "id": 3 }), None).unwrap();
        append(&path, json!({ "id": 4 }), Some("finish".into())).unwrap();

        let cassette: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(cassette["version"], 1);
        assert_eq!(cassette["metadata"]["name"], "recording");
        assert_eq!(cassette["metadata"]["source"], "mare-record");
        assert!(cassette["metadata"]["recordedAt"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(cassette["interactions"], json!([{ "id": 1 }, { "id": 2 }, { "id": 3 }, { "id": 4 }]));
        assert_eq!(cassette["metadata"]["phases"], json!(["", "start", "", "finish"]));
    }

    #[test]
    fn append_refuses_non_json_without_changing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        let original = "this is not a cassette\n";
        std::fs::write(&path, original).unwrap();
        let error = append(&path, json!({ "id": 1 }), Some("phase".into())).unwrap_err();
        assert!(error.starts_with("existing cassette is not JSON:"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    // Like Codex login/src/oauth/diagnostics_tests.rs:7, check sensitive and safe URL parts together.
    #[test]
    fn redact_url_masks_userinfo_and_each_sensitive_query_name() {
        let keys = [
            "key",
            "api_key",
            "api-key",
            "apikey",
            "token",
            "access_token",
            "signature",
            "sig",
            "code",
            "API-KEY",
            "x-amz-Credential",
            "X-AmZ-Signature",
        ];
        let query = keys.iter().map(|key| format!("{key}=value-{key}")).collect::<Vec<_>>().join("&");
        let redacted = redact_url(&format!("https://alice:password@example.com/v1?{query}&model=demo"));
        let parsed = url::Url::parse(&redacted).unwrap();
        assert_eq!(parsed.username(), "%5BREDACTED%5D");
        assert_eq!(parsed.password(), None);
        assert_eq!(parsed.host_str(), Some("example.com"));
        assert_eq!(parsed.path(), "/v1");
        let pairs = parsed.query_pairs().into_owned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(pairs.len(), keys.len() + 1);
        for key in keys {
            assert_eq!(pairs.get(key).map(String::as_str), Some("[REDACTED]"), "{key}: {redacted}");
        }
        assert_eq!(pairs.get("model").map(String::as_str), Some("demo"));
    }

    #[test]
    fn redact_url_uses_text_redaction_for_an_invalid_url() {
        let input = "not a url?token=hidden-value&model=demo";
        assert_eq!(redact_url(input), "not a url?token=[REDACTED]&model=demo");
    }

    #[test]
    fn find_secrets_recognizes_each_supported_pattern() {
        for (sample, expected) in [
            ("Bearer abcdefghijklmnop", "bearer token"),
            ("sk-abcdefghijklmnopqrst", "sk- key"),
            ("AIza012345678901234567890123456789", "Google API key"),
            ("AKIA0123456789ABCDEF", "AWS access key"),
            ("ghp_012345678901234567890123456789", "GitHub token"),
            ("-----BEGIN RSA PRIVATE KEY-----", "private key"),
            ("eyJabcdefgh.abcdefghij.klmnopqrst", "JWT"),
        ] {
            let hits = find_secrets(sample);
            assert!(hits.iter().any(|hit| hit == expected), "expected {expected}: {hits:?}");
        }
    }

    #[test]
    fn find_secrets_detects_a_credential_environment_value() {
        const TEST: &str = "http_record::tests::find_secrets_detects_a_credential_environment_value";
        const KEY: &str = "MARE_COV_RECORD_SECRET_2D09C1";
        const VALUE: &str = "cov-record-env-fixture-2d09c1";
        if std::env::var("MARE_COV_HTTP_RECORD_CHILD").as_deref() != Ok(TEST) {
            run_isolated(TEST, &[(KEY, std::ffi::OsStr::new(VALUE))]);
            return;
        }
        let hits = find_secrets(&format!("prefix {VALUE} suffix"));
        assert!(hits.iter().any(|hit| hit == &format!("value of ${KEY}")), "{hits:?}");
    }

    // Lazy audit 2135 ①: a known credential the cassette would keep in an encoded form (a form field
    // re-encoded with the rest of the body once another field is redacted, the client's own form
    // encoding, a JSON escape, a re-encoded query) is refused like a verbatim one, and the cassette
    // already on disk stays byte for byte as it was.
    #[test]
    fn append_refuses_a_credential_kept_encoded() {
        const TEST: &str = "http_record::tests::append_refuses_a_credential_kept_encoded";
        const KEY: &str = "MARE_COV_RECORD_TOKEN_5E8A27";
        const VALUE: &str = r#"a&b=c+d%"q\-5e8a27"#;
        if std::env::var("MARE_COV_HTTP_RECORD_CHILD").as_deref() != Ok(TEST) {
            run_isolated(TEST, &[(KEY, std::ffi::OsStr::new(VALUE))]);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encoded.json");
        append(&path, json!({ "id": 1 }), None).unwrap();
        let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let encoded = encode(VALUE);
        let form = "application/x-www-form-urlencoded";
        let query_url = format!("https://example.com/token?note={encoded}&token=t");
        // review b-http-secret ②: a query value that is itself percent-encoded (a whole target URL)
        let nested_url = format!("https://example.com/probe?target={}", encode(&format!("https://u:{encoded}@h/")));
        // review b-http-secret ①: a tool result that is a JSON string (the credential serialized)
        let json_string = json!({ "messages": [{ "content": serde_json::to_string(VALUE).unwrap() }] }).to_string();
        // review b-http-secret ③: a UTF-16LE text response (BOM first), which the recorder stores as base64
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(format!("password: {VALUE}").encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let none: &[(u64, Bytes)] = &[];
        let utf16_chunks = [(0, Bytes::from(utf16))];
        let cases = [
            ("redacted form", "https://example.com/token", form, format!("password=hunter2&note={encoded}"), none),
            ("kept form", "https://example.com/token", form, format!("note={encoded}&model=demo"), none),
            ("json", "https://example.com/token", "application/json", json!({ "note": VALUE }).to_string(), none),
            ("query", query_url.as_str(), form, "model=demo".to_string(), none),
            ("json string", "https://example.com/token", "application/json", json_string, none),
            ("nested query", nested_url.as_str(), form, "model=demo".to_string(), none),
            ("utf-16 response", "https://example.com/doc", form, "model=demo".to_string(), &utf16_chunks[..]),
        ];
        // every case is tried, so a failure names each one that got through
        let mut leaked = vec![];
        for (case, url, content_type, body, chunks) in cases {
            let before = std::fs::read(&path).unwrap();
            let req = RequestSnapshot {
                method: "POST".into(),
                url: url.to_string(),
                headers: vec![("content-type".into(), content_type.into())],
                body: Some(body.into_bytes()),
            };
            // refused while the interaction is built (a body stored as base64) or when it is written
            let response_type = (!chunks.is_empty()).then_some("text/plain; charset=utf-16");
            match interaction(&req, 200, response_type, chunks, None).and_then(|it| append(&path, it, None)) {
                Err(error) if error.contains(&format!("value of ${KEY}")) => {
                    assert_eq!(std::fs::read(&path).unwrap(), before, "{case}: the cassette changed");
                }
                outcome => leaked.push(format!("{case}: {outcome:?}")),
            }
        }
        assert!(leaked.is_empty(), "not refused for the credential: {leaked:?}");
    }

    // Review b-http-secret ④: `Bearer` and the next line are not a credential (the shared redactor's
    // rule, mare-shared redact.rs; Codex secrets/src/sanitizer.rs:72 avoids_bearer_false_positives).
    #[test]
    fn find_secrets_does_not_join_bearer_across_a_line() {
        for text in ["Bearer\nabcdefghijklmnop", "Bearer of good news", "NotABearer abcdefghijklmnop"] {
            assert!(!find_secrets(text).iter().any(|hit| hit == "bearer token"), "{text:?}");
        }
        assert!(find_secrets("Bearer \tabcdefghijklmnop").iter().any(|hit| hit == "bearer token"));
    }

    #[test]
    fn interaction_keeps_plain_chunks_and_their_times() {
        let req =
            RequestSnapshot { method: "GET".into(), url: "https://example.com/".into(), headers: vec![], body: None };
        let chunks = [(11, Bytes::from_static(b"hello ")), (27, Bytes::from_static(b"world"))];
        let it = interaction(&req, 200, None, &chunks, Some("close")).unwrap();
        assert_eq!(it["response"]["body"], "hello world");
        assert_eq!(
            it["response"]["chunks"],
            json!([{ "t_ms": 11, "text": "hello " }, { "t_ms": 27, "text": "world" }])
        );
        assert!(it["response"].get("end").is_none());
    }

    #[test]
    fn interaction_encodes_binary_chunks_and_records_abnormal_ends() {
        let req =
            RequestSnapshot { method: "GET".into(), url: "https://example.com/".into(), headers: vec![], body: None };
        let chunks = [(3, Bytes::from_static(b"hello")), (8, Bytes::from_static(b"\xff\0"))];
        for end in ["reset", "truncate"] {
            let it = interaction(&req, 206, Some("application/octet-stream"), &chunks, Some(end)).unwrap();
            assert_eq!(it["response"]["end"], end);
            assert_eq!(it["response"]["bodyEncoding"], "base64");
            let body =
                base64::engine::general_purpose::STANDARD.decode(it["response"]["body"].as_str().unwrap()).unwrap();
            assert_eq!(body, b"hello\xff\0");
            assert_eq!(it["response"]["chunks"], json!([{ "t_ms": 3, "text": "hello" }, { "t_ms": 8, "b64": "/wA=" }]));
        }
    }

    #[tokio::test]
    async fn tee_preserves_stream_items_and_records_close_reset_and_truncate() {
        use futures_util::{StreamExt, stream};

        const TEST: &str = "http_record::tests::tee_preserves_stream_items_and_records_close_reset_and_truncate";
        if std::env::var("MARE_COV_HTTP_RECORD_CHILD").as_deref() != Ok(TEST) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stream.json");
            run_isolated(TEST, &[("MARE_RECORD_CASSETTE", path.as_os_str())]);
            return;
        }

        let request = || snapshot("POST", "https://example.com/stream", &[], Some(b"request body")).unwrap();
        let headers = [("content-type".into(), "text/plain".into())];
        let mut closed = tee(
            request(),
            200,
            &headers,
            Box::pin(stream::iter(vec![Ok(Bytes::from_static(b"first")), Ok(Bytes::from_static(b"second"))])),
        );
        assert_eq!(closed.next().await.unwrap().unwrap(), Bytes::from_static(b"first"));
        assert_eq!(closed.next().await.unwrap().unwrap(), Bytes::from_static(b"second"));
        assert!(closed.next().await.is_none());
        drop(closed);

        let response = reqwest::Response::from(::http::Response::builder().status(502).body("").unwrap());
        let error = response.error_for_status().unwrap_err();
        let error_message = error.to_string();
        let mut reset = tee(
            request(),
            502,
            &headers,
            Box::pin(stream::iter(vec![Ok(Bytes::from_static(b"before-error")), Err(error)])),
        );
        assert_eq!(reset.next().await.unwrap().unwrap(), Bytes::from_static(b"before-error"));
        assert_eq!(reset.next().await.unwrap().unwrap_err().to_string(), error_message);
        assert!(reset.next().await.is_none());
        drop(reset);

        let mut truncated = tee(
            request(),
            200,
            &headers,
            Box::pin(stream::iter(vec![Ok(Bytes::from_static(b"visible")), Ok(Bytes::from_static(b"unseen"))])),
        );
        assert_eq!(truncated.next().await.unwrap().unwrap(), Bytes::from_static(b"visible"));
        drop(truncated);

        let cassette: Value = serde_json::from_slice(&std::fs::read(target().unwrap()).unwrap()).unwrap();
        let interactions = cassette["interactions"].as_array().unwrap();
        assert_eq!(interactions.len(), 3);
        assert_eq!(interactions[0]["request"]["body"], "request body");
        assert_eq!(interactions[0]["response"]["headers"]["content-type"], "text/plain");
        assert_eq!(interactions[0]["response"]["body"], "firstsecond");
        assert!(interactions[0]["response"].get("end").is_none());
        let chunks = interactions[0]["response"]["chunks"].as_array().unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0]["text"], "first");
        assert_eq!(chunks[1]["text"], "second");
        assert!(chunks[0]["t_ms"].as_u64().unwrap() <= chunks[1]["t_ms"].as_u64().unwrap());
        assert_eq!(interactions[1]["response"]["body"], "before-error");
        assert_eq!(interactions[1]["response"]["end"], "reset");
        assert_eq!(interactions[2]["response"]["body"], "visible");
        assert_eq!(interactions[2]["response"]["end"], "truncate");
    }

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

    #[test]
    fn an_oauth_code_exchange_form_is_written_without_credentials() {
        // provider-openai/login.lua sends these fields; form field order is not guaranteed.
        let form = "code=auth-code-fixture-6712&code_verifier=pkce-verifier-fixture-5834\
                    &grant_type=authorization_code&client_id=app_mock\
                    &redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback";
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://auth.example.com/oauth/token".into(),
            headers: vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())],
            body: Some(form.as_bytes().to_vec()),
        };
        let it = interaction(&req, 200, Some("application/json"), &[(0, Bytes::from_static(b"{}"))], None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        append(&path, it, None).unwrap();
        let written = std::fs::read_to_string(path).unwrap();
        let leaks: Vec<_> = ["auth-code-fixture-6712", "pkce-verifier-fixture-5834"]
            .into_iter()
            .filter(|value| written.contains(value))
            .collect();
        assert!(leaks.is_empty(), "cassette leaked OAuth credentials: {leaks:?}");

        let cassette: Value = serde_json::from_str(&written).unwrap();
        let body = cassette["interactions"][0]["request"]["body"].as_str().unwrap();
        let fields =
            url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(fields.get("code").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(fields.get("code_verifier").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(fields.get("grant_type").map(String::as_str), Some("authorization_code"));
        assert_eq!(fields.get("client_id").map(String::as_str), Some("app_mock"));
        assert_eq!(fields.get("redirect_uri").map(String::as_str), Some("http://localhost:1455/auth/callback"));
    }

    // Codex codex-rs/rmcp-client/src/ema_exchange_tests.rs:251-257 checks this exchange's token
    // and both public type URNs; login/src/server.rs:1052-1057 also sends an ID-token exchange.
    #[test]
    fn an_oauth_token_exchange_form_keeps_token_types_without_credentials() {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange")
            .append_pair("subject_token", "subject-token-fixture-6712")
            .append_pair("subject_token_type", "urn:ietf:params:oauth:token-type:refresh_token")
            .append_pair("requested_token_type", "urn:ietf:params:oauth:token-type:id-jag")
            .append_pair("subject_token_type_secret", "near-match-fixture-5834")
            .append_pair("subject-token-type", "separator-variant-fixture-3791")
            .finish();
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://auth.example.com/oauth/token".into(),
            headers: vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())],
            body: Some(form.into_bytes()),
        };
        let it = interaction(&req, 200, Some("application/json"), &[(0, Bytes::from_static(b"{}"))], None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth-token-exchange.json");
        append(&path, it, None).unwrap();
        let written = std::fs::read_to_string(path).unwrap();
        for secret in ["subject-token-fixture-6712", "near-match-fixture-5834", "separator-variant-fixture-3791"] {
            assert!(!written.contains(secret), "cassette leaked {secret}: {written}");
        }

        let cassette: Value = serde_json::from_str(&written).unwrap();
        let body = cassette["interactions"][0]["request"]["body"].as_str().unwrap();
        let fields =
            url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(fields.get("subject_token").map(String::as_str), Some(REDACTED));
        assert_eq!(
            fields.get("subject_token_type").map(String::as_str),
            Some("urn:ietf:params:oauth:token-type:refresh_token")
        );
        assert_eq!(
            fields.get("requested_token_type").map(String::as_str),
            Some("urn:ietf:params:oauth:token-type:id-jag")
        );
        assert_eq!(fields.get("subject_token_type_secret").map(String::as_str), Some(REDACTED));
        assert_eq!(fields.get("subject-token-type").map(String::as_str), Some(REDACTED));
        assert_eq!(
            fields.get("grant_type").map(String::as_str),
            Some("urn:ietf:params:oauth:grant-type:token-exchange")
        );
    }

    #[test]
    fn oauth_token_type_form_values_still_use_text_redaction() {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("subject_token_type", "Bearer abcdefghijklmnop")
            .append_pair("requested_token_type", "token=fixture-secret")
            .finish();
        let (body, changed) = redact_body(form.as_bytes(), Some("application/x-www-form-urlencoded"));
        assert!(changed);
        let fields =
            url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(fields.get("subject_token_type").map(String::as_str), Some("Bearer [REDACTED]"));
        assert_eq!(fields.get("requested_token_type").map(String::as_str), Some("token=[REDACTED]"));
    }

    #[test]
    fn form_field_with_a_secret_in_its_name_masks_the_value() {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("Bearer abcdefghijklmnop", "fixture-secret")
            .finish();
        let (body, changed) = redact_body(form.as_bytes(), Some("application/x-www-form-urlencoded"));
        assert!(changed);
        let fields = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<Vec<_>>();
        assert_eq!(fields, vec![("Bearer [REDACTED]".into(), REDACTED.into())]);
    }

    #[test]
    fn form_fields_use_the_shared_json_credential_rules() {
        let keys = [
            "code",
            "code_verifier",
            "authorization",
            "proxy_authorization",
            "api_key",
            "x-api-key",
            "token",
            "refresh_token",
            "access_token",
            "id_token",
            "password",
            "secret",
            "client_secret",
            "api_secret",
            "cookie",
            "set_cookie",
            "bearer",
            "custom.password",
            "github_token",
            "signature",
            "sig",
            "custom_key",
            "custom_auth",
            "prefix&sig",
            "signature=embedded",
        ];
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (index, key) in keys.iter().enumerate() {
            serializer.append_pair(key, &format!("fixture-{index}"));
        }
        serializer.append_pair("client_id", "keep me");
        serializer.append_pair("code", "another-code");
        serializer.append_pair("note", "Bearer abcdefghijklmnop");
        let body = serializer.finish().replace("code_verifier=", "%63ode%5Fverifier=");
        let req = RequestSnapshot {
            method: "POST".into(),
            url: "https://example.com/".into(),
            headers: vec![("CONTENT-TYPE".into(), "Application/X-Www-Form-Urlencoded; charset=utf-8".into())],
            body: Some(body.into_bytes()),
        };
        let it = interaction(&req, 200, None, &[], None).unwrap();
        let body = it["request"]["body"].as_str().unwrap();
        let fields = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<Vec<_>>();
        for key in keys {
            let values: Vec<_> = fields.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_str()).collect();
            assert!(!values.is_empty(), "{key}: {body}");
            assert!(values.iter().all(|value| *value == "[REDACTED]"), "{key}: {body}");
        }
        assert_eq!(fields.iter().filter(|(key, _)| key == "code").count(), 2);
        assert!(fields.contains(&("client_id".into(), "keep me".into())));
        assert!(fields.contains(&("note".into(), "Bearer [REDACTED]".into())));

        for key in keys {
            if matches!(
                key,
                "code"
                    | "code_verifier"
                    | "signature"
                    | "sig"
                    | "custom_key"
                    | "custom_auth"
                    | "prefix&sig"
                    | "signature=embedded"
            ) {
                continue;
            }
            let mut object = serde_json::Map::new();
            object.insert(key.into(), json!("fixture"));
            assert_eq!(mare_shared::redact::redact_json(&Value::Object(object))[key], "[REDACTED]", "{key}");
        }
        let safe_json = json!({ "code": "invalid_request", "code_verifier": "ordinary text", "client_id": "app" });
        assert_eq!(mare_shared::redact::redact_json(&safe_json), safe_json);
        let safe_form = "note=hello%20world&empty=&flag";
        assert_eq!(
            redact_body(safe_form.as_bytes(), Some("application/x-www-form-urlencoded")),
            (safe_form.into(), false)
        );
    }

    #[test]
    fn a_form_response_redacts_credentials_and_drops_raw_chunks() {
        let req =
            RequestSnapshot { method: "POST".into(), url: "https://example.com/".into(), headers: vec![], body: None };
        let chunks = [
            (0, Bytes::from_static(b"code=response-code-fixture&")),
            (3, Bytes::from_static(b"code_verifier=response-verifier-fixture&client_id=app")),
        ];
        let it =
            interaction(&req, 200, Some("application/x-www-form-urlencoded; charset=utf-8"), &chunks, None).unwrap();
        let body = it["response"]["body"].as_str().unwrap();
        let fields =
            url::form_urlencoded::parse(body.as_bytes()).into_owned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(fields.get("code").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(fields.get("code_verifier").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(fields.get("client_id").map(String::as_str), Some("app"));
        assert!(it["response"].get("chunks").is_none(), "raw chunks must not expose credentials: {it}");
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
