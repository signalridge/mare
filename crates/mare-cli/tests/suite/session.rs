//! Session persistence: the JSONL tree (branch / fork), resume (ancestry across compactions,
//! interrupted turns, crash recovery), the persistence barrier, and sub-sessions
//! (pi agent-session-branching / tree-navigation, Codex compact_resume_fork).

use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn set_leaf_branches_in_place_and_fork_copies_the_path() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        // branch from before "two": move the leaf to the first answer
        let n: i64 =
            eval(&h, "local path = S:path_to(nil, nil); S:set_leaf(nil, path[2].id); return #A:messages(nil)").await;
        assert_eq!(n, 2, "context rebuilt from the chosen branch point");
        h.prompt("three", json!({})).await.unwrap();
        let (users, path_len, file): (i64, i64, String) = eval(
            &h,
            r#"local users = 0
               for _, e in ipairs(S:entries(nil)) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               return users, #S:path_to(nil, nil), S:info(nil).path"#,
        )
        .await;
        assert_eq!(users, 3, "both branches are kept in the tree");
        assert_eq!(path_len, 4, "current path: one, answer, three, answer");
        let (forked, msgs): (String, i64) = eval(
            &h,
            "local path = S:path_to(nil, nil); S:fork(nil, path[3].id); return S:info(nil).path, #A:messages(nil)",
        )
        .await;
        assert_ne!(forked, file);
        assert_eq!(msgs, 2, "the fork holds only the path before the fork point");
        assert!(std::path::Path::new(&forked).exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn every_entry_is_written_exactly_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let ids: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(ids.len(), uniq.len(), "duplicate entries: {ids:?}");
    })
    .await
}

#[tokio::test]
async fn resume_keeps_branch_ancestry_across_another_branchs_compaction() {
    local(async {
        let env = TestEnv::new().await;
        // branch A: u1 a1 u2 a2 + compaction (keeps u2); back to a1, new branch u3 a3
        env.write_session(
            "2026-01-01T00-00-00_test.jsonl",
            &[
                msg("u1", None, "user", "original task"),
                msg("a1", Some("u1"), "assistant", "ack"),
                msg("u2", Some("a1"), "user", "branch A"),
                msg("a2", Some("u2"), "assistant", "on A"),
                json!({ "type": "compaction", "id": "c1", "parent": "a2", "summary": "A summary", "first_kept": "u2" }),
                json!({ "type": "leaf", "target": "a1" }),
                msg("u3", Some("a1"), "user", "branch B"),
                msg("a3", Some("u3"), "assistant", "on B"),
            ],
        );
        let h = env.host().resume().build().await;
        let st = h.state().await;
        assert_eq!(st["message_count"], 4, "u1 a1 u3 a3 must survive: {st}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interrupted_turn_continues_without_a_new_prompt() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session("2026-01-01T00-00-00_test.jsonl", &[msg("u1", None, "user", "do the thing")]);
        let h = env.host().resume().build().await;
        assert_eq!(h.state().await["message_count"], 1);
        let res = h.continue_turn().await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(h.state().await["message_count"], 2, "continue adds the answer, no new user message");
        assert_eq!(h.continue_turn().await.unwrap()["error"], "nothing to continue");
        h.shutdown().await;
    })
    .await
}

// --- crash windows (SPEC §3.6 part 4, §8): a real `mare` process is killed (SIGKILL) at each
// persistence window, then resumed with `-c`; the verdicts must be in the session file itself.

/// Test-only user plugin: an external tool `effect` (declared idempotent — which must not
/// matter), a read-only `peek`, and park points that write `ready` and sleep at one window.
#[cfg(unix)]
const FAULT_PLUGIN: &str = r#"
return {
  name = "fault",
  inject = { "tools" },
  apply = function(ctx)
    local window, dir = mare.env("FAULT_WINDOW"), mare.env("FAULT_DIR")
    local function park(tag)
      if tag ~= window then return end
      mare.fs.write(dir .. "/ready", tag)
      while true do mare.task.sleep(1000) end
    end
    local function obj() return { type = "object", properties = {} } end
    ctx.tools:register("effect", { description = "side effect", parameters = obj(),
      side_effect = "external", idempotent = true,
      execute = function()
        local prev = mare.fs.read(dir .. "/effects") or ""
        mare.fs.write(dir .. "/effects", prev .. "x")
        park("effect")
        return "effect ok"
      end })
    ctx.tools:register("peek", { description = "read", parameters = obj(), side_effect = "read",
      readonly = true, execute = function() return "peeked" end })
    ctx:on("tool/before", function(call) if call.name == "effect" then park("prepared") end end)
    ctx:on("agent/tool-start", function(ev) if ev.call.name == "effect" then park("started") end end)
    ctx:on("agent/message", function(ev)
      local m = ev.message
      if m.role == "tool_result" and m.tool_name == "effect" then park("result") end
    end)
  end,
}
"#;

/// Run `mare` until it parks at `window`, kill -9 it, resume with `-c`, and return the tool
/// results persisted in the session file (call id -> texts) plus how often `effect` ran.
#[cfg(unix)]
fn crash_and_resume(window: &str) -> (std::collections::HashMap<String, Vec<String>>, String) {
    use std::process::{Command, Stdio};
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    let dir = cwd.join(".fault");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
    std::fs::write(home.path().join("config/plugins/fault.lua"), FAULT_PLUGIN).unwrap();
    let script = |name: &str, v: Value| {
        let p = dir.join(name);
        std::fs::write(&p, v.to_string()).unwrap();
        p
    };
    let first =
        script("s1.json", json!([{ "tool_calls": [{ "name": "effect" }, { "name": "peek" }] }, { "text": "done" }]));
    let second = script("s2.json", json!([{ "text": "ok" }]));
    let run = |args: &[&str], faux: &std::path::Path, window: Option<&str>| {
        let mut c = Command::new(mare_bin());
        c.args(["--yolo", "--model", "faux/echo"])
            .args(args)
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", faux)
            .env("FAULT_DIR", &dir)
            .env_remove("FAULT_WINDOW")
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(w) = window {
            c.env("FAULT_WINDOW", w);
        }
        c
    };
    let mut child = run(&["-p", "go"], &first, Some(window)).spawn().unwrap();
    let ready = dir.join("ready");
    let t0 = std::time::Instant::now();
    while !ready.exists() {
        if let Some(st) = child.try_wait().unwrap() {
            panic!("mare exited ({st}) before parking at {window}");
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "never parked at {window}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap(); // SIGKILL: no cleanup, no flush
    child.wait().unwrap();
    let out = run(&["-c", "-p", "what happened?"], &second, None).output().unwrap();
    assert!(out.status.success(), "resume failed: {}", String::from_utf8_lossy(&out.stderr));

    let mut results: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut files = vec![];
    let mut stack = vec![home.path().join("state/sessions")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") && !p.ends_with("index.jsonl") {
                files.push(p);
            }
        }
    }
    for f in files {
        for line in std::fs::read_to_string(&f).unwrap().lines() {
            let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
            let m = &e["message"];
            if e["type"] == "message" && m["role"] == "tool_result" {
                let text =
                    m["content"].as_array().map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<String>());
                results
                    .entry(m["tool_call_id"].as_str().unwrap_or("").to_string())
                    .or_default()
                    .push(text.unwrap_or_default());
            }
        }
    }
    let effects = std::fs::read_to_string(dir.join("effects")).unwrap_or_default();
    (results, effects)
}

#[cfg(unix)]
fn only(results: &std::collections::HashMap<String, Vec<String>>, id: &str) -> String {
    let v = results.get(id).unwrap_or_else(|| panic!("no persisted result for {id}: {results:?}"));
    assert_eq!(v.len(), 1, "exactly one result per call in the session file: {results:?}");
    v[0].clone()
}

#[cfg(unix)]
#[test]
fn killed_after_prepared_resumes_as_never_started() {
    let (r, effects) = crash_and_resume("prepared");
    assert!(only(&r, "call_1_1").starts_with("interrupted: this call never started"), "{r:?}");
    assert!(only(&r, "call_1_2").starts_with("interrupted:"), "{r:?}");
    assert_eq!(effects, "", "nothing ran, nothing replayed");
}

#[cfg(unix)]
#[test]
fn killed_after_started_resumes_as_outcome_unknown_even_if_idempotent() {
    let (r, effects) = crash_and_resume("started");
    assert!(only(&r, "call_1_1").starts_with("outcome_unknown:"), "{r:?}");
    assert!(only(&r, "call_1_2").starts_with("interrupted:"), "read-only call: {r:?}");
    assert_eq!(effects, "", "never auto-replayed");
}

#[cfg(unix)]
#[test]
fn killed_after_the_side_effect_resumes_as_outcome_unknown_not_replayed() {
    let (r, effects) = crash_and_resume("effect");
    assert!(only(&r, "call_1_1").starts_with("outcome_unknown:"), "{r:?}");
    assert_eq!(effects, "x", "the effect happened once and was not replayed");
}

#[cfg(unix)]
#[test]
fn killed_after_the_result_keeps_the_result() {
    let (r, effects) = crash_and_resume("result");
    assert_eq!(only(&r, "call_1_1"), "effect ok", "a persisted result is the completion: {r:?}");
    assert!(only(&r, "call_1_2").starts_with("interrupted:"), "{r:?}");
    assert_eq!(effects, "x");
}

#[cfg(unix)]
#[tokio::test]
async fn failed_session_write_blocks_side_effecting_tools() {
    local(async {
        let env = TestEnv::new().await;
        // a regular file where the sessions dir belongs: every session write fails (also as root)
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(env.home.path().join("state/sessions"), "").unwrap();
        let marker = env.cwd.join("tool-ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).build().await;
        let res = h.prompt("touch it", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("session write failed"), "{res}");
        assert!(!marker.exists(), "a tool with side effects ran although the session could not be persisted");
        h.shutdown().await;
    })
    .await
}

/// A persistence fault stops every tool — read-only ones too — and is cleared only after the
/// records that failed are written again, in order (SPEC §3.6 part 4); a later successful write
/// alone doesn't clear it.
#[tokio::test]
async fn persistence_fault_stops_all_tools_until_missing_records_are_rewritten() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "text": "recovered" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        exec(
            &h,
            r#"FAIL = true
            local function fail() if FAIL then return { error = "disk full" } end end
            C:on("agent/persist", fail, { priority = 1000 })
            C:on("agent/tool-state", fail, { priority = 1000 })"#,
        )
        .await;
        let res = h.prompt("first", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("can't be saved"), "{res}");
        exec(&h, "FAIL = false").await;
        let res = h.prompt("second", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let msgs: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["type"] == "message")
            .map(|e| e["message"].clone())
            .collect();
        let text = |m: &Value| {
            m["content"]
                .as_array()
                .map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<String>())
                .unwrap_or_default()
        };
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        // the failed records came back first, in their original order, then the new ones
        assert_eq!(&roles[..4], ["user", "assistant", "tool_result", "user"], "{roles:?}");
        assert_eq!(text(&msgs[0]), "first");
        assert!(text(&msgs[2]).starts_with("Not run: the session can't be saved"), "read-only ls was stopped too");
        assert_eq!(text(&msgs[3]), "second");
        let second_ls = msgs.iter().filter(|m| m["role"] == "tool_result").nth(1).expect("second ls result");
        assert!(!text(second_ls).starts_with("Not run"), "tools run again after recovery: {}", text(second_ls));
    })
    .await
}

#[tokio::test]
async fn sub_session_is_a_normal_session_readable_while_written() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        global(&h, "U", h.service_table("ui").unwrap());
        let (path, listed, roles, parent, mh): (String, usize, String, String, i64) = eval(
            &h,
            r#"
            local c = S:child(C, { run_id = "run1", seq = 2, label = "review api" })
            c.append({ type = "message", message = { role = "user", content = { { type = "text", text = "check it" } } } })
            c.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = "ok" } } } })
            local entries = mare.store.read(c.path)       -- still open for writing
            S:open_transcript(C, c.path)
            local roles = {}
            for _, e in ipairs(entries) do if e.type == "message" then roles[#roles + 1] = e.message.role end end
            local got
            U:widget(C, "probe", { render = function(w, max_h) got = max_h; return ui.Line({}) end })
            return c.path, #S:children(C, "run1"), table.concat(roles, ","), entries[1].parent_session, got
        "#,
        )
        .await;
        assert!(path.replace('\\', "/").contains("/agents/run1/002-review-api.jsonl"), "{path}");
        assert_eq!((listed, roles.as_str()), (1, "user,assistant"));
        let sid: String = eval(&h, "return S:info(nil).id").await;
        assert_eq!(parent, sid);
        assert!(mh >= 1, "widget render(width, max_height) got {mh}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_restores_the_sessions_model_effort_and_queued_inputs() {
    local(async {
        let env = TestEnv::new().await;
        // no `model` in the host config: a config model would count as --model (which wins)
        let cfg = json!({ "plugins": { "provider-faux": { "script": [{ "text": "a" }, { "text": "b" }] } } });
        let h = env.host().config(cfg.clone()).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("hi", json!({})).await.unwrap();
        exec(&h, r#"L:set_effort(nil, "high") L:set_model(nil, "faux/echo2") A:follow_up(nil, "queued while busy")"#)
            .await;
        h.shutdown().await;
        // the saved default moves on; the session keeps what it used
        let h = env.host().config(cfg.clone()).build().await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"L:set_model(nil, "faux/echo") L:set_effort(nil, "low")"#).await;
        h.shutdown().await;

        let h = env.host().config(cfg).resume().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        let (model, effort, queued): (String, String, String) =
            eval(&h, "return L:current(nil).ref, L:raw_effort(nil), A:queued(nil).follow[1] or ''").await;
        assert_eq!((model.as_str(), effort.as_str()), ("faux/echo2", "high"));
        assert_eq!(queued, "queued while busy", "queued input restored after the restart");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_header_records_the_parent_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        expose(&h);
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        let (parent, child_path): (String, String) =
            eval(&h, "local id = S:info(nil).id S:fork(nil, nil, true) return id, S:info(nil).path").await;
        h.shutdown().await;
        let header: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(&child_path).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(header["parent_session"], parent.as_str(), "{header}");
    })
    .await
}

#[tokio::test]
async fn branch_summary_entry_is_part_of_the_resumed_context() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session(
            "2026-01-01T00-00-00_bs.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "ok"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "BRANCH-MARKER tried X, failed", "files": ["src/x.rs"] }),
                msg("u2", Some("bs1"), "user", "go on"),
            ],
        );
        let h = env.host().faux(json!([{ "text": "fine" }])).resume().build().await;
        expose(&h);
        exec(&h, r#"C:on("request/build", function(req) LAST = mare.json.encode(req.messages) end)"#).await;
        h.continue_turn().await.unwrap();
        let last: String = eval(&h, "return LAST").await;
        assert!(last.contains("BRANCH-MARKER"), "{last}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn damaged_session_is_not_resumed_writable_and_left_untouched() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_damaged.jsonl",
            &[msg("m1", None, "user", "hello"), msg("m2", Some("m1"), "assistant", "hi")],
        );
        // a bad line in the middle (not a torn tail): never skipped, migrated or rewritten
        let mut body = std::fs::read_to_string(&path).unwrap();
        let second = body.find('\n').unwrap() + 1;
        body.insert_str(second, "{\"type\":\"message\",\"id\":\"half\n");
        std::fs::write(&path, &body).unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        let (ok, err): (bool, String) =
            eval(&h, "local ok, e = pcall(S.load, S, nil, PATH); return ok, tostring(e)").await;
        assert!(!ok);
        assert!(err.contains("damaged") && err.contains("read-only"), "headless offers fork / read-only: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "file bytes unchanged");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_locked_by_another_holder_is_not_resumed_writable() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("2026-01-01T00-00-00_locked.jsonl", &[msg("m1", None, "user", "hello")]);
        let body = std::fs::read_to_string(&path).unwrap();
        // stands in for another mare process holding the session (the lock is <session>.lock)
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        let (ok, err): (bool, String) =
            eval(&h, "local ok, e = pcall(S.load, S, nil, PATH); return ok, tostring(e)").await;
        assert!(!ok && err.contains("another mare process"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn forking_a_session_that_is_still_being_written_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("2026-01-01T00-00-00_busy.jsonl", &[msg("m1", None, "user", "hello")]);
        // another writer holds the session and keeps appending (a real process)
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        // the file changes during every read (deterministic: a real background writer races the
        // read and can look stable on a loaded machine)
        // SAFETY: env-dependent tests are serialized by TestEnv's global lock
        unsafe { std::env::set_var("MARE_TEST_UNSTABLE_READ", "2026-01-01T00-00-00_busy.jsonl") };
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        // the user picks "Fork into a new session"
        let (ok, err): (bool, String) = eval(
            &h,
            r#"mare.ui.connected = function() return true end
               mare.ui.select = function() return 1 end
               local ok, e = pcall(S.load, S, nil, PATH); return ok, tostring(e)"#,
        )
        .await;
        assert!(!ok && err.contains("being written"), "{err}");
        // the read-only view still opens, marked unstable (SPEC §3.6 part four)
        let (ok, err, unstable, readonly): (bool, String, bool, bool) = eval(
            &h,
            r#"mare.ui.select = function() return 2 end
               local ok, e = pcall(S.load, S, nil, PATH)
               local info = S:info(nil)
               return ok, tostring(e), info.unstable == true, info.readonly == true"#,
        )
        .await;
        unsafe { std::env::remove_var("MARE_TEST_UNSTABLE_READ") };
        assert!(ok, "{err}");
        assert!(unstable && readonly, "read-only view marked unstable");
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_session_is_open_at_most_once_per_process() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("hello", json!({})).await.unwrap();
        expose(&h);
        let (second, reload, writes): (String, String, bool) = eval(
            &h,
            r#"local path = S:info(nil).path
               -- a second open of the session this process holds is refused (in-process registry)
               local ok, e = pcall(mare.store.open, path)
               local second = ok and "opened" or tostring(e)
               -- resuming the session that is open right now releases it first, then reopens
               local rok, re = pcall(S.load, S, nil, path)
               return second, rok and "ok" or tostring(re), S:info(nil).readonly ~= true"#,
        )
        .await;
        assert!(second.contains("already open in this process"), "{second}");
        assert_eq!(reload, "ok");
        assert!(writes, "the session is writable again after the reload");
        h.prompt("again", json!({})).await.unwrap();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn retry_branches_at_the_last_user_message_and_sends_it_again() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "first answer" }, { "text": "second answer" }])).build().await;
        h.prompt("hello", json!({})).await.unwrap();
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/retry")"#).await;
        wait_until(5, "the retried answer", || {
            let h = h.clone();
            async move {
                let n: i64 = eval(
                    &h,
                    r#"local n = 0
                       for _, e in ipairs(S:entries(nil)) do
                         if e.type == "message" and e.message.role == "assistant" then n = n + 1 end
                       end
                       return n"#,
                )
                .await;
                n == 2 && !h.is_busy().await
            }
        })
        .await;
        let (path_users, last, tree_users): (i64, String, i64) = eval(
            &h,
            r#"local path, users = S:path_to(nil, nil), 0
               for _, e in ipairs(path) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               local tree = 0
               for _, e in ipairs(S:entries(nil)) do
                 if e.type == "message" and e.message.role == "user" then tree = tree + 1 end
               end
               local m = path[#path].message
               return users, m.content[1].text, tree"#,
        )
        .await;
        assert_eq!(path_users, 1, "the current path holds the message once");
        assert_eq!(last, "second answer");
        assert_eq!(tree_users, 2, "the old branch (with the first answer) is kept in the tree");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resuming_a_session_from_another_directory_asks_and_never_switches_silently() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().canonicalize().unwrap();
        let path = env.write_session("2026-01-01T00-00-00_moved.jsonl", &[msg("m1", None, "user", "hello")]);
        // the header says the session was recorded in `other`
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        // the user picks "Use the session's directory": the shell starts there; the file keeps it
        let (title, cwd): (String, String) = eval(
            &h,
            r#"mare.ui.connected = function() return true end
               local seen
               mare.ui.select = function(o) seen = o.title; return 1 end
               S.load(S, nil, PATH)
               return seen, T:cwd()"#,
        )
        .await;
        assert!(title.contains("another directory"), "{title}");
        assert_eq!(std::path::Path::new(&cwd).canonicalize().unwrap(), other);
        h.shutdown().await;
    })
    .await
}
