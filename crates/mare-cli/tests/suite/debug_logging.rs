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
    assert!(
        !home_default.path().join("state/log").exists(),
        "default MARE_LOG=info must preserve lazy writer zero-I/O behavior without creating log dir"
    );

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
            "-p",
            "RAW_PROMPT_SECRET Bearer sk-secret-1234567890abcdefghij",
        ])
        .env("MARE_HOME", home_debug.path())
        .env("MARE_FAUX_SCRIPT", &script_debug)
        .env("MARE_LOG", "debug")
        .stdin(Stdio::null())
        .run_output();
    assert!(out_debug.status.success(), "debug headless run failed: {out_debug:?}");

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
    let records = parse_log_records(&log);
    assert!(!records.is_empty(), "expected DEBUG records in mare.log:\n{log}");
    assert!(
        records.iter().any(|r| {
            r.level == "DEBUG"
                && r.target == "mare::dispatch"
                && r.field("phase") == Some("dispatch")
                && r.field("session_id") == Some(actual_sid.as_str())
                && is_nonempty_id(r.field("session_epoch"))
                && is_nonempty_id(r.field("turn_id"))
                && r.field("seq").is_some()
                && r.field("outcome").is_some()
        }),
        "expected shared kernel dispatch debug records matching session_id={actual_sid} with non-empty epoch/turn:\n{log}"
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

    let read_lua_start = lua_starts
        .iter()
        .copied()
        .find(|r| r.field("tool") == Some("read"))
        .unwrap_or_else(|| panic!("expected Lua tool execution start record for read:\n{log}"));
    let read_call_id = read_lua_start.field("tool_call_id").unwrap();
    let read_epoch = read_lua_start.field("session_epoch").unwrap();
    assert!(is_nonempty_id(Some(read_call_id)), "expected real tool_call_id:\n{log}");
    assert_eq!(read_lua_start.field("session_id"), Some(actual_sid.as_str()));
    assert!(is_nonempty_id(Some(read_epoch)), "expected real session_epoch:\n{log}");
    assert_eq!(
        lua_finishes
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "finish"),
                    ("tool", "read"),
                    ("tool_call_id", read_call_id),
                    ("session_id", actual_sid.as_str()),
                    ("session_epoch", read_epoch),
                    ("outcome", "ok"),
                    ("error_code", "-"),
                ])
            })
            .count(),
        1,
        "expected correlated Lua finish record for read:\n{log}"
    );
    assert!(
        rust_starts[0].has(&[
            ("phase", "start"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", actual_sid.as_str()),
            ("session_epoch", read_epoch),
        ]) && rust_finishes[0].has(&[
            ("phase", "finish"),
            ("tool", "read"),
            ("tool_call_id", read_call_id),
            ("session_id", actual_sid.as_str()),
            ("session_epoch", read_epoch),
            ("outcome", "ok"),
        ]),
        "expected correlated Rust mare::exec boundary records for read:\n{log}"
    );

    let missing_lua_start = lua_starts
        .iter()
        .copied()
        .find(|r| r.field("tool") == Some("missing_tool_probe"))
        .unwrap_or_else(|| panic!("expected Lua tool execution start record for missing_tool_probe:\n{log}"));
    let missing_call_id = missing_lua_start.field("tool_call_id").unwrap();
    assert!(is_nonempty_id(Some(missing_call_id)) && missing_call_id != read_call_id);
    assert_eq!(missing_lua_start.field("session_id"), Some(actual_sid.as_str()));
    assert_eq!(
        lua_finishes
            .iter()
            .filter(|r| {
                r.has(&[
                    ("phase", "finish"),
                    ("tool", "missing_tool_probe"),
                    ("tool_call_id", missing_call_id),
                    ("session_id", actual_sid.as_str()),
                    ("session_epoch", read_epoch),
                    ("outcome", "error"),
                ])
            })
            .count(),
        1,
        "expected correlated Lua error finish record for missing_tool_probe:\n{log}"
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

    let actual_sid = single_session_id(home.path());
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

    let mut seen_call_ids = std::collections::BTreeSet::new();
    let mut assert_tool_pair = |tool: &str, expected_outcome: &str| {
        let starts: Vec<&&LogRecord> = all_lua_starts.iter().filter(|r| r.field("tool") == Some(tool)).collect();
        let finishes: Vec<&&LogRecord> =
            all_lua_finishes.iter().filter(|r| r.has(&[("tool", tool), ("outcome", expected_outcome)])).collect();
        assert_eq!(starts.len(), 1, "expected 1 Lua start record for tool={tool}:\n{log}");
        assert_eq!(
            finishes.len(),
            1,
            "expected 1 Lua finish record for tool={tool} outcome={expected_outcome}:\n{log}"
        );
        let call_id = starts[0].field("tool_call_id").unwrap();
        assert!(is_nonempty_id(Some(call_id)), "expected non-empty tool_call_id for {tool}:\n{log}");
        assert!(seen_call_ids.insert(call_id.to_owned()), "duplicate tool_call_id {call_id}:\n{log}");
        assert_eq!(starts[0].field("session_id"), Some(actual_sid.as_str()));
        assert_eq!(finishes[0].field("session_id"), Some(actual_sid.as_str()));
        assert!(is_nonempty_id(starts[0].field("session_epoch")));
        assert_eq!(starts[0].field("tool_call_id"), finishes[0].field("tool_call_id"));
        assert_eq!(starts[0].field("session_epoch"), finishes[0].field("session_epoch"));
    };

    assert_tool_pair("read", "ok");
    assert_tool_pair("write", "refused");
    assert_tool_pair("missing_tool_probe", "error");

    assert!(
        all_rust_finishes[0].has(&[
            ("phase", "finish"),
            ("tool", "read"),
            ("session_id", actual_sid.as_str()),
            ("outcome", "ok"),
        ]),
        "expected Rust mare::exec finish record for allowed read tool:\n{log}"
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

    let mut cmd = mare_cmd();
    cmd.current_dir(&cwd)
        .args(["--rpc"])
        .env("MARE_HOME", home.path())
        .env("MARE_LOG", "info,mare::rpc=debug,mare::plugin_lifecycle=debug")
        .stderr(Stdio::piped());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);

    let init =
        rpc.call("initialize", json!({ "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": {} }));
    assert!(init.get("protocol_version").is_some(), "{init}");

    let err_resp = rpc.call_raw("unknown.method", json!({ "secret_field": "RPC_RAW_PAYLOAD_SECRET" }), |_| json!(null));
    assert!(err_resp.get("error").is_some(), "{err_resp}");

    // Send two concurrent `session.create` calls with distinct IDs so request_id correlation is required.
    let req_a = rpc.request("session.create", json!({}));
    let req_b = rpc.request("session.create", json!({}));
    let mut sid_a = None;
    let mut sid_b = None;
    while sid_a.is_none() || sid_b.is_none() {
        let msg = rpc.read();
        if msg["id"] == req_a {
            sid_a = msg["result"]["session_id"].as_str().map(str::to_owned);
            assert!(sid_a.is_some(), "{msg}");
        } else if msg["id"] == req_b {
            sid_b = msg["result"]["session_id"].as_str().map(str::to_owned);
            assert!(sid_b.is_some(), "{msg}");
        }
    }
    let sid_a = sid_a.unwrap();

    // Verify real non-empty `session_id` and `turn_id` correlation on `mare::rpc`.
    let req_agent_get = rpc.request("agent.get", json!({ "session_id": sid_a }));
    let req_agent_cancel = rpc.request("agent.cancel", json!({ "session_id": sid_a, "turn_id": "turn-rpc-corr-1" }));
    let mut got_get = false;
    let mut got_cancel = false;
    while !got_get || !got_cancel {
        let msg = rpc.read();
        if msg["id"] == req_agent_get {
            assert!(msg.get("result").is_some(), "{msg}");
            got_get = true;
        } else if msg["id"] == req_agent_cancel {
            assert!(msg.get("result").is_some(), "{msg}");
            got_cancel = true;
        }
    }

    let _ = rpc.call("shutdown", json!({}));
    rpc.kill_and_wait();

    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    assert!(!log.contains("RPC_RAW_PAYLOAD_SECRET"), "rpc debug log must not leak raw payload:\n{log}");

    let records = parse_log_records(&log);
    let rpc_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::rpc").collect();
    assert_eq!(
        rpc_records.iter().filter(|r| r.field("phase") == Some("start")).count(),
        7,
        "expected exact total 7 rpc start records:\n{log}"
    );
    assert_eq!(
        rpc_records.iter().filter(|r| r.field("phase") == Some("finish")).count(),
        7,
        "expected exact total 7 rpc finish records:\n{log}"
    );

    assert!(
        rpc_records.iter().any(|r| { r.has(&[("request_id", "n:1"), ("phase", "start"), ("method", "initialize")]) })
            && rpc_records.iter().any(|r| {
                r.has(&[("request_id", "n:1"), ("phase", "finish"), ("method", "initialize"), ("outcome", "ok")])
            }),
        "expected correlated start+finish records for initialize:\n{log}"
    );
    assert!(
        rpc_records
            .iter()
            .any(|r| { r.has(&[("request_id", "n:2"), ("phase", "start"), ("method", "unknown.method")]) })
            && rpc_records.iter().any(|r| {
                r.has(&[
                    ("request_id", "n:2"),
                    ("phase", "finish"),
                    ("method", "unknown.method"),
                    ("outcome", "error"),
                    ("error_code", "method_not_found"),
                ])
            }),
        "expected correlated error record with error_code for unknown.method:\n{log}"
    );
    for req_id in [format!("n:{req_a}"), format!("n:{req_b}")] {
        assert_eq!(
            rpc_records
                .iter()
                .filter(|r| r.has(&[("request_id", req_id.as_str()), ("phase", "start"), ("method", "session.create")]))
                .count(),
            1,
            "expected 1 start record for concurrent session.create request_id={req_id}:\n{log}"
        );
        assert_eq!(
            rpc_records
                .iter()
                .filter(|r| {
                    r.has(&[
                        ("request_id", req_id.as_str()),
                        ("phase", "finish"),
                        ("method", "session.create"),
                        ("outcome", "ok"),
                    ])
                })
                .count(),
            1,
            "expected 1 finish record for concurrent session.create request_id={req_id}:\n{log}"
        );
    }
    let agent_get_tag = format!("n:{req_agent_get}");
    assert!(
        rpc_records.iter().any(|r| {
            r.has(&[
                ("request_id", agent_get_tag.as_str()),
                ("phase", "start"),
                ("method", "agent.get"),
                ("session_id", sid_a.as_str()),
            ])
        }) && rpc_records.iter().any(|r| {
            r.has(&[
                ("request_id", agent_get_tag.as_str()),
                ("phase", "finish"),
                ("method", "agent.get"),
                ("session_id", sid_a.as_str()),
                ("outcome", "ok"),
            ])
        }),
        "expected correlated real session_id on agent.get:\n{log}"
    );
    let agent_cancel_tag = format!("n:{req_agent_cancel}");
    assert!(
        rpc_records.iter().any(|r| {
            r.has(&[
                ("request_id", agent_cancel_tag.as_str()),
                ("phase", "start"),
                ("method", "agent.cancel"),
                ("session_id", sid_a.as_str()),
                ("turn_id", "turn-rpc-corr-1"),
            ])
        }) && rpc_records.iter().any(|r| {
            r.has(&[
                ("request_id", agent_cancel_tag.as_str()),
                ("phase", "finish"),
                ("method", "agent.cancel"),
                ("session_id", sid_a.as_str()),
                ("turn_id", "turn-rpc-corr-1"),
                ("outcome", "ok"),
            ])
        }),
        "expected correlated real session_id and turn_id on agent.cancel:\n{log}"
    );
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
                inject = { "tools" },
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
                            elseif args.mode == "valid_result_code" then
                                return { content = "persist err", is_error = true, error_code = "persist_failed" }
                            elseif args.mode == "domain_result_code" then
                                return { content = "domain err", is_error = true, error_code = "probe.bad_input" }
                            elseif args.mode == "bad_exec_error" then
                                error(mare.Error("RAW_LEAK/bad", "RAW_ERR_MSG_SECRET"))
                            elseif args.mode == "valid_exec_error" then
                                error(mare.Error("denied", "DENIED_MSG_SECRET"))
                            end
                            return { content = "ok" }
                        end,
                    })
                    ctx.tools:register("unsafe/name secret", {
                        description = "unsafe",
                        parameters = { type = "object", properties = {} },
                        side_effect = "read",
                        idempotent = true,
                        execute = function() return { content = "ok" } end,
                    })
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
            let count: usize = h
                .lua()
                .load(
                    r#"
                    local tools = C.cordis:get("tools")
                    local results = {}
                    local calls = {
                        { id = "id META_SECRET_TOKEN_99 /bad", name = "unsafe/name secret", arguments = {} },
                        { id = "call_bad_res", name = "probe_tool", arguments = { mode = "bad_result_code" } },
                        { id = "call_valid_res", name = "probe_tool", arguments = { mode = "valid_result_code" } },
                        { id = "call_domain_res", name = "probe_tool", arguments = { mode = "domain_result_code" } },
                    }
                    for _, c in ipairs(calls) do
                        local r = tools:execute(c, { on_state = function() return true end })
                        results[#results + 1] = { id = c.id, is_error = r.is_error == true, error_code = r.error_code }
                    end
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
                    return #results
                "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert_eq!(count, 4);
        }

        let log = buf.contents();
        let records = parse_log_records(&log);
        let exec_records: Vec<&LogRecord> = records.iter().filter(|r| r.target == "mare::exec").collect();

        for forbidden in [
            "META_SECRET_TOKEN_99",
            "unsafe/name",
            "bad/tool",
            "sid=secret",
            "SECRET_UNLISTED_CODE",
            "RAW_LEAK/bad",
            "RAW_ERR_MSG_SECRET",
            "DENIED_MSG_SECRET",
        ] {
            assert!(!log.contains(forbidden), "allowlist/projection must strip {forbidden}:\n{log}");
        }

        // Disallowed tool name & projected call id normalize cleanly to "-".
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("tool execution finished")
                    && r.has(&[("phase", "finish"), ("tool", "-"), ("tool_call_id", "-"), ("outcome", "ok")])
            }),
            "expected allowlist-normalized tool='-' and tool_call_id='-':\n{log}"
        );

        // Result error_code allowlist: unlisted -> "-", core -> "persist_failed", domain -> "probe.bad_input".
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("tool execution finished")
                    && r.has(&[
                        ("phase", "finish"),
                        ("tool_call_id", "call_bad_res"),
                        ("outcome", "error"),
                        ("error_code", "-"),
                    ])
            }),
            "expected unlisted result error_code sanitized to '-':\n{log}"
        );
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("tool execution finished")
                    && r.has(&[
                        ("phase", "finish"),
                        ("tool_call_id", "call_valid_res"),
                        ("outcome", "error"),
                        ("error_code", "persist_failed"),
                    ])
            }),
            "expected valid core result error_code preserved:\n{log}"
        );
        assert!(
            exec_records.iter().any(|r| {
                r.raw.contains("tool execution finished")
                    && r.has(&[
                        ("phase", "finish"),
                        ("tool_call_id", "call_domain_res"),
                        ("outcome", "error"),
                        ("error_code", "probe.bad_input"),
                    ])
            }),
            "expected valid domain result error_code preserved:\n{log}"
        );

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
