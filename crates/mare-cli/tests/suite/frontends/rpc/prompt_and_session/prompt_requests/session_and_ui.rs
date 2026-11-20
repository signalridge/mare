use super::*;

/// A blocked startup (`-c` with nothing to continue) refuses an RPC `prompt` with an error instead
/// of holding it or running it in a silent new session (SPEC §3.3, after pi); `session.new` lifts
/// the block.
#[test]
fn rpc_prompt_fails_while_startup_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "answered" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "-c"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call_raw("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let refused = c.call_raw("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    let msg = refused["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(msg.starts_with("startup blocked:") && msg.contains("session.create"), "{refused}");
    c.call_raw("session.create", json!({}), |_| json!(null));
    let ok = c.call_raw("prompt", json!({ "text": "hi", "wait": true }), |_| json!(null));
    assert!(ok["result"]["turnId"].is_string(), "{ok}");
    c.call_raw("shutdown", json!({}), |_| json!(null));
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
    local impl = {
      record = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      records = function() return {} end,
      set_sandbox_mode = function(_, spec) return mare.proc.sandbox.set_current(spec) end,
      info = function() return { id = cur.id, path = cur.path, count = 0 } end,
      available = function() return true end,
      switching = function() return false end,
      child = function() return nil end,
      children = function() return {} end,
      short_id = function(_, id) return id end,
      load_transcript = function() end,
      create = function()
        open("stub-")
        return { session_id = cur.id, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      close = function() return {} end,
      get = function()
        return { session_id = cur.id, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      list = function()
        local out = {}
        for i, s in ipairs(all) do
          out[i] = {
            session_id = s.id,
            cwd = mare.cwd,
            path = s.path,
            loaded = (s.id == cur.id),
            created_at = 0,
            updated_at = 0,
          }
        end
        return { data = out }
      end,
      load = function(_, opts)
        for _, s in ipairs(all) do
          if s.id == (opts and opts.session_id) or s.path == (opts and opts.path) then cur = s end
        end
        return { session_id = cur.id, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      fork = function()
        open("fork-")
        return { session_id = cur.id, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      entries = function() return { { id = "e1", type = "message", from = cur.id } } end,
      list_items = function() return { data = { { id = "e1", type = "message", from = cur.id } }, leaf_id = "e1" } end,
      add_record = function() return { item_id = "r1", durable = false } end,
      list_records = function() return { data = {} } end,
      leaf = function() return "e1" end,
      entry_id = function() return nil end,
      id_of = function() return nil end,
      file_changes = function() return {} end,
      path_to = function() return {} end,
      set_leaf = function() return true end,
      hold = function() return function() end end,
      switching = function() return false end,
      set_name = function() return true end,
      update = function(_, name)
        cur.name = name
        return { session_id = cur.id, name = cur.name, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      label_item = function() return { item_id = "e1" } end,
      archive = function() return {} end,
      unarchive = function() return {} end,
      delete = function() return {} end,
      rewind = function() return { id = cur.id, path = cur.path, leaf = "e1" } end,
      rewind_conversation = function() return true end,
      transition = function() return { status = "rejected", error = "unsupported" } end,
      persist_message = function() return "mock-msg" end,
      record_tool_state = function() return "mock-ts" end,
      record_request = function() return "mock-req" end,
      record_request_end = function() return "mock-req-end" end,
      record_request_aborted = function() return "mock-req-abort" end,
      baseline_cut = function() return { parts = {} } end,
      snapshot = function() return { session_id = cur.id, path = cur.path, leaf = "e1" } end,
      snapshot_context = function() return { entries = {}, message_count = 0 } end,
      search = function() return { hits = {}, generation = "g0", incomplete = false } end,
      search_items = function() return { hits = {}, generation = "g0", incomplete = false } end,
      get_item = function() return {} end,
      trace = function() return {} end,
      trace_item = function() return {} end,
    }
    local Session = require("cordis").class("Session", mare.Service)
    function Session:constructor(c)
      Session.super.constructor(self, c, "session")
    end
    -- every contract method on the class, `new` included (cordis-lua constructs a class whose
    -- method is named `new`, b74525e9)
    for name, fn in pairs(impl) do
      Session[name] = fn
    end
    ctx:plugin(Session)
  end,
}"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call_raw("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");
    let new = c.call_raw("session.create", json!({}), |_| json!(null));
    assert_eq!(new["result"]["session_id"], "stub-2", "{new}");
    let list = c.call_raw("session.list", json!({}), |_| json!(null));
    let ids: Vec<&str> =
        list["result"]["data"].as_array().into_iter().flatten().filter_map(|s| s["session_id"].as_str()).collect();
    assert_eq!(ids, ["stub-1", "stub-2"], "{list}");
    let resumed = c.call_raw("session.load", json!({ "session_id": "stub-1" }), |_| json!(null));
    assert_eq!(resumed["result"]["session_id"], "stub-1", "{resumed}");
    let forked = c.call_raw("session.fork", json!({ "session_id": "stub-1" }), |_| json!(null));
    assert_eq!(forked["result"]["session_id"], "fork-3", "{forked}");
    let entries = c.call_raw("session.list_items", json!({ "session_id": "fork-3" }), |_| json!(null));
    assert_eq!(entries["result"]["leaf_id"], "e1", "{entries}");
    assert_eq!(entries["result"]["data"][0]["from"], "fork-3", "{entries}");
    c.call_raw("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_select_forwards_string_and_list_bodies() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("select_body.lua"),
        r#"return { name = "select-body", inject = { "commands" }, apply = function(ctx)
      ctx.commands:register("select-body", { run = function()
        mare.ui.select({title = "first", body = "line one\nline two", items = {"ok"}})
        mare.ui.select({title = "second", body = {"third", "fourth"}, items = {"ok"}})
      end })
    end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call_raw("initialize", json!({"capabilities": {"ui": true}}), |_| json!(null));
    let mut bodies = Vec::new();
    let r = c.call_raw("commands.run", json!({"line": "/select-body"}), |m| {
        if m["method"] == "ui.select" {
            bodies.push(m["params"]["body"].clone());
            json!({"index": 0})
        } else {
            json!(null)
        }
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(bodies, vec![json!(["line one", "line two"]), json!(["third", "fourth"])]);
    c.call_raw("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_compact_with_nothing_to_summarize_returns_ok_false() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call_raw("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let res = c.call_raw("compact", json!({}), |_| json!(null));
    assert_eq!(res["result"], json!({ "ok": false }), "{res}");
    c.call_raw("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
