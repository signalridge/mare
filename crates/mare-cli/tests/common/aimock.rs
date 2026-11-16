//! aimock (`@copilotkit/aimock`, MIT) as the model behaviour layer (TEST-KIT design v2,
//! `review/test-corpus/design.md`; SPEC §3.7.1 conventions). One fixture set answers on every
//! wire (Responses, Anthropic Messages, Chat Completions, Gemini); fixtures match by content.
//!
//! Three observation surfaces, each for its own kind of assertion:
//! - [`spy_requests`] / [`spied_requests`]: the final request object mare serializes (a deep
//!   copy of `opts.json` at the `mare.http.request` call). Pairing, order, duplicate ids,
//!   signatures and exact parameters are asserted here ([`assert_tool_pairs`]).
//! - [`Aimock::journal`]: aimock's *normalized* chat-shaped view — routing (which fixture
//!   answered), request counts and plain text. Not evidence for pairing or ids: aimock
//!   synthesizes a call for an orphan Responses `function_call_output` and drops Anthropic
//!   thinking signatures while normalizing.
//! - `suite/providers/golden_wire.rs`: the bytes actually sent.
//!
//! Byte/timing control and non-model endpoints stay on the in-process `MockServer`. The version
//! is pinned by `tests/aimock/package-lock.json`; missing Node.js or an uninstalled/stale
//! package fails the test with the command that fixes it — nothing skips.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use mare_host::Host;
use serde_json::{Value, json};

const FIX: &str = "aimock tests need Node.js >= 20.15 on PATH (or MARE_TEST_NODE=/path/to/node) and the pinned \
                   package: `npm ci --prefix crates/mare-cli/tests/aimock`";

/// The wires one scenario runs on: `(name, model, journal path suffix)`.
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

/// The installed CLI, checked against the lockfile so a stale `node_modules` can't run.
fn cli() -> PathBuf {
    let pinned = read_json(&dir().join("package-lock.json"))["packages"]["node_modules/@copilotkit/aimock"]["version"]
        .as_str()
        .unwrap_or_else(|| panic!("package-lock.json has no @copilotkit/aimock entry\n{FIX}"))
        .to_string();
    let pkg = dir().join("node_modules/@copilotkit/aimock");
    let installed = read_json(&pkg.join("package.json"))["version"].as_str().unwrap_or_default().to_string();
    assert_eq!(installed, pinned, "installed aimock {installed} differs from the lockfile's {pinned}\n{FIX}");
    pkg.join("dist/cli.js")
}

/// A running aimock process on a free port. End every test with [`Aimock::finish`] after the
/// host shut down; `Drop` only kills and reaps the process.
pub struct Aimock {
    pub url: String,
    child: Child,
    http: reqwest::Client,
    finished: bool,
    _fixtures: tempfile::TempDir,
}

impl Aimock {
    pub fn start() -> Self {
        // these tests stay off the network by the offline guard; refuse its live override
        assert_ne!(
            std::env::var("MARE_TEST_ALLOW_LIVE").as_deref(),
            Ok("1"),
            "aimock tests never run with MARE_TEST_ALLOW_LIVE=1 (it turns the offline guard off)"
        );
        let node = std::env::var_os("MARE_TEST_NODE").unwrap_or_else(|| "node".into());
        // fixtures come over the control API; the directory only satisfies the CLI
        let fixtures = tempfile::tempdir().unwrap();
        let mut child = Command::new(&node)
            .arg(cli())
            // the journal must hold every request of the test (default: the last 1000)
            // `misbehavior` fixtures are ignored unless enabled
            .args(["--port", "0", "--host", "127.0.0.1", "--log-level", "info", "--journal-max", "0", "--misbehavior"])
            .arg("--fixtures")
            .arg(fixtures.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {e}\n{FIX}", PathBuf::from(&node).display()));
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        // keep draining: aimock logs every request, and a full pipe would stall it
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(url) = line.split("listening on ").nth(1) {
                    let _ = tx.send(url.trim().to_string());
                }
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
        Self { url, child, http: reqwest::Client::new(), finished: false, _fixtures: fixtures }
    }

    /// mare configuration for `wire`: every built-in provider (and opencode Go) points at this
    /// server, HTTP streaming, millisecond retries, dummy keys. Pointing *all* of them here means
    /// a wrong model ref still stays local; leaving the network is the offline guard's job.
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
    pub async fn fixtures(&self, fixtures: Value) {
        let r = self.http.post(format!("{}/__aimock/fixtures", self.url)).json(&json!({ "fixtures": fixtures }));
        let r = r.send().await.unwrap();
        let status = r.status();
        let body = r.text().await.unwrap();
        assert!(status.is_success(), "aimock rejected the fixtures ({status}): {body}");
    }

    /// Every model request so far, oldest first (aimock's normalized view, see the module docs).
    pub async fn journal(&self) -> Vec<Value> {
        let r = self.http.get(format!("{}/__aimock/journal", self.url)).send().await.unwrap();
        let total: Option<usize> =
            r.headers().get("x-total-count").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
        let mut entries: Vec<Value> = r.json().await.unwrap();
        if let Some(total) = total {
            assert_eq!(entries.len(), total, "the aimock journal dropped entries");
        }
        entries.sort_by_key(|e| e["timestamp"].as_i64());
        // a body over 64 KiB is replaced by a marker (aimock journal.js capBody): content
        // assertions on it would silently look at the marker
        for e in &entries {
            assert!(e["body"]["__aimock_truncated"].is_null(), "journal body truncated by aimock: {}", e["path"]);
        }
        entries
    }

    /// The test's final check, after the host shut down: `requests` is the number of model
    /// requests mare made, counted independently of aimock (e.g. from [`spied_requests`]: the
    /// journal skips a request whose client hung up during an injected delay); the journal must
    /// hold exactly that many, each answered by a fixture (an unmatched request gets a 404 that
    /// mare may report or retry unseen). Business assertions stay in the test.
    pub async fn finish(mut self, requests: usize) -> Vec<Value> {
        self.finished = true;
        let journal = self.journal().await;
        let unmatched: Vec<String> = journal
            .iter()
            .filter(|e| e["response"]["fixture"].is_null())
            .map(|e| format!("{} {} → {}", e["method"], e["path"], e["response"]["status"]))
            .collect();
        assert!(unmatched.is_empty(), "requests no fixture answered: {unmatched:?}");
        assert_eq!(
            journal.len(),
            requests,
            "model requests: {:#?}",
            journal.iter().map(|e| &e["path"]).collect::<Vec<_>>()
        );
        journal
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

/// Record a deep copy of the JSON body of every POST mare makes through `mare.http.request`
/// (wraps and calls through). Read them with [`spied_requests`].
pub async fn spy_requests(h: &Host) {
    super::exec(
        h,
        r#"MARE_SPY = {}
           local orig = mare.http.request
           mare.http.request = function(o)
             if type(o) == "table" and o.method == "POST" and o.json ~= nil then
               MARE_SPY[#MARE_SPY + 1] = mare.json.encode({ url = o.url, json = o.json })
             end
             return orig(o)
           end"#,
    )
    .await;
}

/// The requests recorded by [`spy_requests`], oldest first: `{ url, json }`.
pub async fn spied_requests(h: &Host) -> Vec<Value> {
    let raw: Vec<String> = super::eval(h, "return MARE_SPY").await;
    raw.iter().map(|s| serde_json::from_str(s).unwrap()).collect()
}

/// Every tool call in a serialized request has exactly one result and every result exactly one
/// call (Codex `validate_request_body_invariants`, core/tests/common/responses.rs:1645, which
/// compares id sets; this also counts). `allow` names call ids a test leaves unpaired on purpose.
pub fn assert_tool_pairs(wire: &str, body: &Value, allow: &[&str]) {
    let (mut calls, mut results) = (Vec::<String>::new(), Vec::<String>::new());
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    match wire {
        "responses" => {
            for item in body["input"].as_array().into_iter().flatten() {
                match item["type"].as_str() {
                    Some("function_call" | "custom_tool_call") => calls.push(s(&item["call_id"])),
                    Some("function_call_output" | "custom_tool_call_output") => results.push(s(&item["call_id"])),
                    _ => {}
                }
            }
        }
        "anthropic" => {
            for m in body["messages"].as_array().into_iter().flatten() {
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("tool_use") => calls.push(s(&b["id"])),
                        Some("tool_result") => results.push(s(&b["tool_use_id"])),
                        _ => {}
                    }
                }
            }
        }
        "compat" => {
            for m in body["messages"].as_array().into_iter().flatten() {
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    calls.push(s(&c["id"]));
                }
                if m["role"] == "tool" {
                    results.push(s(&m["tool_call_id"]));
                }
            }
        }
        "gemini" => {
            // ids are optional on this wire: pair by id when given, else by function name
            let key = |p: &Value| match p["id"].as_str() {
                Some(id) if !id.is_empty() => id.to_string(),
                _ => format!("name:{}", s(&p["name"])),
            };
            for c in body["contents"].as_array().into_iter().flatten() {
                for p in c["parts"].as_array().into_iter().flatten() {
                    if p.get("functionCall").is_some() {
                        calls.push(key(&p["functionCall"]));
                    }
                    if p.get("functionResponse").is_some() {
                        results.push(key(&p["functionResponse"]));
                    }
                }
            }
        }
        other => panic!("assert_tool_pairs: no pairing rule for wire {other}"),
    }
    let count = |v: &[String], id: &str| v.iter().filter(|x| *x == id).count();
    let mut problems = Vec::new();
    for id in calls.iter().chain(results.iter()) {
        if id.is_empty() {
            problems.push("an empty call id".to_string());
        } else if !allow.contains(&id.as_str()) && (count(&calls, id) != 1 || count(&results, id) != 1) {
            problems.push(format!("{id}: {} call(s), {} result(s)", count(&calls, id), count(&results, id)));
        }
    }
    problems.dedup();
    assert!(problems.is_empty(), "{wire}: tool calls and results don't pair: {problems:?}\n{body}");
}
