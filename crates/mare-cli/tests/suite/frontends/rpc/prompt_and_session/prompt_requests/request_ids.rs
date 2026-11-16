use super::*;

/// RPC `prompt` with a `requestId` is idempotent per session (SPEC §5.8): a repeat returns the
/// original turn, the same id with different content is refused.
#[test]
fn prompt_request_ids_are_idempotent() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let first = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r1" }), |_| json!(null));
    let turn = first["result"]["turnId"].clone();
    assert!(turn.is_string(), "{first}");
    let again = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r1" }), |_| json!(null));
    assert_eq!(again["result"]["turnId"], turn, "{again}");
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    let conflict = c.call("prompt", json!({ "text": "something else", "requestId": "r1" }), |_| json!(null));
    assert_eq!(conflict["error"]["data"]["code"], "request_id_conflict", "{conflict}");
    // a new id starts a new turn
    let other = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r2" }), |_| json!(null));
    assert_ne!(other["result"]["turnId"], turn, "{other}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Switching sessions (`A -> B -> A`) must retain session A's `requestId` receipt so retrying the
/// same `requestId` after switching back is still idempotent and does not re-run the turn (LZ225).
#[test]
fn prompt_request_id_survives_session_switch_a_b_a() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "turn-a" }, { "text": "turn-b" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    let info_a = c.call("session.new", json!({}), |_| json!(null));
    let sid_a = info_a["result"]["id"].as_str().unwrap().to_string();

    let first_a = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    let turn_a = first_a["result"]["turnId"].clone();
    assert!(turn_a.is_string(), "{first_a}");
    assert_ne!(first_a["result"]["duplicate"], true, "{first_a}");

    // Switch to session B and use the same requestId (scoped per session, so B runs a new turn).
    let info_b = c.call("session.new", json!({}), |_| json!(null));
    let sid_b = info_b["result"]["id"].as_str().unwrap().to_string();
    assert_ne!(sid_b, sid_a);

    let first_b = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    let turn_b = first_b["result"]["turnId"].clone();
    assert!(turn_b.is_string(), "{first_b}");
    assert_ne!(turn_b, turn_a, "{first_b}");
    assert_ne!(first_b["result"]["duplicate"], true, "{first_b}");

    // Switch back to session A: retrying r-aba must return turn_a as a duplicate without running a 3rd turn.
    let resumed_a = c.call("session.resume", json!({ "session": sid_a }), |_| json!(null));
    assert_eq!(resumed_a["result"]["id"], sid_a, "{resumed_a}");

    let replay_a = c.call("prompt", json!({ "text": "hello A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    assert_eq!(replay_a["result"]["turnId"], turn_a, "{replay_a}");
    assert_eq!(replay_a["result"]["duplicate"], true, "{replay_a}");

    let conflict_a =
        c.call("prompt", json!({ "text": "changed A", "wait": true, "requestId": "r-aba" }), |_| json!(null));
    assert_eq!(conflict_a["error"]["data"]["code"], "request_id_conflict", "{conflict_a}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A `requestId` too large to keep in the idempotency cache is refused before the prompt runs, so
/// a request is never executed without being retry-safe; a retry gets the same refusal and still
/// runs nothing (LZ256).
#[test]
fn oversized_prompt_request_id_is_rejected_before_execution() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "first-scripted-answer" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let huge = "r".repeat(64 * 1024);
    for attempt in 0..2 {
        let refused = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": huge }), |_| json!(null));
        assert_eq!(refused["error"]["code"], -32602, "attempt {attempt}: {refused}");
        assert!(refused["result"].is_null(), "attempt {attempt}: {refused}");
        let msg = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("requestId"), "attempt {attempt}: {refused}");
    }
    // nothing ran: the first scripted answer is still unconsumed and no turn was recorded
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-ok" }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    assert!(ok["result"]["result"].to_string().contains("first-scripted-answer"), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// An empty `requestId` is refused before anything runs (the schema says `minLength: 1`); a
/// repeat is refused the same way, so it can never run a prompt twice unkeyed (LZ271).
#[test]
fn empty_prompt_request_id_is_rejected_before_execution() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "first-scripted-answer" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    for attempt in 0..2 {
        let refused = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "" }), |_| json!(null));
        assert_eq!(refused["error"]["code"], -32602, "attempt {attempt}: {refused}");
        assert!(refused["result"].is_null(), "attempt {attempt}: {refused}");
        let msg = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("requestId"), "attempt {attempt}: {refused}");
    }
    // nothing ran: the first scripted answer is still unconsumed
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-ok" }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    assert!(ok["result"]["result"].to_string().contains("first-scripted-answer"), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A `session.delete` that fails leaves the session's `requestId` receipts in place: a retry of
/// an already-answered prompt still returns the cached turn instead of running again (LZ256).
#[test]
fn failed_session_delete_keeps_prompt_request_receipts() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let info = c.call("session.new", json!({}), |_| json!(null));
    let sid = info["result"]["id"].as_str().unwrap_or_else(|| panic!("{info}")).to_string();
    let first = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-del" }), |_| json!(null));
    let turn = first["result"]["turnId"].clone();
    assert!(turn.is_string(), "{first}");

    // nothing is saved without a session file, so both delete forms fail without deleting
    let del_current = c.call("session.delete", json!({}), |_| json!(null));
    assert!(del_current["result"]["deleted_id"].is_null(), "{del_current}");
    let del_target = c.call("session.delete", json!({ "session": sid }), |_| json!(null));
    assert!(del_target["result"]["deleted_id"].is_null(), "{del_target}");

    let again = c.call("prompt", json!({ "text": "hi", "wait": true, "requestId": "r-del" }), |_| json!(null));
    assert_eq!(again["result"]["turnId"], turn, "{again}");
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
