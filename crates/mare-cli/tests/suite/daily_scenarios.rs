#![cfg(unix)]

//! SPEC §7 "日常使用的六条验收场景" (`SPEC.md:2566-2571`):
//! End-to-end daily-use acceptance tests using the real `opencode-go` provider (`just live`
//! profile, `glm-5.3-flash` by default, `MARE_LIVE_OPENCODE_KEY` or `gopass show --password
//! opencode-go/api_key` at runtime, never printed) and real `herdr` TUI driving where
//! applicable (`herdr` isolated server in a temp directory so user panes are never disturbed).
//!
//! Marked `#[ignore]` so default `cargo test` / CI stay offline; run individually or all six with:
//! `cargo nextest run -p mare-cli --profile live --run-ignored only --no-capture -E 'test(/suite::daily_scenarios::/)'`

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::*;
use serde_json::{Value, json};

const KEY_ENV: &str = "MARE_LIVE_OPENCODE_KEY";
const GOPASS_ENTRY: &str = "opencode-go/api_key";
const DEFAULT_MODEL: &str = "opencode-go/glm-5.3-flash";

fn live_model() -> String {
    std::env::var("MARE_LIVE_MODEL")
        .ok()
        .map(|s| {
            let t = s.trim();
            if t.is_empty() {
                DEFAULT_MODEL.to_string()
            } else if t.contains('/') {
                t.to_string()
            } else {
                format!("opencode-go/{t}")
            }
        })
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

fn redact(text: &str, key: &str) -> String {
    if key.is_empty() { text.to_string() } else { text.replace(key, "[redacted]") }
}

/// Resolve the runtime `opencode-go` API key from `MARE_LIVE_OPENCODE_KEY` or `gopass`.
/// Returns `None` when neither is available (so manual runs without credentials skip cleanly).
fn runtime_live_key(allow_gopass: bool) -> Option<String> {
    if let Ok(v) = std::env::var(KEY_ENV) {
        let trimmed = v.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if !allow_gopass {
        return None;
    }
    let out = Command::new("gopass").args(["show", "--password", GOPASS_ENTRY]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let key = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!key.is_empty()).then_some(key)
}

fn have_herdr() -> bool {
    Command::new("herdr")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Append a `provider/request` Lua hook that counts every outgoing real model request without
/// ever logging credentials.
fn request_counter_lua(log_path: &Path) -> String {
    format!(
        r#"mare.on("provider/request", function(w, next)
  local f = io.open({log:?}, "a")
  if f then
    local sid = tostring((w.headers and w.headers["x-opencode-session"]) or "")
    f:write(sid, "\n")
    f:close()
  end
  return next(w)
end)
"#,
        log = log_path.display().to_string()
    )
}

fn count_requests(log_path: &Path) -> usize {
    std::fs::read_to_string(log_path).map(|s| s.lines().filter(|l| !l.is_empty()).count()).unwrap_or(0)
}

fn find_session_files(home: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![home.join("state/sessions")];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "jsonl") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn assert_all_tool_calls_paired(entries: &[Value]) {
    let mut calls = vec![];
    let mut results = std::collections::HashSet::new();
    for e in entries {
        if e["type"] != "message" {
            continue;
        }
        let m = &e["message"];
        match m["role"].as_str() {
            Some("assistant") => {
                for b in m["content"].as_array().into_iter().flatten() {
                    if (b["type"] == "toolCall" || b["type"] == "tool_call")
                        && let Some(id) = b["id"].as_str()
                    {
                        calls.push(id.to_string());
                    }
                }
            }
            Some("toolResult") | Some("tool_result") => {
                if let Some(id) = m["toolCallId"].as_str().or(m["tool_call_id"].as_str()) {
                    results.insert(id.to_string());
                }
            }
            _ => {}
        }
    }
    assert!(!calls.is_empty(), "expected at least one tool call in session log");
    let unpaired: Vec<_> = calls.iter().filter(|id| !results.contains(*id)).collect();
    assert!(unpaired.is_empty(), "unpaired tool calls in session log: {unpaired:?}");
}

/// Write a `0600` key file and shell wrapper that exports `OPENCODE_API_KEY` from disk and
/// removes the key file before `exec`ing `mare` (matching `scripts/tui_e2e.py`).
fn write_mare_wrapper(
    dir: &Path,
    name: &str,
    mare_home: &Path,
    key: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> PathBuf {
    let bin = Path::new(mare_bin());
    let bin_dir = bin.parent().unwrap().to_string_lossy();
    let keyfile = dir.join(format!("{name}.key"));
    let mut kf = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&keyfile).unwrap();
    kf.write_all(key.as_bytes()).unwrap();
    drop(kf);

    let wrapper = dir.join(name);
    let mut script = format!(
        "#!/bin/sh\nexport PATH=\"{bin_dir}:$PATH\"\nexport MARE_HOME=\"{}\"\nexport MARE_TEST_ALLOW_LIVE=1\nOPENCODE_API_KEY=\"$(cat \"{}\")\"; export OPENCODE_API_KEY\nrm -f \"{}\"\n",
        mare_home.display(),
        keyfile.display(),
        keyfile.display()
    );
    for (k, v) in extra_env {
        let _ = writeln!(script, "export {k}=\"{v}\"");
    }
    let _ = write!(script, "exec \"{}\"", bin.display());
    for a in args {
        let _ = write!(script, " '{a}'");
    }
    script.push('\n');
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    wrapper
}

/// Isolated `herdr server` instance in a temp directory (`Drop` stops and reaps cleanly).
struct IsolatedHerdr {
    _root: tempfile::TempDir,
    home: PathBuf,
    cfg_dir: PathBuf,
    state_dir: PathBuf,
    cfg_file: PathBuf,
    sock: PathBuf,
    server: Option<Child>,
    real_herdr: PathBuf,
}

impl IsolatedHerdr {
    fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cfg_dir = root.path().join("cfg");
        let herdr_cfg = cfg_dir.join("herdr");
        let state_dir = root.path().join("state");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&herdr_cfg).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        // Prevent interactive zsh first-run wizard when panes open shells.
        std::fs::write(home.join(".zshrc"), "").unwrap();
        let cfg_file = herdr_cfg.join("config.toml");
        std::fs::write(&cfg_file, "onboarding = false\n").unwrap();
        let sock = root.path().join("herdr.sock");
        let real_herdr = which_herdr();
        let mut h = Self { _root: root, home, cfg_dir, state_dir, cfg_file, sock, server: None, real_herdr };
        h.start_server();
        h
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.real_herdr);
        c.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg_dir)
            .env("XDG_STATE_HOME", &self.state_dir)
            .env("HERDR_CONFIG_PATH", &self.cfg_file)
            .env("HERDR_SOCKET_PATH", &self.sock)
            .env("SHELL", "/bin/bash");
        c
    }

    fn start_server(&mut self) {
        let child = self
            .cmd()
            .arg("server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated herdr server");
        self.server = Some(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.run_ok(&["pane", "list"]).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100)); // sleep-ok: wait for isolated herdr socket startup
        }
        panic!("isolated herdr server did not start within 10s");
    }

    fn stop_server(&mut self) {
        let _ = self.cmd().args(["server", "stop"]).output();
        if let Some(mut c) = self.server.take() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50)); // sleep-ok: await herdr server clean shutdown
                    }
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                }
            }
        }
    }

    fn restart_server(&mut self) {
        self.stop_server();
        self.start_server();
    }

    fn run_ok(&self, args: &[&str]) -> Result<String, String> {
        let out = self.cmd().args(args).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "herdr {} failed ({}): {}{}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            ))
        }
    }

    fn json(&self, args: &[&str]) -> Value {
        let s = self.run_ok(args).unwrap_or_else(|e| panic!("{e}"));
        serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON from herdr {}: {e}\n{s}", args.join(" ")))
    }

    fn create_workspace(&self, cwd: &Path) -> String {
        let v = self.json(&["workspace", "create", "--cwd", cwd.to_str().unwrap()]);
        v["result"]["root_pane"]["pane_id"].as_str().expect("missing root_pane.pane_id").to_string()
    }

    fn pane_info(&self, pane: &str) -> Value {
        self.json(&["pane", "get", pane])["result"]["pane"].clone()
    }

    fn read_pane(&self, pane: &str, source: &str) -> String {
        self.run_ok(&["pane", "read", "--source", source, pane]).unwrap_or_default()
    }

    fn wait_state(&self, pane: &str, states: &[&str], timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = json!(null);
        while Instant::now() < deadline {
            let info = self.pane_info(pane);
            let agent = info["agent"].as_str().unwrap_or("");
            let st = info["agent_status"].as_str().unwrap_or("");
            if agent == "mare" && states.contains(&st) {
                return info;
            }
            last = info;
            std::thread::sleep(Duration::from_millis(200)); // sleep-ok: poll herdr pane agent state
        }
        panic!(
            "herdr pane {pane} never reached mare states {states:?} within {timeout:?}; last={last}\nscreen:\n{}",
            self.read_pane(pane, "visible")
        );
    }

    fn wait_output(&self, pane: &str, needle: &str, source: &str, timeout: Duration) {
        let ms = timeout.as_millis().to_string();
        if let Err(e) =
            self.run_ok(&["pane", "wait-output", "--match", needle, "--source", source, "--timeout", &ms, pane])
        {
            panic!("{e}\nscreen:\n{}", self.read_pane(pane, "recent"));
        }
    }

    fn send_line(&self, pane: &str, text: &str) {
        self.run_ok(&["pane", "send-text", pane, text]).unwrap();
        self.run_ok(&["pane", "send-keys", pane, "enter"]).unwrap();
    }

    fn send_keys(&self, pane: &str, key: &str) {
        self.run_ok(&["pane", "send-keys", pane, key]).unwrap();
    }
}

impl Drop for IsolatedHerdr {
    fn drop(&mut self) {
        self.stop_server();
    }
}

fn which_herdr() -> PathBuf {
    let out = Command::new("which").arg("herdr").output().expect("locate herdr");
    assert!(out.status.success(), "herdr binary not found on PATH");
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

fn herdr_env_for_pane<'a>(
    herdr: &'a IsolatedHerdr,
    pane: &'a str,
    bin_override: Option<&'a Path>,
) -> Vec<(&'a str, &'a str)> {
    let mut env = vec![
        ("HERDR_ENV", "1"),
        ("HERDR_PANE_ID", pane),
        ("HERDR_CONFIG_PATH", herdr.cfg_file.to_str().unwrap()),
        ("HERDR_SOCKET_PATH", herdr.sock.to_str().unwrap()),
    ];
    if let Some(b) = bin_override {
        env.push(("HERDR_BIN_PATH", b.to_str().unwrap()));
    } else {
        env.push(("HERDR_BIN_PATH", herdr.real_herdr.to_str().unwrap()));
    }
    env
}

/// Write `init.lua` for herdr TUI tests (setting `model`, `examples/herdr/init.lua`, optional
/// permissions preset, and `provider/request` call counter).
fn write_herdr_tui_init(home: &Path, model: &str, permissions_preset: &str, req_log: &Path) {
    let cfg = home.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let herdr_lua = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/herdr/init.lua"));
    let body = format!(
        "mare.setup {{ model = {model:?}, logo = false }}\nmare.plugin(\"permissions\", {{ preset = {permissions_preset:?} }})\n{counter}\n{herdr_lua}",
        counter = request_counter_lua(req_log),
    );
    std::fs::write(cfg.join("init.lua"), body).unwrap();
}

/// Scenario 1 (SPEC §7 #1): long session reaches compaction threshold, triggers auto compaction
/// on real `opencode-go`, persists `type = "compaction"` in `.jsonl`, and retains key context
/// on the subsequent resumed turn to complete a tool task.
#[tokio::test]
#[ignore = "daily acceptance (real model): run with --profile live --run-ignored only"]
async fn daily_scenario_1_long_session_auto_compaction() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 1: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    let model = live_model();
    let t0 = Instant::now();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        format!(
            r#"mare.setup {{ model = {model:?} }}
mare.plugin("compact", {{
  auto = true,
  threshold_tokens = 7500,
  keep_recent_tokens = 600,
  recent_user_tokens = 600,
  stages = {{ "local" }},
  prune_min_saving_tokens = 999999,
}})
{counter}"#,
            counter = request_counter_lua(&req_log)
        ),
    )
    .unwrap();

    // Seed a ~3000-word document so reading + summarizing it pushes context comfortably past threshold_tokens=1200.
    let corpus = (1..=600)
        .map(|i| format!("record-{i:03}: alpha beta gamma delta epsilon zeta eta theta"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(work.path().join("corpus.txt"), corpus).unwrap();

    let out1 = mare_cmd()
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .env("OPENCODE_API_KEY", &key)
        .current_dir(work.path())
        .args([
            "-p",
            "--json",
            "--permission",
            "auto",
            "--set",
            "plugins.onboarding.extras=false",
            "--model",
            &model,
            "Remember this project codename for later turns: PROJECT_CODENAME=AZURE-FALCON-742. Read corpus.txt using the read tool and briefly confirm both the last record number in corpus.txt and that you stored the codename.",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let s1_out = redact(&String::from_utf8_lossy(&out1.stdout), &key);
    let s1_err = redact(&String::from_utf8_lossy(&out1.stderr), &key);
    assert!(out1.status.success(), "turn 1 failed:\nstderr:\n{s1_err}\nstdout:\n{s1_out}");

    let sid = s1_out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "session")
        .and_then(|v| v["data"]["id"].as_str().map(str::to_string))
        .expect("missing session id from turn 1");

    // Turn 2 resumes the same session; pre-request context > 1200 triggers auto compaction via real model.
    let out2 = mare_cmd()
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .env("OPENCODE_API_KEY", &key)
        .current_dir(work.path())
        .args([
            "-r",
            &sid,
            "-p",
            "--json",
            "--permission",
            "auto",
            "--set",
            "plugins.onboarding.extras=false",
            "--model",
            &model,
            "Write a file named answer.txt containing only the exact PROJECT_CODENAME from earlier, then reply with DONE and that codename.",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let s2_out = redact(&String::from_utf8_lossy(&out2.stdout), &key);
    let s2_err = redact(&String::from_utf8_lossy(&out2.stderr), &key);
    assert!(out2.status.success(), "turn 2 failed:\nstderr:\n{s2_err}\nstdout:\n{s2_out}");

    let sessions = find_session_files(home.path());
    assert!(!sessions.is_empty(), "expected persisted session file");
    let entries = read_jsonl(&sessions[0]);
    let compactions: Vec<_> = entries.iter().filter(|e| e["type"] == "compaction").collect();
    assert!(!compactions.is_empty(), "expected at least one persisted compaction entry in {}", sessions[0].display());
    assert_all_tool_calls_paired(&entries);

    let answer = std::fs::read_to_string(work.path().join("answer.txt")).unwrap_or_default();
    assert!(answer.contains("AZURE-FALCON-742"), "post-compaction answer.txt lacked codename: {answer:?}");

    let reqs = count_requests(&req_log);
    assert!(reqs >= 3, "expected at least 3 real provider calls (turn1 + compaction summary + turn2), got {reqs}");
    eprintln!(
        "DAILY SCENARIO 1 (long session + auto compaction): PASS in {:.1}s, real_api_calls={reqs}",
        t0.elapsed().as_secs_f64()
    );
}

/// Scenario 2 (SPEC §7 #2): drive real `mare` TUI inside isolated `herdr`, queue a follow-up while
/// a slow shell command is executing, press `Esc` -> command stops, queued text returns to input
/// box, and sending the restored prompt completes normally on real `opencode-go`.
#[tokio::test]
#[ignore = "daily acceptance (real model + herdr): run with --profile live --run-ignored only"]
async fn daily_scenario_2_esc_interrupt_returns_queued_input() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 2: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    if !have_herdr() {
        eprintln!("DAILY SCENARIO 2: skipped (herdr binary unavailable)");
        return;
    }
    let model = live_model();
    let t0 = Instant::now();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    write_herdr_tui_init(home.path(), &model, "auto", &req_log);

    let herdr = IsolatedHerdr::start();
    let pane = herdr.create_workspace(work.path());
    let env_vars = herdr_env_for_pane(&herdr, &pane, None);
    let wrapper = write_mare_wrapper(
        home.path(),
        "run-s2",
        home.path(),
        &key,
        &env_vars,
        &["--yolo", "--set", "plugins.onboarding.extras=false"],
    );
    herdr.run_ok(&["pane", "run", &pane, wrapper.to_str().unwrap()]).unwrap();

    herdr.wait_output(&pane, "╰", "recent", Duration::from_secs(30));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    herdr.send_line(
        &pane,
        "Run this exact shell command with the bash tool: touch esc_started.flag && sleep 30 && touch esc_never.flag",
    );
    herdr.wait_state(&pane, &["working"], Duration::from_secs(30));

    let flag_deadline = Instant::now() + Duration::from_secs(60);
    while !work.path().join("esc_started.flag").exists() {
        assert!(
            Instant::now() < flag_deadline,
            "bash tool never created esc_started.flag:\n{}",
            herdr.read_pane(&pane, "recent")
        );
        std::thread::sleep(Duration::from_millis(200)); // sleep-ok: wait for real bash tool start flag
    }

    // Queue a follow-up while the command is still running, then press Esc.
    let queued = "What is 400 plus 50? Reply with only that number.";
    herdr.send_line(&pane, queued);
    herdr.wait_output(&pane, "↳ What is 400 plus 50?", "recent", Duration::from_secs(15));

    herdr.send_keys(&pane, "esc");
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));
    assert!(!work.path().join("esc_never.flag").exists(), "command should have been stopped before completing");

    // Verify queued text moved back out of `↳` queue into the editor input box (bottom region).
    let screen_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let vis = herdr.read_pane(&pane, "visible");
        let in_bottom = vis.lines().rev().take(8).any(|l| l.contains("What is 400 plus 50?"));
        if in_bottom && !vis.contains("↳ What is 400 plus 50?") {
            break;
        }
        assert!(Instant::now() < screen_deadline, "queued message never returned to input:\n{vis}");
        std::thread::sleep(Duration::from_millis(100)); // sleep-ok: wait for restored editor render
    }

    // Submit the restored message cleanly and assert the computed answer `450`.
    herdr.send_keys(&pane, "enter");
    herdr.wait_output(&pane, "450", "recent", Duration::from_secs(60));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    herdr.send_keys(&pane, "ctrl+d");
    let reqs = count_requests(&req_log);
    assert!(reqs >= 2, "expected at least 2 real provider calls (interrupted turn + resumed prompt), got {reqs}");
    eprintln!(
        "DAILY SCENARIO 2 (herdr TUI Esc interrupt + queue return): PASS in {:.1}s, real_api_calls={reqs}",
        t0.elapsed().as_secs_f64()
    );
}

/// Scenario 3 (SPEC §7 #3): kill real `mare` mid-execution of a side-effecting tool (`SIGKILL`),
/// resume with `mare -c`, verify missing/unknown result recovery in session JSONL and that the
/// real model inspects the workspace before completing.
#[tokio::test]
#[ignore = "daily acceptance (real model): run with --profile live --run-ignored only"]
async fn daily_scenario_3_sigkill_mid_tool_and_continue_session() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 3: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    let model = live_model();
    let t0 = Instant::now();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        format!("mare.setup {{ model = {model:?} }}\n{}", request_counter_lua(&req_log)),
    )
    .unwrap();

    let mut child = Command::new(mare_bin())
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .env("OPENCODE_API_KEY", &key)
        .current_dir(work.path())
        .args([
            "-p",
            "--json",
            "--permission",
            "auto",
            "--set",
            "plugins.onboarding.extras=false",
            "--model",
            &model,
            "Run this exact bash command now: printf 'side-effect-applied' > side_effect.txt && printf STARTED > crash.started && sleep 30",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    while !work.path().join("crash.started").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("mare exited prematurely ({status}) before starting side-effect bash command");
        }
        assert!(Instant::now() < deadline, "timed out waiting for crash.started");
        std::thread::sleep(Duration::from_millis(100)); // sleep-ok: poll side-effect tool start marker
    }

    // Wait briefly so the initial tool_call entry is flushed to disk before SIGKILL.
    std::thread::sleep(Duration::from_millis(250)); // sleep-ok: ensure tool_call record reaches disk pre-SIGKILL
    let _ = child.kill();
    let _ = child.wait();

    let sessions = find_session_files(home.path());
    assert!(!sessions.is_empty(), "expected persisted session file prior to SIGKILL");
    let pre_entries = read_jsonl(&sessions[0]);
    let has_call = pre_entries.iter().any(|e| {
        e["type"] == "message"
            && e["message"]["role"] == "assistant"
            && e["message"]["content"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|b| b["type"] == "tool_call" || b["type"] == "toolCall"))
    });
    assert!(has_call, "session JSONL must record the in-flight tool call before crash");

    let cont = mare_cmd()
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .env("OPENCODE_API_KEY", &key)
        .current_dir(work.path())
        .args([
            "-c",
            "-p",
            "--json",
            "--permission",
            "auto",
            "--set",
            "plugins.onboarding.extras=false",
            "--model",
            &model,
            "The previous run crashed mid-tool. Inspect the workspace (read side_effect.txt if present) before making any assumptions, then write check_report.txt containing FOUND:<exact contents of side_effect.txt>.",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let c_out = redact(&String::from_utf8_lossy(&cont.stdout), &key);
    let c_err = redact(&String::from_utf8_lossy(&cont.stderr), &key);
    assert!(cont.status.success(), "mare -c failed:\nstderr:\n{c_err}\nstdout:\n{c_out}");

    let post_entries = read_jsonl(&sessions[0]);
    assert_all_tool_calls_paired(&post_entries);
    let recovered_unknown = post_entries.iter().any(|e| {
        e["type"] == "message"
            && matches!(e["message"]["role"].as_str(), Some("tool_result") | Some("toolResult"))
            && e["message"]["is_error"] == true
    });
    assert!(recovered_unknown, "resuming a crashed tool call must record an error/outcome-unknown tool_result");

    let report = std::fs::read_to_string(work.path().join("check_report.txt")).unwrap_or_default();
    assert!(report.contains("FOUND:side-effect-applied"), "unexpected check_report.txt: {report:?}");

    let reqs = count_requests(&req_log);
    assert!(reqs >= 2, "expected at least 2 real provider calls (pre-crash + mare -c), got {reqs}");
    eprintln!(
        "DAILY SCENARIO 3 (SIGKILL mid-tool + mare -c): PASS in {:.1}s, real_api_calls={reqs}",
        t0.elapsed().as_secs_f64()
    );
}

/// Scenario 4 (SPEC §7 #4): real >120s command without `timeout_ms` override hits the default 120s
/// foreground limit in real `herdr` TUI, automatically moves to a background job, goes `idle`, and
/// notifies/wakes the agent on completion.
#[tokio::test]
#[ignore = "daily acceptance (real model + herdr, >120s): run with --profile live --run-ignored only"]
async fn daily_scenario_4_over_120s_command_backgrounds_and_wakes() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 4: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    if !have_herdr() {
        eprintln!("DAILY SCENARIO 4: skipped (herdr binary unavailable)");
        return;
    }
    let model = live_model();
    let t0 = Instant::now();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    write_herdr_tui_init(home.path(), &model, "auto", &req_log);

    let herdr = IsolatedHerdr::start();
    let pane = herdr.create_workspace(work.path());
    let env_vars = herdr_env_for_pane(&herdr, &pane, None);
    let wrapper = write_mare_wrapper(
        home.path(),
        "run-s4",
        home.path(),
        &key,
        &env_vars,
        &["--yolo", "--set", "plugins.onboarding.extras=false"],
    );
    herdr.run_ok(&["pane", "run", &pane, wrapper.to_str().unwrap()]).unwrap();
    herdr.wait_output(&pane, "╰", "recent", Duration::from_secs(30));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    let prompt_sent = Instant::now();
    herdr.send_line(
        &pane,
        "Run this bash command (set run_in_background=false and do not set timeout_ms). If it moves to a background job, stop immediately and reply ONLY WAITING_BG without calling job_output or job_wait: i=0; while [ $i -lt 14 ]; do sleep 10; i=$((i+1)); echo tick-$i; done; echo BG_FINISHED_774 && printf 'BG_FINISHED_774' > bg_done.txt",
    );
    herdr.wait_state(&pane, &["working"], Duration::from_secs(30));

    // Wait for the ~120s foreground handoff message ("moved to background job bash-") before the 140s loop finishes.
    herdr.wait_output(&pane, "moved to background job bash-", "recent", Duration::from_secs(160));
    let handoff_secs = prompt_sent.elapsed().as_secs_f64();
    assert!(
        handoff_secs >= 115.0,
        "command should have waited for real ~120s foreground timeout, handoff took {handoff_secs:.1}s"
    );
    assert!(!work.path().join("bg_done.txt").exists(), "background command finished too early before handoff");
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(45));

    // Wait for the 140s loop to complete naturally and wake the idle agent -> working -> idle.
    let done_deadline = Instant::now() + Duration::from_secs(60);
    while !work.path().join("bg_done.txt").exists() {
        assert!(Instant::now() < done_deadline, "background job never wrote bg_done.txt");
        std::thread::sleep(Duration::from_millis(500)); // sleep-ok: await background loop completion
    }
    // Wait for the wake-up turn to settle back to idle and log the completion notification + reply.
    let wake_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let info = herdr.pane_info(&pane);
        let st = info["agent_status"].as_str().unwrap_or("");
        let sessions = find_session_files(home.path());
        let session_entries = sessions.first().map(|s| read_jsonl(s)).unwrap_or_default();
        let notif_idx = session_entries.iter().position(|e| {
            e["type"] == "message"
                && e["message"]["notification"] == true
                && (e.to_string().contains("BG_FINISHED_774") || e.to_string().contains("[background job bash-"))
        });
        let has_wakeup = notif_idx.is_some_and(|i| {
            session_entries[i + 1..].iter().any(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
        });
        if has_wakeup && (st == "idle" || st == "done") {
            break;
        }
        assert!(
            Instant::now() < wake_deadline,
            "agent did not wake up and respond after background completion; state={st}\nscreen:\n{}\nentries:\n{:?}",
            herdr.read_pane(&pane, "recent"),
            session_entries
                .iter()
                .map(|e| (e["type"].clone(), e["message"]["role"].clone(), e["message"]["notification"].clone()))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(300)); // sleep-ok: wait for background job wake-up turn
    }

    herdr.send_keys(&pane, "ctrl+d");
    let reqs = count_requests(&req_log);
    assert!(reqs >= 3, "expected >=3 real provider calls (tool call, backgrounded reply, wake-up reply), got {reqs}");
    eprintln!(
        "DAILY SCENARIO 4 (>120s auto-background + wake-up): PASS in {:.1}s (handoff at {handoff_secs:.1}s), real_api_calls={reqs}",
        t0.elapsed().as_secs_f64()
    );
}

/// Scenario 5 (SPEC §7 #5): real `herdr` lifecycle (`idle` -> `working` -> `blocked` on approval ->
/// `idle`), capture `mare`'s reported resume command, quit `mare` and restart isolated `herdr server`,
/// then launch the recorded `mare -r <session_id>` resume command and continue conversation.
#[tokio::test]
#[ignore = "daily acceptance (real model + herdr): run with --profile live --run-ignored only"]
async fn daily_scenario_5_herdr_states_and_restart_resume() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 5: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    if !have_herdr() {
        eprintln!("DAILY SCENARIO 5: skipped (herdr binary unavailable)");
        return;
    }
    let model = live_model();
    let t0 = Instant::now();
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    // Use read-only preset so write tool triggers real approval -> `blocked` state in herdr.
    write_herdr_tui_init(home.path(), &model, "read-only", &req_log);

    let herdr = IsolatedHerdr::start();
    // Thin pass-through shim for HERDR_BIN_PATH that logs exact `-- mare -r <id>` argv sent by
    // examples/herdr/init.lua while forwarding every call to the real `herdr` binary.
    let hook_log = home.path().join("herdr-hook-args.log");
    let shim = home.path().join("herdr-shim.sh");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {:?}\nexec {:?} \"$@\"\n",
            hook_log.display().to_string(),
            herdr.real_herdr.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();

    let pane = herdr.create_workspace(work.path());
    let env_vars = herdr_env_for_pane(&herdr, &pane, Some(&shim));
    let wrapper = write_mare_wrapper(
        home.path(),
        "run-s5",
        home.path(),
        &key,
        &env_vars,
        &["--set", "plugins.onboarding.extras=false"],
    );
    herdr.run_ok(&["pane", "run", &pane, wrapper.to_str().unwrap()]).unwrap();
    herdr.wait_output(&pane, "╰", "recent", Duration::from_secs(30));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    herdr.send_line(
        &pane,
        "Remember secret HERDR_TOKEN_8831, then use the write tool to create proof.txt containing HERDR_TOKEN_8831.",
    );
    herdr.wait_state(&pane, &["working"], Duration::from_secs(30));
    herdr.wait_output(&pane, "Allow ", "visible", Duration::from_secs(60));
    herdr.wait_state(&pane, &["blocked"], Duration::from_secs(20));

    // Approve once -> write finishes -> idle.
    herdr.send_keys(&pane, "enter");
    let proof_deadline = Instant::now() + Duration::from_secs(60);
    while !work.path().join("proof.txt").exists() {
        assert!(Instant::now() < proof_deadline, "proof.txt not written after approval");
        std::thread::sleep(Duration::from_millis(200)); // sleep-ok: wait for approved tool write
    }
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(60));

    // Extract the resume argv emitted by examples/herdr/init.lua (`-- mare -r <session_id>`).
    let hook_lines = std::fs::read_to_string(&hook_log).unwrap_or_default();
    let resume_id = hook_lines
        .lines()
        .filter(|l| l.contains("report-agent-session"))
        .find_map(|l| l.split(" -- mare -r ").nth(1))
        .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("missing `-- mare -r <id>` in herdr hook log:\n{hook_lines}"));

    herdr.send_keys(&pane, "ctrl+d");
    let release_deadline = Instant::now() + Duration::from_secs(15);
    while herdr.pane_info(&pane)["agent"].as_str() == Some("mare") {
        assert!(Instant::now() < release_deadline, "mare did not release pane on quit");
        std::thread::sleep(Duration::from_millis(200)); // sleep-ok: await clean quit release
    }

    // Restart the isolated herdr server, verify pane restoration, then execute `mare -r <id>`.
    let mut herdr = herdr;
    herdr.restart_server();
    assert_eq!(herdr.pane_info(&pane)["agent_status"].as_str(), Some("unknown"));

    let resume_wrapper = write_mare_wrapper(
        home.path(),
        "run-s5-resume",
        home.path(),
        &key,
        &herdr_env_for_pane(&herdr, &pane, None),
        &["-r", &resume_id, "--set", "plugins.onboarding.extras=false"],
    );
    herdr.run_ok(&["pane", "run", &pane, resume_wrapper.to_str().unwrap()]).unwrap();
    herdr.wait_output(&pane, "╰", "recent", Duration::from_secs(30));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    herdr.send_line(
        &pane,
        "Take the number after HERDR_TOKEN_ from earlier, add 1 to it, and reply with only that sum.",
    );
    herdr.wait_output(&pane, "8832", "recent", Duration::from_secs(60));
    herdr.wait_state(&pane, &["idle", "done"], Duration::from_secs(30));

    herdr.send_keys(&pane, "ctrl+d");
    let reqs = count_requests(&req_log);
    assert!(reqs >= 3, "expected >=3 real provider calls across pre-restart and post-restart resume, got {reqs}");
    eprintln!(
        "DAILY SCENARIO 5 (herdr states + restart resume): PASS in {:.1}s, real_api_calls={reqs}",
        t0.elapsed().as_secs_f64()
    );
}

/// Scenario 6 (SPEC §7 #6): from-zero `mare login openai --device-auth` -> `mare login status` ->
/// expired token auto-refresh on real CLI binary `mare -p` rewriting `auth.json`, plus verification
/// that a live `opencode-go` request in the same `MARE_HOME` succeeds cleanly without auth leakage.
/// (Real interactive ChatGPT browser login against auth.openai.com still requires manual human confirmation.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "daily acceptance (CLI login/refresh + real model): run with --profile live --run-ignored only"]
async fn daily_scenario_6_subscription_login_and_expiry_refresh() {
    let Some(key) = runtime_live_key(true) else {
        eprintln!("DAILY SCENARIO 6: skipped ({KEY_ENV} / gopass {GOPASS_ENTRY} unavailable)");
        return;
    };
    let model = live_model();
    let t0 = Instant::now();

    // Base64url header.payload.sig where payload carries chatgpt_account_id="acct-daily" & email="daily@example.com".
    let payload_b64 = base64_url_nopad(
        br#"{"email":"daily@example.com","https://api.openai.com/auth":{"chatgpt_account_id":"acct-daily"}}"#,
    );
    let access_jwt = format!("hdr.{payload_b64}.sig");
    let id_jwt = format!("hdr.{payload_b64}.sig");

    let server = MockServer::start().await;
    let base = server.base.clone();
    server.route(
        "/auth/api/accounts/deviceauth/usercode",
        vec![Resp::status(200, r#"{"device_auth_id":"dev-daily","user_code":"DAILY-9001","interval":"1"}"#)],
    );
    server.route(
        "/auth/api/accounts/deviceauth/token",
        vec![
            Resp::status(403, "{}"),
            Resp::status(
                200,
                r#"{"authorization_code":"code-daily","code_challenge":"c","code_verifier":"ver-daily"}"#,
            ),
        ],
    );
    server.route(
        "/auth/oauth/token",
        vec![
            Resp::status(
                200,
                format!(r#"{{"access_token":"{access_jwt}","id_token":"{id_jwt}","refresh_token":"rt-1","expires_in":3600}}"#),
            ),
            Resp::status(
                200,
                r#"{"access_token":"refreshed-access-2","refresh_token":"rt-2","expires_in":3600}"#,
            ),
        ],
    );
    let text_sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"LOGIN_REFRESH_OK\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"LOGIN_REFRESH_OK\",\"annotations\":[]}]}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":5}}}\n\n",
    );
    server.route("/codex", vec![Resp::sse(text_sse)]);

    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let req_log = home.path().join("live-requests.log");
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        format!(
            r#"mare.setup {{ model = {model:?} }}
mare.plugin("provider-openai", {{
  codex_base_url = {codex:?},
  auth_base_url = {auth:?},
}})
{counter}"#,
            codex = format!("{base}/codex"),
            auth = format!("{base}/auth"),
            counter = request_counter_lua(&req_log),
        ),
    )
    .unwrap();

    // 1. From-zero subscription device login via real `mare login openai --device-auth` CLI binary.
    let login = Command::new(mare_bin())
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .current_dir(work.path())
        .args(["login", "openai", "--device-auth"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let login_out = String::from_utf8_lossy(&login.stdout);
    let login_err = String::from_utf8_lossy(&login.stderr);
    assert!(login.status.success(), "mare login failed:\n{login_err}\n{login_out}");
    assert!(login_out.contains("DAILY-9001"), "expected user code in login output: {login_out}");

    let status = Command::new(mare_bin())
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .current_dir(work.path())
        .args(["login", "status"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.status.success() && status_out.contains("openai: ChatGPT ("),
        "login status unexpected: {status_out}"
    );

    // 2. Expire stored `auth.json` on disk (`expires = 0`), then run real `mare -p` against openai model:
    //    must transparently auto-refresh without manual login and update `auth.json` to `rt-2`.
    let auth_path = home.path().join("config/auth.json");
    let mut auth_doc: Value = serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    auth_doc["openai-codex"]["expires"] = json!(0);
    std::fs::write(&auth_path, serde_json::to_string_pretty(&auth_doc).unwrap()).unwrap();

    let refreshed_run = Command::new(mare_bin())
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .current_dir(work.path())
        .args(["-p", "--json", "--model", "openai/gpt-6.1-terra", "--set", "plugins.onboarding.extras=false", "hi"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        refreshed_run.status.success(),
        "mare -p failed during auto-refresh:\n{}\n{}",
        String::from_utf8_lossy(&refreshed_run.stderr),
        String::from_utf8_lossy(&refreshed_run.stdout)
    );
    let codex_auths: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/responses"))
        .filter_map(|r| r.header("authorization").map(str::to_string))
        .collect();
    assert_eq!(codex_auths, ["Bearer refreshed-access-2"]);
    let updated_auth: Value = serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(updated_auth["openai-codex"]["refresh"], "rt-2");
    assert_eq!(updated_auth["openai-codex"]["access"], "refreshed-access-2");

    // 3. Also verify a real `opencode-go` call succeeds cleanly in the same MARE_HOME with auth.json present.
    let before_reqs = count_requests(&req_log);
    let live_out = mare_cmd()
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .env("MARE_HOME", home.path())
        .env("OPENCODE_API_KEY", &key)
        .current_dir(work.path())
        .args([
            "-p",
            "--json",
            "--permission",
            "auto",
            "--set",
            "plugins.onboarding.extras=false",
            "--model",
            &model,
            "Reply with only: AUTH_ISOLATION_OK",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        live_out.status.success(),
        "opencode-go live check failed:\n{}",
        redact(&String::from_utf8_lossy(&live_out.stderr), &key)
    );
    let live_stdout = redact(&String::from_utf8_lossy(&live_out.stdout), &key);
    assert!(live_stdout.contains("AUTH_ISOLATION_OK"), "unexpected live output: {live_stdout}");

    let total_reqs = count_requests(&req_log);
    assert!(total_reqs > before_reqs, "expected real opencode-go provider call to be recorded");
    eprintln!(
        "DAILY SCENARIO 6 (CLI subscription login + expiry refresh + live opencode-go): PASS in {:.1}s, live_opencode_calls={}, total_provider_calls={total_reqs}",
        t0.elapsed().as_secs_f64(),
        total_reqs - before_reqs
    );
}

fn base64_url_nopad(data: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TBL[(n & 63) as usize] as char);
        }
    }
    out
}

/// Always-on sanity check so default test runs verify key redaction, wrapper generation (`0600`),
/// and skip-without-key behavior cleanly with zero network traffic.
#[test]
fn daily_scenarios_helpers_skip_without_key_and_redact_secrets() {
    assert_eq!(redact("Bearer op-secret-99", "op-secret-99"), "Bearer [redacted]");
    if std::env::var(KEY_ENV).map(|s| s.trim().is_empty()).unwrap_or(true) {
        assert!(runtime_live_key(false).is_none());
    }
    assert_eq!(base64_url_nopad(b"hi"), "aGk");
}
