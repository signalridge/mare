use super::*;

#[cfg(unix)]
#[test]
fn rpc_python_client_end_to_end() {
    python_helper("rpc_client.py");
}

/// RPC `prompt` with a `requestId` is idempotent per session (SPEC §5.8): a repeat returns the
/// original turn, the same id with different content is refused.
#[test]
fn prompt_request_ids_are_idempotent() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    assert_eq!(conflict["error"]["code"], -32003, "{conflict}");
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
    let mut child = Command::new(mare_bin())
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
    assert_eq!(conflict_a["error"]["code"], -32003, "{conflict_a}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// A blocked startup (`-c` with nothing to continue) refuses an RPC `prompt` with an error instead
/// of holding it or running it in a silent new session (SPEC §3.3, after pi); `session.new` lifts
/// the block.
#[test]
fn rpc_prompt_fails_while_startup_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "answered" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "-c"])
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
    let refused = c.call("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    let msg = refused["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(msg.starts_with("startup blocked:") && msg.contains("session.new"), "{refused}");
    c.call("session.new", json!({}), |_| json!(null));
    let ok = c.call("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// The RPC session methods are a contract with the `session` *service*, not the built-in plugin
/// (SPEC §5.8; dsh: consumers depend on Service Definitions, never concrete providers,
/// `packages/README.md:99`): a user plugin replacing `session` can implement the required contract
/// and omit optional methods such as `set_default_sandbox_mode` and `rewind_conversation`.
#[test]
fn rpc_session_methods_work_against_a_replaced_session_service() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("session.lua"),
        r#"return {
  name = "session", override = true, provide = { "session" },
  apply = function(ctx)
    local all, cur, n = {}, nil, 0
    local function open(prefix)
      n = n + 1
      cur = { id = prefix .. n, path = "/stub/" .. prefix .. n .. ".jsonl" }
      all[#all + 1] = cur
    end
    open("stub-")
    ctx:provide("session", {
      record = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      records = function() return {} end,
      set_sandbox_mode = function(_, _, spec) return mare.proc.sandbox.set_current(spec) end,
      info = function() return { id = cur.id, path = cur.path, count = 0 } end,
      available = function() return true end,
      switching = function() return false end,
      child = function() return nil end,
      children = function() return {} end,
      short_id = function(_, _, id) return id end,
      open_transcript = function() end,
      new = function() open("stub-") end,
      list = function()
        local out = {}
        for i, s in ipairs(all) do out[i] = { id = s.id, path = s.path } end
        return out
      end,
      load = function(_, _, path) for _, s in ipairs(all) do if s.path == path then cur = s end end end,
      fork = function() open("fork-") end,
      entries = function() return { { id = "e1", type = "message", from = cur.id } } end,
      leaf = function() return "e1" end,
      path_to = function() return {} end,
      set_leaf = function() return true end,
      set_name = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      rename = function(_, _, name) cur.name = name; return { id = cur.id, path = cur.path, name = cur.name } end,
      label = function() return { id = cur.id, path = cur.path } end,
      archive = function() open("stub-"); return { id = cur.id, path = cur.path } end,
      unarchive = function(_, _, id) return { id = id, archived = false } end,
      delete = function(_, _, id) return { deleted_id = id } end,
      rewind = function() return { id = cur.id, path = cur.path, leaf = "e1" } end,
      rewind_conversation = function() return true end,
      transition = function() return { status = "rejected", error = "unsupported" } end,
    })
  end,
}"#,
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");
    let new = c.call("session.new", json!({}), |_| json!(null));
    assert_eq!(new["result"]["id"], "stub-2", "{new}");
    let list = c.call("session.list", json!({}), |_| json!(null));
    let ids: Vec<&str> = list["result"].as_array().into_iter().flatten().filter_map(|s| s["id"].as_str()).collect();
    assert_eq!(ids, ["stub-1", "stub-2"], "{list}");
    let resumed = c.call("session.resume", json!({ "session": "stub-1" }), |_| json!(null));
    assert_eq!(resumed["result"]["id"], "stub-1", "{resumed}");
    let forked = c.call("session.fork", json!({}), |_| json!(null));
    assert_eq!(forked["result"]["id"], "fork-3", "{forked}");
    let entries = c.call("session.entries", json!({}), |_| json!(null));
    assert_eq!(entries["result"]["leaf"], "e1", "{entries}");
    assert_eq!(entries["result"]["entries"][0]["from"], "fork-3", "{entries}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_select_forwards_string_and_list_bodies() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("select_body.lua"),
        r#"return { name = "select-body", optional = { "commands" }, apply = function(ctx)
      ctx.commands:register("select-body", { run = function()
        mare.ui.select({title = "first", body = "line one\nline two", items = {"ok"}})
        mare.ui.select({title = "second", body = {"third", "fourth"}, items = {"ok"}})
      end })
    end }"#,
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({"capabilities": {"ui": true}}), |_| json!(null));
    let mut bodies = Vec::new();
    let r = c.call("command.run", json!({"text": "/select-body"}), |m| {
        if m["method"] == "ui.select" {
            bodies.push(m["params"]["body"].clone());
            json!({"index": 0})
        } else {
            json!(null)
        }
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(bodies, vec![json!(["line one", "line two"]), json!(["third", "fourth"])]);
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
    let mut child = Command::new(mare_bin())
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
    let mut child = Command::new(mare_bin())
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
    let mut child = Command::new(mare_bin())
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
