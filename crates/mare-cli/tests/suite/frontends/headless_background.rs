//! Headless runs stay open for background work that wakes the agent: a background subagent's
//! completion notice starts a turn, and the run settles on that turn's answer.
use super::*;

/// Parent: starts a background subagent, then ends its turn with "started"; the subagent's
/// completion notice wakes it into the turn that answers. The child (a separate process on the
/// same faux script) gets the same two replies: its `subagent` call is refused at `max_depth = 1`,
/// then it ends with "started".
fn background_subagent_script(woken: Value) -> Value {
    json!([
        { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "bg-worker" } }] },
        { "text": "started" },
        woken
    ])
}

/// `mare <args>` headless with a faux script and `agents.max_depth = 1`: (exit code, stdout, stderr).
fn run_headless(script: &Value, args: &[&str]) -> (Option<i32>, String, String) {
    run_headless_with(script, args, "")
}

/// [`run_headless`] with more `init.lua`.
fn run_headless_with(script: &Value, args: &[&str], init_lua: &str) -> (Option<i32>, String, String) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("faux.json");
    std::fs::write(&path, script.to_string()).unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("init.lua"), format!("mare.setup({{ agents = {{ max_depth = 1 }} }})\n{init_lua}"))
        .unwrap();
    let mut full = vec!["--model", "faux/echo", "--no-session", "--yolo"];
    full.extend_from_slice(args);
    let out = mare_cmd()
        .args(&full)
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &path)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn events(stdout: &str) -> Vec<Value> {
    stdout.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}"))).collect()
}

/// Text mode prints the woken turn's answer, not the interim "started", and the subagent ran to
/// completion instead of being killed at exit.
#[test]
fn headless_print_answers_from_the_turn_a_background_subagent_wakes() {
    let (code, stdout, stderr) =
        run_headless(&background_subagent_script(json!({ "text": "SUMMARY" })), &["-p", "delegate it"]);
    assert_eq!(code, Some(0), "stdout={stdout:?} stderr={stderr}");
    assert_eq!(stdout.trim_end(), "SUMMARY", "stderr={stderr}");
}

/// `--json`: the woken turn's events come before the one `settled`, which carries its answer; the
/// notice that woke it reports the subagent completed.
#[test]
fn headless_json_streams_the_woken_turn_before_a_single_settled() {
    let (code, stdout, stderr) =
        run_headless(&background_subagent_script(json!({ "text": "SUMMARY" })), &["--json", "delegate it"]);
    assert_eq!(code, Some(0), "stderr={stderr}");
    let evs = events(&stdout);
    let names: Vec<&str> = evs.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(names.iter().filter(|n| **n == "settled").count(), 1, "{names:?}");
    assert_eq!(names.last(), Some(&"settled"), "{names:?}");
    let started: Vec<usize> = names.iter().enumerate().filter(|(_, n)| **n == "turn/started").map(|(i, _)| i).collect();
    let completed: Vec<usize> =
        names.iter().enumerate().filter(|(_, n)| **n == "turn/completed").map(|(i, _)| i).collect();
    assert_eq!((started.len(), completed.len()), (2, 2), "{names:?}");
    assert!(completed[0] < started[1] && completed[1] < names.len() - 1, "{names:?}");
    assert_eq!(evs[started[1]]["data"]["trigger"], "notification", "{}", evs[started[1]]);
    let notice = evs.iter().any(|e| {
        e["type"] == "item/completed"
            && e["data"]["item"]["type"] == "user_message"
            && e.to_string().contains("finished: completed — bg-worker")
    });
    assert!(notice, "no completed-subagent notice in {stdout}");
    let settled = &evs[names.len() - 1]["data"];
    assert_eq!((settled["text"].as_str(), settled["exit_code"].as_i64()), (Some("SUMMARY"), Some(0)), "{settled}");
}

/// A finished job leaves `status` before its notice is delivered (here a 300 ms batch window):
/// the run must not settle in that gap, but answer from the turn the notice wakes.
#[test]
fn headless_print_waits_for_a_notice_delivered_after_its_job_ended() {
    let script = json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": "sleep 1", "run_in_background": true } }] },
        { "text": "started" },
        { "text": "SUMMARY" }
    ]);
    let (code, stdout, stderr) =
        run_headless_with(&script, &["-p", "run it"], r#"mare.plugin("jobs", { batch_ms = 300 })"#);
    assert_eq!(code, Some(0), "stdout={stdout:?} stderr={stderr}");
    assert_eq!(stdout.trim_end(), "SUMMARY", "stderr={stderr}");
}

/// A woken turn that fails fails the run (exit 1), like the prompt's own turn would.
/// Port of kimi-code apps/kimi-code/test/cli/print-run.test.ts:214.
#[test]
fn headless_run_fails_when_the_turn_a_background_subagent_wakes_fails() {
    let script = background_subagent_script(json!({ "error": "provider exploded", "retryable": false }));
    let (code, stdout, stderr) = run_headless(&script, &["--json", "delegate it"]);
    assert_eq!(code, Some(1), "stdout={stdout} stderr={stderr}");
    let evs = events(&stdout);
    let settled = &evs.last().unwrap()["data"];
    assert_eq!((settled["exit_code"].as_i64(), settled["reason"].as_str()), (Some(1), Some("error")), "{settled}");
    assert!(settled["error"]["message"].as_str().unwrap_or("").contains("provider exploded"), "{settled}");
}

/// `--timeout` bounds the wait for background work too: exit 4, and the job is stopped.
/// Port of kimi-code apps/kimi-code/test/cli/print-run.test.ts:256 (its wait ceiling is
/// mare's `--timeout`).
#[cfg(unix)]
#[test]
fn headless_timeout_ends_the_wait_for_a_background_job_and_stops_it() {
    let home = tempfile::tempdir().unwrap();
    let pid_file = home.path().join("job.pid");
    let command = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
    let script = json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": command, "run_in_background": true } }] },
        { "text": "started" }
    ]);
    let begin = std::time::Instant::now();
    let (code, stdout, stderr) = run_headless(&script, &["--json", "--timeout", "8s", "run it"]);
    assert_eq!(code, Some(4), "stdout={stdout} stderr={stderr}");
    assert!(begin.elapsed() < std::time::Duration::from_secs(25), "took {:?}", begin.elapsed());
    let evs = events(&stdout);
    let settled = &evs.last().unwrap()["data"];
    assert_eq!(settled["reason"], "timeout", "{settled}");
    let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    // SAFETY: signal 0 only probes whether the pid exists
    let alive = || unsafe { libc::kill(pid, 0) } == 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!alive(), "background job {pid} outlived the run");
}
