//! Behavioral tests for M8-SAVEFAIL: session save failure degradation
//! (still output final answer, quarantine unsaved records, warn, exit code 5).

use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::common::*;

#[test]
fn headless_plain_save_failure_outputs_final_answer_quarantines_warns_and_exits_5() {
    let home = tempfile::tempdir().unwrap();
    // A regular file where `state/sessions` belongs makes every session write fail (even as root).
    std::fs::create_dir_all(home.path().join("state")).unwrap();
    std::fs::write(home.path().join("state/sessions"), "").unwrap();

    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "final answer from model" }]).to_string()).unwrap();

    let out = Command::new(mare_bin())
        .args(["-p", "--model", "faux/echo", "hello"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("final answer from model"), "expected final answer on stdout, got:\n{stdout}");
    assert!(stderr.contains("mare: warning:"), "expected warning on stderr, got:\n{stderr}");
    assert!(stderr.contains("quarantine"), "expected quarantine path in stderr warning, got:\n{stderr}");

    let qdir = home.path().join("state/quarantine");
    let qfiles: Vec<_> = std::fs::read_dir(&qdir)
        .expect("quarantine dir should exist")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    assert_eq!(qfiles.len(), 1, "expected 1 quarantine file, got: {qfiles:?}");
    let qtext = std::fs::read_to_string(&qfiles[0]).unwrap();
    assert!(stderr.contains(qfiles[0].to_string_lossy().as_ref()), "stderr should name quarantine file:\n{stderr}");
    let records: Vec<Value> = qtext
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSONL line ({e}): {l}")))
        .collect();
    assert!(!records.is_empty(), "quarantine file should not be empty");
    assert!(qtext.contains("final answer from model"), "quarantine should contain assistant reply:\n{qtext}");
}

#[test]
fn headless_json_save_failure_emits_settled_text_reason_save_failed_and_quarantines() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("state")).unwrap();
    std::fs::write(home.path().join("state/sessions"), "").unwrap();

    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "json final answer" }]).to_string()).unwrap();

    let out = Command::new(mare_bin())
        .args(["--json", "--model", "faux/echo", "hello"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let events: Vec<Value> =
        stdout.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}"))).collect();
    assert!(events.iter().any(|e| e["type"] == "turn.failed"), "{events:?}");
    let settled = events.last().expect("settled event");
    assert_eq!(settled["type"], "settled", "{settled}");
    assert_eq!(settled["data"]["exit_code"], 5, "{settled}");
    assert_eq!(settled["data"]["reason"], "save_failed", "{settled}");
    assert_eq!(settled["data"]["text"], "json final answer", "{settled}");
    assert!(
        settled["data"]["error"].as_str().unwrap_or("").contains("quarantine"),
        "settled.error should mention quarantine: {settled}"
    );
    assert!(stderr.contains("mare: warning:"), "stderr:\n{stderr}");
}

#[test]
fn run_end_save_failure_after_response_outputs_answer_quarantines_and_exits_5() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("fail_run_end.lua"),
        r#"return {
  name = "fail_run_end",
  apply = function(ctx)
    ctx:on("agent/run-end", function()
      return { error = "run-end disk full" }
    end, { priority = 1000 })
  end
}"#,
    )
    .unwrap();

    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "answer before run-end fail" }]).to_string()).unwrap();

    let out = Command::new(mare_bin())
        .args(["-p", "--model", "faux/echo", "hello"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("answer before run-end fail"), "stdout:\n{stdout}");
    assert!(stderr.contains("mare: warning:"), "stderr:\n{stderr}");
    assert!(stderr.contains("quarantine"), "stderr:\n{stderr}");

    let qdir = home.path().join("state/quarantine");
    let qfiles: Vec<_> = std::fs::read_dir(&qdir)
        .expect("quarantine dir should exist")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    assert_eq!(qfiles.len(), 1, "expected 1 quarantine file, got: {qfiles:?}");
    let qtext = std::fs::read_to_string(&qfiles[0]).unwrap();
    assert!(qtext.contains("run-end"), "quarantine should contain run-end record:\n{qtext}");
}

#[test]
fn save_failure_does_not_override_max_turns() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("fail_run_end.lua"),
        r#"return {
  name = "fail_run_end",
  apply = function(ctx)
    ctx:on("agent/run-end", function()
      return { error = "run-end disk full" }
    end, { priority = 1000 })
  end
}"#,
    )
    .unwrap();

    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "echo hi" } }] },
            { "text": "never reached" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut cmd = Command::new(mare_bin());
    if cfg!(windows) {
        cmd.arg("--yolo");
    }
    let out = cmd
        .args(["--json", "--model", "faux/echo", "--max-turns", "1", "hello"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(4), "max_turns (4) must win over save_failed:\n{stdout}");
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["data"]["reason"], "max_turns", "{last}");
}

#[tokio::test]
async fn quarantine_handles_non_utf8_bytes_with_safe_fallback() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(env.home.path().join("state/sessions"), "").unwrap();
        let h = env.host().build().await;
        expose(&h);
        // Trigger a session.record write with invalid UTF-8 bytes in the payload while session writes fail.
        let ok: bool = eval(
            &h,
            r#"local ok, err = S:record(nil, "bad_bytes", { raw = "\xff\xfe\x00abc" }, { persist = true })
               return ok == nil and err ~= nil"#,
        )
        .await;
        assert!(ok, "session.record should fail when sessions dir is blocked");
        h.shutdown().await;

        let qdir = env.home.path().join("state/quarantine");
        let qfiles: Vec<_> = std::fs::read_dir(&qdir)
            .expect("quarantine dir should exist")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        assert_eq!(qfiles.len(), 1, "expected 1 quarantine file, got: {qfiles:?}");
        let qtext = std::fs::read_to_string(&qfiles[0]).unwrap();
        let lines: Vec<Value> = qtext
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSONL fallback ({e}): {l}")))
            .collect();
        assert!(!lines.is_empty(), "quarantine file should contain fallback JSONL record");
    })
    .await
}
