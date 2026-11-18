//! Command-line behaviour of the real binary: prompt from piped stdin (after Codex
//! exec/tests/suite/prompt_stdin.rs), headless output and signals, RPC input limits, config
//! warnings, `--set` validation, `mare doctor` colour / JSON, version and completion.

use std::io::Read;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use crate::common::*;
use serde_json::{Value, json};

/// `mare -p … <args>` with `stdin` piped in: (exit code, stdout, stderr).
fn headless(home: &std::path::Path, args: &[&str], stdin: Option<&[u8]>) -> (Option<i32>, String, String) {
    let mut c = mare_cmd();
    c.args(["-p", "--model", "faux/echo", "--no-session"])
        .args(args)
        .env("MARE_HOME", home)
        .env_remove("NO_COLOR")
        .current_dir(home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = c.spawn().unwrap();
    if let Some(data) = stdin {
        let mut w = child.stdin.take().unwrap();
        w.write_all(data).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn piped_stdin_is_appended_read_with_dash_or_alone_and_empty_input_is_handled() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    // a prompt argument + piped stdin: appended as a <stdin> block
    let (code, out, err) = headless(h, &["Summarize this"], Some(b"my output\n"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: Summarize this\n\n<stdin>\nmy output\n</stdin>", "{out}");
    // a prompt argument + empty stdin: the prompt alone
    let (code, out, err) = headless(h, &["Summarize this"], Some(b""));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: Summarize this");
    // `-`: stdin is the prompt
    let (code, out, err) = headless(h, &["-"], Some(b"prompt from stdin\n"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: prompt from stdin");
    // no prompt argument: piped stdin is the prompt
    let (code, out, err) = headless(h, &[], Some(b"prompt from stdin\n"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: prompt from stdin");
    // `-` with empty stdin, and invalid UTF-8: usage errors (exit 2), said clearly
    let (code, _, err) = headless(h, &["-"], Some(b""));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("no prompt provided via stdin"), "{err}");
    let (code, _, err) = headless(h, &["-"], Some(b"bad \xff\xfe bytes"));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("not valid UTF-8"), "{err}");
}

/// An inherited pipe that never reaches EOF doesn't hang a run that has a prompt argument.
#[test]
fn a_stdin_pipe_without_eof_does_not_hang_a_prompt_argument() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["-p", "--model", "faux/echo", "--no-session", "hello"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _keep_open = child.stdin.take().unwrap();
    let t0 = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "the run waited for stdin forever");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert_eq!(out.trim_end(), "echo: hello");
}

/// stdout closed under a `--json` run (`| head -1`): the turn stops and mare leaves quietly —
/// no panic, no crash report, no "failed printing" noise.
#[cfg(unix)]
#[test]
fn headless_stops_quietly_when_stdout_is_closed() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    // a slow, long stream: the run would take ~20 s if it kept going for nobody
    std::fs::write(&script, json!([{ "text": "x".repeat(2000), "delay_ms": 10 }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--json", "--model", "faux/echo", "--no-session", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    assert!(first.contains("\"session\""), "{first}");
    drop(out); // the reader goes away, like `head -1`
    let t0 = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(15), "kept running after stdout closed");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut err = String::new();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert_eq!(status.code(), Some(141), "{err}");
    assert!(!err.contains("panicked") && !err.contains("crash"), "{err}");
    assert!(!home.path().join("state/crashes").exists(), "no crash report");
}

/// SIGTERM during a headless turn: the turn is stopped, plugins shut down, mare exits.
#[cfg(unix)]
#[test]
fn headless_sigterm_ends_the_run() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": "touch started; sleep 30" } }] }, { "text": "done" }])
            .to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--json", "--model", "faux/echo", "--no-session", "--yolo", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    while !home.path().join("started").exists() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "the command never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let t0 = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(15), "SIGTERM didn't end the run");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "settled", "{stdout}");
    assert_eq!(last["data"]["exit_code"], 1, "{last}");
    assert_eq!(out.status.code(), Some(1));
}

/// RPC input: a malformed line, an oversized line and an unknown method each get their error,
/// and the connection keeps working.
#[test]
fn rpc_rejects_malformed_oversized_and_unknown_requests_and_keeps_going() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut w = child.stdin.take().unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    // responses only (skip notifications)
    let mut next = || loop {
        let mut l = String::new();
        assert!(r.read_line(&mut l).unwrap() > 0, "rpc closed");
        let v: Value = serde_json::from_str(&l).unwrap();
        if v.get("id").is_some() || v.get("error").is_some() {
            return v;
        }
    };
    w.write_all(b"{not json\n").unwrap();
    assert_eq!(next()["error"]["code"], -32700);
    // one line over the 64 MiB limit
    let big = vec![b'x'; 64 * 1024 * 1024 + 16];
    w.write_all(&big).unwrap();
    w.write_all(b"\n").unwrap();
    assert_eq!(next()["error"]["code"], -32600);
    w.write_all(format!("{}\n", json!({ "jsonrpc": "2.0", "id": 7, "method": "no/such" })).as_bytes()).unwrap();
    let v = next();
    assert_eq!((v["id"].as_i64(), v["error"]["code"].as_i64()), (Some(7), Some(-32601)), "{v}");
    w.write_all(format!("{}\n", json!({ "jsonrpc": "2.0", "id": 8, "method": "status.get" })).as_bytes()).unwrap();
    let v = next();
    assert_eq!((v["id"].as_i64(), v["error"]["code"].as_i64()), (Some(8), Some(-32600)), "{v}");
    w.write_all(
        format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": 9, "method": "initialize", "params": { "protocolVersion": "2.0" } })
        )
        .as_bytes(),
    )
    .unwrap();
    let v = next();
    assert_eq!(v["id"], 9, "{v}");
    assert!(v.get("result").is_some(), "initialize failed after bad input: {v}");
    w.write_all(format!("{}\n", json!({ "jsonrpc": "2.0", "id": 10, "method": "status.get" })).as_bytes()).unwrap();
    let v = next();
    assert_eq!(v["id"], 10, "{v}");
    assert!(v.get("result").is_some(), "still serving after bad input: {v}");
    drop(w);
    let _ = child.wait();
}

/// Headless runs print configuration warnings on stderr; `--strict-config` refuses to start.
#[test]
fn headless_prints_config_warnings_and_strict_config_refuses() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("init.lua"), "mare.o.scrol_lines = 5\n").unwrap();
    let (code, out, err) = headless(home.path(), &["hi"], None);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert!(err.contains("config warning") && err.contains("scrol_lines"), "{err}");
    let (code, _, err) = headless(home.path(), &["--strict-config", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--strict-config") && err.contains("scrol_lines"), "{err}");
}

/// A plugin definition's removed field is a configuration warning like an unknown option: on
/// stderr in a headless run (which still answers), refused under `--strict-config`.
#[test]
fn headless_warns_about_a_removed_definition_field_and_strict_config_refuses() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("legacy-def.lua"),
        "return { name = 'legacy-def', optional = { 'jobs' }, apply = function() end }",
    )
    .unwrap();
    let (code, out, err) = headless(home.path(), &["hi"], None);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert!(err.contains("config warning") && err.contains("`legacy-def`") && err.contains("`optional`"), "{err}");
    let (code, _, err) = headless(home.path(), &["--strict-config", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--strict-config") && err.contains("`optional`"), "{err}");
}

/// Invocation overrides obey the same soft contract as Lua files, including strict exit 2.
#[test]
fn invocation_config_overrides_warn_and_strict_config_refuses() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/init.lua"), "mare.options.custom_switch = { type = 'boolean' }\n").unwrap();
    for (key, value, warning, non_strict_code) in [
        ("modle", "typo", "unknown option `modle`", 0),
        ("custom_switch", "oops", "option `custom_switch` expects a boolean, got string", 0),
        ("reduce_motion", "oops", "option `reduce_motion` expects a boolean, got string", 0),
        ("editor", "42", "option `editor` expects a string, got number", 0),
        // b12 #2: an invalid restrictive policy never falls back to `ask` — the approvals plugin
        // (`on_invalid = "fail"`, an essential service) does not start (exit 1); `--strict-config`
        // refuses earlier on the warning itself (exit 2). Wrong type and wrong word alike.
        ("plugins.approvals.policy", "42", "plugin `approvals` option `policy` matches none of its forms", 1),
        ("plugins.approvals.policy", "sometimes", "plugin `approvals` option `policy` matches none of its forms", 1),
        ("logo", "42", "option `logo` expects a boolean or string, got number", 0),
        ("peer", "42", "option `peer` expects a boolean or table, got number", 0),
        ("working_indicator", "42", "option `working_indicator` expects a string or table, got number", 0),
        ("plugins", r#"{"probe":{"count":"oops"}}"#, "plugin `probe` option `count` expects an integer", 0),
        ("plugins", r#"{"probe":{"coutn":3}}"#, "plugin `probe` has no option `coutn`", 0),
    ] {
        let dir = home.path().join("config/plugins/probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            "return { name='probe', config_schema={count={type='integer', default=1, desc='a count'}}, apply=function() end }",
        )
            .unwrap();
        for strict in [false, true] {
            let mut cmd = mare_cmd();
            cmd.args(["-p", "--model", "faux/echo", "--no-session"])
                .env("MARE_HOME", home.path())
                .current_dir(home.path())
                .stdin(Stdio::null());
            if strict {
                cmd.arg("--strict-config");
            }
            cmd.args(["--set", &format!("{key}={value}"), "hi"]);
            let output = cmd.output().unwrap();
            let err = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(if strict { 2 } else { non_strict_code }), "{key}: {err}");
            assert!(err.contains(warning) && err.contains("cli"), "{key}: {err}");
        }
    }
    let (code, out, err) = headless(
        home.path(),
        &[
            "--strict-config",
            "--set",
            "custom_switch=true",
            "--set",
            "watchdog_ms=10000",
            "--set",
            "plugins.approvals.policy=ask",
            "--set",
            "logo=compact",
            "--set",
            "peer=false",
            "--set",
            "working_indicator=dots",
            "hi",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert!(!err.contains("config warning"), "{err}");
    let (code, out, err) = headless(
        home.path(),
        &[
            "--strict-config",
            "--set",
            r#"plugins.approvals.policy={"mode":"granular","categories":{"tool":true}}"#,
            "hi",
        ],
        None,
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert!(!err.contains("config warning"), "{err}");
    // b12 #2: a granular table the schema accepts but the approvals plugin cannot use (no
    // categories) also fails startup instead of running with `ask`, strict or not
    for strict in [false, true] {
        let mut args = vec!["--set", r#"plugins.approvals.policy={"mode":"granular"}"#, "hi"];
        if strict {
            args.insert(0, "--strict-config");
        }
        let (code, out, err) = headless(home.path(), &args, None);
        assert_eq!(code, Some(1), "strict={strict}: {err}");
        assert!(!out.contains("echo: hi") && err.contains("approval policy must be"), "strict={strict}: {err}");
    }
    for (var, val, expected, non_strict_code) in [("MARE_REDUCE_MOTION", "oops", "expects a boolean", 0)] {
        for strict in [false, true] {
            let mut cmd = mare_cmd();
            cmd.args(["-p", "--model", "faux/echo", "--no-session"])
                .env("MARE_HOME", home.path())
                .env(var, val)
                .current_dir(home.path())
                .stdin(Stdio::null());
            if strict {
                cmd.arg("--strict-config");
            }
            let output = cmd.arg("hi").output().unwrap();
            let err = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(if strict { 2 } else { non_strict_code }), "{var}: {err}");
            assert!(err.contains(expected) && err.contains(var), "{var}: {err}");
        }
    }
}

#[test]
fn strict_config_accepts_declared_optional_plugin_options_and_rejects_wrong_types() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config/plugins/optional-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("init.lua"),
        r#"return { name="optional-probe", config_schema={
          count={type="integer", default=1, desc="a count"},
          endpoint={type="string", desc="an optional endpoint"},
          prelude={type={"string","table"}, desc="a string or a list"},
        }, apply=function() end }"#,
    )
    .unwrap();
    for (key, value) in [
        ("provider-openai.base_url", "http://127.0.0.1:1"),
        ("approval-review-model.model", "faux/echo"),
        ("optional-probe.endpoint", "local"),
        ("optional-probe.prelude", r#"["one","two"]"#),
    ] {
        let assignment = format!("plugins.{key}={value}");
        let (code, out, err) = headless(home.path(), &["--strict-config", "--set", &assignment, "hi"], None);
        assert_eq!(code, Some(0), "{key}: {err}");
        assert_eq!(out.trim_end(), "echo: hi");
        assert!(!err.contains("config warning"), "{key}: {err}");
    }
    for key in ["provider-openai.base_url", "optional-probe.endpoint", "optional-probe.prelude"] {
        let assignment = format!("plugins.{key}=42");
        let (code, _, err) = headless(home.path(), &["--strict-config", "--set", &assignment, "hi"], None);
        assert_eq!(code, Some(2), "{key}: {err}");
        assert!(err.contains("expects a string") && err.contains("got number"), "{key}: {err}");
    }
    // Replacing a plugin also replaces its declarations; built-in optional keys do not leak.
    let replacement = home.path().join("config/plugins/provider-openai");
    std::fs::create_dir_all(&replacement).unwrap();
    std::fs::write(
        replacement.join("init.lua"),
        "return {name='provider-openai', override=true, config_schema={count={type='integer', default=1, desc='a count'}}, apply=function() end}",
    )
    .unwrap();
    let (code, _, err) =
        headless(home.path(), &["--strict-config", "--set", "plugins.provider-openai.base_url=local", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("has no option `base_url`"), "{err}");
}

#[test]
fn strict_config_rpc_startup_rejects_invocation_type_warnings() {
    let home = tempfile::tempdir().unwrap();
    for (set_arg, expected) in
        [("editor=42", "expects a string"), ("plugins.approvals.policy=42", "matches none of its forms")]
    {
        let output = mare_cmd()
            .args(["--rpc", "--strict-config", "--model", "faux/echo", "--set", set_arg, "--no-session"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{set_arg}: {err}");
        assert!(err.contains(expected) && err.contains("cli") && err.contains("--strict-config"), "{set_arg}: {err}");
    }
    let output = mare_cmd()
        .args(["--rpc", "--strict-config", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_REDUCE_MOTION", "oops")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(
        err.contains("expects a boolean") && err.contains("MARE_REDUCE_MOTION") && err.contains("--strict-config"),
        "{err}"
    );
}

#[test]
fn strict_config_clean_startup_checks_cli_overrides() {
    let home = tempfile::tempdir().unwrap();
    let (code, _, err) = headless(home.path(), &["--clean", "--strict-config", "--set", "modle=typo", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("unknown option `modle`") && err.contains("cli"), "{err}");
}

/// SPEC §3.6 part two.6: a mare started from a tool's shell inherits the outer session's
/// `MARE_SESSION_MODEL`; that is a fact for the child, not the `MARE_<OPTION>` config layer, so
/// the nested mare keeps its own init.lua model (with the old `MARE_MODEL` name it took the
/// outer one, which outranks init.lua).
#[test]
fn a_nested_mare_does_not_take_the_injected_session_model_as_its_model() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
    let out = mare_cmd()
        .args(["-p", "--no-session", "hi"])
        .env("MARE_HOME", home.path())
        .env("MARE_SESSION_MODEL", "outer-provider/outer-model")
        .env("MARE_SESSION_EFFORT", "max")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout.trim_end(), "echo: hi", "{stderr}");
    assert!(!stderr.contains("outer"), "{stderr}");
}

/// SPEC §3.3: a non-essential plugin that fails to start is a warning on stderr; the headless
/// run goes on without it.
#[test]
fn headless_warns_about_a_failed_optional_plugin_and_runs() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config/plugins/broken_optional");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("init.lua"),
        "return { name = 'broken_optional', apply = function() error('optional sentinel') end }",
    )
    .unwrap();
    // a definition error too: one line each, nothing raw (no loader text, no traceback)
    std::fs::write(home.path().join("config/plugins/no_return.lua"), "local x = 1\n").unwrap();
    let (code, out, err) = headless(home.path(), &["hi"], None);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert_eq!(err.matches("mare: warning: plugin `broken_optional` setup failed").count(), 1, "{err}");
    assert!(err.contains("optional sentinel") && err.contains("/reload"), "{err}");
    assert_eq!(err.matches("mare: warning: plugin `no_return` definition failed").count(), 1, "{err}");
    assert!(!err.contains("stack traceback") && !err.contains("loading plugin"), "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
}

/// SPEC §3.6: headless has no way to fix a broken init.lua, so it reports it and exits non-zero;
/// the escape hatch `--clean` (`nvim --clean`, `wezterm --skip-config`) skips user config.
#[test]
fn a_broken_init_lua_stops_headless_and_clean_skips_it() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(cfg.join("plugins")).unwrap();
    std::fs::write(cfg.join("init.lua"), "mare.setup {\n").unwrap();
    std::fs::write(cfg.join("plugins/boom.lua"), "return { name = 'boom', apply = function() error('x') end }")
        .unwrap();
    let (code, out, err) = headless(home.path(), &["hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert_eq!(out, "");
    assert!(err.contains("init.lua has an error") && err.contains("mare --clean"), "{err}");
    let (code, out, err) = headless(home.path(), &["--clean", "hi"], None);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), "echo: hi");
    assert!(!err.contains("warning"), "nothing of the user config ran: {err}");
}

/// `--set` without `=` or with broken JSON is a usage error, also in `--json` (one settled line).
#[test]
fn invalid_set_values_are_usage_errors() {
    let home = tempfile::tempdir().unwrap();
    let (code, _, err) = headless(home.path(), &["--set", "foo", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("KEY=VALUE"), "{err}");
    let out = mare_cmd()
        .args(["--json", "--model", "faux/echo", "--no-session", "--set", "plugins.x={broken", "hi"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!((last["type"].as_str(), last["data"]["reason"].as_str()), (Some("settled"), Some("usage")), "{last}");
    assert!(last["data"]["error"].as_str().unwrap().contains("invalid JSON"), "{last}");
}

/// An absent setup is informational by default, but cannot satisfy the enhanced CI gate.
#[test]
fn sandbox_status_requires_a_self_test_only_when_requested() {
    let home = tempfile::tempdir().unwrap();
    for (extra, expected) in [(None, 0), (Some("--require-full"), 1)] {
        let out = mare_cmd()
            .args(["sandbox", "status"])
            .args(extra)
            .env("MARE_HOME", home.path())
            .env("MARE_SANDBOX_DIR", home.path().join("not-installed"))
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(expected), "{text}; stderr={:?}", out.stderr);
        assert!(text.contains("setup: not installed"), "{text}");
        assert!(text.contains("self-test: skipped"), "{text}");
    }
}

/// `mare doctor`: no ANSI colours when stdout isn't a terminal or NO_COLOR is set; `--json`.
#[test]
fn doctor_has_no_colour_off_a_terminal_and_a_json_mode() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = mare_cmd()
            .arg("doctor")
            .args(args)
            .env("MARE_HOME", home.path())
            .env("NO_COLOR", "1")
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let text = run(&[]);
    assert!(text.contains("doctor") && !text.contains('\x1b'), "{text:?}");
    let doc: Value = serde_json::from_str(&run(&["--json"])).unwrap();
    let checks = doc["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["name"] == "sandbox" && c["ok"].is_boolean()), "{doc}");
    assert_eq!(doc["ok"], doc["failures"] == 0);
}

#[test]
fn version_is_long_and_completion_scripts_are_generated() {
    let out = mare_cmd().arg("--version").output().unwrap();
    let v = String::from_utf8_lossy(&out.stdout);
    assert!(v.contains("commit:") && v.contains("target:"), "{v}");
    let head = fixture_git(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .unwrap();
    if head.status.success() {
        let expected = String::from_utf8_lossy(&head.stdout).trim().to_string();
        assert!(v.contains(&format!("commit: {expected}")), "the binary must report its source revision: {v}");
    }
    let out = mare_cmd().args(["completion", "bash"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("_mare"), "bash completion");
    // --timeout is for headless runs only
    let out = mare_cmd().args(["--rpc", "--timeout", "5s"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn extension_cli_flags_discover_help_parse_and_respect_trust_and_no_plugins() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    let plug_dir = cfg.join("plugins/ext-flags");
    std::fs::create_dir_all(&plug_dir).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        r#"
mare.flags.register("init-mode", { type = "string", description = "Init mode", default = "fast" })
"#,
    )
    .unwrap();
    // Declarative plugin flags + print flag values into stdout marker via RPC or headless hook?
    // Even cleaner: register a slash command or read flags in apply & expose via custom rpc/status or check via --rpc flags.list/get!
    std::fs::write(
        plug_dir.join("init.lua"),
        r#"
return {
    name = "ext-flags",
    flags = {
        ["plugin-bool"] = { type = "boolean", description = "Enable feature", default = false },
        ["plugin-str"] = { type = "string", description = "Target label", default = "default-label" },
    },
    apply = function(ctx)
        assert(mare.flags.get("plugin-bool") ~= nil)
        assert(mare.flags.get("init-mode") ~= nil)
        mare.g.ext_bool = mare.flags.get("plugin-bool")
        mare.g.ext_str = mare.flags.get("plugin-str")
        mare.g.init_mode = mare.flags.get("init-mode")
    end,
}
"#,
    )
    .unwrap();

    // 1. `--help` displays "Extension CLI Flags" with registered flags.
    let help_out = mare_cmd()
        .arg("--help")
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(help_out.status.success());
    let help = String::from_utf8_lossy(&help_out.stdout);
    assert!(help.contains("Extension CLI Flags"), "{help}");
    assert!(help.contains("--init-mode <VALUE>"), "{help}");
    assert!(help.contains("--plugin-bool"), "{help}");
    assert!(help.contains("--plugin-str <VALUE>"), "{help}");

    // 2. Passing extension flags reaches runtime `flags.get` / `flags.list` via `--rpc`.
    let mut child = mare_cmd()
        .args(["--rpc", "--plugin-bool", "--plugin-str", "canary"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::{BufRead, BufReader, Write};
        let mut w = child.stdin.take().unwrap();
        let mut r = BufReader::new(child.stdout.take().unwrap());
        let mut rpc_call = |id: i64, method: &str, params: Value| -> Value {
            let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            writeln!(w, "{line}").unwrap();
            w.flush().unwrap();
            loop {
                let mut buf = String::new();
                assert!(r.read_line(&mut buf).unwrap() > 0, "rpc closed");
                let v: Value = serde_json::from_str(&buf).unwrap();
                if v.get("id") == Some(&json!(id)) {
                    return v;
                }
            }
        };
        let init = rpc_call(1, "initialize", json!({ "protocolVersion": "2.0" }));
        assert!(init.get("result").is_some(), "{init}");
        let res = rpc_call(2, "flags.get", json!({ "name": "plugin-bool" }));
        assert_eq!(res["result"]["registered"], true, "{res}");
        assert_eq!(res["result"]["value"], true, "{res}");
        let res = rpc_call(3, "flags.get", json!({ "name": "plugin-str" }));
        assert_eq!(res["result"]["value"], "canary", "{res}");
        let res = rpc_call(4, "flags.get", json!({ "name": "init-mode" }));
        assert_eq!(res["result"]["value"], "fast", "{res}");
        let res = rpc_call(5, "flags.get", json!({ "name": "missing-flag" }));
        assert_eq!(res["result"]["registered"], false, "{res}");
        assert!(res["result"].get("value").is_none(), "{res}");
        let list = rpc_call(6, "flags.list", json!({}));
        let names: Vec<&str> =
            list["result"]["flags"].as_array().unwrap().iter().filter_map(|f| f["name"].as_str()).collect();
        assert_eq!(names, vec!["init-mode", "plugin-bool", "plugin-str"]);
        let _ = rpc_call(7, "shutdown", json!({}));
    }
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");

    // 3. `--no-plugins` does not discover user flags, so `--plugin-bool` fails as unknown.
    let (code, _, err) = headless(home.path(), &["--no-plugins", "--plugin-bool", "hi"], None);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--plugin-bool"), "{err}");

    // 4. Untrusted project `.mare/` flags are NOT discovered without `--approve`.
    let proj = home.path().join("untrusted-proj");
    std::fs::create_dir_all(proj.join(".mare/plugins/proj-flag")).unwrap();
    std::fs::write(
        proj.join(".mare/plugins/proj-flag/init.lua"),
        r#"return { name = "proj-flag", flags = { ["proj-only"] = { type = "boolean" } } }"#,
    )
    .unwrap();
    let denied = mare_cmd()
        .args(["-C", proj.to_str().unwrap(), "--proj-only", "--json", "-p", "--model", "faux/echo", "hi"])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(2));
    let approved = mare_cmd()
        .args([
            "-C",
            proj.to_str().unwrap(),
            "--approve",
            "--proj-only",
            "-p",
            "--model",
            "faux/echo",
            "--no-session",
            "hi",
        ])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(approved.status.success(), "{}", String::from_utf8_lossy(&approved.stderr));
}

/// SPEC §5.1 (:1007, :1009): invalid extension CLI flags (missing string value, value on a
/// boolean flag, unknown flag) fail with exit code 2, and under `--json` emit a final
/// `settled` record with `exit_code == 2`.
/// Ref: Kimi Code `packages/node-sdk/test/config.test.ts:34-59`; Codex `codex-rs/cli/src/exec_args_tests.rs:8`.
#[test]
fn extension_cli_flags_reject_missing_values_type_errors_and_emit_settled_on_json() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    let plug_dir = cfg.join("plugins/ext-flags");
    std::fs::create_dir_all(&plug_dir).unwrap();
    std::fs::write(
        plug_dir.join("init.lua"),
        r#"return {
    name = "ext-flags",
    flags = {
        ["plugin-bool"] = { type = "boolean", description = "Enable feature", default = false },
        ["plugin-str"] = { type = "string", description = "Target label", default = "dev" },
    },
}"#,
    )
    .unwrap();

    // 1. Missing value for string extension flag -> exit 2.
    let (code, _, err) = headless(home.path(), &["--plugin-str"], None);
    assert_eq!(code, Some(2), "missing string value must exit 2: {err}");
    assert!(err.contains("--plugin-str"), "{err}");

    // 2. Passing an explicit value to a boolean extension flag -> exit 2.
    let (code, _, err) = headless(home.path(), &["--plugin-bool=yes", "hi"], None);
    assert_eq!(code, Some(2), "value on boolean flag must exit 2: {err}");

    // 3. Unknown flag -> exit 2.
    let (code, _, err) = headless(home.path(), &["--does-not-exist", "hi"], None);
    assert_eq!(code, Some(2), "unknown flag must exit 2: {err}");
    assert!(err.contains("--does-not-exist"), "{err}");

    // 4. With `--json`, usage errors still exit 2 and emit a valid `settled` JSON line.
    for args in [&["--json", "-p", "--plugin-str"][..], &["--json", "-p", "--does-not-exist", "hi"][..]] {
        let out = mare_cmd()
            .args(args)
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let settled: Value = serde_json::from_str(stdout.lines().last().unwrap_or(""))
            .unwrap_or_else(|e| panic!("expected valid settled JSON on stdout for {args:?} ({e}): stdout={stdout:?}"));
        assert_eq!(settled["type"], "settled", "{settled}");
        assert_eq!(settled["data"]["exit_code"], 2, "{settled}");
        assert_eq!(settled["data"]["reason"], "usage", "{settled}");
        assert!(settled["data"]["error"].as_str().is_some_and(|s| !s.is_empty()), "{settled}");
    }
}

#[test]
fn token_rotate_creates_0600_token_and_rotates_without_printing_secret() {
    let assert_rotate_pair_at = |home_path: &std::path::Path, extra_env: &[(&str, &str)], extra_args: &[&str]| {
        let token_path = home_path.join("state").join("host").join("token");

        let mut args1 = vec!["token", "rotate"];
        args1.extend_from_slice(extra_args);
        let mut cmd1 = mare_cmd();
        cmd1.args(&args1).env("MARE_HOME", home_path).stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd1.env(k, v);
        }
        let out1 = cmd1.output().unwrap();
        assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
        let tok1 = std::fs::read_to_string(&token_path).unwrap();
        assert_eq!(tok1.len(), 43);
        assert!(!String::from_utf8_lossy(&out1.stdout).contains(&tok1));
        assert!(!String::from_utf8_lossy(&out1.stderr).contains(&tok1));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(token_path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }

        let mut cmd2 = mare_cmd();
        cmd2.args(&args1).env("MARE_HOME", home_path).stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd2.env(k, v);
        }
        let out2 = cmd2.output().unwrap();
        assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
        let tok2 = std::fs::read_to_string(&token_path).unwrap();
        assert_eq!(tok2.len(), 43);
        assert_ne!(tok1, tok2);
        assert!(!String::from_utf8_lossy(&out2.stdout).contains(&tok2));
        assert!(!String::from_utf8_lossy(&out2.stderr).contains(&tok2));
    };

    let assert_rotate_pair = |extra_env: &[(&str, &str)], extra_args: &[&str]| {
        let home = tempfile::tempdir().unwrap();
        assert_rotate_pair_at(home.path(), extra_env, extra_args);
    };

    let assert_refused_at = |home_path: &std::path::Path, extra_env: &[(&str, &str)], extra_args: &[&str]| {
        let token_path = home_path.join("state").join("host").join("token");
        let mut args = vec!["token", "rotate"];
        args.extend_from_slice(extra_args);
        let mut cmd = mare_cmd();
        cmd.args(&args).env("MARE_HOME", home_path).stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "expected refusal, got success");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("SANDBOX_INSUFFICIENT"), "{stderr}");
        assert!(stderr.contains("fs_host_protect"), "{stderr}");
        assert!(!token_path.exists(), "refused token rotate must not create {}", token_path.display());
    };

    let assert_refused = |extra_env: &[(&str, &str)], extra_args: &[&str]| {
        let home = tempfile::tempdir().unwrap();
        assert_refused_at(home.path(), extra_env, extra_args);
    };

    // 1. Default host backend: evaluate `host_protect_available()` against the exact same
    //    `MARE_HOME` passed to the `mare token rotate` subprocess.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let env = rt.block_on(TestEnv::new());
    let default_home = env.home.path().to_path_buf();
    if mare_binding::ossandbox::protected::host_protect_available() {
        assert_rotate_pair_at(&default_home, &[], &[]);
    } else {
        assert_refused_at(&default_home, &[], &[]);
        assert_rotate_pair_at(&default_home, &[], &["--accept-partial", "fs_host_protect"]);
    }
    drop(env);

    // 2. All platforms: narrowed caps without fs_host_protect strictly refuse unless explicitly accepted.
    let no_host_caps = [("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket")];
    assert_refused(&no_host_caps, &[]);
    assert_refused(&no_host_caps, &["--accept-partial", "fs_protect"]);
    assert_rotate_pair(&no_host_caps, &["--accept-partial", "fs_host_protect"]);

    // 3. Linux Landlock backend (if available): strictly refuses without --accept-partial, succeeds with it.
    #[cfg(target_os = "linux")]
    if mare_binding::ossandbox::landlock_abi().is_some() {
        let ll_env = [("MARE_SANDBOX_BACKEND", "landlock")];
        assert_refused(&ll_env, &[]);
        assert_rotate_pair(&ll_env, &["--accept-partial", "fs_host_protect"]);
    }
}

/// `-C/dir` is clap's attached short value: approving the project at `dir` must evaluate that
/// project's configuration, never the untrusted current directory's (terra api-audit-mid #3).
#[test]
fn attached_short_cwd_approves_that_project_and_never_runs_the_current_directorys_config() {
    let home = tempfile::tempdir().unwrap();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for (dir, mark) in [(a.path(), "a-ran"), (b.path(), "b-ran")] {
        std::fs::create_dir_all(dir.join(".mare")).unwrap();
        let marker = dir.join(mark);
        std::fs::write(
            dir.join(".mare/init.lua"),
            format!("local f = io.open({:?}, 'w'); f:write('x'); f:close()\n", marker.display().to_string()),
        )
        .unwrap();
    }
    let out = mare_cmd()
        .current_dir(a.path())
        .args([format!("-C{}", b.path().display()), "--approve".into(), "--help".into()])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!a.path().join("a-ran").exists(), "the unapproved current directory's init.lua ran");
    assert!(b.path().join("b-ran").exists(), "the approved -C project was not the one evaluated");
}

/// Non-UTF-8 `-C` / `--cwd=` arguments must not panic in `main.rs` startup dispatch or in
/// `cli.rs` parse-error handling (lazy#50 #3).
#[cfg(unix)]
#[test]
fn non_utf8_cwd_args_do_not_panic_in_startup_or_parse_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::tempdir().unwrap();
    for arg in [OsStr::from_bytes(b"-C/tmp/nonutf8-\xff"), OsStr::from_bytes(b"--cwd=/tmp/nonutf8-\xff")] {
        let out = mare_cmd()
            .args([arg, OsStr::new("--help")])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("panicked"), "panic on {arg:?}: {stderr}");
        assert!(out.status.success(), "expected exit 0 for {arg:?} --help, got {:?}: {stderr}", out.status.code());
    }

    let out = mare_cmd()
        .args([
            OsStr::new("--json"),
            OsStr::new("--nonexistent-flag-for-test"),
            OsStr::from_bytes(b"-C/tmp/nonutf8-\xff"),
        ])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "panic on --json parse error: {stderr}");
    assert_eq!(out.status.code(), Some(2), "expected usage error exit 2, got {:?}: {stderr}", out.status.code());
}

/// `mare plugins` lists the tree a run with the same flags would start: a user plugin is listed,
/// and with `--no-plugins` it is not (lazy#51 #4: it used to ignore the global flags).
#[test]
fn mare_plugins_follows_the_global_flags() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config/plugins/listed-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("init.lua"), r#"return { name = "listed-probe", apply = function() end }"#).unwrap();
    let ids = |extra: &[&str]| -> Vec<String> {
        let out = mare_cmd()
            .args(extra)
            .args(["plugins", "--json"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let dump: Value = serde_json::from_slice(&out.stdout).unwrap();
        dump.as_array().unwrap().iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect()
    };
    let all = ids(&[]);
    assert!(all.iter().any(|i| i == "listed-probe"), "{all:?}");
    assert!(all.iter().any(|i| i == "llm"), "{all:?}");
    let none = ids(&["--no-plugins"]);
    assert!(!none.iter().any(|i| i == "listed-probe"), "{none:?}");
    assert!(none.iter().any(|i| i == "llm"), "built-ins still run: {none:?}");
}
