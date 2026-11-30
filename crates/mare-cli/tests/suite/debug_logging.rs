//! Regression tests for metadata-only debug logging controlled by `MARE_LOG`.

use std::io::Write;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use mlua::{MultiValue, Value};
use serde_json::json;
use tracing_subscriber::EnvFilter;

use crate::common::*;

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

    assert!(log.contains("DEBUG"), "expected DEBUG records in mare.log:\n{log}");
    assert!(
        log.contains("mare::dispatch") && log.contains("session_id=") && log.contains("session_epoch="),
        "expected shared kernel dispatch debug records with correlation fields:\n{log}"
    );
    assert!(
        log.contains("tool=read") && log.contains("outcome=ok"),
        "expected successful tool execution debug record:\n{log}"
    );
    assert!(
        log.contains("tool=missing_tool_probe") && log.contains("outcome=error"),
        "expected failing tool execution debug record:\n{log}"
    );
    assert!(log.contains("mare::exec"), "expected Rust exec boundary debug records:\n{log}");
    assert!(
        log.contains("mare::plugin_lifecycle")
            && log.contains("startup_start")
            && log.contains("startup_finish")
            && log.contains("shutdown_finish"),
        "expected plugin lifecycle debug records:\n{log}"
    );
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

    let created = rpc.call("session.create", json!({}));
    assert!(created.get("session_id").is_some(), "{created}");

    let _ = rpc.call("shutdown", json!({}));
    rpc.kill_and_wait();

    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap();
    assert!(
        log.contains("mare::rpc") && log.contains("method=initialize") && log.contains("outcome=ok"),
        "expected initialize rpc debug log:\n{log}"
    );
    assert!(
        log.contains("method=unknown.method") && log.contains("outcome=error") && log.contains("error_code="),
        "expected failing rpc debug log with error code:\n{log}"
    );
    assert!(log.contains("method=session.create"), "expected session.create rpc debug log:\n{log}");
    assert!(!log.contains("RPC_RAW_PAYLOAD_SECRET"), "rpc debug log must not leak raw payload:\n{log}");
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
                            ["checked-ok"] = { doc = "checked ok", mode = "emit", expose = "process" },
                            ["checked-err"] = { doc = "checked err", mode = "emit", expose = "process" },
                            bail = { doc = "bail", mode = "bail", expose = "process" },
                            ["bail-empty"] = { doc = "bail empty", mode = "bail", expose = "process" },
                            wf = { doc = "wf", mode = "waterfall", expose = "process" },
                            ["wf-err"] = { doc = "wf err", mode = "waterfall", expose = "process" },
                        },
                    },
                },
                apply = function(ctx)
                    _G.DISPATCH_SEEN = {}
                    ctx:on("probe/emit", function(d) DISPATCH_SEEN[#DISPATCH_SEEN + 1] = "emit:" .. tostring(d.secret or "") end)
                    ctx:on("probe/checked-ok", function() DISPATCH_SEEN[#DISPATCH_SEEN + 1] = "checked-ok" end)
                    ctx:on("probe/checked-err", function() error("CHECKED_BOOM_SECRET") end)
                    ctx:on("probe/bail", function(d) return "winner:" .. tostring(d.k) end)
                    ctx:on("probe/wf", function(v, next) return next(v .. "+a") end)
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

        // 2. `debug` filter captures 1 record per dispatch, with correlation and no payload leaks.
        let dbg_buf = BufWriter::default();
        let dbg_sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("info,mare::dispatch=debug,mare::plugin_lifecycle=debug"))
            .with_ansi(false)
            .with_writer(dbg_buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(dbg_sub);
            k.emit_json("probe/emit", json!({ "secret": "DBG_PAYLOAD_SECRET", "turn_id": "t-dbg-1" })).await;
            k.emit_checked("probe/checked-ok", MultiValue::new()).await.unwrap();
            let err_checked = k.emit_checked("probe/checked-err", MultiValue::new()).await.unwrap_err();
            assert!(err_checked.to_string().contains("CHECKED_BOOM_SECRET"), "{err_checked}");

            let bailed = k.bail_json("probe/bail", json!({ "k": "BAIL_SECRET" })).await;
            assert_eq!(bailed, Some(json!("winner:BAIL_SECRET")));
            let missed = k.bail("probe/bail-empty", MultiValue::new()).await;
            assert!(matches!(missed, Value::Nil));

            let wf_in = Value::String(k.lua().create_string("seed").unwrap());
            let wf_out = k.waterfall("probe/wf", wf_in, MultiValue::new()).await;
            assert_eq!(wf_out.as_string().and_then(|s| s.to_str().ok()).as_deref(), Some("seed+a"));

            let wf_err_in = Value::String(k.lua().create_string("seed").unwrap());
            let wf_err = k.waterfall_checked("probe/wf-err", wf_err_in, MultiValue::new()).await.unwrap_err();
            assert!(wf_err.to_string().contains("WATERFALL_BOOM_SECRET"), "{wf_err}");

            let Err(reload_err) = k.reload_report_in_host_transaction(Some("no-such-plugin")).await else {
                panic!("expected unknown plugin reload error");
            };
            assert!(reload_err.to_string().contains("unknown plugin"), "{reload_err}");
        }

        let out = dbg_buf.contents();
        let dispatch_lines: Vec<&str> = out.lines().filter(|l| l.contains("mare::dispatch")).collect();
        // Exactly 7 dispatches above (emit, emit_checked ok, emit_checked err, bail handled,
        // bail unhandled, waterfall, waterfall_checked err) -> 7 lines, zero duplicates.
        assert_eq!(dispatch_lines.len(), 7, "expected 7 dispatch lines without duplicates:\n{out}");
        assert!(out.contains("mode=emit event=probe/emit") && out.contains("turn_id=\"t-dbg-1\""), "{out}");
        assert!(out.contains("mode=emit_checked event=probe/checked-ok") && out.contains("outcome=ok"), "{out}");
        assert!(out.contains("mode=emit_checked event=probe/checked-err") && out.contains("outcome=error"), "{out}");
        assert!(out.contains("mode=bail event=probe/bail") && out.contains("outcome=handled"), "{out}");
        assert!(out.contains("mode=bail event=probe/bail-empty") && out.contains("outcome=unhandled"), "{out}");
        assert!(out.contains("mode=waterfall event=probe/wf") && out.contains("outcome=ok"), "{out}");
        assert!(
            out.contains("mode=waterfall_checked event=probe/wf-err") && out.contains("outcome=error"),
            "{out}"
        );
        assert!(
            out.contains("mare::plugin_lifecycle")
                && out.contains("phase=\"reload_finish\"")
                && out.contains("error_code=\"unknown_plugin\""),
            "{out}"
        );
        for forbidden in ["DBG_PAYLOAD_SECRET", "BAIL_SECRET"] {
            assert!(!out.contains(forbidden), "dispatch debug log must not leak {forbidden}:\n{out}");
        }
        for line in &dispatch_lines {
            for forbidden in ["CHECKED_BOOM_SECRET", "WATERFALL_BOOM_SECRET"] {
                assert!(!line.contains(forbidden), "mare::dispatch must not leak listener error text {forbidden}: {line}");
            }
        }
        h.shutdown().await;
    })
    .await;
}
