//! Regression tests for metadata-only debug logging controlled by `MARE_LOG`.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use mlua::{MultiValue, Value};
use serde_json::json;
use tracing_subscriber::EnvFilter;

use crate::common::*;

#[derive(Debug, Clone)]
struct LogRecord {
    level: String,
    target: String,
    fields: BTreeMap<String, String>,
    raw: String,
}

impl LogRecord {
    fn field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    fn has(&self, pairs: &[(&str, &str)]) -> bool {
        pairs.iter().all(|(k, v)| self.field(k) == Some(*v))
    }
}

fn parse_log_records(text: &str) -> Vec<LogRecord> {
    let mut records = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((head, rest)) = trimmed.split_once(": ") else {
            continue;
        };
        let mut head_parts = head.split_whitespace();
        let Some(_ts) = head_parts.next() else { continue };
        let Some(level) = head_parts.next() else { continue };
        let Some(target) = head_parts.next() else { continue };
        let mut fields = BTreeMap::new();
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                let key = rest[start..i].to_owned();
                i += 1;
                let val = if i < bytes.len() && bytes[i] == b'"' {
                    i += 1;
                    let v_start = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    let v = rest[v_start..i].to_owned();
                    if i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                    v
                } else {
                    let v_start = i;
                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    rest[v_start..i].to_owned()
                };
                fields.insert(key, val);
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        }
        records.push(LogRecord { level: level.to_owned(), target: target.to_owned(), fields, raw: line.to_owned() });
    }
    records
}

#[derive(Debug, Clone)]
struct HeadlessRunMeta {
    session_id: String,
    session_epoch: String,
    turn_id: String,
    tool_call_ids: BTreeMap<String, String>,
}

fn parse_headless_json(stdout: &[u8]) -> HeadlessRunMeta {
    let text = String::from_utf8_lossy(stdout);
    let mut header_sid = None;
    let mut session_id = None;
    let mut session_epoch = None;
    let mut turn_id = None;
    let mut tool_call_ids = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value =
            serde_json::from_str(trimmed).unwrap_or_else(|e| panic!("invalid --json line `{trimmed}`: {e}"));
        match val.get("type").and_then(serde_json::Value::as_str) {
            Some("session") => {
                header_sid = val["data"]["session_id"].as_str().map(str::to_owned);
            }
            Some("turn/started") => {
                session_id = val["session_id"].as_str().map(str::to_owned);
                session_epoch = val["session_epoch"].as_str().map(str::to_owned);
                turn_id = val["turn_id"].as_str().map(str::to_owned);
            }
            Some("item/completed") if val["data"]["item"]["type"].as_str() == Some("tool_call") => {
                if let (Some(name), Some(call_id)) =
                    (val["data"]["item"]["name"].as_str(), val["data"]["item"]["tool_call_id"].as_str())
                {
                    tool_call_ids.insert(name.to_owned(), call_id.to_owned());
                }
            }
            _ => {}
        }
    }
    let session_id = session_id.expect("expected turn/started session_id in --json stdout");
    if let Some(hdr) = header_sid {
        assert_eq!(hdr, session_id, "headless session header must match turn/started session_id");
    }
    HeadlessRunMeta {
        session_id,
        session_epoch: session_epoch.expect("expected turn/started session_epoch in --json stdout"),
        turn_id: turn_id.expect("expected turn/started turn_id in --json stdout"),
        tool_call_ids,
    }
}

fn collect_jsonl_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn single_session_id(home: &std::path::Path) -> String {
    let sessions_dir = home.join("state/sessions");
    let mut files = Vec::new();
    collect_jsonl_files(&sessions_dir, &mut files);
    let mut sids = Vec::new();
    for path in files {
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let Some(line) = content.lines().next() else { continue };
        let Ok(header) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if header.get("type").and_then(serde_json::Value::as_str) == Some("session")
            && let Some(sid) = header.get("session_id").and_then(serde_json::Value::as_str)
            && !sid.is_empty()
            && sid != "-"
        {
            sids.push(sid.to_owned());
        }
    }
    assert_eq!(sids.len(), 1, "expected 1 persisted session header under {}: {sids:?}", sessions_dir.display());
    sids.pop().unwrap()
}

fn is_nonempty_id(v: Option<&str>) -> bool {
    v.is_some_and(|s| !s.is_empty() && s != "-")
}

#[derive(Clone, Default)]
struct BufWriter(Arc<Mutex<Vec<u8>>>);

impl BufWriter {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for BufWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn mare_log_debug_records_dispatch_tool_and_lifecycle_metadata_while_default_stays_silent() {
    let home_default = tempfile::tempdir().unwrap();
    let work_default = tempfile::tempdir().unwrap();
    let cwd_default = dunce::canonicalize(work_default.path()).unwrap();
    std::fs::write(cwd_default.join("note.txt"), "DEFAULT_SECRET_FILE_BODY\n").unwrap();
    let script_default = home_default.path().join("faux.json");
    std::fs::write(
        &script_default,
        json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "note.txt" } }] },
            { "text": "done" }
        ])
        .to_string(),
    )
    .unwrap();

    let out_default = mare_cmd()
        .current_dir(&cwd_default)
        .args(["--trust", "--permission", "auto", "--approval-policy", "never", "--model", "faux/echo", "-p", "hi"])
        .env("MARE_HOME", home_default.path())
        .env("MARE_FAUX_SCRIPT", &script_default)
        .env_remove("MARE_LOG")
        .stdin(Stdio::null())
        .run_output();
    assert!(out_default.status.success(), "default headless run failed: {out_default:?}");
    let default_log = home_default.path().join("state/log/mare.log");
    if default_log.exists() {
        let text = std::fs::read_to_string(&default_log).unwrap();
        assert!(
            !text.contains("DEFAULT_SECRET_FILE_BODY"),
            "default MARE_LOG=info log must never contain file contents:\n{text}"
        );
        let non_empty_lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        let records = parse_log_records(&text);
        assert_eq!(records.len(), non_empty_lines, "default MARE_LOG=info log contained unparsed lines:\n{text}");
        for r in &records {
            let is_slow_callback = r.target == "mare_kernel::dispatch::timing" && r.raw.contains("slow callback:");
            // On Windows, neither WinAcl nor WinUser declares `fs_protect`, so
            // `permissions/lifecycle.lua:notice_partial` logs a WARN on startup.
            let is_win_partial =
                cfg!(windows) && r.target == "plugin" && r.raw.contains("Sandbox file protection is PARTIAL");
            assert!(
                r.level == "WARN" && (is_slow_callback || is_win_partial),
                "default MARE_LOG=info logged unexpected record:\n{text}"
            );
        }
    } else {
        assert!(
            !home_default.path().join("state/log").exists(),
            "default MARE_LOG=info must not create log dir without logging a line"
        );
    }

    let home_debug = tempfile::tempdir().unwrap();
    let work_debug = tempfile::tempdir().unwrap();
    let cwd_debug = dunce::canonicalize(work_debug.path()).unwrap();
    std::fs::write(cwd_debug.join("note.txt"), "SECRET_FILE_BODY_SHOULD_NOT_LOG\n").unwrap();
    let script_debug = home_debug.path().join("faux.json");
    std::fs::write(
        &script_debug,
        json!([
            {
                "tool_calls": [
                    { "name": "read", "arguments": { "path": "note.txt" } },
                    { "name": "missing_tool_probe", "arguments": { "secret_arg": "RAW_ARG_SECRET" } }
                ]
            },
            { "text": "ASSISTANT_SECRET_REPLY" }
        ])
        .to_string(),
    )
    .unwrap();

    let out_debug = mare_cmd()
        .current_dir(&cwd_debug)
        .args([
            "--trust",
            "--permission",
            "auto",
            "--approval-policy",
            "never",
            "--model",
            "faux/echo",
            "--json",
            "-p",
            "RAW_PROMPT_SECRET Bearer sk-secret-1234567890abcdefghij",
        ])
        .env("MARE_HOME", home_debug.path())
        .env("MARE_FAUX_SCRIPT", &script_debug)
        .env("MARE_LOG", "debug")
        .stdin(Stdio::null())
        .run_output();
    assert!(out_debug.status.success(), "debug headless run failed: {out_debug:?}");

    let run_meta = parse_headless_json(&out_debug.stdout);
    let log_path = home_debug.path().join("state/log/mare.log");
    let log = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|e| panic!("expected MARE_LOG=debug to write {}: {e}", log_path.display()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(log_path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "log dir permissions must stay 0700");
        assert_eq!(file_mode, 0o600, "log file permissions must stay 0600");
    }

    let actual_sid = single_session_id(home_debug.path());
    assert_eq!(run_meta.session_id, actual_sid);
    let read_call_id = run_meta.tool_call_ids.get("read").expect("read tool_call_id in --json").as_str();
    let missing_call_id =
        run_meta.tool_call_ids.get("missing_tool_probe").expect("missing_tool_probe tool_call_id in --json").as_str();
    assert_ne!(read_call_id, missing_call_id);

    let records = parse_log_records(&log);
    assert!(!records.is_empty(), "expected DEBUG records in mare.log:\n{log}");
    assert!(
        records.iter().any(|r| {
            r.level == "DEBUG"
                && r.target == "mare::dispatch"
                && r.has(&[
                    ("phase", "dispatch"),
                    ("event", "turn/started"),
                    ("session_id", run_meta.session_id.as_str()),
                    ("session_epoch", run_meta.session_epoch.as_str()),
                    ("turn_id", run_meta.turn_id.as_str()),
                    ("outcome", "ok"),
                ])
                && r.field("seq").is_some()
        }),
        "expected mare::dispatch record matching turn/started session_id, session_epoch, and turn_id:\n{log}"
    );

    let lua_starts: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("tool execution started") && r.field("phase") == Some("start")
        })
        .collect();
    let lua_finishes: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("tool execution finished") && r.field("phase") == Some("finish")
        })
        .collect();
    assert_eq!(lua_starts.len(), 2, "expected exact total 2 Lua tool start records:\n{log}");
    assert_eq!(lua_finishes.len(), 2, "expected exact total 2 Lua tool finish records:\n{log}");

    let rust_starts: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("exec context started") && r.field("phase") == Some("start")
        })
        .collect();
    let rust_finishes: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("exec context finished") && r.field("phase") == Some("finish")
        })
        .collect();
    assert_eq!(rust_starts.len(), 1, "expected exact total 1 Rust exec_ctx start record:\n{log}");
    assert_eq!(rust_finishes.len(), 1, "expected exact total 1 Rust exec_ctx finish record:\n{log}");

    assert_eq!(
        lua_starts
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "start"),
                    ("tool", "read"),
                    ("tool_call_id", read_call_id),
                    ("session_id", run_meta.session_id.as_str()),
                    ("session_epoch", run_meta.session_epoch.as_str()),
                ])
            })
            .count(),
        1,
        "expected Lua start record for read matching --json metadata:\n{log}"
    );
    assert_eq!(
        lua_finishes
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "finish"),
                    ("tool", "read"),
                    ("tool_call_id", read_call_id),
                    ("session_id", run_meta.session_id.as_str()),
                    ("session_epoch", run_meta.session_epoch.as_str()),
                    ("outcome", "ok"),
                    ("error_code", "-"),
                ])
            })
            .count(),
        1,
        "expected Lua finish record for read matching --json metadata:\n{log}"
    );
    assert!(
        rust_starts[0].has(&[
            ("phase", "start"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
        ]) && rust_finishes[0].has(&[
            ("phase", "finish"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
            ("outcome", "ok"),
        ]),
        "expected correlated Rust mare::exec boundary records for read matching --json metadata:\n{log}"
    );

    assert_eq!(
        lua_starts
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "start"),
                    ("tool", "missing_tool_probe"),
                    ("tool_call_id", missing_call_id),
                    ("session_id", run_meta.session_id.as_str()),
                    ("session_epoch", run_meta.session_epoch.as_str()),
                ])
            })
            .count(),
        1,
        "expected Lua start record for missing_tool_probe matching --json metadata:\n{log}"
    );
    assert_eq!(
        lua_finishes
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "finish"),
                    ("tool", "missing_tool_probe"),
                    ("tool_call_id", missing_call_id),
                    ("session_id", run_meta.session_id.as_str()),
                    ("session_epoch", run_meta.session_epoch.as_str()),
                    ("outcome", "error"),
                ])
            })
            .count(),
        1,
        "expected Lua error finish record for missing_tool_probe matching --json metadata:\n{log}"
    );

    for lifecycle_phase in ["startup_start", "startup_finish", "shutdown_finish"] {
        assert!(
            records.iter().any(|r| r.target == "mare::plugin_lifecycle" && r.field("phase") == Some(lifecycle_phase)),
            "expected plugin lifecycle debug record phase={lifecycle_phase}:\n{log}"
        );
    }
    for forbidden in [
        "RAW_PROMPT_SECRET",
        "SECRET_FILE_BODY_SHOULD_NOT_LOG",
        "RAW_ARG_SECRET",
        "ASSISTANT_SECRET_REPLY",
        "sk-secret-1234567890abcdefghij",
    ] {
        assert!(!log.contains(forbidden), "debug log must not leak {forbidden}:\n{log}");
    }
}

#[test]
fn narrow_exec_filter_captures_lua_tool_success_denial_and_failure_without_unrelated_targets() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    std::fs::write(cwd.join("note.txt"), "NARROW_FILTER_FILE_SECRET\n").unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            {
                "tool_calls": [
                    { "name": "read", "arguments": { "path": "note.txt" } },
                    { "name": "write", "arguments": { "path": "blocked.txt", "content": "DENIED_BODY_SECRET" } },
                    { "name": "missing_tool_probe", "arguments": { "secret_arg": "FAIL_ARG_SECRET" } }
                ]
            },
            { "text": "done" }
        ])
        .to_string(),
    )
    .unwrap();

    let out = mare_cmd()
        .current_dir(&cwd)
        .args([
            "--trust",
            "--permission",
            "read-only",
            "--approval-policy",
            "never",
            "--model",
            "faux/echo",
            "--json",
            "-p",
            "NARROW_PROMPT_SECRET",
        ])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .env("MARE_LOG", "info,mare::exec=debug")
        .stdin(Stdio::null())
        .run_output();
    assert!(out.status.success(), "narrow exec filter run failed: {out:?}");
    assert!(!cwd.join("blocked.txt").exists(), "read-only write must be denied");

    let run_meta = parse_headless_json(&out.stdout);
    let actual_sid = single_session_id(home.path());
    assert_eq!(run_meta.session_id, actual_sid);
    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    let records = parse_log_records(&log);

    assert!(
        records.iter().all(|r| r.level != "DEBUG" || r.target == "mare::exec"),
        "narrow filter MARE_LOG=info,mare::exec=debug must not emit DEBUG records for other targets:\n{log}"
    );

    let all_lua_starts: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("tool execution started") && r.field("phase") == Some("start")
        })
        .collect();
    let all_lua_finishes: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("tool execution finished") && r.field("phase") == Some("finish")
        })
        .collect();
    let all_rust_starts: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("exec context started") && r.field("phase") == Some("start")
        })
        .collect();
    let all_rust_finishes: Vec<&LogRecord> = records
        .iter()
        .filter(|r| {
            r.target == "mare::exec" && r.raw.contains("exec context finished") && r.field("phase") == Some("finish")
        })
        .collect();
    assert_eq!(all_lua_starts.len(), 3, "expected exact total 3 Lua tool start records:\n{log}");
    assert_eq!(all_lua_finishes.len(), 3, "expected exact total 3 Lua tool finish records:\n{log}");
    assert_eq!(all_rust_starts.len(), 1, "expected exact total 1 Rust exec_ctx start record:\n{log}");
    assert_eq!(all_rust_finishes.len(), 1, "expected exact total 1 Rust exec_ctx finish record:\n{log}");

    let assert_tool_pair = |tool: &str, expected_outcome: &str| {
        let expected_call_id = run_meta
            .tool_call_ids
            .get(tool)
            .unwrap_or_else(|| panic!("expected tool_call_id for {tool} in --json stdout"))
            .as_str();
        let starts: Vec<&&LogRecord> = all_lua_starts.iter().filter(|r| r.field("tool") == Some(tool)).collect();
        let finishes: Vec<&&LogRecord> =
            all_lua_finishes.iter().filter(|r| r.has(&[("tool", tool), ("outcome", expected_outcome)])).collect();
        assert_eq!(starts.len(), 1, "expected 1 Lua start record for tool={tool}:\n{log}");
        assert_eq!(
            finishes.len(),
            1,
            "expected 1 Lua finish record for tool={tool} outcome={expected_outcome}:\n{log}"
        );
        assert!(starts[0].has(&[
            ("tool_call_id", expected_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
        ]));
        assert!(finishes[0].has(&[
            ("tool_call_id", expected_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
        ]));
    };

    assert_tool_pair("read", "ok");
    assert_tool_pair("write", "refused");
    assert_tool_pair("missing_tool_probe", "error");

    let read_call_id = run_meta.tool_call_ids.get("read").unwrap().as_str();
    assert!(
        all_rust_starts[0].has(&[
            ("phase", "start"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
        ]) && all_rust_finishes[0].has(&[
            ("phase", "finish"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", run_meta.session_id.as_str()),
            ("session_epoch", run_meta.session_epoch.as_str()),
            ("outcome", "ok"),
        ]),
        "expected Rust mare::exec records for allowed read tool matching --json metadata:\n{log}"
    );

    for forbidden in ["NARROW_FILTER_FILE_SECRET", "DENIED_BODY_SECRET", "FAIL_ARG_SECRET", "NARROW_PROMPT_SECRET"] {
        assert!(!log.contains(forbidden), "narrow exec log must not leak {forbidden}:\n{log}");
    }
}

#[test]
fn mare_log_debug_records_rpc_requests_and_errors_without_payloads() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(
        &faux,
        json!([
            { "tool_calls": [{ "name": "slow_tool", "arguments": {} }] },
            { "text": "after" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut cmd = mare_cmd();
    cmd.current_dir(&cwd)
        .args(["--rpc", "--trust", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .env("MARE_LOG", "info,mare::rpc=debug,mare::plugin_lifecycle=debug")
        .stderr(Stdio::piped());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);

    let init = rpc.call_raw(
        "initialize",
        json!({
            "protocol_version": mare_protocol::PROTOCOL_VERSION,
            "capabilities": { "callbacks": true },
            "callback_timeout_ms": 10_000
        }),
        |_| json!(null),
    );
    let init_id = init["id"].as_u64().unwrap();
    let sid_anchor = init["result"]["session"]["session_id"].as_str().expect("anchor session_id").to_owned();

    let reg = rpc.call_raw(
        "tools.register",
        json!({
            "name": "slow_tool",
            "description": "Waits until cancelled",
            "parameters": { "type": "object", "properties": {} },
            "callbacks": ["execute"]
        }),
        |_| json!(null),
    );
    assert!(reg.get("result").is_some(), "{reg}");
    let reg_id = reg["id"].as_u64().unwrap();

    let err_resp = rpc.call_raw("unknown.method", json!({ "secret_field": "RPC_RAW_PAYLOAD_SECRET" }), |_| json!(null));
    assert!(err_resp.get("error").is_some(), "{err_resp}");
    let err_id = err_resp["id"].as_u64().unwrap();

    // Send two concurrent `session.create` calls and collect replies in any arrival order.
    let req_a = rpc.request("session.create", json!({}));
    let req_b = rpc.request("session.create", json!({}));
    let mut create_replies = BTreeMap::new();
    while create_replies.len() < 2 {
        let msg = rpc.read();
        if let Some(id) = msg.get("id").and_then(serde_json::Value::as_u64)
            && (id == req_a || id == req_b)
        {
            assert!(msg["result"]["session_id"].as_str().is_some(), "{msg}");
            create_replies.insert(id, msg);
        }
    }

    // Start a real turn invoking `slow_tool`, hold its callback reply so the turn stays live.
    let req_prompt =
        rpc.request("agent.prompt", json!({ "session_id": sid_anchor, "input": "RPC_RAW_PAYLOAD_SECRET" }));
    let prompt_resp = rpc.wait_holding_timeout(req_prompt, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(prompt_resp["result"]["status"], "started", "{prompt_resp}");
    let turn_id = prompt_resp["result"]["turn_id"].as_str().expect("agent.prompt turn_id").to_owned();

    let cb_msg = loop {
        let msg = rpc.read();
        if msg.get("method").and_then(serde_json::Value::as_str) == Some("callback.call") {
            break msg;
        }
    };
    assert_eq!(cb_msg["params"]["callback"], "execute", "{cb_msg}");

    // Cancel `agent.wait` while the turn is live (`W` -> -32800 / cancelled), then confirm turn stays busy.
    let req_wait = rpc.request("agent.wait", json!({ "session_id": sid_anchor, "turn_id": turn_id }));
    rpc.notify("$/cancel_request", json!({ "id": req_wait }));
    let wait_err = rpc.wait_holding_timeout(req_wait, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(wait_err["error"]["code"], -32800, "{wait_err}");
    assert_eq!(wait_err["error"]["data"]["code"], "cancelled", "{wait_err}");

    let req_get = rpc.request("agent.get", json!({ "session_id": sid_anchor }));
    let get_resp = rpc.wait_holding_timeout(req_get, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(get_resp["result"]["busy"], true, "{get_resp}");
    assert_eq!(get_resp["result"]["turn_id"], turn_id, "{get_resp}");

    // Cancel the running turn itself (`agent.cancel`), then wait for `status="cancelled"` with `turn_id=T`.
    let req_cancel = rpc.request("agent.cancel", json!({ "session_id": sid_anchor, "turn_id": turn_id }));
    let cancel_resp = rpc.wait_holding_timeout(req_cancel, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(cancel_resp["result"]["turn_id"], turn_id, "{cancel_resp}");

    let req_wait_final = rpc.request("agent.wait", json!({ "session_id": sid_anchor, "turn_id": turn_id }));
    let wait_final_resp = rpc.wait_holding_timeout(req_wait_final, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(wait_final_resp["result"]["status"], "cancelled", "{wait_final_resp}");
    assert_eq!(wait_final_resp["result"]["turn_id"], turn_id, "{wait_final_resp}");

    let req_shutdown = rpc.request("shutdown", json!({}));
    let shutdown_resp = rpc.wait_holding_timeout(req_shutdown, std::time::Duration::from_secs(10)).unwrap();
    assert!(shutdown_resp.get("result").is_some(), "{shutdown_resp}");
    rpc.wait_exit();

    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    assert!(!log.contains("RPC_RAW_PAYLOAD_SECRET"), "rpc debug log must not leak raw payload:\n{log}");

    let records = parse_log_records(&log);
    let rpc_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::rpc").collect();
    let mut by_req: BTreeMap<(String, String), Vec<&LogRecord>> = BTreeMap::new();
    for rec in &rpc_records {
        let conn_id = rec.field("conn_id").expect("conn_id on mare::rpc record").to_owned();
        let req_id = rec.field("request_id").expect("request_id on mare::rpc record").to_owned();
        by_req.entry((conn_id, req_id)).or_default().push(rec);
    }

    let expected_requests = [
        (init_id, "initialize", "ok", "-", None, None),
        (reg_id, "tools.register", "ok", "-", None, None),
        (err_id, "unknown.method", "error", "method_not_found", None, None),
        (req_a, "session.create", "ok", "-", None, None),
        (req_b, "session.create", "ok", "-", None, None),
        (req_prompt, "agent.prompt", "ok", "-", Some(sid_anchor.as_str()), None),
        (req_wait, "agent.wait", "cancelled", "cancelled", Some(sid_anchor.as_str()), Some(turn_id.as_str())),
        (req_get, "agent.get", "ok", "-", Some(sid_anchor.as_str()), None),
        (req_cancel, "agent.cancel", "ok", "-", Some(sid_anchor.as_str()), Some(turn_id.as_str())),
        (req_wait_final, "agent.wait", "ok", "-", Some(sid_anchor.as_str()), Some(turn_id.as_str())),
        (req_shutdown, "shutdown", "ok", "-", None, None),
    ];

    assert_eq!(
        by_req.len(),
        expected_requests.len(),
        "expected exact {} request pairs in mare::rpc log:\n{log}",
        expected_requests.len()
    );
    for (pair_key, pair) in &by_req {
        assert_eq!(pair.len(), 2, "expected exact [start, finish] for {pair_key:?}:\n{log}");
        assert_eq!(pair[0].field("phase"), Some("start"), "first record must be start for {pair_key:?}:\n{log}");
        assert_eq!(pair[1].field("phase"), Some("finish"), "second record must be finish for {pair_key:?}:\n{log}");
    }

    for (raw_id, method, outcome, error_code, exp_sid, exp_turn) in expected_requests {
        let req_tag = format!("n:{raw_id}");
        let pair = by_req
            .iter()
            .find(|((_, rid), _)| rid == &req_tag)
            .map(|(_, v)| v)
            .unwrap_or_else(|| panic!("missing mare::rpc pair for {req_tag} ({method}):\n{log}"));
        assert_eq!(pair[0].field("method"), Some(method));
        assert_eq!(pair[1].field("method"), Some(method));
        assert_eq!(pair[1].field("outcome"), Some(outcome));
        assert_eq!(pair[1].field("error_code"), Some(error_code));
        if let Some(sid) = exp_sid {
            assert_eq!(pair[0].field("session_id"), Some(sid));
            assert_eq!(pair[1].field("session_id"), Some(sid));
        }
        if let Some(tid) = exp_turn {
            assert_eq!(pair[0].field("turn_id"), Some(tid));
            assert_eq!(pair[1].field("turn_id"), Some(tid));
        }
    }
}

#[tokio::test]
async fn shared_dispatch_avoids_duplicates_preserves_semantics_and_gates_by_filter() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("dispatch-probe.lua"),
            r#"return {
                name = "dispatch-probe",
                contracts = {
                    probe = {
                        owner = "dispatch-probe",
                        events = {
                            emit = { doc = "emit", mode = "emit", expose = "process" },
                            ["emit-degraded"] = { doc = "emit degraded", mode = "emit", expose = "process" },
                            ["get-seen"] = { doc = "get seen", mode = "bail", expose = "process" },
                            ["checked-ok"] = { doc = "checked ok", mode = "emit", expose = "process" },
                            ["checked-err"] = { doc = "checked err", mode = "emit", expose = "process" },
                            bail = { doc = "bail", mode = "bail", expose = "process" },
                            ["bail-empty"] = { doc = "bail empty", mode = "bail", expose = "process" },
                            ["bail-all-fail"] = { doc = "bail all fail", mode = "bail", expose = "process" },
                            ["bail-degraded"] = { doc = "bail degraded", mode = "bail", expose = "process" },
                            wf = { doc = "wf", mode = "waterfall", expose = "process" },
                            ["wf-degraded"] = { doc = "wf degraded", mode = "waterfall", expose = "process" },
                            ["wf-err"] = { doc = "wf err", mode = "waterfall", expose = "process" },
                        },
                    },
                },
                apply = function(ctx)
                    local seen = {}
                    ctx:on("probe/emit", function(d) seen[#seen + 1] = "emit:" .. tostring(d.secret or "") end)
                    ctx:on("probe/emit-degraded", function() error("EMIT_BOOM_SECRET") end)
                    ctx:on("probe/emit-degraded", function() seen[#seen + 1] = "emit-degraded-second" end)
                    ctx:on("probe/get-seen", function() return table.concat(seen, ",") end)
                    ctx:on("probe/checked-ok", function() seen[#seen + 1] = "checked-ok" end)
                    ctx:on("probe/checked-err", function() error("CHECKED_BOOM_SECRET") end)
                    ctx:on("probe/bail", function(d) return "winner:" .. tostring(d.k) end)
                    ctx:on("probe/bail-all-fail", function() error("BAIL_FAIL_SECRET") end)
                    ctx:on("probe/bail-degraded", function() error("BAIL_FIRST_SECRET") end)
                    ctx:on("probe/bail-degraded", function() return "second-wins" end)
                    ctx:on("probe/wf", function(v, next) return next(v .. "+a") end)
                    ctx:on("probe/wf-degraded", function() error("WF_UNCHECKED_SECRET") end)
                    ctx:on("probe/wf-degraded", function(v, next) return next(v .. "+b") end)
                    ctx:on("probe/wf-err", function() error("WATERFALL_BOOM_SECRET") end)
                end,
            }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let k = &h.kernel;

        // 1. Default `info` filter emits zero debug dispatch/lifecycle records.
        let info_buf = BufWriter::default();
        let info_sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info"))
            .with_ansi(false)
            .with_writer(info_buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(info_sub);
            k.emit_json("probe/emit", json!({ "secret": "INFO_PAYLOAD_SECRET", "turn_id": "t-info" })).await;
        }
        assert!(
            info_buf.contents().is_empty(),
            "info filter must suppress debug dispatch logs, got: {}",
            info_buf.contents()
        );

        // 2. `debug` filter captures 1 record per dispatch, with correlation, non-checked failure accuracy, and no payload leaks.
        let dbg_buf = BufWriter::default();
        let dbg_sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info,mare::dispatch=debug,mare::plugin_lifecycle=debug"))
            .with_ansi(false)
            .with_writer(dbg_buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(dbg_sub);
            k.emit_json("probe/emit", json!({ "secret": "DBG_PAYLOAD_SECRET", "turn_id": "t-dbg-1" })).await;
            k.emit("probe/emit-degraded", MultiValue::new()).await;
            k.emit_checked("probe/checked-ok", MultiValue::new()).await.unwrap();
            let err_checked = k.emit_checked("probe/checked-err", MultiValue::new()).await.unwrap_err();
            assert!(err_checked.to_string().contains("CHECKED_BOOM_SECRET"), "{err_checked}");

            let bailed = k.bail_json("probe/bail", json!({ "k": "BAIL_SECRET" })).await;
            assert_eq!(bailed, Some(json!("winner:BAIL_SECRET")));
            let missed = k.bail("probe/bail-empty", MultiValue::new()).await;
            assert!(matches!(missed, Value::Nil));
            let bail_failed = k.bail("probe/bail-all-fail", MultiValue::new()).await;
            assert!(matches!(bail_failed, Value::Nil));
            let bail_degraded = k.bail("probe/bail-degraded", MultiValue::new()).await;
            assert_eq!(bail_degraded.as_string().and_then(|s| s.to_str().ok()).as_deref(), Some("second-wins"));

            let wf_in = Value::String(k.lua().create_string("seed").unwrap());
            let wf_out = k.waterfall("probe/wf", wf_in, MultiValue::new()).await;
            assert_eq!(wf_out.as_string().and_then(|s| s.to_str().ok()).as_deref(), Some("seed+a"));

            let wf_deg_in = Value::String(k.lua().create_string("seed").unwrap());
            let wf_deg_out = k.waterfall("probe/wf-degraded", wf_deg_in, MultiValue::new()).await;
            assert_eq!(wf_deg_out.as_string().and_then(|s| s.to_str().ok()).as_deref(), Some("seed+b"));

            let wf_err_in = Value::String(k.lua().create_string("seed").unwrap());
            let wf_err = k.waterfall_checked("probe/wf-err", wf_err_in, MultiValue::new()).await.unwrap_err();
            assert!(wf_err.to_string().contains("WATERFALL_BOOM_SECRET"), "{wf_err}");

            let Err(reload_err) = k.reload_report_in_host_transaction(Some("no-such-plugin")).await else {
                panic!("expected unknown plugin reload error");
            };
            assert!(reload_err.to_string().contains("unknown plugin"), "{reload_err}");
        }

        let seen_str = k.bail("probe/get-seen", MultiValue::new()).await;
        assert!(
            seen_str.as_string().and_then(|s| s.to_str().ok()).is_some_and(|s| s.contains("emit-degraded-second")),
            "non-checked emit failure must still run subsequent listeners: {seen_str:?}"
        );

        let out = dbg_buf.contents();
        let records = parse_log_records(&out);
        let dispatch_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::dispatch").collect();
        // Exactly 11 dispatches above -> 11 lines, zero duplicates.
        assert_eq!(dispatch_records.len(), 11, "expected 11 dispatch lines without duplicates:\n{out}");

        let expected = [
            ("emit", "probe/emit", Some("t-dbg-1"), "ok", "-", "0"),
            ("emit", "probe/emit-degraded", None, "degraded", "listener_failed", "1"),
            ("emit_checked", "probe/checked-ok", None, "ok", "-", "0"),
            ("emit_checked", "probe/checked-err", None, "error", "listener_failed", "1"),
            ("bail", "probe/bail", None, "handled", "-", "0"),
            ("bail", "probe/bail-empty", None, "unhandled", "-", "0"),
            ("bail", "probe/bail-all-fail", None, "error", "listener_failed", "1"),
            ("bail", "probe/bail-degraded", None, "degraded", "listener_failed", "1"),
            ("waterfall", "probe/wf", None, "ok", "-", "0"),
            ("waterfall", "probe/wf-degraded", None, "degraded", "listener_failed", "1"),
            ("waterfall_checked", "probe/wf-err", None, "error", "listener_failed", "1"),
        ];
        for (mode, event, turn_id, outcome, error_code, failed) in expected {
            let matches: Vec<&&LogRecord> = dispatch_records
                .iter()
                .filter(|r| {
                    r.has(&[
                        ("phase", "dispatch"),
                        ("mode", mode),
                        ("event", event),
                        ("outcome", outcome),
                        ("error_code", error_code),
                        ("failed", failed),
                    ]) && turn_id.is_none_or(|t| r.field("turn_id") == Some(t))
                })
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "expected exactly 1 record for mode={mode} event={event} outcome={outcome} failed={failed}:\n{out}"
            );
        }

        assert!(
            records.iter().any(|r| {
                r.target == "mare::plugin_lifecycle"
                    && r.has(&[("phase", "reload_finish"), ("error_code", "unknown_plugin")])
            }),
            "expected reload_finish lifecycle record:\n{out}"
        );
        for forbidden in ["DBG_PAYLOAD_SECRET", "BAIL_SECRET"] {
            assert!(!out.contains(forbidden), "dispatch debug log must not leak {forbidden}:\n{out}");
        }
        for rec in &dispatch_records {
            for forbidden in [
                "EMIT_BOOM_SECRET",
                "CHECKED_BOOM_SECRET",
                "BAIL_FAIL_SECRET",
                "BAIL_FIRST_SECRET",
                "WF_UNCHECKED_SECRET",
                "WATERFALL_BOOM_SECRET",
            ] {
                assert!(
                    !rec.raw.contains(forbidden),
                    "mare::dispatch must not leak listener error text {forbidden}: {}",
                    rec.raw
                );
            }
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn tool_and_exec_metadata_allowlist_and_error_code_vocabulary() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("meta-probe.lua"),
            r#"return {
                name = "meta-probe",
                inject = { "tools", "bus" },
                apply = function(ctx)
                    _G.KEEP_META_SECRET_LEASE = mare.projection.register("META_SECRET_TOKEN_99")
                    ctx.tools:register("probe_tool", {
                        description = "probe",
                        parameters = { type = "object", properties = {} },
                        side_effect = "read",
                        idempotent = true,
                        execute = function(args)
                            if args.mode == "bad_result_code" then
                                return { content = "nope", is_error = true, error_code = "SECRET_UNLISTED_CODE" }
                            elseif args.mode == "lower_unknown_code" then
                                return { content = "nope", is_error = true, error_code = "private_token" }
                            elseif args.mode == "sandbox_unknown_code" then
                                return { content = "nope", is_error = true, error_code = "sandbox_private_token" }
                            elseif args.mode == "sandbox_native_code" then
                                return { content = "bad root", is_error = true, error_code = "sandbox_invalid_root" }
                            elseif args.mode == "valid_result_code" then
                                return { content = "persist err", is_error = true, error_code = "persist_failed" }
                            elseif args.mode == "domain_result_code" then
                                return { content = "domain err", is_error = true, error_code = "probe.bad_input" }
                            elseif args.mode == "non_utf8_result" then
                                return { content = "raw bytes", is_error = true }
                            elseif args.mode == "bad_exec_error" then
                                error(mare.error("RAW_LEAK/bad", "RAW_ERR_MSG_SECRET"), 0)
                            elseif args.mode == "valid_exec_error" then
                                error(mare.error("denied", "DENIED_MSG_SECRET"), 0)
                            end
                            return { content = "ok" }
                        end,
                    })
                    ctx:on("tool/after", function(data, ev)
                        if data.call.name == "probe_tool"
                            and type(data.call.arguments) == "table"
                            and data.call.arguments.mode == "non_utf8_result"
                        then
                            data.result.details = { raw = "prefix\228\184suffix" }
                            data.result.error_code = "raw\228\184code"
                        end
                        return ev.next(data)
                    end)
                end,
            }"#,
        )
        .unwrap();
        let h = env.host().builtins(&["tools-apply-patch"]).user_plugins().no_session().build().await;
        expose(&h);
        std::fs::write(h.cwd().join("blob.bin"), b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03").unwrap();
        std::fs::write(h.cwd().join("guard.txt"), "before\n").unwrap();

        let buf = BufWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info,mare::exec=debug"))
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(sub);
            let (count, bin_code, patch_code): (usize, String, String) = h
                .lua()
                .load(
                    r#"
                    local tools = C.cordis:get("tools")
                    local results = {}
                    local calls = {
                        { id = "id META_SECRET_TOKEN_99 /bad", name = "probe_tool", arguments = {} },
                        { id = "call_bad_res", name = "probe_tool", arguments = { mode = "bad_result_code" } },
                        { id = "call_lower_unknown", name = "probe_tool", arguments = { mode = "lower_unknown_code" } },
                        { id = "call_sandbox_unknown", name = "probe_tool", arguments = { mode = "sandbox_unknown_code" } },
                        { id = "call_sandbox_native", name = "probe_tool", arguments = { mode = "sandbox_native_code" } },
                        { id = "call_valid_res", name = "probe_tool", arguments = { mode = "valid_result_code" } },
                        { id = "call_domain_res", name = "probe_tool", arguments = { mode = "domain_result_code" } },
                    }
                    for _, c in ipairs(calls) do
                        local r = tools:execute(c, { on_state = function() return true end })
                        results[#results + 1] = { id = c.id, is_error = r.is_error == true, error_code = r.error_code }
                    end
                    local non_utf8_res = tools:execute(
                        { id = "call_non_utf8_res", name = "probe_tool", arguments = { mode = "non_utf8_result" } },
                        { on_state = function() return true end }
                    )
                    assert(non_utf8_res.is_error == true, "non-UTF-8 probe must return error result")
                    assert(
                        type(non_utf8_res.details) == "table" and non_utf8_res.details.raw == "prefix\239\191\189suffix",
                        "active projection must lossily sanitize non-UTF-8 bytes in details"
                    )
                    local bin_res = tools:execute(
                        { id = "call_binary_read", name = "read", arguments = { path = "blob.bin" } },
                        { on_state = function() return true end }
                    )
                    assert(bin_res.is_error == true, "binary read must return error result")
                    local patch_res = tools:execute(
                        {
                            id = "call_apply_patch_guard",
                            name = "apply_patch",
                            arguments = {
                                input = "*** Begin Patch\n*** Update File: guard.txt\n@@\n-before\n+after\n*** End Patch",
                            },
                        },
                        { on_state = function() return true end }
                    )
                    assert(patch_res.is_error == true, "unread apply_patch target must return error result")
                    local ok_bad = pcall(mare.exec.run, {
                        tool = "bad/tool",
                        tool_call_id = "call_bad_exec",
                        session_id = "sid=secret",
                        session_generation = "1",
                        execution_id = "exec_bad_1",
                        unconfined = true,
                    }, function()
                        error(mare.error("RAW_LEAK/bad", "RAW_ERR_MSG_SECRET"), 0)
                    end)
                    assert(not ok_bad)
                    local ok_valid = pcall(mare.exec.run, {
                        tool = "probe_tool",
                        tool_call_id = "call_valid_exec",
                        session_id = "sid_ok",
                        session_generation = "1",
                        execution_id = "exec_valid_1",
                        unconfined = true,
                    }, function()
                        error(mare.error("denied", "DENIED_MSG_SECRET"), 0)
                    end)
                    assert(not ok_valid)
                    return #results, tostring(bin_res.error_code), tostring(patch_res.error_code)
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(count, 7);
            assert_eq!(bin_code, "binary_file", "caller-visible binary read code must stay unqualified");
            assert_eq!(patch_code, "fs_guard", "caller-visible apply_patch guard code must stay unqualified");
        }

        let log = buf.contents();
        let records = parse_log_records(&log);
        let exec_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::exec").collect();

        for forbidden in [
            "META_SECRET_TOKEN_99",
            "bad/tool",
            "sid=secret",
            "SECRET_UNLISTED_CODE",
            "private_token",
            "sandbox_private_token",
            "RAW_LEAK/bad",
            "RAW_ERR_MSG_SECRET",
            "DENIED_MSG_SECRET",
        ] {
            assert!(!log.contains(forbidden), "allowlist/projection must strip {forbidden}:\n{log}");
        }

        // A projected call id normalizes cleanly to "-" (unsafe tool names are covered by `bad/tool` below:
        // tools.register rejects them, #1150).
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("tool execution finished")
                    && r.has(&[("phase", "finish"), ("tool", "probe_tool"), ("tool_call_id", "-"), ("outcome", "ok")])
            }),
            "expected allowlist-normalized tool_call_id='-':\n{log}"
        );

        // Real binary read and apply_patch fs_guard keep caller-visible codes unqualified while trace qualifies them.
        for (call_id, tool_name, expected_code) in [
            ("call_binary_read", "read", "tools.binary_file"),
            ("call_apply_patch_guard", "apply_patch", "tools.fs_guard"),
        ] {
            assert_eq!(
                exec_records
                    .iter()
                    .filter(|r| {
                        r.raw.contains("tool execution finished")
                            && r.has(&[
                                ("phase", "finish"),
                                ("tool", tool_name),
                                ("tool_call_id", call_id),
                                ("outcome", "error"),
                                ("error_code", expected_code),
                            ])
                    })
                    .count(),
                1,
                "expected 1 Lua finish record for {call_id} carrying {expected_code}:\n{log}"
            );
        }

        // Result error_code allowlist & ossandbox normalizer.
        for (call_id, expected_code) in [
            ("call_bad_res", "-"),
            ("call_lower_unknown", "-"),
            ("call_sandbox_unknown", "-"),
            ("call_non_utf8_res", "-"),
            ("call_sandbox_native", "sandbox.invalid_root"),
            ("call_valid_res", "persist_failed"),
            ("call_domain_res", "probe.bad_input"),
        ] {
            assert!(
                exec_records.iter().any(|r| {
                    r.raw.contains("tool execution finished")
                        && r.has(&[
                            ("phase", "finish"),
                            ("tool_call_id", call_id),
                            ("outcome", "error"),
                            ("error_code", expected_code),
                        ])
                }),
                "expected {call_id} error_code={expected_code}:\n{log}"
            );
        }

        // Rust exec_ctx recalled structured mare.Error: invalid code falls back to "tool_error", valid vocabulary code kept.
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("exec context failed")
                    && r.has(&[
                        ("phase", "finish"),
                        ("tool", "-"),
                        ("session_id", "-"),
                        ("tool_call_id", "call_bad_exec"),
                        ("outcome", "error"),
                        ("error_code", "tool_error"),
                    ])
            }),
            "expected Rust exec_ctx to reject unlisted mare.Error code and unsafe meta:\n{log}"
        );
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("exec context failed")
                    && r.has(&[
                        ("phase", "finish"),
                        ("tool_call_id", "call_valid_exec"),
                        ("outcome", "error"),
                        ("error_code", "denied"),
                    ])
            }),
            "expected Rust exec_ctx to retain valid mare.Error code 'denied':\n{log}"
        );

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn non_utf8_tool_result_preserves_raw_bytes_under_exec_debug_logging() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("raw-probe.lua"),
            r#"return {
                name = "raw-probe",
                inject = { "tools", "bus" },
                apply = function(ctx)
                    ctx.tools:register("raw_probe_tool", {
                        description = "raw probe",
                        parameters = { type = "object", properties = {} },
                        side_effect = "read",
                        idempotent = true,
                        execute = function() return { content = "ok", is_error = true } end,
                    })
                    ctx:on("tool/after", function(data, ev)
                        if data.call.name == "raw_probe_tool" then
                            data.result.details = { raw = "prefix\228\184suffix" }
                            data.result.error_code = "raw\228\184code"
                        end
                        return ev.next(data)
                    end)
                end,
            }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);

        let buf = BufWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info,mare::exec=debug"))
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(sub);
            h.lua()
                .load(
                    r#"
                    assert(not mare.projection.active(), "test requires inactive projection")
                    local tools = C.cordis:get("tools")
                    local res = tools:execute(
                        { id = "call_raw_inactive", name = "raw_probe_tool", arguments = {} },
                        { on_state = function() return true end }
                    )
                    assert(res.is_error == true)
                    assert(
                        type(res.details) == "table" and res.details.raw == "prefix\228\184suffix",
                        "expected raw non-UTF-8 bytes to survive when projection is inactive"
                    )
                "#,
                )
                .eval_async::<()>()
                .await
                .unwrap();
        }

        let log = buf.contents();
        let records = parse_log_records(&log);
        assert_eq!(
            records
                .iter()
                .filter(|r| {
                    r.target == "mare::exec"
                        && r.raw.contains("tool execution finished")
                        && r.has(&[
                            ("phase", "finish"),
                            ("tool", "raw_probe_tool"),
                            ("tool_call_id", "call_raw_inactive"),
                            ("outcome", "error"),
                            ("error_code", "-"),
                        ])
                })
                .count(),
            1,
            "expected clean mare::exec finish record with sanitized error_code='-':\n{log}"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn exec_debug_logs_track_session_epoch_across_switch_and_resume() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "note.txt" } }] },
            { "text": "done-a" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "note.txt" } }] },
            { "text": "done-b" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "note.txt" } }] },
            { "text": "done-a2" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        std::fs::write(h.cwd().join("note.txt"), "EPOCH_ROTATION_FILE_SECRET\n").unwrap();

        let buf = BufWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info,mare::exec=debug"))
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();

        let (sid_a, epoch_a) = h.kernel.event_log().session_identity();
        let sid_a = sid_a.expect("initial session_id A");
        let saved_path: String;
        let sid_b: String;
        let epoch_b: String;
        let sid_a2: String;
        let epoch_a2: String;

        {
            let _guard = tracing::subscriber::set_default(sub);
            h.prompt("read stage 1", json!({})).await.unwrap();
            saved_path = eval(&h, "return S:info().path").await;

            eval::<()>(&h, "S:switch({ kind = 'new' })").await;
            let (maybe_b, eb) = h.kernel.event_log().session_identity();
            sid_b = maybe_b.expect("switched session_id B");
            epoch_b = eb;
            h.prompt("read stage 2", json!({})).await.unwrap();

            global(&h, "SAVED_PATH", saved_path);
            eval::<()>(&h, "S:switch({ kind = 'load', path = SAVED_PATH })").await;
            let (maybe_a2, ea2) = h.kernel.event_log().session_identity();
            sid_a2 = maybe_a2.expect("resumed session_id A");
            epoch_a2 = ea2;
            h.prompt("read stage 3", json!({})).await.unwrap();
        }

        assert_ne!(sid_a, sid_b, "new session B must have a distinct session_id");
        assert_eq!(sid_a2, sid_a, "resumed session must restore session_id A");
        assert_ne!(epoch_a, epoch_b, "epoch B must differ from epoch A");
        assert_ne!(epoch_b, epoch_a2, "resumed epoch A2 must differ from epoch B");
        assert_ne!(epoch_a, epoch_a2, "resumed epoch A2 must differ from initial epoch A");

        let log = buf.contents();
        assert!(!log.contains("EPOCH_ROTATION_FILE_SECRET"), "{log}");
        let records = parse_log_records(&log);
        let exec_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::exec").collect();

        let lua_starts: Vec<&LogRecord> = exec_records
            .iter()
            .copied()
            .filter(|r| r.raw.contains("tool execution started") && r.field("phase") == Some("start"))
            .collect();
        let lua_finishes: Vec<&LogRecord> = exec_records
            .iter()
            .copied()
            .filter(|r| r.raw.contains("tool execution finished") && r.field("phase") == Some("finish"))
            .collect();
        let rust_starts: Vec<&LogRecord> = exec_records
            .iter()
            .copied()
            .filter(|r| r.raw.contains("exec context started") && r.field("phase") == Some("start"))
            .collect();
        let rust_finishes: Vec<&LogRecord> = exec_records
            .iter()
            .copied()
            .filter(|r| r.raw.contains("exec context finished") && r.field("phase") == Some("finish"))
            .collect();

        assert_eq!(lua_starts.len(), 3, "expected 3 Lua start records across A -> B -> A:\n{log}");
        assert_eq!(lua_finishes.len(), 3, "expected 3 Lua finish records across A -> B -> A:\n{log}");
        assert_eq!(rust_starts.len(), 3, "expected 3 Rust start records across A -> B -> A:\n{log}");
        assert_eq!(rust_finishes.len(), 3, "expected 3 Rust finish records across A -> B -> A:\n{log}");

        for (idx, (exp_sid, exp_epoch)) in
            [(&sid_a, &epoch_a), (&sid_b, &epoch_b), (&sid_a2, &epoch_a2)].iter().enumerate()
        {
            assert_eq!(lua_starts[idx].field("tool"), Some("read"));
            assert_eq!(lua_finishes[idx].field("outcome"), Some("ok"));
            assert_eq!(rust_finishes[idx].field("outcome"), Some("ok"));
            let call_id = lua_starts[idx].field("tool_call_id").unwrap();
            assert!(is_nonempty_id(Some(call_id)));
            for rec in [lua_starts[idx], lua_finishes[idx], rust_starts[idx], rust_finishes[idx]] {
                assert_eq!(rec.field("session_id"), Some(exp_sid.as_str()), "stage {idx} session_id mismatch:\n{log}");
                assert_eq!(
                    rec.field("session_epoch"),
                    Some(exp_epoch.as_str()),
                    "stage {idx} session_epoch mismatch:\n{log}"
                );
                assert_eq!(rec.field("tool_call_id"), Some(call_id));
            }
        }

        h.shutdown().await;
    })
    .await;
}
