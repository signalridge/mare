//! aimock (`@copilotkit/aimock`, MIT) as the model behaviour layer (TEST-KIT design v2.1,
//! `review/test-corpus/design.md`; SPEC §3.7.1 conventions). One fixture set answers on every
//! wire (Responses, Anthropic Messages, Chat Completions, Gemini); fixtures match by content.
//!
//! Three observation surfaces, each for its own kind of assertion:
//! - [`Spy`] ([`spy_requests`]): every request object mare serializes, deep-copied at the
//!   `mare.http.request` call into Rust-owned storage, so it is complete after the host shut
//!   down. The independent request count, wire checks ([`assert_wire`]), pairing
//!   ([`assert_tool_pairs`]) and tool rounds ([`tool_round`]) are read here.
//! - [`Aimock::journal`]: aimock's *normalized* chat-shaped view — which fixture answered and
//!   how often. Not evidence for pairing or ids (aimock synthesizes calls for orphan Responses
//!   outputs and drops Anthropic signatures while normalizing).
//! - `suite/providers/golden_wire.rs`: the bytes actually sent.
//!
//! Byte/timing control and non-model endpoints stay on the in-process `MockServer`. The version
//! is pinned exactly in `tests/aimock/package.json` (lockfile `bun.lock`) and runs under bun;
//! missing bun or an uninstalled/stale package fails the test with the command that fixes it —
//! nothing skips.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use mare_host::Host;
use serde_json::{Value, json};

const FIX: &str = "aimock tests need bun on PATH (or MARE_TEST_BUN=/path/to/bun) and the pinned package: \
                   `bun install --frozen-lockfile --cwd crates/mare-cli/tests/aimock`";

/// The wires one scenario runs on: `(name, model, request path marker)`.
pub const WIRES: &[(&str, &str, &str)] = &[
    ("responses", "openai/gpt-6.1-terra", "/v1/responses"),
    ("anthropic", "anthropic/claude-sonnet-5-5", "/v1/messages"),
    ("compat", "deepseek/deepseek-chat", "/v1/chat/completions"),
    ("gemini", "google/gemini-2.5-pro", ":streamGenerateContent"),
];

/// One wire of [`WIRES`] by name.
pub fn wire(name: &str) -> (&'static str, &'static str, &'static str) {
    *WIRES.iter().find(|w| w.0 == name).unwrap_or_else(|| panic!("unknown wire {name}"))
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/aimock")
}

fn read_json(path: &std::path::Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}\n{FIX}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}\n{FIX}", path.display()))
}

/// The installed CLI, checked against the exact version package.json pins (`bun.lock` freezes
/// the rest), so a stale `node_modules` can't run.
fn cli() -> PathBuf {
    let pinned = read_json(&dir().join("package.json"))["dependencies"]["@copilotkit/aimock"]
        .as_str()
        .unwrap_or_else(|| panic!("package.json pins no @copilotkit/aimock\n{FIX}"))
        .to_string();
    let pkg = dir().join("node_modules/@copilotkit/aimock");
    let installed = read_json(&pkg.join("package.json"))["version"].as_str().unwrap_or_default().to_string();
    assert_eq!(installed, pinned, "installed aimock {installed} differs from the pinned {pinned}\n{FIX}");
    pkg.join("dist/cli.js")
}

/// aimock's stdout lines, for server-side barriers ([`Aimock::wait_log`]).
#[derive(Default)]
struct Log {
    lines: Mutex<Vec<String>>,
    grew: tokio::sync::Notify,
}

/// A running aimock process on a free port. End every test with [`Aimock::finish`] after the
/// host shut down; `Drop` only kills and reaps the process.
pub struct Aimock {
    pub url: String,
    child: Child,
    posted: Mutex<Vec<Value>>,
    log: Arc<Log>,
    finished: bool,
    _fixtures: tempfile::TempDir,
}

impl Aimock {
    pub fn start() -> Self {
        // these tests stay off the network by the offline guard; refuse its live override before
        // any server or host exists (checked by `aimock_refuses_the_live_override`)
        assert_ne!(
            std::env::var("MARE_TEST_ALLOW_LIVE").as_deref(),
            Ok("1"),
            "aimock tests never run with MARE_TEST_ALLOW_LIVE=1 (it turns the offline guard off)"
        );
        let bun = std::env::var_os("MARE_TEST_BUN").unwrap_or_else(|| "bun".into());
        // fixtures come over the control API; the directory only satisfies the CLI
        let fixtures = tempfile::tempdir().unwrap();
        let mut child = Command::new(&bun)
            .arg(cli())
            // the journal must hold every request of the test (default: the last 1000);
            // `misbehavior` fixtures are ignored unless enabled; debug logs the server-side
            // milestones `wait_log` waits for (server.js "Fixture matched", "[chaos] … not journalled")
            .args(["--port", "0", "--host", "127.0.0.1", "--log-level", "debug", "--journal-max", "0", "--misbehavior"])
            .arg("--fixtures")
            .arg(fixtures.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {e}\n{FIX}", PathBuf::from(&bun).display()));
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        let log = Arc::new(Log::default());
        let sink = log.clone();
        // keep draining: aimock logs every request, and a full pipe would stall it
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(url) = line.split("listening on ").nth(1) {
                    let _ = tx.send(url.trim().to_string());
                }
                sink.lines.lock().unwrap().push(line);
                sink.grew.notify_waiters();
            }
        });
        let url = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(url) => url,
            Err(_) => {
                let _ = child.kill();
                let mut err = String::new();
                let _ = child.stderr.take().unwrap().read_to_string(&mut err);
                let _ = child.wait();
                panic!("aimock did not report its address within 30s: {err}\n{FIX}");
            }
        };
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || std::io::copy(&mut BufReader::new(stderr), &mut std::io::sink()));
        // the control API is on loopback: never through a proxy from the environment
        Self { url, child, posted: Mutex::default(), log, finished: false, _fixtures: fixtures }
    }

    /// mare configuration for `wire`: every built-in provider (and opencode Go) points at this
    /// server, HTTP streaming, millisecond retries. Pointing *all* of them here means a wrong
    /// model ref still stays local; leaving the network is the offline guard's job.
    pub fn host_config(&self, wire: &str) -> Value {
        let (_, model, _) = self::wire(wire);
        let u = &self.url;
        json!({
            "model": model,
            "plugins": {
                "provider-openai": { "base_url": format!("{u}/v1"), "transport": "http" },
                "provider-anthropic": { "base_url": u },
                "provider-openai-compat": { "endpoints": { "deepseek": { "base_url": format!("{u}/v1") } } },
                "provider-google": { "base_url": format!("{u}/v1beta") },
                "provider-opencode-go": { "base_url": u },
                "llm": { "retry_base_ms": 1 },
            },
        })
    }

    /// Add fixtures (aimock's objects: `{ match, response, truncateAfterChunks, latency, … }`).
    /// They are numbered in posting order for [`Aimock::finish`]'s consumption counts.
    pub async fn fixtures(&self, fixtures: Value) {
        let r = self.send("POST", "/__aimock/fixtures", Some(&json!({ "fixtures": fixtures }))).await;
        assert!((200..300).contains(&r.status), "aimock rejected the fixtures ({}): {}", r.status, r.body);
        // `finish` tells fixtures apart by `match` (aimock journals a normalized copy of the rest,
        // e.g. `misbehavior`), so each must be unique
        let mut posted = self.posted.lock().unwrap();
        for f in fixtures.as_array().cloned().unwrap_or_default() {
            assert!(
                !posted.iter().any(|p| p["match"] == f["match"]),
                "two fixtures with the same match: {}",
                f["match"]
            );
            posted.push(f);
        }
    }

    /// One request to aimock (its control API, or a model endpoint for tests that talk to it
    /// directly), over plain HTTP/1.0 on loopback. No HTTP client crate: the M11-R10 scan
    /// (mare-binding http_tests.rs `no_test_bypasses_http_entry`) admits clients only through
    /// mare_binding::http, and this port is the local mock, never the network. HTTP/1.0 keeps the
    /// reply unchunked and the server closes the connection, so the body is all that follows the
    /// header block.
    pub async fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Reply {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let host = self.url.strip_prefix("http://").unwrap_or(&self.url).trim_end_matches('/');
        let body = body.map(Value::to_string).unwrap_or_default();
        let mut sock = tokio::net::TcpStream::connect(host).await.unwrap_or_else(|e| panic!("aimock at {host}: {e}"));
        let head = format!(
            "{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(body.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let raw = String::from_utf8(raw).expect("aimock replied with UTF-8");
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no HTTP header block: {raw}"));
        let mut lines = head.lines();
        let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        Reply { status, headers, body: body.to_string() }
    }

    /// Wait until aimock has logged `count` lines containing `needle` (a server-side barrier:
    /// the request reached the server and passed that point); fails after 30 s.
    pub async fn wait_log(&self, needle: &str, count: usize) {
        let seen = || self.log.lines.lock().unwrap().iter().filter(|l| l.contains(needle)).count();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let grew = self.log.grew.notified();
            tokio::pin!(grew);
            grew.as_mut().enable();
            if seen() >= count {
                return;
            }
            if tokio::time::timeout_at(deadline, grew).await.is_err() {
                panic!("aimock never logged {needle:?} {count}x: {:#?}", self.log.lines.lock().unwrap());
            }
        }
    }

    /// Every request so far, oldest first (aimock's normalized view, see the module docs).
    /// Fails on aimock's 64 KiB body truncation marker (journal.js capBody), so no assertion ever
    /// reads the marker as a request.
    pub async fn journal(&self) -> Vec<Value> {
        let r = self.send("GET", "/__aimock/journal", None).await;
        let total: Option<usize> = r.header("x-total-count").and_then(|v| v.parse().ok());
        let mut entries: Vec<Value> =
            serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("journal: {e}: {}", r.body));
        if let Some(total) = total {
            assert_eq!(entries.len(), total, "the aimock journal dropped entries");
        }
        entries.sort_by_key(|e| e["timestamp"].as_i64());
        for e in &entries {
            assert!(e["body"]["__aimock_truncated"].is_null(), "journal body truncated by aimock: {}", e["path"]);
        }
        entries
    }

    /// The final check, after the host shut down and the [`Spy`] was read:
    /// - `sent` (mare's own count, from the spy) equals the journal's count: aimock does not
    ///   journal a request whose client hung up during an injected delay, so a missing entry is
    ///   a request that was made but never answered;
    /// - every request went to `wire` and was answered by a fixture (an unmatched one gets a
    ///   404 that mare may report or retry unseen);
    /// - fixture `i` (in posting order) answered exactly `consumed[i]` requests.
    pub async fn finish(mut self, wire: &str, sent: usize, consumed: &[usize]) -> Vec<Value> {
        self.finished = true;
        let journal = self.journal().await;
        let marker = self::wire(wire).2;
        let paths: Vec<&str> = journal.iter().map(|e| e["path"].as_str().unwrap_or("")).collect();
        assert!(paths.iter().all(|p| p.contains(marker)), "{wire}: requests to another wire: {paths:?}");
        let unmatched: Vec<&str> = journal
            .iter()
            .filter(|e| e["response"]["fixture"].is_null())
            .map(|e| e["path"].as_str().unwrap_or(""))
            .collect();
        assert!(unmatched.is_empty(), "{wire}: requests no fixture answered: {unmatched:?}");
        assert_eq!(journal.len(), sent, "{wire}: mare sent {sent} model requests, aimock journaled {}", journal.len());
        let posted = self.posted.lock().unwrap().clone();
        assert_eq!(consumed.len(), posted.len(), "{wire}: one expected count per posted fixture");
        let got: Vec<usize> = posted
            .iter()
            .map(|f| journal.iter().filter(|e| e["response"]["fixture"]["match"] == f["match"]).count())
            .collect();
        assert_eq!(got, consumed, "{wire}: requests answered per fixture (posting order)");
        journal
    }
}

/// A reply from [`Aimock::send`].
pub struct Reply {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: String,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

impl Drop for Aimock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !self.finished && !std::thread::panicking() {
            eprintln!("aimock: the test never called finish(); its requests were not checked");
        }
    }
}

/// aimock fixture helpers. They only save boilerplate and claim no determinism beyond what
/// aimock does: `cut` means "the server destroys the stream after writing `frames` frames"
/// (whether the client saw a given frame is for the test to observe).
pub mod fx {
    use serde_json::{Value, json};

    /// Answer `m` with text.
    pub fn text(m: Value, content: &str) -> Value {
        json!({ "match": m, "response": { "content": content } })
    }

    /// Answer `m` with one tool call.
    pub fn tool_call(m: Value, id: &str, name: &str, args: Value) -> Value {
        json!({ "match": m, "response": { "toolCalls": [{ "id": id, "name": name, "arguments": args.to_string() }] } })
    }

    /// The finish reasons the real API sends on `wire`, where aimock's defaults differ: Gemini
    /// ends a function-call turn with `STOP` (the API's FinishReason enum has no
    /// `FUNCTION_CALL`, which aimock 1.48 sends by default; ai.google.dev/api/generate-content
    /// FinishReason), so its tool-call responses get that override. Other wires are unchanged.
    pub fn native(wire: &str, mut fixtures: Value) -> Value {
        if wire == "gemini" {
            for f in fixtures.as_array_mut().into_iter().flatten() {
                let r = &mut f["response"];
                if r.get("toolCalls").is_some() && r.get("finishReason").is_none() {
                    r["finishReason"] = json!("STOP");
                }
            }
        }
        fixtures
    }

    /// Destroy the stream after the server wrote `frames` frames. One character per text frame
    /// keeps the cut before the end on every wire (their frame counts differ: a short answer is
    /// two Gemini frames, so a cut at frame 3 would cut nothing); assert the journal entry's
    /// `response.interrupted` to know it happened. A small pause between frames gives the
    /// earlier ones a chance to leave before the socket is destroyed; without it none usually does.
    pub fn cut(mut f: Value, frames: u32) -> Value {
        f["truncateAfterChunks"] = json!(frames);
        f["chunkSize"] = json!(1);
        f["latency"] = json!(5);
        f
    }
}

/// The requests recorded by [`spy_requests`]: `{ url, json }`, oldest first. The storage is
/// Rust-owned, so reading after `h.shutdown()` sees requests made during shutdown too.
#[derive(Clone, Default)]
pub struct Spy(Arc<Mutex<Vec<Value>>>);

impl Spy {
    pub fn requests(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }
}

/// Record every POST mare makes through `mare.http.request` (wraps and calls through), whatever
/// carries its body: a `json` table is deep-copied, a serialized `body` is parsed as JSON. A body
/// that is not JSON (or a `form`) is kept as `raw` with `json: null`, so [`assert_wire`] refuses
/// it instead of the spy dropping the request.
pub async fn spy_requests(h: &Host) -> Spy {
    let spy = Spy::default();
    let store = spy.0.clone();
    let record = h
        .lua()
        .create_function(move |_, (s, body): (String, Option<mlua::LuaString>)| {
            let mut req: Value = serde_json::from_str(&s).map_err(mlua::Error::external)?;
            if let Some(body) = body {
                let raw = String::from_utf8_lossy(&body.as_bytes()).into_owned();
                match serde_json::from_str::<Value>(&raw) {
                    Ok(v) if req["json"].is_null() => req["json"] = v,
                    _ => req["raw"] = Value::String(raw),
                }
            }
            store.lock().unwrap().push(req);
            Ok(())
        })
        .unwrap();
    super::global(h, "MARE_SPY_RECORD", record);
    super::exec(
        h,
        r#"local orig = mare.http.request
           mare.http.request = function(o)
             if type(o) == "table" and string.upper(o.method or "GET") == "POST" then
               local body = o.body
               if o.form ~= nil then body = "form: " .. mare.json.encode(o.form) end
               MARE_SPY_RECORD(mare.json.encode({ url = o.url, json = o.json }), body)
             end
             return orig(o)
           end"#,
    )
    .await;
    spy
}

/// A host whose model is `wire`'s, every provider pointed at `mock` (fake keys set in `env`),
/// with the test globals exposed and a [`Spy`] on its requests. `resume` continues the last
/// session.
pub async fn agent_host(env: &mut super::TestEnv, mock: &Aimock, wire: &str, resume: bool) -> (Arc<Host>, Spy) {
    for (k, v) in [
        ("OPENAI_API_KEY", "test-openai"),
        ("ANTHROPIC_API_KEY", "test-anthropic"),
        ("DEEPSEEK_API_KEY", "test-deepseek"),
        ("GEMINI_API_KEY", "test-google"),
    ] {
        env.set_var(k, v);
    }
    let b = env.host().config(mock.host_config(wire));
    let h = if resume { b.resume() } else { b }.build().await;
    super::expose(&h);
    let spy = spy_requests(&h).await;
    (h, spy)
}

/// The request went to `wire`'s endpoint and has that wire's body shape.
pub fn assert_wire(wire: &str, req: &Value) {
    let (_, _, marker) = self::wire(wire);
    let url = req["url"].as_str().unwrap_or("");
    assert!(url.contains(marker), "{wire}: request to {url}");
    let key = match wire {
        "responses" => "input",
        "anthropic" | "compat" => "messages",
        "gemini" => "contents",
        other => panic!("no body shape for wire {other}"),
    };
    assert!(req["json"].is_object(), "{wire}: a POST without a JSON body: {req}");
    assert!(req["json"][key].is_array(), "{wire}: the body has no `{key}` array: {}", req["json"]);
    if wire == "anthropic" {
        assert!(req["json"]["max_tokens"].is_number(), "anthropic: no max_tokens: {}", req["json"]);
    }
}

/// One step of a request's history, in order.
#[derive(Debug)]
enum Step {
    /// a model message begins (its calls follow)
    Turn,
    Call {
        key: String,
        name: String,
        args: Value,
        /// Gemini's id-less call, keyed by `name:<name>`: the same key may recur (pairing is by
        /// name and occurrence); an id must be unique.
        by_name: bool,
    },
    Result {
        key: String,
        text: String,
    },
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The tool-call history of a serialized request, per wire. Ids pair calls and results; Gemini
/// carries none in mare's requests, so there the function name pairs them in order. A present
/// but empty or non-string Gemini id is kept as an empty key (an error), not read as "no id".
fn steps(wire: &str, body: &Value) -> Vec<Step> {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let args = |v: &Value| match v {
        Value::String(raw) => serde_json::from_str(raw).unwrap_or(Value::String(raw.clone())),
        other => other.clone(),
    };
    let mut out = Vec::new();
    match wire {
        "responses" => {
            let mut after_result = true;
            for item in body["input"].as_array().into_iter().flatten() {
                match item["type"].as_str() {
                    Some("function_call" | "custom_tool_call") => {
                        if after_result {
                            out.push(Step::Turn);
                        }
                        after_result = false;
                        let a = if item["type"] == "function_call" {
                            args(&item["arguments"])
                        } else {
                            item["input"].clone()
                        };
                        out.push(Step::Call {
                            key: s(&item["call_id"]),
                            name: s(&item["name"]),
                            args: a,
                            by_name: false,
                        });
                    }
                    Some("function_call_output" | "custom_tool_call_output") => {
                        after_result = true;
                        out.push(Step::Result { key: s(&item["call_id"]), text: text_of(&item["output"]) });
                    }
                    Some("message") if item["role"] == "assistant" => {
                        out.push(Step::Turn);
                        after_result = false;
                    }
                    _ => {}
                }
            }
        }
        "anthropic" => {
            for m in body["messages"].as_array().into_iter().flatten() {
                if m["role"] == "assistant" {
                    out.push(Step::Turn);
                }
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("tool_use") => out.push(Step::Call {
                            key: s(&b["id"]),
                            name: s(&b["name"]),
                            args: b["input"].clone(),
                            by_name: false,
                        }),
                        Some("tool_result") => {
                            out.push(Step::Result { key: s(&b["tool_use_id"]), text: text_of(&b["content"]) })
                        }
                        _ => {}
                    }
                }
            }
        }
        "compat" => {
            for m in body["messages"].as_array().into_iter().flatten() {
                if m["role"] == "assistant" {
                    out.push(Step::Turn);
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    out.push(Step::Call {
                        key: s(&c["id"]),
                        name: s(&c["function"]["name"]),
                        args: args(&c["function"]["arguments"]),
                        by_name: false,
                    });
                }
                if m["role"] == "tool" {
                    out.push(Step::Result { key: s(&m["tool_call_id"]), text: text_of(&m["content"]) });
                }
            }
        }
        "gemini" => {
            for c in body["contents"].as_array().into_iter().flatten() {
                if c["role"] == "model" {
                    out.push(Step::Turn);
                }
                for p in c["parts"].as_array().into_iter().flatten() {
                    // (key, by_name): absent id → by name; present → the id, "" unless a non-empty string
                    let key = |f: &Value| match f.get("id") {
                        None => (format!("name:{}", s(&f["name"])), true),
                        Some(id) => (s(id), false),
                    };
                    if let Some(f) = p.get("functionCall") {
                        let (key, by_name) = key(f);
                        out.push(Step::Call { key, name: s(&f["name"]), args: f["args"].clone(), by_name });
                    }
                    if let Some(f) = p.get("functionResponse") {
                        out.push(Step::Result { key: key(f).0, text: text_of(&f["response"]) });
                    }
                }
            }
        }
        other => panic!("no pairing rule for wire {other}"),
    }
    out
}

/// Calls and results pair up in order (Codex `validate_request_body_invariants`,
/// core/tests/common/responses.rs:1645, compares id sets; this also checks order and counts):
/// every result answers an earlier, still-open call (no orphan, no duplicate, never before its
/// call), a model turn starts only after all calls of the previous one were answered, and a
/// call id is never reused (only Gemini's id-less calls share a key). `pending` names calls the
/// test leaves open on purpose — only at the end of the history.
pub fn assert_tool_pairs(wire: &str, body: &Value, pending: &[&str]) {
    let mut open: Vec<(String, String)> = Vec::new(); // (key, name)
    let mut ids = std::collections::HashSet::new();
    let mut problems = Vec::new();
    for step in steps(wire, body) {
        match step {
            Step::Turn => {
                if !open.is_empty() {
                    problems.push(format!("a model turn starts with calls unanswered: {open:?}"));
                }
            }
            Step::Call { key, name, by_name, .. } => {
                if key.is_empty() || key == "name:" || name.is_empty() {
                    problems.push(format!("a call without id or name: {key:?} {name:?}"));
                }
                if !by_name && !ids.insert(key.clone()) {
                    problems.push(format!("{key}: a call id used twice"));
                }
                open.push((key, name));
            }
            Step::Result { key, .. } if key.is_empty() => problems.push("a result with an empty id".into()),
            Step::Result { key, .. } => match open.iter().position(|(k, _)| *k == key) {
                Some(i) => {
                    open.remove(i);
                }
                None => problems.push(format!("{key}: a result with no open call (orphan, duplicate or early)")),
            },
        }
    }
    let unanswered: Vec<_> = open.iter().filter(|(k, _)| !pending.contains(&k.as_str())).collect();
    if !unanswered.is_empty() {
        problems.push(format!("calls never answered: {unanswered:?}"));
    }
    assert!(problems.is_empty(), "{wire}: tool calls and results don't pair: {problems:?}\n{body}");
}

/// The tool rounds of a serialized request, in order: `(name, arguments, result text)` per call
/// (pairing as in [`assert_tool_pairs`]; a call without a result has an empty text).
pub fn tool_round(wire: &str, body: &Value) -> Vec<(String, Value, String)> {
    let mut rounds: Vec<(String, String, Value, Option<String>)> = Vec::new(); // key, name, args, result
    for step in steps(wire, body) {
        match step {
            Step::Turn => {}
            Step::Call { key, name, args, .. } => rounds.push((key, name, args, None)),
            Step::Result { key, text } => {
                if let Some(r) = rounds.iter_mut().find(|r| r.0 == key && r.3.is_none()) {
                    r.3 = Some(text);
                }
            }
        }
    }
    rounds.into_iter().map(|(_, name, args, text)| (name, args, text.unwrap_or_default())).collect()
}
