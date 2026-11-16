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
    assert_eq!(conflict_a["error"]["data"]["code"], "request_id_conflict", "{conflict_a}");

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

/// `session.resume` aligns with TUI `resolve_resume` (`session/browser.lua:98-160`, Codex
/// `main.rs:366-390`): resolves by exact id, unique id prefix, or case-insensitive session name,
/// rejects ambiguous matches, and does not match arbitrary path substrings.
#[test]
fn rpc_session_resume_resolves_by_id_prefix_and_name_without_path_substring() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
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

    let s1 = c.call("session.new", json!({}), |_| json!(null));
    let id1 = s1["result"]["id"].as_str().unwrap().to_string();
    let p1 = c.call("prompt", json!({ "text": "hi 1", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");
    let r1 = c.call("session.rename", json!({ "name": "Alpha-Work" }), |_| json!(null));
    assert_eq!(r1["result"]["name"], "Alpha-Work", "{r1}");
    let path1 = r1["result"]["path"].as_str().unwrap().to_string();

    let s2 = c.call("session.new", json!({}), |_| json!(null));
    let id2 = s2["result"]["id"].as_str().unwrap().to_string();
    let p2 = c.call("prompt", json!({ "text": "hi 2", "wait": true }), |_| json!(null));
    assert!(p2.get("error").is_none(), "{p2}");
    let r2 = c.call("session.rename", json!({ "name": "Beta-Work" }), |_| json!(null));
    assert_eq!(r2["result"]["name"], "Beta-Work", "{r2}");

    // Path substring must NOT match (e.g., "sessions" or ".jsonl" or parent dir slug).
    let sub_err = c.call("session.resume", json!({ "session": "sessions" }), |_| json!(null));
    assert!(sub_err.get("error").is_some(), "path substring should not match: {sub_err}");

    // Existing file path still resolves directly.
    let by_path = c.call("session.resume", json!({ "session": path1 }), |_| json!(null));
    assert_eq!(by_path["result"]["id"], id1, "{by_path}");

    // Switch to s2, then resume s1 by case-insensitive session name.
    let back_to_2 = c.call("session.resume", json!({ "session": id2 }), |_| json!(null));
    assert_eq!(back_to_2["result"]["id"], id2, "{back_to_2}");

    let by_name = c.call("session.resume", json!({ "session": "alpha-work" }), |_| json!(null));
    assert_eq!(by_name["result"]["id"], id1, "{by_name}");

    // Ambiguous name must be rejected with a clear error.
    let r2_dup = c.call("session.rename", json!({ "name": "alpha-work", "session": id2 }), |_| json!(null));
    assert!(r2_dup.get("error").is_none(), "{r2_dup}");
    let amb_name = c.call("session.resume", json!({ "session": "alpha-work" }), |_| json!(null));
    let amb_msg = amb_name["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(amb_msg.contains("matches 2 sessions") || amb_msg.contains("ambiguous"), "{amb_name}");

    // Unique id prefix resolves s2.
    let prefix_len = id1.chars().zip(id2.chars()).take_while(|(a, b)| a == b).count() + 1;
    let unique_prefix: String = id2.chars().take(prefix_len).collect();
    let by_prefix = c.call("session.resume", json!({ "session": unique_prefix }), |_| json!(null));
    assert_eq!(by_prefix["result"]["id"], id2, "{by_prefix}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Exact id match takes precedence over a colliding session name, and ambiguous id prefixes
/// are rejected rather than picking the first entry.
#[test]
fn rpc_session_resume_prioritizes_exact_id_and_rejects_ambiguous_prefix() {
    let home = tempfile::tempdir().unwrap();
    // Even when unrelated local sessions exist on disk, a replaced `session` service must still
    // resolve against its own `session.list` contract rather than the built-in index.
    let local_dir = home.path().join("state/sessions/proj");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(
        local_dir.join("2026-01-01T00-00-00_local.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type": "session", "version": 2, "id": "local-disk-0001", "cwd": home.path()}),
            json!({"type": "message", "id": "m1", "role": "user", "content": "local"}),
        ),
    )
    .unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("session.lua"),
        r#"return {
  name = "session", override = true, provide = { "session" },
  apply = function(ctx)
    local all = {
      { id = "11111111-0000-0000-0000-000000000001", path = "/stub/first.jsonl", title = "22222222-0000-0000-0000-000000000002" },
      { id = "22222222-0000-0000-0000-000000000002", path = "/stub/second.jsonl", title = "shared-name" },
      { id = "11111111-9999-0000-0000-000000000003", path = "/stub/third.jsonl", title = "other" },
    }
    local cur = all[1]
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
      new = function() return cur end,
      list = function() return all end,
      load = function(_, _, path) for _, s in ipairs(all) do if s.path == path then cur = s end end end,
      fork = function() return cur end,
      entries = function() return {} end,
      leaf = function() return nil end,
      path_to = function() return {} end,
      set_leaf = function() return true end,
      set_name = function() return true end,
      rename = function() return cur end,
      label = function() return cur end,
      archive = function() return cur end,
      unarchive = function(_, _, id) return { id = id, archived = false } end,
      delete = function(_, _, id) return { deleted_id = id } end,
      rewind = function() return cur end,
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
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    // Exact id match wins even though entry #1 has title == entry #2's id.
    let exact = c.call("session.resume", json!({ "session": "22222222-0000-0000-0000-000000000002" }), |_| json!(null));
    assert_eq!(exact["result"]["id"], "22222222-0000-0000-0000-000000000002", "{exact}");

    // Ambiguous id prefix "11111111-" matches two entries -> must be rejected.
    let amb = c.call("session.resume", json!({ "session": "11111111-" }), |_| json!(null));
    let amb_msg = amb["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(amb_msg.contains("matches 2 sessions") || amb_msg.contains("ambiguous"), "{amb}");

    // Path substring "first" must NOT match "/stub/first.jsonl".
    let path_sub = c.call("session.resume", json!({ "session": "first" }), |_| json!(null));
    assert!(path_sub.get("error").is_some(), "path substring should not match: {path_sub}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Name matching uses the same whitespace normalization and 160-char truncation as the TUI
/// session index (`mare_store::index::scan::one_line`), and rejects archived sessions by name.
#[test]
fn rpc_session_resume_normalizes_whitespace_and_truncation_and_rejects_archived_names() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(
        &faux,
        json!([{ "text": "one" }, { "text": "two" }, { "text": "three" }, { "text": "four" }]).to_string(),
    )
    .unwrap();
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

    // Two sessions whose names differ only by whitespace ("release  plan" vs "release plan").
    let s1 = c.call("session.new", json!({}), |_| json!(null));
    let id1 = s1["result"]["id"].as_str().unwrap().to_string();
    assert!(c.call("prompt", json!({ "text": "hi 1", "wait": true }), |_| json!(null)).get("error").is_none());
    c.call("session.rename", json!({ "name": "release  plan" }), |_| json!(null));

    let s2 = c.call("session.new", json!({}), |_| json!(null));
    let id2 = s2["result"]["id"].as_str().unwrap().to_string();
    assert!(c.call("prompt", json!({ "text": "hi 2", "wait": true }), |_| json!(null)).get("error").is_none());
    c.call("session.rename", json!({ "name": "release plan" }), |_| json!(null));

    let amb_ws = c.call("session.resume", json!({ "session": "release plan" }), |_| json!(null));
    let amb_ws_msg = amb_ws["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(amb_ws_msg.contains("matches 2 sessions"), "{amb_ws}");

    // Two sessions whose >160-char names share the first 160 chars collide after truncation.
    let prefix_160 = "x".repeat(160);
    let long_a = format!("{prefix_160}-one");
    let long_b = format!("{prefix_160}-two");
    c.call("session.rename", json!({ "name": long_a, "session": id1 }), |_| json!(null));
    c.call("session.rename", json!({ "name": long_b, "session": id2 }), |_| json!(null));

    let amb_trunc = c.call("session.resume", json!({ "session": long_a }), |_| json!(null));
    let amb_trunc_msg = amb_trunc["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(amb_trunc_msg.contains("matches 2 sessions"), "{amb_trunc}");

    // Archived session matched by name must be rejected.
    let s3 = c.call("session.new", json!({}), |_| json!(null));
    let id3 = s3["result"]["id"].as_str().unwrap().to_string();
    assert!(c.call("prompt", json!({ "text": "hi 3", "wait": true }), |_| json!(null)).get("error").is_none());
    c.call("session.rename", json!({ "name": "archived-target" }), |_| json!(null));
    let arch = c.call("session.archive", json!({}), |_| json!(null));
    assert_eq!(arch["result"]["archived_id"], id3, "{arch}");

    let arch_err = c.call("session.resume", json!({ "session": "archived-target" }), |_| json!(null));
    let arch_msg = arch_err["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(arch_msg.contains("archived"), "{arch_err}");

    // Archived session whose name overlaps its own unique id prefix is still rejected.
    let s4 = c.call("session.new", json!({}), |_| json!(null));
    let id4 = s4["result"]["id"].as_str().unwrap().to_string();
    let max_shared = [id1.as_str(), id2.as_str(), id3.as_str()]
        .into_iter()
        .map(|other| id4.chars().zip(other.chars()).take_while(|(a, b)| a == b).count())
        .max()
        .unwrap_or(0);
    let prefix4: String = id4.chars().take(max_shared + 1).collect();
    assert!(c.call("prompt", json!({ "text": "hi 4", "wait": true }), |_| json!(null)).get("error").is_none());
    let ren4 = c.call("session.rename", json!({ "name": prefix4 }), |_| json!(null));
    assert_eq!(ren4["result"]["name"], prefix4, "{ren4}");
    let arch4 = c.call("session.archive", json!({}), |_| json!(null));
    assert_eq!(arch4["result"]["archived_id"], id4, "{arch4}");
    let by_prefix4 = c.call("session.resume", json!({ "session": prefix4 }), |_| json!(null));
    let arch4_msg = by_prefix4["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(arch4_msg.contains("archived"), "{by_prefix4}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Incomplete trailing JSONL lines and truncated UTF-8 bytes at EOF are ignored by the index
/// snapshot reader (`scan.rs:372`), preserving the last complete name and ambiguity detection.
#[test]
fn rpc_session_resume_ignores_incomplete_trailing_line_and_truncated_utf8() {
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "one" }, { "text": "two" }]).to_string()).unwrap();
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

    let s1 = c.call("session.new", json!({}), |_| json!(null));
    let id1 = s1["result"]["id"].as_str().unwrap().to_string();
    assert!(c.call("prompt", json!({ "text": "hi 1", "wait": true }), |_| json!(null)).get("error").is_none());
    let r1 = c.call("session.rename", json!({ "name": "beta" }), |_| json!(null));
    let path1 = r1["result"]["path"].as_str().unwrap().to_string();

    let s2 = c.call("session.new", json!({}), |_| json!(null));
    let id2 = s2["result"]["id"].as_str().unwrap().to_string();
    assert!(c.call("prompt", json!({ "text": "hi 2", "wait": true }), |_| json!(null)).get("error").is_none());
    c.call("session.rename", json!({ "name": "beta" }), |_| json!(null));

    // Switch away to a fresh session so session 1 is not locked, then append an unterminated
    // trailing line changing its name to "alpha" (without trailing newline).
    c.call("session.new", json!({}), |_| json!(null));
    let mut f1 = std::fs::OpenOptions::new().append(true).open(&path1).unwrap();
    f1.write_all(br#"{"type":"name","name":"alpha"}"#).unwrap();
    f1.flush().unwrap();
    drop(f1);

    // "beta" must STILL see both sessions and reject ambiguity!
    let amb = c.call("session.resume", json!({ "session": "beta" }), |_| json!(null));
    let amb_msg = amb["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(amb_msg.contains("matches 2 sessions"), "{amb}");

    // Rename session 2 away, and append truncated UTF-8 bytes to session 1's incomplete tail.
    c.call("session.rename", json!({ "name": "gamma", "session": id2 }), |_| json!(null));
    let mut f1 = std::fs::OpenOptions::new().append(true).open(&path1).unwrap();
    f1.write_all(b"\xe3\x81").unwrap();
    f1.flush().unwrap();
    drop(f1);

    // Session 1's last complete name ("beta") must still resolve cleanly.
    let res = c.call("session.resume", json!({ "session": "beta" }), |_| json!(null));
    assert_eq!(res["result"]["id"], id1, "{res}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

/// Resolving a session with a large session file on disk runs index reconciliation on a blocking
/// thread so concurrent RPC requests on the single-threaded runtime remain responsive.
#[test]
fn rpc_session_resume_does_not_block_concurrent_requests_on_large_session_file() {
    use std::io::{BufRead, Write};

    let home = tempfile::tempdir().unwrap();
    let sessions_dir = home.path().join("state/sessions/large-test");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let big_path = sessions_dir.join("2026-01-01T00-00-00_big.jsonl");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&big_path).unwrap());
    writeln!(f, r#"{{"type":"session","version":2,"id":"big-0001","cwd":"{}"}}"#, home.path().display()).unwrap();
    let pad = "a".repeat(4096);
    for i in 0..3000 {
        writeln!(f, r#"{{"type":"message","id":"m{i}","role":"user","content":"{pad}"}}"#).unwrap();
    }
    writeln!(f, r#"{{"type":"name","name":"big-session"}}"#).unwrap();
    f.flush().unwrap();
    drop(f);

    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        while stdout.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(v) = line.parse::<Value>() {
                let _ = tx.send(v);
            }
            line.clear();
        }
    });

    // Initialize first.
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"capabilities":{{}}}}}}"#).unwrap();
    stdin.flush().unwrap();
    let init = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("timeout waiting for initialize");
    assert_eq!(init["id"], 1, "{init}");

    // Pipeline session.resume (which reconciles the ~12 MB file on spawn_blocking) and a
    // concurrent options.get request; both must complete within bounded time with exact expected results.
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"session.resume","params":{{"session":"nonexistent"}}}}"#)
        .unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"options.get","params":{{}}}}"#).unwrap();
    stdin.flush().unwrap();

    let mut seen = std::collections::HashMap::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while seen.len() < 2 {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        let v = rx.recv_timeout(rem).expect("timeout waiting for pipelined responses");
        if let Some(id) = v.get("id").and_then(|x| x.as_i64()) {
            seen.insert(id, v);
        }
    }
    let resume_msg = seen[&2]["error"]["message"].as_str().unwrap_or_default();
    assert!(resume_msg.contains("no session matches `nonexistent`"), "{}", seen[&2]);
    assert!(seen[&3].get("result").is_some(), "{}", seen[&3]);

    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":4,"method":"shutdown","params":{{}}}}"#).unwrap();
    stdin.flush().unwrap();
    let _ = child.wait();
    let _ = reader.join();
}

/// Primary RPC `prompt` (`source = "rpc"`) is user input and must reset `jobs.max_wakeups`.
#[test]
fn primary_rpc_prompt_resets_jobs_max_wakeups() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("init.lua"), "mare.setup { plugins = { jobs = { max_wakeups = 1, batch_ms = 50 } } }\n")
        .unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(
        &faux,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg1", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-1" },
            { "text": "woke-1" },
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg2", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-2" },
            { "text": "woke-2" }
        ])
        .to_string(),
    )
    .unwrap();
    let mut cmd = Command::new(mare_bin());
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().unwrap();
    let mut c = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    c.call("events.subscribe", json!({ "include": ["agent/end", "agent/error", "agent/start"] }), |_| json!(null));

    let p1 = c.call("prompt", json!({ "text": "start 1", "wait": true }), |_| json!(null));
    assert!(p1.get("error").is_none(), "{p1}");
    wait_end(&mut c, &mut child, "woke-1", std::time::Duration::from_secs(10)).unwrap_or_else(|e| panic!("{e}"));

    // Exhausted max_wakeups=1; a second primary RPC prompt must reset the counter.
    let p2 = c.call("prompt", json!({ "text": "start 2", "wait": true }), |_| json!(null));
    assert!(p2.get("error").is_none(), "{p2}");
    wait_end(&mut c, &mut child, "woke-2", std::time::Duration::from_secs(10)).unwrap_or_else(|e| panic!("{e}"));

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

fn read_stderr_bounded(mut err: std::process::ChildStderr, timeout: std::time::Duration) -> String {
    use std::io::Read as _;
    const MAX_BYTES: usize = 64 * 1024;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match err.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut out = Vec::new();
    let mut timed_out = false;
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            timed_out = true;
            break;
        }
        match rx.recv_timeout(rem) {
            Ok(chunk) => {
                let avail = MAX_BYTES.saturating_sub(out.len());
                out.extend_from_slice(&chunk[..chunk.len().min(avail)]);
                if out.len() >= MAX_BYTES {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let mut s = String::from_utf8_lossy(&out).into_owned();
    if timed_out {
        s.push_str("\n[stderr read timed out]");
    }
    s
}

fn kill_and_collect_diagnostics(child: &mut std::process::Child) -> String {
    // Kill the whole process group (when isolated) before reaping / reading stderr so a
    // descendant holding the stderr write end cannot block diagnostics indefinitely.
    #[cfg(unix)]
    {
        let pid = child.id();
        let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
        if pgid == pid as libc::pid_t {
            mare_binding::platform::signal_tree(Some(pid), mare_binding::platform::Signal::Kill);
        }
    }
    #[cfg(not(unix))]
    mare_binding::platform::signal_tree(Some(child.id()), mare_binding::platform::Signal::Kill);
    let _ = child.kill();
    let status = child.wait().map(|s| s.to_string()).unwrap_or_else(|e| format!("wait err: {e}"));
    let stderr = child
        .stderr
        .take()
        .map(|err| read_stderr_bounded(err, std::time::Duration::from_millis(500)))
        .unwrap_or_default();
    format!("status={status}; stderr={stderr:?}")
}

fn wait_end<W: std::io::Write>(
    c: &mut TimedLineRpc<W>,
    child: &mut std::process::Child,
    expected: &str,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match c.read_timeout(deadline) {
            Ok(m) => {
                if m["method"] == "event" {
                    let ty = m["params"]["type"].as_str().unwrap_or("");
                    if ty == "agent/end" && m["params"]["data"]["text"] == expected {
                        if !m["params"]["data"]["error"].is_null() {
                            let diag = kill_and_collect_diagnostics(child);
                            return Err(format!("unexpected agent/end error: {m}; {diag}"));
                        }
                        return Ok(());
                    }
                    seen.push(m);
                }
            }
            Err(reason) => {
                let diag = kill_and_collect_diagnostics(child);
                return Err(format!("timed out waiting for agent/end `{expected}` ({reason}); {diag}; seen: {seen:?}"));
            }
        }
    }
}

/// Regression test (TDD, scenario inspired by Codex `codex-rs/utils/pty/src/child_tests.rs:18-42`):
/// when a child process hangs without writing EOF, `wait_end` must return by the deadline,
/// kill the child first, and then collect stderr diagnostics without blocking on child exit or EOF.
#[cfg(unix)]
#[test]
fn wait_end_times_out_and_kills_hung_child_before_collecting_diagnostics() {
    let mut child = Command::new("sh")
        .args(["-c", "echo hung-diag >&2; exec sleep 60"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut c = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = wait_end(&mut c, &mut child, "woke-1", std::time::Duration::from_millis(200));
        let exited = child.try_wait().map(|s| s.is_some()).unwrap_or(false);
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.send((res, exited));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok((res, exited)) => {
            let err = res.expect_err("expected timeout failure, got Ok");
            assert!(exited, "child {pid} should already be killed and reaped on timeout: {err}");
            assert!(err.contains("hung-diag"), "expected stderr diagnostics in error: {err}");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("wait_end hung past 2s watchdog for pid {pid} (timeout=200ms did not fire)");
        }
        Err(e) => {
            panic!("watchdog recv error: {e}");
        }
    }
}

/// Regression test (TDD): when a hung child has a descendant holding `stderr` open
/// (`sleep 60 &`), `kill_and_collect_diagnostics` must kill the process group and bound stderr
/// reads so `wait_end` still returns by the deadline with `hung-diag` diagnostics, and the
/// descendant itself is dead/reaped without hitting the stderr read timeout fallback.
#[cfg(unix)]
#[test]
fn wait_end_kills_descendant_holding_stderr_and_returns_diagnostics_within_deadline() {
    use std::os::unix::process::CommandExt as _;
    struct PgGuard(u32);
    impl Drop for PgGuard {
        fn drop(&mut self) {
            mare_binding::platform::signal_tree(Some(self.0), mare_binding::platform::Signal::Kill);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("descendant.pid");
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        "echo hung-diag >&2; sleep 60 & echo $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exec sleep 60",
        "sh",
        pid_file.to_str().unwrap(),
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();
    let guard = PgGuard(pid);
    let desc_pid: libc::pid_t = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file)
                && let Ok(parsed) = contents.trim().parse::<libc::pid_t>()
            {
                break parsed;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for descendant pid file");
            // sleep-ok: poll interval on an external process state (pid file / /proc); bounded by the deadline above
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let mut c = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = wait_end(&mut c, &mut child, "woke-1", std::time::Duration::from_millis(200));
        let exited = child.try_wait().map(|s| s.is_some()).unwrap_or(false);
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.send((res, exited));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok((res, exited)) => {
            let err = res.expect_err("expected timeout failure, got Ok");
            assert!(exited, "child {pid} should already be killed and reaped on timeout: {err}");
            assert!(err.contains("hung-diag"), "expected stderr diagnostics in error: {err}");
            assert!(
                !err.contains("[stderr read timed out]"),
                "stderr diagnostics should reach EOF without hitting the read timeout fallback: {err}"
            );
            // Verify before PgGuard drops that the descendant itself has stopped (reaped or zombie).
            let reap_deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            loop {
                if pid_stopped(desc_pid) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < reap_deadline,
                    "descendant {desc_pid} was still running after wait_end timeout (before PgGuard cleanup)"
                );
                // sleep-ok: poll interval on an external process state (pid file / /proc); bounded by the deadline above
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            drop(guard);
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("wait_end hung past 2s watchdog for pid {pid} with descendant holding stderr");
        }
        Err(e) => {
            panic!("watchdog recv error: {e}");
        }
    }
}

/// Separate regression test verifying `read_stderr_bounded` enforces both its timeout fallback
/// (`[stderr read timed out]`) when the write end remains open and its 64 KiB byte cap.
#[cfg(unix)]
#[test]
fn read_stderr_bounded_enforces_timeout_and_byte_cap() {
    let mut sleeping = Command::new("sh")
        .args(["-c", "echo partial-diag >&2; exec sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = sleeping.stderr.take().unwrap();
    let start = std::time::Instant::now();
    let bounded = read_stderr_bounded(err, std::time::Duration::from_millis(100));
    let elapsed = start.elapsed();
    let _ = sleeping.kill();
    let _ = sleeping.wait();
    assert!(bounded.contains("partial-diag"), "expected partial stderr output: {bounded:?}");
    assert!(bounded.contains("[stderr read timed out]"), "expected timeout marker in bounded stderr: {bounded:?}");
    assert!(elapsed < std::time::Duration::from_secs(1), "bounded read took too long: {elapsed:?}");

    let mut noisy = Command::new("sh")
        .args(["-c", "head -c 80000 /dev/zero | tr '\\0' 'a' >&2"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let capped = read_stderr_bounded(noisy.stderr.take().unwrap(), std::time::Duration::from_secs(2));
    let _ = noisy.wait();
    assert_eq!(capped.len(), 64 * 1024, "expected 64 KiB cap, got {} bytes", capped.len());
    assert!(!capped.contains("[stderr read timed out]"), "byte-capped read should stop without timeout marker");
}

#[cfg(unix)]
fn pid_stopped(pid: libc::pid_t) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == -1 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((_, rest)) = stat.rsplit_once(')')
            && let Some(state) = rest.trim_start().chars().next()
        {
            return matches!(state, 'Z' | 'X' | 'x');
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(out) = std::process::Command::new("ps").args(["-o", "state=", "-p", &pid.to_string()]).output() {
            if !out.status.success() {
                return unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            }
            return String::from_utf8_lossy(&out.stdout).trim_start().starts_with('Z');
        }
        false
    }
}

#[cfg(unix)]
#[test]
fn pid_stopped_treats_unreaped_zombie_as_stopped() {
    let mut running = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let running_pid = running.id() as libc::pid_t;
    assert!(!pid_stopped(running_pid), "running process {running_pid} must not be treated as stopped");
    let _ = running.kill();
    let _ = running.wait();
    assert!(pid_stopped(running_pid), "killed and reaped process {running_pid} must be treated as stopped");

    let mut zombie_child = Command::new("sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let zombie_pid = zombie_child.id() as libc::pid_t;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !pid_stopped(zombie_pid) {
        if std::time::Instant::now() >= deadline {
            let _ = zombie_child.wait();
            panic!("unreaped zombie {zombie_pid} was not treated as stopped");
        }
        // sleep-ok: poll interval on an external process state (pid file / /proc); bounded by the deadline above
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(unsafe { libc::kill(zombie_pid, 0) }, 0, "unreaped zombie {zombie_pid} still has a PID entry");
    let _ = zombie_child.wait();
    assert!(pid_stopped(zombie_pid), "reaped zombie {zombie_pid} must still be treated as stopped");
}
