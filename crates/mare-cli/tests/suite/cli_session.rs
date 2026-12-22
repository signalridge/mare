//! CLI session management through the real binary.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use serde_json::{Value, json};

use crate::common::{ChildCommandExt, RpcClient, mare_cmd};

struct Sessions {
    _root: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    other: PathBuf,
}

impl Sessions {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let work = root.path().join("work");
        let other = root.path().join("other");
        for path in [&home, &work, &other] {
            std::fs::create_dir_all(path).unwrap();
        }
        Self { _root: root, home, work, other }
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        mare_cmd().args(args).env("MARE_HOME", &self.home).current_dir(cwd).stdin(Stdio::null()).run_output()
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.run(cwd, args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn create(&self, cwd: &Path, name: &str) -> String {
        self.ok(cwd, &["session", "new", "--name", name]).trim().to_owned()
    }

    fn turn(&self, cwd: &Path, id: &str) {
        self.ok(cwd, &["--resume", id, "-p", "--model", "faux/echo", "--yolo", "hello"]);
    }

    fn list(&self, cwd: &Path, options: &[&str]) -> Vec<Value> {
        let mut args = vec!["session", "list", "--json"];
        args.extend_from_slice(options);
        let val: Value = serde_json::from_str(&self.ok(cwd, &args)).unwrap();
        val["data"].as_array().cloned().unwrap_or_default()
    }
}

fn ids(rows: &[Value]) -> Vec<&str> {
    rows.iter().map(|row| row["session_id"].as_str().unwrap()).collect()
}

#[test]
fn cli_session_list_scopes_formats_and_limits_results() {
    let s = Sessions::new();
    let one = s.create(&s.work, "first session");
    s.turn(&s.work, &one);
    let two = s.create(&s.work, "second session");
    s.turn(&s.work, &two);
    let outside = s.create(&s.other, "other session");
    s.turn(&s.other, &outside);

    let local = s.ok(&s.work, &["session", "list"]);
    let short_ids: Vec<&str> = local.lines().filter_map(|l| l.split_whitespace().next()).collect();
    assert_eq!(short_ids.len(), 2, "{local}");
    assert_ne!(short_ids[0], short_ids[1], "{local}");
    assert!(local.contains(&one[..8]) && local.contains(&two[..8]), "{local}");
    assert!(local.contains("first session") && local.contains("second session"), "{local}");
    assert!(
        !local.contains("other session")
            && short_ids.iter().all(|id| !outside.starts_with(id))
            && !local.contains(s.work.to_str().unwrap()),
        "{local}"
    );
    let all = s.ok(&s.work, &["session", "list", "--all"]);
    assert!(
        all.contains(&outside[..8]) && all.contains("other session") && all.contains(s.other.to_str().unwrap()),
        "{all}"
    );
    assert_eq!(s.list(&s.work, &["--limit", "1"]).len(), 1);
    let invalid = s.run(&s.work, &["session", "list", "--limit", "0"]);
    assert_eq!(invalid.status.code(), Some(2), "{}", String::from_utf8_lossy(&invalid.stderr));
}

#[test]
fn cli_session_list_json_matches_rpc_session_list() {
    let s = Sessions::new();
    let id = s.create(&s.work, "rpc parity");
    s.turn(&s.work, &id);
    let second = s.create(&s.work, "rpc second");
    s.turn(&s.work, &second);
    let cli = s.list(&s.work, &[]);
    assert_eq!(ids(&cli), vec![second.as_str(), id.as_str()]);

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--model", "faux/echo"]).env("MARE_HOME", &s.home).current_dir(&s.work).stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": {}}), |_| Value::Null);
    assert!(init["result"]["protocol_version"].is_string(), "{init}");
    let result = rpc.call_raw("session.list", json!({}), |_| Value::Null);
    assert_eq!(Value::Array(cli), result["result"]["data"], "{result}");

    let limited = rpc.call_raw("session.list", json!({"limit": 1}), |_| Value::Null);
    assert_eq!(limited["result"]["data"].as_array().unwrap().len(), 1, "{limited}");

    s.ok(&s.work, &["session", "archive", &id]);
    let active_after = rpc.call_raw("session.list", json!({}), |_| Value::Null);
    assert!(!active_after["result"]["data"].to_string().contains(&id), "{active_after}");
    let archived = rpc.call_raw("session.list", json!({"archived": true}), |_| Value::Null);
    assert!(archived["result"]["data"].to_string().contains(&id), "{archived}");
    assert_eq!(Value::Array(s.list(&s.work, &["--archived"])), archived["result"]["data"], "{archived}");

    rpc.kill_and_wait();
}

#[test]
fn cli_session_archive_and_unarchive_by_name() {
    let s = Sessions::new();
    let id = s.create(&s.work, "archive target");
    s.turn(&s.work, &id);
    s.ok(&s.work, &["session", "archive", "ARCHIVE TARGET"]);
    assert!(!ids(&s.list(&s.work, &[])).contains(&id.as_str()));
    assert!(ids(&s.list(&s.work, &["--archived"])).contains(&id.as_str()));
    s.ok(&s.work, &["session", "unarchive", "archive target"]);
    assert!(ids(&s.list(&s.work, &[])).contains(&id.as_str()));
    assert!(!ids(&s.list(&s.work, &["--archived"])).contains(&id.as_str()));
}

#[test]
fn cli_session_fork_prints_id_of_listed_session() {
    let s = Sessions::new();
    let id = s.create(&s.work, "fork source");
    s.turn(&s.work, &id);
    let fork = s.ok(&s.work, &["session", "fork", "FORK SOURCE", "--name", "forked session"]);
    let fork = fork.trim();
    assert!(!fork.is_empty() && fork != id, "{fork}");
    assert!(ids(&s.list(&s.work, &[])).contains(&fork));
    assert!(s.ok(&s.work, &["session", "list"]).contains("forked session"));
}

#[test]
fn cli_session_delete_requires_yes_without_tty() {
    let s = Sessions::new();
    let id = s.create(&s.work, "delete target");
    s.turn(&s.work, &id);
    let refused = s.run(&s.work, &["session", "delete", &id]);
    assert_eq!(refused.status.code(), Some(2), "{}", String::from_utf8_lossy(&refused.stderr));
    assert!(ids(&s.list(&s.work, &[])).contains(&id.as_str()));
    s.ok(&s.work, &["session", "delete", &id, "--yes"]);
    assert!(!ids(&s.list(&s.work, &[])).contains(&id.as_str()));
    let missing = s.run(&s.work, &["session", "archive", "missing-session-id"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no session matches"));
}

#[test]
fn cli_session_delete_reports_unknown_address_before_confirmation() {
    // Resolve a missing session before asking to confirm.
    let s = Sessions::new();
    let output = s.run(&s.work, &["session", "delete", "missing-session-id"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(error.contains("no session matches"), "{error}");
}

#[cfg(unix)]
#[test]
fn cli_session_delete_asks_for_confirmation_on_tty() {
    use crate::common::MareCmd;

    let s = Sessions::new();
    let id = s.create(&s.work, "tty target");
    s.turn(&s.work, &id);
    for (answer, remains) in [(b"n\n".as_slice(), true), (b"y\n".as_slice(), false)] {
        let mut tty = MareCmd::new().home_dir(&s.home).args(["session", "delete", &id]).pty(80, 24);
        tty.wait_text("delete confirmation", |text| text.contains("Delete") && text.contains('?'));
        tty.send(answer);
        let success = tty.wait_exit(20);
        assert!(remains || success);
        assert_eq!(ids(&s.list(&s.work, &[])).contains(&id.as_str()), remains);
    }
}

#[test]
fn cli_session_rejects_ambiguous_id_prefix() {
    let s = Sessions::new();
    let mut seen = std::collections::HashMap::new();
    let mut pair = None;
    for _ in 0..17 {
        let id = s.create(&s.work, "prefix target");
        let prefix = id.chars().next().unwrap();
        if let Some(previous) = seen.insert(prefix, id.clone()) {
            pair = Some((prefix, previous, id));
            break;
        }
    }
    let (prefix, first, second) = pair.expect("UUIDs have hexadecimal first digits");
    s.turn(&s.work, &first);
    s.turn(&s.work, &second);
    let output = s.run(&s.work, &["session", "archive", &prefix.to_string()]);
    assert_eq!(output.status.code(), Some(2), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stderr).contains("matches"));
    let listed = s.list(&s.work, &[]);
    assert!(ids(&listed).contains(&first.as_str()) && ids(&listed).contains(&second.as_str()));
}

#[test]
fn cli_session_startup_boundaries_session_id_fork_continue_all_and_relative_resume() {
    let s = Sessions::new();
    let one = s.create(&s.work, "first boundary");
    s.turn(&s.work, &one);
    std::thread::sleep(std::time::Duration::from_millis(50)); // sleep-ok: separate session timestamps so --continue picks the newer session deterministically
    let two = s.create(&s.work, "second boundary");
    s.turn(&s.work, &two);

    // 1. `--session-id` with an existing id fails loudly.
    let dup = s.run(&s.work, &["--session-id", &one, "-p", "--model", "faux/echo", "--yolo", "hi"]);
    assert!(!dup.status.success(), "duplicate --session-id must fail");
    let dup_err = String::from_utf8_lossy(&dup.stderr);
    assert!(dup_err.contains("already exists"), "{dup_err}");

    // 1b. The same holds for the copy `--fork-session` makes: no second session with that id.
    let before = s.list(&s.work, &[]);
    let dup_fork = s.run(
        &s.work,
        &["--resume", &two, "--fork-session", "--session-id", &one, "-p", "--model", "faux/echo", "--yolo", "hi"],
    );
    assert_eq!(dup_fork.status.code(), Some(2), "fork onto an existing --session-id must fail as usage");
    let dup_fork_err = String::from_utf8_lossy(&dup_fork.stderr);
    assert!(dup_fork_err.contains("already exists"), "{dup_fork_err}");
    assert_eq!(ids(&s.list(&s.work, &[])), ids(&before), "no forked copy may be written");

    // 2. `--fork-session` without `-c` or `-r` fails loudly.
    let bad_fork = s.run(&s.work, &["--fork-session", "-p", "--model", "faux/echo", "--yolo", "hi"]);
    assert!(!bad_fork.status.success(), "--fork-session alone must fail");
    let fork_err = String::from_utf8_lossy(&bad_fork.stderr);
    assert!(fork_err.contains("--fork-session goes with -c or --resume"), "{fork_err}");

    // 3. `-r -2` resumes the second most recent session cleanly.
    let rel = s.run(&s.work, &["-r", "-2", "-p", "--model", "faux/echo", "--yolo", "second-latest"]);
    assert!(rel.status.success(), "-r -2 failed: {}", String::from_utf8_lossy(&rel.stderr));

    // 4. `-c --all` from another directory continues the most recent session across directories.
    let cont_all = s.run(&s.other, &["-c", "--all", "-p", "--model", "faux/echo", "--yolo", "from-other"]);
    assert!(cont_all.status.success(), "-c --all failed: {}", String::from_utf8_lossy(&cont_all.stderr));
}

#[test]
fn continue_all_preserves_session_directory_for_scoped_continue() {
    let s = Sessions::new();
    let dir_a = s.work.join("dir_a");
    let dir_b = s.work.join("dir_b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    let first = s.run(&dir_a, &["-p", "--model", "faux/echo", "--yolo", "codeword PLUM3"]);
    assert!(first.status.success(), "first turn in dir_a failed: {}", String::from_utf8_lossy(&first.stderr));

    // Continuing across directories from dir_b with `-c --all` must NOT move the session to dir_b.
    let cross = s.run(&dir_b, &["-c", "--all", "-p", "--model", "faux/echo", "--yolo", "ok"]);
    assert!(cross.status.success(), "-c --all from dir_b failed: {}", String::from_utf8_lossy(&cross.stderr));

    assert!(s.list(&dir_b, &[]).is_empty(), "session list in dir_b must remain empty");
    let scoped_b = s.run(&dir_b, &["-c", "-p", "--model", "faux/echo", "--yolo", "codeword?"]);
    assert!(!scoped_b.status.success(), "dir_b `-c` without `--all` must not continue dir_a's session");

    let scoped_a = s.run(&dir_a, &["-c", "-p", "--model", "faux/echo", "--yolo", "codeword?"]);
    assert!(
        scoped_a.status.success(),
        "dir_a `-c` must still find dir_a's session: {}",
        String::from_utf8_lossy(&scoped_a.stderr)
    );
}

/// Issue #873: `mare session fork <empty-sid>` prints one clean user-facing error without spurious
/// default-model/effort warnings or raw `Error: invalid_arguments:` wrapping.
#[test]
fn cli_session_fork_empty_session_prints_single_clean_error() {
    let s = Sessions::new();
    let empty_id = s.create(&s.work, "empty fork source");
    let out = s.run(&s.work, &["session", "fork", &empty_id]);
    assert_eq!(out.status.code(), Some(1), "empty session fork must exit 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "expected a single clean stderr error line, got:\n{stderr}");
    assert!(
        lines[0].contains("Cannot fork: source has no recorded completed turn"),
        "expected fork refusal message, got: {stderr}"
    );
    assert!(!stderr.contains("no available default model"), "spurious model warning:\n{stderr}");
    assert!(!stderr.contains("branch has no effort record"), "spurious effort warning:\n{stderr}");
    assert!(!stderr.contains("invalid_arguments:"), "raw error code leaked:\n{stderr}");
}

/// Issue #918: session CLI/startup validation exits with code 2 on malformed/duplicate
/// `--session-id`, `--no-session` conflicts, standalone `--fork-session`, and corrupt `state.json`.
#[test]
fn session_usage_errors_and_corrupt_state_exit_2() {
    let s = Sessions::new();

    // 1. `--no-session` conflicting with `-c` and `--fork-session` alone -> exit 2.
    for args in [
        &["--no-session", "-c", "-p", "--model", "faux/echo", "hi"][..],
        &["--fork-session", "-p", "--model", "faux/echo", "hi"][..],
        &["--session-id", "bad/slash", "-p", "--model", "faux/echo", "hi"][..],
    ] {
        let out = s.run(&s.work, args);
        assert_eq!(out.status.code(), Some(2), "{args:?} must exit 2, stderr={}", String::from_utf8_lossy(&out.stderr));
    }

    // 2. Duplicate `--session-id` -> exit 2.
    let first = s.run(&s.work, &["--session-id", "dup-0918", "-p", "--model", "faux/echo", "--yolo", "one"]);
    assert!(first.status.success(), "stderr={}", String::from_utf8_lossy(&first.stderr));
    let dup = s.run(&s.work, &["--session-id", "dup-0918", "-p", "--model", "faux/echo", "--yolo", "two"]);
    assert_eq!(
        dup.status.code(),
        Some(2),
        "duplicate --session-id must exit 2, stderr={}",
        String::from_utf8_lossy(&dup.stderr)
    );

    // 3. Corrupt `state/state.json` exits 2 in headless `-p` mode (matching `--json`).
    std::fs::create_dir_all(s.home.join("state")).unwrap();
    std::fs::write(s.home.join("state/state.json"), "{corrupt json").unwrap();
    let corrupt = s.run(&s.work, &["-p", "--model", "faux/echo", "hi"]);
    assert_eq!(
        corrupt.status.code(),
        Some(2),
        "corrupt state.json must exit 2 in -p mode, stderr={}",
        String::from_utf8_lossy(&corrupt.stderr)
    );
}

/// Issue #1161: `-c` must not continue a session the user archived. With the only session
/// of the directory archived, the index path finds nothing, and the "not indexed yet"
/// directory-scan fallback must not pick the archived file either. Codex's latest-session
/// lookup (`--last`) asks for `archived: Some(false)` (codex-rs/tui/src/lib.rs:937) and keeps
/// archived rollouts in their own directory (codex-rs/rollout/src/lib.rs:99-100); no reference
/// has a test for this case.
#[test]
fn cli_continue_does_not_resume_archived_session() {
    let s = Sessions::new();
    let id = s.create(&s.work, "archived only");
    s.turn(&s.work, &id);
    // control: before archiving, `-c` continues it
    s.ok(&s.work, &["-c", "-p", "--model", "faux/echo", "--yolo", "control"]);
    s.ok(&s.work, &["session", "archive", &id]);
    // `-r <id>` already refuses the archived session
    let by_id = s.run(&s.work, &["--resume", &id, "-p", "--model", "faux/echo", "--yolo", "x"]);
    assert!(!by_id.status.success(), "-r on an archived session must be refused");
    let path = s.list(&s.work, &["--archived"]).into_iter().find(|r| r["session_id"] == id.as_str()).unwrap()["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = std::fs::read_to_string(&path).unwrap();

    let out = s.run(&s.work, &["-c", "-p", "--model", "faux/echo", "--yolo", "after archive"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        !out.status.success() && stderr.contains("no session to continue"),
        "-c must refuse when the only session here is archived (archived id {id}); status={:?} stderr={stderr} stdout={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(before, after, "the archived session file must not receive new turns");
}
