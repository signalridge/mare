//! HTTP cassettes: recorded provider exchanges replayed through `MockServer`.
//!
//! Format: opencode `packages/http-recorder` cassette v1 (`src/cassette/model.ts`,
//! `src/http/model.ts`; MIT, anomalyco/opencode@367d24b), read as is, plus two optional
//! response fields of our own: `chunks` (the body as recorded, piece by piece: chunk boundaries
//! and relative time) and `end` (`close` | `reset` | `truncate`: how the connection ended).
//! A reader that does not know them ignores them.
//!
//! Matching (opencode `src/http/matching.ts`): a request takes the first *unused* interaction that
//! matches; the same request again takes the next recorded one (retries, polls), different
//! requests may come in any order. A request no interaction matches gets a JSON-path diff
//! against the closest candidate, and every interaction must be used by the end of the test.
//! Bodies are compared as canonical JSON after the volatile-field table below (docker-agent
//! `pkg/fake/proxy.go:384-470`: call ids, token limits, tool choice, thinking/reasoning config,
//! absolute paths).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Request, Resp};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cassette {
    pub version: u32,
    #[serde(default)]
    pub metadata: Value,
    pub interactions: Vec<Interaction>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Interaction {
    pub transport: String,
    /// absent for response-only fixtures (public chunk recordings): served in order
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RecordedRequest>,
    pub response: RecordedResponse,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    /// `base64` for a binary body (opencode `captureResponseBody`)
    #[serde(rename = "bodyEncoding", default, skip_serializing_if = "Option::is_none")]
    pub body_encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<Vec<Chunk>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<End>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Chunk {
    pub t_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b64: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum End {
    Close,
    Reset,
    Truncate,
}

/// How requests pick interactions: public recordings come from another client (its own system
/// prompt and tools), so only their responses are meaningful; mare's own recordings also pin
/// the request mare sends, so a request-shape change fails the match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    ResponseOnly,
    RequestAndResponse,
}

impl Cassette {
    pub fn load(path: &std::path::Path) -> Self {
        let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cassette {}: {e}", path.display()));
        let c: Self = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("cassette {}: not a v1 cassette: {e}", path.display()));
        assert_eq!(c.version, 1, "cassette {}: unsupported version {}", path.display(), c.version);
        for (i, it) in c.interactions.iter().enumerate() {
            assert_eq!(it.transport, "http", "cassette {} interaction {i}: only http is replayed", path.display());
        }
        c
    }

    pub fn name(&self) -> &str {
        self.metadata["name"].as_str().unwrap_or("<unnamed>")
    }

    /// How to replay it: request+response when every interaction has its request (mare's own
    /// recordings), response-only when none has (public response recordings, a mare extension to
    /// opencode's schema, where `request` is required). A mix is refused.
    pub fn mode(&self) -> MatchMode {
        let with = self.interactions.iter().filter(|it| it.request.is_some()).count();
        match with {
            0 => MatchMode::ResponseOnly,
            n if n == self.interactions.len() => MatchMode::RequestAndResponse,
            n => panic!(
                "cassette {}: {n} of {} interactions have a request: all or none",
                self.name(),
                self.interactions.len()
            ),
        }
    }
}

impl RecordedResponse {
    /// The body bytes: decoded base64, or the chunks joined, or the text body.
    pub fn bytes(&self) -> Vec<u8> {
        if let Some(chunks) = &self.chunks {
            return chunks.iter().flat_map(chunk_bytes).collect();
        }
        if self.body_encoding.as_deref() == Some("base64") {
            return base64::engine::general_purpose::STANDARD
                .decode(self.body.trim())
                .unwrap_or_else(|e| panic!("bodyEncoding base64: {e}"));
        }
        self.body.clone().into_bytes()
    }

    /// The response as `MockServer` serves it: recorded headers (content-type only, as
    /// recorded), the body split at the recorded chunk boundaries, and the recorded end.
    pub fn to_resp(&self) -> Resp {
        let bytes = self.bytes();
        let mut r = Resp::status(self.status, String::new());
        r.headers.clear();
        let ct = self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.clone());
        let ct = ct
            .unwrap_or_else(|| if self.status == 200 { "text/event-stream".into() } else { "application/json".into() });
        r.headers.push(("content-type".into(), ct));
        if let Some(chunks) = &self.chunks {
            let mut at = Vec::new();
            let mut off = 0;
            for c in &chunks[..chunks.len().saturating_sub(1)] {
                off += chunk_bytes(c).len();
                at.push(off);
            }
            r.chunks = Some((at, 0));
        }
        match self.end {
            Some(End::Reset) => r.reset = true,
            Some(End::Truncate) => r.cut_after = Some(bytes.len()),
            Some(End::Close) | None => {}
        }
        r.raw = Some(bytes);
        r
    }
}

fn chunk_bytes(c: &Chunk) -> Vec<u8> {
    match (&c.text, &c.b64) {
        (Some(t), _) => t.clone().into_bytes(),
        (None, Some(b)) => base64::engine::general_purpose::STANDARD.decode(b).expect("chunk b64"),
        (None, None) => Vec::new(),
    }
}

// --- volatile-field table and canonical form --------------------------------------------------

/// Top-level request keys whose values vary run to run or by configuration and are left out of the
/// comparison. Only at the top: the same names inside the history (an Anthropic `thinking` block
/// with its text and signature, a Responses `reasoning` item) are content and are compared.
const VOLATILE_KEYS: &[&str] = &[
    "max_tokens",
    "max_output_tokens",
    "maxOutputTokens",
    "max_completion_tokens",
    "thinkingConfig",
    "thinking",
    "reasoning",
    "reasoning_effort",
    "tool_choice",
    "prompt_cache_key",
    "metadata",
    "user",
    "stream_options",
];

fn volatile_strings() -> &'static [(regex::Regex, &'static str)] {
    static RE: std::sync::OnceLock<Vec<(regex::Regex, &'static str)>> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        [
            (r"\b(call|toolu|fc|tool)_[A-Za-z0-9_-]{6,}", "$1_ID"),
            (r"(/tmp|/mnt|/home|/Users|/private|/var/folders)/[^\s\x22]*", "<PATH>"),
            (r"[A-Za-z]:\\[^\s\x22]*", "<PATH>"),
            (r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<UUID>"),
            // session entry ids, only where a compaction summary names the range it replaced
            // ("summarized: entries <id> … <id>"); any other 16-hex value (a checksum in a message
            // or a tool argument) is compared as is
            (r"(summarized: entries )[0-9a-f]{16}( … )[0-9a-f]{16}", "${1}<ID16>${2}<ID16>"),
        ]
        .into_iter()
        .map(|(p, r)| (regex::Regex::new(p).unwrap(), r))
        .collect()
    })
}

fn normalize(v: &Value) -> Value {
    normalize_at(v, true)
}

fn normalize_at(v: &Value, top: bool) -> Value {
    match v {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            let mut keys: Vec<_> = m.keys().filter(|k| !(top && VOLATILE_KEYS.contains(&k.as_str()))).collect();
            keys.sort();
            for k in keys {
                out.insert(k.clone(), normalize_at(&m[k], false));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| normalize_at(x, false)).collect()),
        Value::String(s) => {
            let mut s = s.clone();
            for (re, rep) in volatile_strings() {
                s = re.replace_all(&s, *rep).into_owned();
            }
            Value::String(s)
        }
        other => other.clone(),
    }
}

/// A body as compared: normalized JSON when it parses, else the normalized text.
pub fn canonical_body(body: &str) -> Value {
    match serde_json::from_str::<Value>(body) {
        Ok(v) => normalize(&v),
        Err(_) => normalize(&Value::String(body.to_string())),
    }
}

/// JSON-path differences, at most `limit` lines (opencode `requestDiff`).
pub fn json_diff(expected: &Value, actual: &Value, limit: usize) -> Vec<String> {
    fn walk(path: &str, e: &Value, a: &Value, out: &mut Vec<String>, limit: usize) {
        if out.len() >= limit || e == a {
            return;
        }
        match (e, a) {
            (Value::Object(em), Value::Object(am)) => {
                let mut keys: Vec<&String> = em.keys().chain(am.keys()).collect();
                keys.sort();
                keys.dedup();
                for k in keys {
                    let p = format!("{path}.{k}");
                    match (em.get(k), am.get(k)) {
                        (Some(x), Some(y)) => walk(&p, x, y, out, limit),
                        (Some(x), None) => out.push(format!("{p} expected {x}, missing")),
                        (None, Some(y)) => out.push(format!("{p} unexpected {y}")),
                        (None, None) => {}
                    }
                }
            }
            (Value::Array(ea), Value::Array(aa)) => {
                for i in 0..ea.len().max(aa.len()) {
                    let p = format!("{path}[{i}]");
                    match (ea.get(i), aa.get(i)) {
                        (Some(x), Some(y)) => walk(&p, x, y, out, limit),
                        (Some(x), None) => out.push(format!("{p} expected {x}, missing")),
                        (None, Some(y)) => out.push(format!("{p} unexpected {y}")),
                        (None, None) => {}
                    }
                }
            }
            (Value::String(x), Value::String(y)) if x.len() > 120 || y.len() > 120 => {
                // long strings: where they part, with some context
                let at = x
                    .char_indices()
                    .zip(y.chars())
                    .find(|((_, c), d)| c != d)
                    .map_or(x.len().min(y.len()), |((i, _), _)| i);
                let from = x.floor_char_boundary(at.saturating_sub(60));
                let window = |t: &str| {
                    let end = t.floor_char_boundary((at + 60).min(t.len()));
                    format!("{:?}", t.get(from..end).unwrap_or(""))
                };
                out.push(format!("{path} differs at byte {at}: expected …{}…, received …{}…", window(x), window(y)));
            }
            _ => {
                let short = |v: &Value| {
                    let s = v.to_string();
                    if s.len() > 120 { format!("{}…", &s[..s.floor_char_boundary(120)]) } else { s }
                };
                out.push(format!("{path} expected {}, received {}", short(e), short(a)));
            }
        }
    }
    let mut out = Vec::new();
    walk("$", expected, actual, &mut out, limit);
    out
}

// --- replay -----------------------------------------------------------------------------------

/// One cassette being served: which interactions were used, and what did not match.
pub struct Replay {
    cassette: Cassette,
    mode: MatchMode,
    /// the route prefix the server strips before comparing paths
    prefix: String,
    used: Mutex<Vec<bool>>,
    misses: Mutex<Vec<String>>,
}

impl Replay {
    pub fn new(cassette: Cassette, mode: MatchMode, prefix: &str) -> Arc<Self> {
        let n = cassette.interactions.len();
        Arc::new(Self {
            cassette,
            mode,
            prefix: prefix.to_string(),
            used: Mutex::new(vec![false; n]),
            misses: Mutex::default(),
        })
    }

    pub fn cassette(&self) -> &Cassette {
        &self.cassette
    }

    fn path_matches(&self, recorded: &RecordedRequest, req: &Request) -> bool {
        let req_path = req.path.strip_prefix(self.prefix.as_str()).unwrap_or(&req.path);
        let req_path = req_path.split('?').next().unwrap_or(req_path);
        let rec_path =
            recorded.url.split("://").nth(1).and_then(|r| r.find('/').map(|i| &r[i..])).unwrap_or(&recorded.url);
        let rec_path = rec_path.split('?').next().unwrap_or(rec_path);
        recorded.method.eq_ignore_ascii_case(&req.method) && (req_path.is_empty() || rec_path.ends_with(req_path))
    }

    /// The response for `req` (marks its interaction used), or a 599 naming what did not match.
    pub fn respond(&self, req: &Request) -> Resp {
        let mut used = self.used.lock().unwrap();
        let pick = match self.mode {
            MatchMode::ResponseOnly => used.iter().position(|u| !u),
            MatchMode::RequestAndResponse => {
                let actual = canonical_body(&req.body);
                self.cassette.interactions.iter().enumerate().position(|(i, it)| {
                    !used[i]
                        && it
                            .request
                            .as_ref()
                            .is_some_and(|r| self.path_matches(r, req) && canonical_body(&r.body) == actual)
                })
            }
        };
        if let Some(i) = pick {
            used[i] = true;
            return self.cassette.interactions[i].response.to_resp();
        }
        let detail = self.miss_detail(req, &used);
        self.misses.lock().unwrap().push(detail.clone());
        Resp::status(599, serde_json::json!({ "error": { "message": detail } }).to_string())
    }

    fn miss_detail(&self, req: &Request, used: &[bool]) -> String {
        let name = self.cassette.name();
        let candidate = self
            .cassette
            .interactions
            .iter()
            .enumerate()
            .find(|(i, it)| !used[*i] && it.request.as_ref().is_some_and(|r| self.path_matches(r, req)));
        match candidate {
            None if self.mode == MatchMode::ResponseOnly => {
                format!("cassette {name}: no unused interaction left for {} {}", req.method, req.path)
            }
            None => format!("cassette {name}: no unused interaction for {} {}", req.method, req.path),
            Some((i, it)) => {
                let expected = canonical_body(&it.request.as_ref().unwrap().body);
                let diff = json_diff(&expected, &canonical_body(&req.body), 8);
                format!("cassette {name}: request does not match interaction {i}:\n  {}", diff.join("\n  "))
            }
        }
    }

    /// What did not match so far (each with its JSON-path differences).
    pub fn unmatched(&self) -> Vec<String> {
        self.misses.lock().unwrap().clone()
    }

    /// Every interaction was used and every request matched.
    pub fn assert_done(&self) {
        let name = self.cassette.name();
        let misses = self.misses.lock().unwrap();
        assert!(misses.is_empty(), "cassette {name}: unmatched requests:\n{}", misses.join("\n"));
        let unused: Vec<usize> =
            self.used.lock().unwrap().iter().enumerate().filter(|(_, u)| !**u).map(|(i, _)| i).collect();
        assert!(unused.is_empty(), "cassette {name}: unused recorded interactions {unused:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volatile_fields_and_ids_do_not_break_a_match() {
        let a =
            r#"{"model":"m","max_tokens":10,"messages":[{"tool_call_id":"call_abcdef123","content":"/tmp/x/a.txt"}]}"#;
        let b = r#"{"messages":[{"content":"/mnt/y/z/a.txt","tool_call_id":"call_zzzzzz999"}],"model":"m","max_tokens":99}"#;
        assert_eq!(canonical_body(a), canonical_body(b));
        let c = r#"{"model":"m","messages":[{"tool_call_id":"call_abcdef123","content":"other"}]}"#;
        let d = json_diff(&canonical_body(a), &canonical_body(c), 8);
        assert_eq!(d, vec![r#"$.messages[0].content expected "<PATH>", received "other""#.to_string()]);
    }

    /// terra review: `thinking` is dropped only as the top-level request option; a history block's
    /// thinking text (and signature) still has to match.
    #[test]
    fn thinking_in_the_history_is_compared() {
        let with = |sig: &str| {
            format!(
                r#"{{"thinking":{{"type":"enabled"}},"messages":[{{"role":"assistant","content":[{{"type":"thinking","thinking":"t","signature":"{sig}"}}]}}]}}"#
            )
        };
        let a = canonical_body(&with("s1"));
        assert_eq!(a, canonical_body(&with("s1").replace(r#""type":"enabled""#, r#""type":"adaptive""#)));
        assert_ne!(a, canonical_body(&with("s2")), "a changed history signature must not match");
    }

    /// Audit report-20261118-0936 #2: only the entry ids a compaction summary names are
    /// normalized; two requests that differ only in a checksum elsewhere do not match.
    #[test]
    fn a_checksum_is_compared_and_only_summary_entry_ids_vary() {
        let summary =
            |a: &str, b: &str| format!(r#"{{"messages":[{{"content":"summarized: entries {a} … {b}\nmore"}}]}}"#);
        assert_eq!(
            canonical_body(&summary("4d3665a36c876b95", "6e2a7356834cb1aa")),
            canonical_body(&summary("9cb10682a9126d4e", "26454fa2535f41da"))
        );
        let sum = |c: &str| format!(r#"{{"messages":[{{"content":"sha {c}"}}],"tools":[{{"args":{{"sum":"{c}"}}}}]}}"#);
        assert_ne!(canonical_body(&sum("0123456789abcdef")), canonical_body(&sum("fedcba9876543210")));
    }
}
