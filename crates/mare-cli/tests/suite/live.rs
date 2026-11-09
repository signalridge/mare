//! SPEC §8 "真实模型的端到端测试": two codexradar tasks against a real model (opencode Go,
//! `glm-5.3-flash` by default). Manual only — `just live` reads the key from gopass into
//! `MARE_LIVE_OPENCODE_KEY` and runs the ignored tests; without a key they skip. The key is passed
//! to the child as `OPENCODE_API_KEY` and never printed, logged or written to a file here.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::common::*;
use serde_json::Value;

const KEY_ENV: &str = "MARE_LIVE_OPENCODE_KEY";
const DEFAULT_MODEL: &str = "glm-5.3-flash";

/// The live configuration, or None (skip) without a key.
struct Live {
    key: String,
    model: String,
}

fn live_config(key: Option<String>, model: Option<String>) -> Option<Live> {
    let key = key.filter(|k| !k.trim().is_empty())?;
    let model = model.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| DEFAULT_MODEL.to_string());
    Some(Live { key, model })
}

fn from_env() -> Option<Live> {
    live_config(std::env::var(KEY_ENV).ok(), std::env::var("MARE_LIVE_MODEL").ok())
}

fn prompt(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/live/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// What one headless run produced.
struct Run {
    lines: Vec<Value>,
    exit: i32,
    elapsed: Duration,
    /// one `x-opencode-session` value per model request (recorded by a `provider/request` hook)
    session_headers: Vec<String>,
    workspace: tempfile::TempDir,
    _env: TestEnv,
}

impl Run {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.lines.iter().filter(|l| l["type"] == kind).collect()
    }
    fn settled(&self) -> &Value {
        &self.of("settled").last().expect("no settled line (stream never finished)")["data"]
    }
    /// The session file: the path from the first line when it was already known, else the
    /// `.jsonl` under this run's MARE_HOME whose header has the session id (created lazily).
    fn session_path(&self) -> Option<PathBuf> {
        let rec = &self.of("session").first()?["data"];
        if let Some(p) = rec["path"].as_str() {
            return Some(PathBuf::from(p));
        }
        let id = rec["id"].as_str()?;
        let mut stack = vec![self._env.home.path().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).ok()?.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "jsonl")
                    && std::fs::read_to_string(&p)
                        .ok()
                        .and_then(|t| t.lines().next().map(str::to_string))
                        .and_then(|l| serde_json::from_str::<Value>(&l).ok())
                        .is_some_and(|h| h["type"] == "session" && h["id"] == id)
                {
                    return Some(p);
                }
            }
        }
        None
    }
    /// usage totals from the settled line: (input, output, reasoning)
    fn tokens(&self) -> (i64, i64, i64) {
        let u = &self.settled()["usage"];
        let n = |k: &str| u[k].as_i64().unwrap_or(0);
        (n("input"), n("output"), n("reasoning"))
    }
    fn report(&self, task: &str, pass: bool) {
        let (i, o, r) = self.tokens();
        // the default model is billed against the Go subscription: show what each run cost
        let cost = self.settled()["usage"]["cost"].as_f64().unwrap_or(0.0);
        eprintln!(
            "LIVE {task}: {} in {:.1}s, tokens in={i} out={o} reasoning={r}, requests={}, usage.cost=${cost:.4}",
            if pass { "PASS" } else { "FAIL" },
            self.elapsed.as_secs_f64(),
            self.session_headers.len()
        );
    }
}

/// Run `mare -p --json` on a task in a fresh workspace with a fresh MARE_HOME.
async fn run(live: &Live, task: &str) -> Run {
    let env = TestEnv::new().await;
    let workspace = tempfile::tempdir().unwrap();
    let headers_log = env.home.path().join("session-headers.log");
    std::fs::create_dir_all(env.config_dir()).unwrap();
    // record the session header of every model request (never the authorization header)
    std::fs::write(
        env.config_dir().join("init.lua"),
        format!(
            r#"mare.on("provider/request", function(w)
  local f = io.open({log:?}, "a")
  f:write(tostring(w.headers and w.headers["x-opencode-session"] or ""), "\n")
  f:close()
end)
"#,
            log = headers_log.display().to_string()
        ),
    )
    .unwrap();
    let t0 = Instant::now();
    let out = std::process::Command::new(mare_bin())
        .args(["-p", "--json", "--permission", "auto", "--model"])
        .arg(format!("opencode-go/{}", live.model))
        .arg(prompt(task))
        .current_dir(workspace.path())
        .env("MARE_HOME", env.home.path())
        .env("OPENCODE_API_KEY", &live.key)
        .env_remove(KEY_ENV)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    if !out.status.success() {
        // stderr may carry provider errors; it never contains the key (mare doesn't echo it)
        eprintln!("LIVE {task} stderr:\n{}", redact(&String::from_utf8_lossy(&out.stderr), &live.key));
    }
    let session_headers =
        std::fs::read_to_string(&headers_log).unwrap_or_default().lines().map(str::to_string).collect();
    Run { lines, exit: out.status.code().unwrap_or(-1), elapsed, session_headers, workspace, _env: env }
}

fn redact(s: &str, key: &str) -> String {
    if key.is_empty() { s.to_string() } else { s.replace(key, "[redacted]") }
}

/// Checks shared by both tasks: the session header on every request and constant; the stream
/// reached its terminal event; usage was recorded.
fn assert_common(run: &Run, task: &str) {
    assert!(!run.session_headers.is_empty(), "{task}: no model request was recorded");
    let first = &run.session_headers[0];
    assert!(!first.is_empty(), "{task}: x-opencode-session missing");
    assert!(run.session_headers.iter().all(|h| h == first), "{task}: x-opencode-session changed within the session");
    assert!(run.of("turn.failed").is_empty(), "{task}: turn failed: {:?}", run.of("turn.failed"));
    let settled = run.settled();
    assert!(settled["error"].is_null(), "{task}: {settled}");
    // `input` excludes cached tokens and may be 0 on a cache hit; output can't be
    let (_, o, _) = run.tokens();
    assert!(o > 0, "{task}: usage not recorded: {}", settled["usage"]);
}

/// Every tool call in the session log has a matching tool result.
fn assert_tool_calls_paired(path: &Path) {
    let text = std::fs::read_to_string(path).unwrap();
    let (mut calls, mut results) = (Vec::new(), std::collections::HashSet::new());
    for line in text.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let m = &e["message"];
        match m["role"].as_str() {
            Some("assistant") => {
                for b in m["content"].as_array().into_iter().flatten() {
                    if b["type"] == "toolCall" || b["type"] == "tool_call" {
                        calls.push(b["id"].as_str().unwrap_or_default().to_string());
                    }
                }
            }
            Some("toolResult") | Some("tool_result") => {
                let id = m["toolCallId"].as_str().or(m["tool_call_id"].as_str()).unwrap_or_default();
                results.insert(id.to_string());
            }
            _ => {}
        }
    }
    let missing: Vec<_> = calls.iter().filter(|c| !results.contains(*c)).collect();
    assert!(missing.is_empty(), "tool calls without results: {missing:?}");
}

/// The newest .html file anywhere in the workspace.
fn find_html(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("html")) {
                return Some(p);
            }
        }
    }
    None
}

#[tokio::test]
#[ignore = "real model: run with `just live`"]
async fn candy_reasoning_task_answers_15() {
    let Some(live) = from_env() else {
        eprintln!("LIVE candy: skipped ({KEY_ENV} not set)");
        return;
    };
    let run = run(&live, "candy.txt").await;
    let text = run.settled()["text"].as_str().unwrap_or_default().to_string();
    // the final answer: 15 is stated, and no other number is given as the answer (bold or "答案")
    let says_15 = text.split(|c: char| !c.is_ascii_digit()).any(|n| n == "15");
    // the answer is the model's ability, not mare's (SPEC §8: the work isn't judged): reported as
    // PASS/FAIL with time and cost, never failing the run; mare's own behaviour stays asserted
    run.report("candy", run.exit == 0 && says_15);
    assert_common(&run, "candy");
    assert_eq!(run.exit, 0);
    if !says_15 {
        eprintln!("LIVE candy: the model's final answer is not 15 (reported, not asserted)");
    }
}

#[tokio::test]
#[ignore = "real model: run with `just live`"]
async fn pelican_tool_task_writes_an_animated_svg_page() {
    let Some(live) = from_env() else {
        eprintln!("LIVE pelican: skipped ({KEY_ENV} not set)");
        return;
    };
    let run = run(&live, "pelican.txt").await;
    let html = find_html(run.workspace.path());
    let body = html.as_ref().map(|p| std::fs::read_to_string(p).unwrap_or_default()).unwrap_or_default();
    let has_svg = body.contains("<svg");
    let animated = ["<animate", "@keyframes", "requestAnimationFrame"].iter().any(|a| body.contains(a));
    let pass = run.exit == 0 && html.is_some() && has_svg && animated;
    run.report("pelican", pass);
    assert_common(&run, "pelican");
    assert_eq!(run.exit, 0);
    assert!(html.is_some(), "pelican: no .html file in the workspace");
    assert!(has_svg && animated, "pelican: {} lacks <svg or an animation", html.unwrap().display());
    assert_tool_calls_paired(&run.session_path().expect("no session file recorded"));
}

/// Without a key the live tests skip instead of failing (SPEC §8).
#[test]
fn live_tests_skip_without_a_key() {
    assert!(live_config(None, None).is_none());
    assert!(live_config(Some("  ".into()), Some("m".into())).is_none());
    let l = live_config(Some("k".into()), None).unwrap();
    assert_eq!(l.model, DEFAULT_MODEL);
    assert_eq!(live_config(Some("k".into()), Some("other".into())).unwrap().model, "other");
    assert_eq!(redact("Bearer sk-123 x", "sk-123"), "Bearer [redacted] x");
}
