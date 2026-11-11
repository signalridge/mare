//! Session persistence: the JSONL tree (branch / fork), resume (ancestry across compactions,
//! interrupted turns, crash recovery), the persistence barrier, and sub-sessions
//! (pi agent-session-branching / tree-navigation, Codex compact_resume_fork).

use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn persistent_agent_refuses_tools_without_a_persistence_listener() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "unsafe.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).config(json!({ "plugins": { "session": { "enabled": false } } })).build().await;
        global(&h, "A", h.service_table("agent").unwrap());
        h.prompt("write the file", json!({})).await.unwrap();
        let results = tool_results(&h).await;
        assert!(!env.cwd.join("unsafe.txt").exists(), "an unlogged write ran: {results}");
        assert!(results.contains("persist") || results.contains("session"), "{results}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicitly_ephemeral_agent_can_run_without_a_persistence_listener() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "ephemeral.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "session": { "enabled": false } } }))
            .no_session()
            .build()
            .await;
        h.prompt("write the file", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(env.cwd.join("ephemeral.txt")).unwrap(), "changed");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn third_party_persistence_listeners_can_acknowledge_agent_records() {
    local(async {
        let env = TestEnv::new().await;
        let plugin = env.config_dir().join("plugins/persistence-probe");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("init.lua"),
            r#"return { name = 'persistence-probe', apply = function(ctx)
                 mare._probe_records = {}
                 for _, event in ipairs({ 'agent/persist', 'agent/tool-state', 'agent/request',
                                           'agent/request-end', 'agent/request-aborted' }) do
                   ctx:on(event, function(record)
                     mare._probe_records[#mare._probe_records + 1] = { event = event, state = record.state }
                     return true
                   end)
                 end
               end }"#,
        )
        .unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "custom.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "session": { "enabled": false } } }))
            .user_plugins()
            .build()
            .await;
        h.prompt("write the file", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(env.cwd.join("custom.txt")).unwrap(), "changed");
        let states: String = eval(
            &h,
            r#"local out = {}
               for _, record in ipairs(mare._probe_records) do
                 if record.event == 'agent/tool-state' then out[#out + 1] = record.state end
               end
               return table.concat(out, ',')"#,
        )
        .await;
        assert_eq!(states, "prepared,started,completed");
        // The probe intentionally acknowledges in memory: the host cannot verify that an
        // arbitrary third-party listener actually made its acknowledgement durable.
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_browser_loads_on_use_and_is_cleared_on_reload() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        global(&h, "CM", h.service_table("commands").unwrap());
        assert!(!eval::<bool>(&h, "return package.loaded['session.browser'] ~= nil").await);
        assert!(eval::<bool>(&h, "return CM:get(nil, 'resume') ~= nil").await);
        exec(&h, "CM:run(nil, '/resume')").await;
        wait_until(5, "the session browser to load", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return package.loaded['session.browser'] ~= nil").await }
        })
        .await;
        h.kernel.reload(Some("session")).await.unwrap();
        assert!(!eval::<bool>(&h, "return package.loaded['session.browser'] ~= nil").await);
        h.shutdown().await;
    })
    .await
}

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
    let cwd = dunce::canonicalize(work.path()).unwrap();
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

/// SPEC §3.6 part four: a resumed crashed session writes the results of its unfinished calls at
/// once — before any prompt — so they are in the file, a second resume adds none, and a fork
/// made right away carries them.
#[tokio::test]
async fn resuming_a_crash_mid_tool_persists_the_missing_results_once() {
    local(async {
        let env = TestEnv::new().await;
        let call = |id: &str, name: &str| json!({ "type": "tool_call", "id": id, "name": name, "arguments": {} });
        // no `state` record: written by a run that never closed it (a crash)
        let path = env.write_session(
            "2026-01-01T00-00-00_cr.jsonl",
            &[
                msg("m1", None, "user", "go"),
                json!({ "type": "message", "id": "m2", "parent": "m1",
                        "message": { "role": "assistant", "content": [call("c1", "bash"), call("c2", "read")] } }),
                json!({ "type": "tool_state", "call_id": "c1", "name": "bash", "state": "started",
                        "side_effect": "external" }),
            ],
        );
        let results = |p: &std::path::Path| -> Vec<(String, String)> {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(|e| e["type"] == "message" && e["message"]["role"] == "tool_result")
                .map(|e| {
                    let m = &e["message"];
                    (m["tool_call_id"].as_str().unwrap().to_string(), m["content"][0]["text"].as_str().unwrap().into())
                })
                .collect()
        };
        let h = env.host().build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let interrupted: bool = eval(&h, "S.load(S, nil, P) return A:interrupted(nil)").await;
        assert!(interrupted, "the turn can be continued from the written results");
        h.shutdown().await;
        let r = results(&path);
        assert_eq!(r.len(), 2, "one result per call, written at resume: {r:?}");
        assert!(r[0].0 == "c1" && r[0].1.starts_with("outcome_unknown:"), "{r:?}");
        assert!(r[1].0 == "c2" && r[1].1.starts_with("interrupted:"), "{r:?}");

        // crash again (no clean close after the next open) and resume: nothing is added twice
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, b"{\"type\":\"state\",\"state\":\"running\"}\n").unwrap();
        drop(f);
        let h = env.host().build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let _: bool = eval(&h, "S.load(S, nil, P) return true").await;
        assert_eq!(results(&path).len(), 2, "a second resume adds nothing: {:?}", results(&path));
        let fork: String = eval(&h, "S:fork(nil, nil, true) return S:info(nil).path").await;
        h.shutdown().await;
        assert_eq!(results(std::path::Path::new(&fork)), r, "the fork carries the results");
    })
    .await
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

/// During a persistence fault no fallback model answers (SPEC §3.6 part four: the retry layer,
/// other credentials and other models must not run on their own while the record is stale).
#[tokio::test]
async fn a_persistence_fault_never_switches_to_a_fallback_model() {
    local(async {
        let env = TestEnv::new().await;
        let quota = json!({ "error": "quota exhausted", "kind": "quota", "retryable": false });
        let h = env
            .host()
            .faux(json!([quota, { "text": "from the fallback" }]))
            .config(json!({ "fallback_models": ["faux/echo2"] }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"FAIL, FALLBACKS = true, 0
               C:on("agent/persist", function() if FAIL then return { error = "disk full" } end end, { priority = 1000 })
               C:on("llm/fallback", function() FALLBACKS = FALLBACKS + 1 end)"#,
        )
        .await;
        let res = h.prompt("first", json!({})).await.unwrap();
        assert!(res["error"].is_string() && res["text"] == "", "the failed request stands: {res}");
        assert_eq!(eval::<i64>(&h, "return FALLBACKS").await, 0, "no fallback during the fault");
        // the fallback's scripted answer was never consumed: the next (healthy) request gets it
        exec(&h, "FAIL = false").await;
        let res = h.prompt("second", json!({})).await.unwrap();
        assert_eq!(res["text"], "from the fallback", "{res}");
        h.shutdown().await;
    })
    .await
}

/// Open / clean-close markers (SPEC §3.6 part four): a resume tells a crash from a clean exit,
/// and a request left without a reply by a clean shutdown isn't counted as a crash.
#[tokio::test]
async fn a_clean_close_is_told_from_a_crash_on_resume() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }])).build().await;
        expose(&h);
        h.prompt("hi", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let lines =
            |p: &str| -> Vec<String> { std::fs::read_to_string(p).unwrap().lines().map(String::from).collect() };
        let mut file = lines(&path);
        assert!(file.iter().any(|l| l.contains(r#""state":"running""#)), "{file:?}");
        assert!(file.last().unwrap().contains(r#""state":"closed""#), "a clean close is the last record: {file:?}");
        // a request marker without a reply, then the clean close (shutdown mid-request)
        let marker = json!({ "type": "custom", "kind": "agent/request", "data": { "request_id": "r1", "attempt": 1 } });
        file.insert(file.len() - 1, marker.to_string());
        std::fs::write(&path, file.join("\n") + "\n").unwrap();

        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        let (crashed, attempt): (bool, i64) =
            eval(&h, "local p = A:pending_request(nil) return S:info(nil).crashed == true, p and p.attempt or -1")
                .await;
        assert!(!crashed);
        assert_eq!(attempt, 1, "a clean shutdown doesn't count the attempt");
        h.shutdown().await;

        // the same, killed: no "closed" after the last "running"
        let mut file = lines(&path);
        assert!(file.pop().unwrap().contains(r#""state":"closed""#));
        std::fs::write(&path, file.join("\n") + "\n").unwrap();
        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        let (crashed, attempt): (bool, i64) =
            eval(&h, "local p = A:pending_request(nil) return S:info(nil).crashed == true, p and p.attempt or -1")
                .await;
        assert!(crashed, "no clean close after the last open");
        assert_eq!(attempt, 2, "a crash counts the attempt");
        // the markers stay out of the tree (never copied into a fork)
        let n: i64 = eval(
            &h,
            r#"local n = 0 for _, e in ipairs(S:entries(nil)) do if e.type == "state" then n = n + 1 end end return n"#,
        )
        .await;
        assert_eq!(n, 0);
        h.shutdown().await;
    })
    .await
}

/// A clean close in the middle of a model request ends the core crash-guard mark (`release`):
/// the resumed retry of the same request counts no crash. A clean resume also ends a mark an
/// older run left behind, keeping the count of earlier real crashes.
#[tokio::test]
async fn a_clean_close_mid_request_counts_no_crash() {
    local(async {
        let env = TestEnv::new().await;
        let guard = env.home.path().join("state/crash-guard.json");
        let inflight = |g: &std::path::Path| -> Vec<(String, bool, u64)> {
            let v: Value =
                std::fs::read_to_string(g).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            v["entries"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter(|(k, _)| k.starts_with("req:"))
                        .map(|(k, e)| (k.clone(), e["inflight"] == true, e["crashes"].as_u64().unwrap_or(0)))
                        .collect()
                })
                .unwrap_or_default()
        };
        let h = env.host().faux(json!([{ "text": "x".repeat(40_000), "delay_ms": 10 }])).build().await;
        expose(&h);
        exec(&h, r#"C:spawn(function() A:prompt(nil, "go") end)"#).await;
        wait_until(10, "the request in flight", || {
            let g = guard.clone();
            async move { inflight(&g).iter().any(|e| e.1) }
        })
        .await;
        h.shutdown().await;
        let entries = inflight(&guard);
        assert!(
            !entries.is_empty() && entries.iter().all(|e| !e.1 && e.2 == 0),
            "released on the clean close: {entries:?}"
        );

        // a mark an older run left behind (one real crash before), then a clean close: the
        // resume ends it and keeps the earlier count
        let (id, ..) = entries[0].clone();
        // the cut-off turn may still land its own `finish` after the shutdown: let it
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        mare_binding::crashguard::begin(&guard, &id).unwrap();
        mare_binding::crashguard::begin(&guard, &id).unwrap();
        let h = env.host().faux(json!([{ "text": "done" }])).resume().build().await;
        expose(&h);
        exec(
            &h,
            r#"local orig = mare.crash.begin
               mare.crash.begin = function(fp) local n = orig(fp) FP, CRASHES = fp, n return n end"#,
        )
        .await;
        let pending: String = eval(&h, "local p = A:pending_request(nil) return p and ('req:' .. p.id) or ''").await;
        assert_eq!(pending, id, "the interrupted request is picked up");
        let res: String = eval(&h, "local r = A:continue(nil) return tostring(r.error)").await;
        assert_eq!(res, "nil");
        let (fp, crashes): (String, i64) = eval(&h, "return FP, CRASHES").await;
        assert_eq!(fp, id);
        assert_eq!(crashes, 1, "the earlier crash stays counted, the clean close adds none");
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
async fn branch_summary_preserves_earlier_files_and_reports_dropped_history() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_branch_files.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "ok"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "earlier work", "files": ["src/previous.rs"] }),
                msg("u2", Some("bs1"), "user", "new work"),
            ],
        );
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env.host().faux(json!([overflow, { "text": "new summary" }])).resume().build().await;
        expose(&h);
        fake_ui(&h).await;
        let ok: bool = eval(&h, r#"return S:rewind_conversation(nil, "a1", { summarize = true }) == true"#).await;
        assert!(ok);
        let entries: Vec<serde_json::Value> =
            std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let summary = entries.iter().rev().find(|entry| entry["type"] == "branch_summary").unwrap();
        assert_eq!(summary["parent"], "a1");
        assert_eq!(summary["files"], json!(["src/previous.rs"]));
        let text = summary["summary"].as_str().unwrap();
        assert!(text.contains("new summary") && text.contains("oldest 1") && text.contains("u2"), "{text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tree_branch_summary_carries_files_from_an_abandoned_summary() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_tree_files.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "return here"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "earlier work", "files": ["src/previous.rs"] }),
                msg("u2", Some("bs1"), "user", "new work"),
            ],
        );
        let h = env.host().faux(json!([{ "text": "new summary" }])).resume().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"mare.ui.select = function(o)
                 if o.title:find("Session tree", 1, true) then
                   for i, item in ipairs(o.items) do if item.label:find("return here", 1, true) then return i end end
                 end
                 return 2
               end
               CM:run(nil, "/tree")"#,
        )
        .await;
        wait_until(5, "the branch summary", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"local p = S:path_to(nil, nil) return p[#p] and p[#p].type == "branch_summary" and p[#p].id ~= "bs1""#).await
            }
        })
        .await;
        let entries: Vec<Value> =
            std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let summary = entries.iter().rev().find(|entry| entry["type"] == "branch_summary").unwrap();
        assert_eq!(summary["parent"], "a1");
        assert_eq!(summary["files"], json!(["src/previous.rs"]));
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
        let h = env.host().build().await;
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
        let h = env.host().build().await;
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
        let h = env.host().build().await;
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

/// A read-only view (the session is locked by another process) is a calm state: one notice
/// when it opens, then turns run in memory with no write-failed error per turn; a tool with
/// side effects is refused with a result that names /fork, read-only tools still run, and
/// nothing reaches the file or the index.
#[tokio::test]
async fn a_read_only_view_runs_turns_in_memory_and_refuses_side_effects() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("2026-01-01T00-00-00_locked.jsonl", &[msg("m1", None, "user", "hello")]);
        let before = std::fs::read(&path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let script = json!([
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "A" } },
                { "name": "ls", "arguments": { "path": "." } }
            ] },
            { "text": "done" },
            { "text": "second answer" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        fake_ui(&h).await;
        exec(&h, r#"NOTICES = {} C:on("agent/notice", function(ev) NOTICES[#NOTICES + 1] = ev.text end)"#).await;
        global(&h, "PATH", path.to_string_lossy().to_string());
        let (ok, err): (bool, String) = eval(
            &h,
            r#"mare.ui.select = function() return 2 end
               local ok, e = pcall(S.load, S, nil, PATH) return ok, tostring(e)"#,
        )
        .await;
        assert!(ok, "{err}");
        let n = notices(&h).await;
        assert_eq!(n.matches("read-only view — nothing is saved").count(), 1, "{n}");
        assert!(n.contains("/fork"), "{n}");
        let rows_before: String =
            eval(&h, r#"return mare.json.encode((mare.store.index_read({ scope = "all", archived = "any" })))"#).await;
        for text in ["go", "and again"] {
            let res = h.prompt(text, json!({})).await.unwrap();
            assert!(res["error"].is_null(), "{res}");
        }
        assert!(!env.cwd.join("a.txt").exists(), "the side effect never ran");
        let results: Vec<(String, String)> = serde_json::from_str(
            &eval::<String>(
                &h,
                r#"local out = {}
                   for _, m in ipairs(A:messages(nil)) do
                     if m.role == "tool_result" then
                       out[#out + 1] = { m.tool_name, m.content[1] and m.content[1].text or "" }
                     end
                   end
                   return mare.json.encode(out)"#,
            )
            .await,
        )
        .unwrap();
        let write = &results.iter().find(|(name, _)| name == "write").unwrap().1;
        assert!(write.contains("read-only view") && write.contains("/fork"), "{write}");
        let ls = &results.iter().find(|(name, _)| name == "ls").unwrap().1;
        assert!(!ls.contains("blocked"), "read-only tools still run: {ls}");
        let quiet: String = eval(&h, "return table.concat(NOTICES, '\\n')").await;
        assert!(!quiet.contains("write failed") && !quiet.contains("can't be saved"), "{quiet}");
        let n = notices(&h).await;
        assert!(!n.contains("write failed") && !n.contains("can't be saved"), "{n}");
        assert!(eval::<bool>(&h, "return S:info(nil).readonly == true").await);
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing reached the file");
        let rows_after: String =
            eval(&h, r#"return mare.json.encode((mare.store.index_read({ scope = "all", archived = "any" })))"#).await;
        assert_eq!(rows_after, rows_before, "nor the index");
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
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("2026-01-01T00-00-00_moved.jsonl", &[msg("m1", None, "user", "hello")]);
        // the header says the session was recorded in `other`
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().build().await;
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
        assert_eq!(dunce::canonicalize(&cwd).unwrap(), other);
        h.shutdown().await;
    })
    .await
}

// --- batch S / SE: session storage integrity and the session UI (SPEC §3.6, §5.3.2) ----------

/// Capture `mare.ui.notify` / `set_editor` / `confirm` into globals (`N` = notices, `ED` = the
/// last editor text) and make the UI look connected.
async fn fake_ui(h: &mare_host::Host) {
    exec(
        h,
        r#"N = {}
           mare.ui.connected = function() return true end
           mare.ui.notify = function(t) N[#N + 1] = tostring(t) end
           mare.ui.set_editor = function(t, o) ED = t; ED_KEEP = o and o.keep_draft end
           mare.ui.confirm = function() return true end"#,
    )
    .await;
}

async fn notices(h: &mare_host::Host) -> String {
    eval(h, "return table.concat(N, '\\n')").await
}

/// Every row of the session index (all kinds, archived too), as the Lua side sees them.
fn index_rows() -> Vec<Value> {
    let root = mare_shared::paths::sessions_dir();
    let ix = mare_store::index::ready(&root, &[]).unwrap();
    let q = mare_store::index::Query { kinds: mare_store::index::Kinds::Any, ..Default::default() };
    let rows = ix.lock().unwrap().list(&q).unwrap().0;
    rows.iter().map(|r| r.to_json()).collect()
}

#[tokio::test]
async fn resuming_a_missing_file_or_a_stale_index_line_creates_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        let gone = env.home.path().join("state/sessions/nowhere/gone.jsonl");
        global(&h, "GONE", gone.to_string_lossy().to_string());
        let (ok, err): (bool, String) =
            eval(&h, "local ok, e = pcall(S.load, S, nil, GONE) return ok, tostring(e)").await;
        assert!(!ok && err.contains("not found"), "{err}");
        assert!(!gone.exists() && !gone.with_extension("jsonl.lock").exists());
        // an index row whose file is gone (deleted behind the index's back): never listed,
        // never resumed
        let dead = env.home.path().join("state/sessions/nowhere/dead.jsonl");
        std::fs::create_dir_all(dead.parent().unwrap()).unwrap();
        std::fs::write(
            &dead,
            format!(
                "{}\n{}\n",
                json!({"type":"session","id":"dead0000-1111","cwd":"/w"}),
                msg("m1", None, "user", "old")
            ),
        )
        .unwrap();
        global(&h, "DEAD", dead.to_string_lossy().to_string());
        exec(&h, "mare.store.index_append({ path = DEAD })").await;
        assert!(index_rows().iter().any(|r| r["id"] == "dead0000-1111"));
        std::fs::remove_file(&dead).unwrap();
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/resume dead0000")"#).await;
        wait_until(5, "the notice", || {
            let h = h.clone();
            async move { !notices(&h).await.is_empty() }
        })
        .await;
        assert!(notices(&h).await.contains("no session matches"), "{}", notices(&h).await);
        assert!(!gone.exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn deleting_a_session_takes_its_lock_and_writes_a_tombstone() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("keep me", json!({})).await.unwrap();
        let (keep_path, keep_id): (String, String) = eval(&h, "return S:info(nil).path, S:info(nil).id").await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        h.prompt("delete me", json!({})).await.unwrap();
        let (path, id): (String, String) = eval(&h, "return S:info(nil).path, S:info(nil).id").await;
        // things that belong to it: attachments, the snapshot journal, a sub-agent's session
        let base = path.trim_end_matches(".jsonl").to_string();
        std::fs::create_dir_all(format!("{base}.attachments")).unwrap();
        std::fs::create_dir_all(format!("{path}.snapshots")).unwrap();
        let run = std::path::Path::new(&path).parent().unwrap().join("agents/r1");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(
            run.join("000-a.jsonl"),
            format!("{{\"type\":\"session\",\"id\":\"c\",\"parent_session\":\"{id}\"}}\n"),
        )
        .unwrap();
        // the kept session is open in "another process": the picker's delete is refused
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(format!("{keep_path}.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        global(&h, "KEEP", keep_id.clone());
        exec(
            &h,
            r#"local calls = 0
               mare.ui.select = function(o)
                 calls = calls + 1
                 if calls > 1 then return nil end
                 for i, it in ipairs(o.tabs[1].items) do
                   if (it.label or ""):find("keep me", 1, true) then return i, 1, "ctrl+d", "" end
                 end
               end
               CM:run(nil, "/resume")"#,
        )
        .await;
        wait_until(5, "the refusal", || {
            let h = h.clone();
            async move { notices(&h).await.contains("not deleted") }
        })
        .await;
        assert!(std::path::Path::new(&keep_path).exists(), "a locked session stays");
        drop(lock);
        // /delete of the current session: everything goes, and its index row
        global(&h, "P", path.clone());
        exec(&h, "S.load(S, nil, P)").await;
        exec(&h, r#"CM:run(nil, "/delete")"#).await;
        wait_until(5, "the delete", || {
            let p = path.clone();
            async move { !std::path::Path::new(&p).exists() }
        })
        .await;
        wait_until(5, "the row removed", || {
            let id = id.clone();
            async move { index_rows().iter().all(|l| l["id"] != id.as_str()) }
        })
        .await;
        for gone in [format!("{base}.attachments"), format!("{path}.snapshots"), format!("{path}.lock")] {
            assert!(!std::path::Path::new(&gone).exists(), "{gone} left behind");
        }
        assert!(!run.exists(), "the sub-agent's session went with it");
        // the other session's row (with its message count) is untouched
        let live = index_rows();
        let kept = live.iter().find(|e| e["id"] == keep_id.as_str()).expect("kept session still indexed");
        assert_eq!(kept["messages"], 2, "{kept}");
        h.shutdown().await;
    })
    .await
}

/// Archive, unarchive and rename are entries in the session file first (the index is derived
/// from it): /archive leaves the file where it is, Ctrl+A lists it and unarchives it, and a
/// rename of a session another process holds open is refused instead of editing only the index.
#[tokio::test]
async fn archive_unarchive_and_rename_go_through_the_session_file() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("archive me", json!({})).await.unwrap();
        let (apath, aid): (String, String) = eval(&h, "return S:info(nil).path, S:info(nil).id").await;
        exec(&h, r#"CM:run(nil, "/archive")"#).await;
        let row = |id: String| async move { index_rows().into_iter().find(|r| r["id"] == id.as_str()) };
        wait_until(5, "the archived row", || {
            let aid = aid.clone();
            async move { row(aid).await.is_some_and(|r| r["archived"] == true) }
        })
        .await;
        let file = |p: &str| std::fs::read_to_string(p).unwrap();
        assert!(file(&apath).contains(r#""type":"archive""#), "the archive is an entry in the session");
        h.prompt("keep me", json!({})).await.unwrap();
        let (bpath, bid): (String, String) = eval(&h, "return S:info(nil).path, S:info(nil).id").await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        // the picker: the archived session isn't listed; B is open in "another process" → its
        // rename is refused; then Ctrl+A lists the archive and Enter unarchives
        let lock =
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(format!("{bpath}.lock")).unwrap();
        lock.try_lock().unwrap();
        exec(
            &h,
            r#"SEEN, calls = {}, 0
               mare.ui.input = function() return "Renamed" end
               mare.ui.select = function(o)
                 calls = calls + 1
                 if o.title and o.title:find("Archived", 1, true) then
                   ARCHIVED = o.items[1] and o.items[1].label
                   return 1
                 end
                 local items = o.tabs and o.tabs[o.tab or 1].items or o.items
                 local labels = {}
                 for _, it in ipairs(items) do labels[#labels + 1] = it.label end
                 SEEN[#SEEN + 1] = table.concat(labels, "\n")
                 for i, it in ipairs(items) do
                   if (it.label or ""):find("keep me", 1, true) then
                     if calls == 1 then return i, 1, "ctrl+r", "" end
                     if calls == 2 then return i, 1, "ctrl+a", "" end
                   end
                 end
               end
               CM:run(nil, "/resume")"#,
        )
        .await;
        wait_until(5, "the unarchive", || {
            let aid = aid.clone();
            async move { row(aid).await.is_some_and(|r| r["archived"] == false) }
        })
        .await;
        let seen: String = eval(&h, "return SEEN[1]").await;
        assert!(seen.contains("keep me") && !seen.contains("archive me"), "archived sessions aren't listed:\n{seen}");
        assert_eq!(eval::<String>(&h, "return ARCHIVED").await, "archive me");
        assert!(notices(&h).await.contains("open in another window"), "{}", notices(&h).await);
        assert!(!file(&bpath).contains("Renamed"), "nothing written to a session open elsewhere");
        assert!(row(bid.clone()).await.unwrap().get("title").is_none(), "nor to its row");
        assert!(file(&apath).contains(r#""archived":false"#));
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_fork_keeps_labels_prunes_the_model_and_the_message_count() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_fk.jsonl",
            &[
                msg("m1", None, "user", "first prompt"),
                msg("m2", Some("m1"), "tool_result", "a very long tool output"),
                msg("m3", Some("m2"), "assistant", "done"),
                json!({ "type": "label", "target": "m3", "label": "good point" }),
                json!({ "type": "prune", "targets": { "m2": [{ "type": "text", "text": "[pruned]" }] } }),
                json!({ "type": "model", "model": "faux/echo", "effort": "high", "at": "m3" }),
                json!({ "type": "custom", "kind": "sandbox/mode", "data": { "level": "read-only" } }),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let fork: String = eval(&h, "S.load(S, nil, P) S:fork(nil, nil, true) return S:info(nil).path").await;
        h.shutdown().await;
        let entries: Vec<Value> =
            std::fs::read_to_string(&fork).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let has = |f: &dyn Fn(&Value) -> bool| entries.iter().any(f);
        assert!(has(&|e| e["type"] == "label" && e["target"] == "m3" && e["label"] == "good point"), "{entries:?}");
        assert!(has(&|e| e["type"] == "prune" && e["targets"]["m2"][0]["text"] == "[pruned]"), "pruned stays pruned");
        assert!(has(&|e| e["type"] == "model" && e["effort"] == "high"));
        assert!(has(&|e| e["kind"] == "sandbox/mode"));
        let fork = mare_store::index::norm(std::path::Path::new(&fork));
        let line = index_rows().into_iter().find(|l| l["path"] == fork.as_str()).expect("the fork is indexed");
        assert_eq!((line["messages"].as_i64(), line["preview"].as_str()), (Some(3), Some("first prompt")), "{line}");
        assert_eq!(line["parent_session"], "s1");
    })
    .await
}

#[tokio::test]
async fn set_leaf_checks_its_target_and_ids_resist_collisions_and_cycles() {
    local(async {
        let env = TestEnv::new().await;
        // two entries that name each other as parents (an old 8-char id collision)
        let path = env.write_session(
            "2026-01-01T00-00-00_cy.jsonl",
            &[msg("aa", Some("bb"), "user", "one"), msg("bb", Some("aa"), "assistant", "two")],
        );
        let h = env.host().faux(json!([{ "text": "x" }])).build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let n: i64 = eval(&h, "S.load(S, nil, P) return #S:path_to(nil, nil)").await;
        assert!(n <= 2, "a parent cycle ends the walk");
        let (ok, err, leaf): (Option<bool>, String, String) = eval(
            &h,
            r#"local before = S:leaf(nil)
               local ok, err = S:set_leaf(nil, "no-such-entry")
               return ok, tostring(err), tostring(S:leaf(nil) == before)"#,
        )
        .await;
        assert_eq!((ok, leaf.as_str()), (None, "true"), "{err}");
        assert!(err.contains("no such session entry"));
        h.prompt("next", json!({})).await.unwrap();
        let id: String = eval(&h, "return S:leaf(nil)").await;
        assert_eq!(id.len(), 16, "new ids are 16 hex chars: {id}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_matches_an_id_prefix_or_a_name_and_refuses_ambiguity() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&env.cwd));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, id, name) in [
            ("2026-01-01T00-00-00_a.jsonl", "abc11111-x", "alpha"),
            ("2026-01-02T00-00-00_b.jsonl", "abc22222-y", "beta"),
        ] {
            let lines = [
                json!({ "type": "session", "version": 2, "id": id, "cwd": env.cwd }),
                msg(&format!("{id}m"), None, "user", &format!("prompt of {name}")),
                json!({ "type": "name", "name": name }),
            ];
            std::fs::write(dir.join(file), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        }
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/resume abc")"#).await;
        wait_until(5, "the ambiguity", || {
            let h = h.clone();
            async move { notices(&h).await.contains("matches 2 sessions") }
        })
        .await;
        for (arg, want) in [("ALPHA", "abc11111-x"), ("abc2", "abc22222-y")] {
            exec(&h, &format!(r#"CM:run(nil, "/resume {arg}")"#)).await;
            let want = want.to_string();
            wait_until(5, "the resume", || {
                let (h, want) = (h.clone(), want.clone());
                async move { eval::<String>(&h, "return S:info(nil).id").await == want }
            })
            .await;
        }
        h.shutdown().await;
    })
    .await
}

fn write_lines(path: &std::path::Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
}

/// Resuming an archived session by id or name is refused with the way back (Codex
/// `read_thread.rs` points to `codex unarchive`); nothing is loaded.
#[tokio::test]
async fn resuming_an_archived_session_by_id_is_refused_with_a_hint() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&env.cwd));
        write_lines(
            &dir.join("2026-01-01T00-00-00_a.jsonl"),
            &[
                json!({ "type": "session", "version": 2, "id": "arch1111-x", "cwd": env.cwd }),
                msg("m1", None, "user", "old work"),
                json!({ "type": "name", "name": "oldwork" }),
                json!({ "type": "archive", "archived": true, "timestamp": 5 }),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        let before: String = eval(&h, "return S:info(nil).id").await;
        for arg in ["arch1111-x", "oldwork", "arch1"] {
            exec(&h, "N = {}").await;
            exec(&h, &format!(r#"CM:run(nil, "/resume {arg}")"#)).await;
            wait_until(5, "the refusal", || {
                let h = h.clone();
                async move { notices(&h).await.contains("is archived") }
            })
            .await;
            let n = notices(&h).await;
            assert!(n.contains("unarchive it first") && n.contains("Ctrl+A"), "{arg}: {n}");
        }
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, before, "nothing was resumed");
        h.shutdown().await;
    })
    .await
}

/// The first tab lists the sessions of the project root (a session from a subdirectory of the
/// same repository is there, one from elsewhere is not), and each row shows its git branch.
#[tokio::test]
async fn the_picker_lists_the_project_and_shows_the_git_branch() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".git")).unwrap();
        std::fs::write(env.cwd.join(".git/HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        let sub = env.cwd.join("crates/sub");
        let dir = env.home.path().join("state/sessions");
        for (file, id, cwd, text) in [
            ("--a--/2026-01-01T00-00-00_a.jsonl", "sa", sub.to_string_lossy().into_owned(), "from the subdirectory"),
            ("--b--/2026-01-02T00-00-00_b.jsonl", "sb", "/somewhere/else".to_string(), "from another project"),
        ] {
            write_lines(
                &dir.join(file),
                &[
                    json!({ "type": "session", "version": 2, "id": id, "cwd": cwd }),
                    msg(&format!("{id}1"), None, "user", text),
                ],
            );
        }
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        // the branch is recorded when a live writer appends (the directory it runs in)
        global(&h, "P", dir.join("--a--/2026-01-01T00-00-00_a.jsonl").to_string_lossy().to_string());
        global(&h, "SUB", sub.to_string_lossy().to_string());
        exec(&h, "mare.store.index_append({ path = P, cwd = SUB })").await;
        exec(
            &h,
            r#"mare.ui.select = function(o)
                 local t = o.tabs[1]
                 local rows = {}
                 for _, it in ipairs(t.items) do rows[#rows + 1] = (it.label or "") .. " | " .. (it.detail or "") end
                 SEEN, TAB = table.concat(rows, "\n"), t.name
               end
               CM:run(nil, "/resume")"#,
        )
        .await;
        wait_until(5, "the picker", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return SEEN").await.is_some() }
        })
        .await;
        let (seen, tab): (String, String) = eval(&h, "return SEEN, TAB").await;
        assert_eq!(tab, "This project");
        assert!(seen.contains("from the subdirectory") && !seen.contains("from another project"), "{seen}");
        assert!(seen.contains("feature-x"), "the row shows the git branch:\n{seen}");
        h.shutdown().await;
    })
    .await
}

/// SE bug 1: while a turn runs, nothing may move the session position — the turn would write
/// its messages under the moved leaf.
#[tokio::test]
async fn commands_that_move_the_session_refuse_while_a_turn_runs() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "one" }, { "text": "x".repeat(4000), "delay_ms": 10 }]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("first", json!({})).await.unwrap();
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("long one", json!({})).await });
        wait_until(5, "the turn", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        let leaf: String = eval(&h, "return S:leaf(nil)").await;
        for cmd in ["/tree", "/fork", "/clone", "/label here", "/resume", "/undo", "/retry"] {
            exec(&h, "N = {}").await;
            exec(&h, &format!(r#"CM:run(nil, "{cmd}")"#)).await;
            let h3 = h.clone();
            wait_until(5, cmd, move || {
                let h = h3.clone();
                // `availability = "idle"` (commands) or the session's own check (/tree's actions)
                async move {
                    let n = notices(&h).await;
                    n.contains("interrupt it first") || n.contains("isn't available while a turn is running")
                }
            })
            .await;
        }
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.abort().await.unwrap();
        let _ = run.await;
        // nothing moved: the turn's messages hang under the leaf it started from
        global(&h, "LEAF", leaf);
        let on_path: bool = eval(
            &h,
            "for _, e in ipairs(S:path_to(nil, nil)) do if e.id == LEAF then return true end end return false",
        )
        .await;
        assert!(on_path, "the leaf moved during the turn");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("\"label\":\"here\""));
        h.shutdown().await;
    })
    .await
}

/// SE bug 2 (Lua side): /undo, /tree and /fork never put text over a draft — they ask for
/// `keep_draft`, which the TUI honours (suite::tui::double_esc_never_overwrites_a_draft).
#[tokio::test]
async fn undo_asks_to_keep_a_draft_and_without_a_count_opens_a_picker() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }, { "text": "c" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        for p in ["one", "two", "three"] {
            h.prompt(p, json!({})).await.unwrap();
        }
        // the picker lists your prompts newest first; pick the second → back to before "two"
        exec(&h, r#"mare.ui.select = function(o) ITEMS = o.items return 2 end CM:run(nil, "/undo")"#).await;
        wait_until(5, "the rewind", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return ED").await.is_some() }
        })
        .await;
        let (first, ed, keep, users): (String, String, bool, i64) = eval(
            &h,
            r#"local users = 0
               for _, e in ipairs(S:path_to(nil, nil)) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               return ITEMS[1].label, ED, ED_KEEP == true, users"#,
        )
        .await;
        assert_eq!((first.as_str(), ed.as_str(), keep, users), ("three", "two", true, 1));
        h.shutdown().await;
    })
    .await
}

/// SE bugs 3, 8, 9: /tree shows every node (answers too, so a label on one is visible) but not
/// `!` shell entries or notifications; its filters cycle; /fork lists other branches too.
#[tokio::test]
async fn the_tree_shows_all_nodes_with_filters_and_fork_lists_every_branch() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_tr.jsonl",
            &[
                msg("u1", None, "user", "question one"),
                msg("a1", Some("u1"), "assistant", "answer one"),
                json!({ "type": "message", "id": "sh", "parent": "a1", "message": { "role": "user",
                        "content": [{ "type": "text", "text": "<bash command=\"ls\">out</bash>" }] } }),
                json!({ "type": "message", "id": "nt", "parent": "sh", "message": { "role": "user", "notification": true,
                        "content": [{ "type": "text", "text": "background task finished" }] } }),
                msg("u2", Some("nt"), "user", "question two"),
                msg("a2", Some("u2"), "assistant", "answer two"),
                msg("u3", Some("a1"), "user", "another branch"),
                msg("a3", Some("u3"), "assistant", "answer three"),
                json!({ "type": "label", "target": "a1", "label": "LBL" }),
                json!({ "type": "leaf", "target": "a2" }),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "P", path.to_string_lossy().to_string());
        exec(&h, "S.load(S, nil, P)").await;
        // capture each view: default, then Ctrl+F through the filters, then Esc
        exec(
            &h,
            r#"VIEWS = {}
               mare.ui.select = function(o)
                 local labels = {}
                 for _, it in ipairs(o.items) do labels[#labels + 1] = it.label end
                 VIEWS[#VIEWS + 1] = table.concat(labels, "\n")
                 if #VIEWS < 5 then return 1, 1, "ctrl+f", "" end
               end
               CM:run(nil, "/tree")"#,
        )
        .await;
        wait_until(5, "five views", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return #VIEWS").await == 5 }
        })
        .await;
        let views: Vec<String> = eval::<mlua::Table>(&h, "return VIEWS").await.sequence_values().map(|v| v.unwrap()).collect();
        let default = &views[0];
        assert!(default.contains("answer one") && default.contains("[LBL]"), "answers and their labels:\n{default}");
        assert!(default.contains("├─") && default.contains("└─"), "branches are drawn:\n{default}");
        assert!(!default.contains("bash command") && !default.contains("background task"), "{default}");
        assert!(!views[2].contains("answer"), "your messages only:\n{}", views[2]);
        assert!(views[3].contains("LBL") && !views[3].contains("question"), "labeled only:\n{}", views[3]);
        assert!(views[4].contains("bash command"), "everything:\n{}", views[4]);
        // /fork: every message of yours, on this branch or not
        exec(&h, r#"mare.ui.select = function(o) FORK = o.items return nil end CM:run(nil, "/fork")"#).await;
        wait_until(5, "the fork list", || {
            let h = h.clone();
            async move { eval::<Option<i64>>(&h, "return FORK and #FORK").await.is_some() }
        })
        .await;
        let n: i64 = eval(&h, "return #FORK").await;
        assert_eq!(n, 3, "question one, question two and the other branch");
        h.shutdown().await;
    })
    .await
}

/// The /resume picker: day headings that can't be chosen, forks under their parent, only
/// named sessions, renaming, and the conversation tail loaded only for the highlighted row.
#[tokio::test]
async fn the_resume_picker_nests_forks_filters_names_and_renames() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&env.cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |file: &str, header: Value, text: &str, name: Option<&str>| {
            let mut lines = vec![
                header,
                msg("m1", None, "user", text),
                msg("m2", Some("m1"), "assistant", &format!("reply to {text}")),
            ];
            if let Some(n) = name {
                lines.push(json!({ "type": "name", "name": n }));
            }
            std::fs::write(dir.join(file), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        };
        write(
            "2026-01-01T00-00-00_p.jsonl",
            json!({ "type": "session", "version": 2, "id": "parent-1", "cwd": env.cwd }),
            "parent work",
            Some("Parent"),
        );
        write(
            "2026-01-02T00-00-00_c.jsonl",
            json!({ "type": "session", "version": 2, "id": "child-1", "cwd": env.cwd, "parent_session": "parent-1" }),
            "forked work",
            None,
        );
        // an empty session is never listed
        std::fs::write(
            dir.join("2026-01-03T00-00-00_e.jsonl"),
            format!("{}\n", json!({ "type": "session", "version": 2, "id": "empty-1", "cwd": env.cwd })),
        )
        .unwrap();
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"SEEN = {}
               mare.ui.input = function() return "Renamed" end
               mare.ui.select = function(o)
                 local items = o.tabs and o.tabs[o.tab or 1].items or o.items
                 local labels = {}
                 for _, it in ipairs(items) do labels[#labels + 1] = (it.header and "H:" or "") .. it.label end
                 SEEN[#SEEN + 1] = table.concat(labels, "\n")
                 if #SEEN == 1 then
                   PREVIEW = o.on_highlight(3, 1)
                   return 3, 1, "ctrl+n", ""         -- named only
                 elseif #SEEN == 2 then
                   return 2, 1, "ctrl+r", ""         -- rename the parent
                 end
               end
               CM:run(nil, "/resume")"#,
        )
        .await;
        wait_until(5, "three picker views", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return #SEEN").await >= 3 }
        })
        .await;
        let seen: Vec<String> =
            eval::<mlua::Table>(&h, "return SEEN").await.sequence_values().map(|v| v.unwrap()).collect();
        let first = &seen[0];
        assert!(first.lines().next().unwrap().starts_with("H:── "), "a heading first:\n{first}");
        assert!(first.contains("↳ forked work"), "the fork sits under its parent:\n{first}");
        assert!(!first.contains("empty"), "empty sessions aren't listed");
        assert!(!seen[1].contains("forked work") && seen[1].contains("Parent"), "named only:\n{}", seen[1]);
        assert!(seen[2].contains("Renamed"), "renamed in the index:\n{}", seen[2]);
        let has_preview: bool = eval(&h, "return PREVIEW ~= nil").await;
        assert!(has_preview, "the highlighted row's preview is built on demand");
        h.shutdown().await;
        let parent = std::fs::read_to_string(dir.join("2026-01-01T00-00-00_p.jsonl")).unwrap();
        assert!(parent.contains("\"name\":\"Renamed\""), "and in the session file, so a resume keeps it");
    })
    .await
}

/// A new session's snapshot journal sits next to its file from the first turn on (not in a
/// per-process directory that nothing cleans up).
#[tokio::test]
async fn a_new_sessions_snapshot_journal_is_kept_next_to_it() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote it" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        h.prompt("write a file", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let idx =
            std::fs::read_to_string(format!("{path}.snapshots/index.jsonl")).expect("journal next to the session");
        assert!(idx.contains("a.txt"), "{idx}");
        let runs = env.home.path().join("state/snapshots");
        assert!(!runs.exists() || std::fs::read_dir(&runs).unwrap().next().is_none(), "no run-<pid> journal");
    })
    .await
}

/// The session's directory is gone: resuming headless continues in the launch directory (and
/// says so on stderr / in the log) instead of failing or switching silently.
#[tokio::test]
async fn resuming_a_session_whose_directory_is_gone_runs_in_the_current_one() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("2026-01-01T00-00-00_gd.jsonl", &[msg("m1", None, "user", "hello")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            "\"/definitely/not/here\"",
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let cwd: String = eval(&h, "S.load(S, nil, P) return T:cwd()").await;
        // dunce: `canonicalize` gives `\\?\C:\…` on Windows, `env.cwd` the plain form
        assert_eq!(dunce::canonicalize(&cwd).unwrap(), env.cwd);
        h.shutdown().await;
    })
    .await
}

/// SE bug 4: headless `--resume <unknown>` and `-c` with nothing to continue exit 1 instead of
/// quietly starting a new session.
#[test]
fn headless_resume_of_nothing_exits_1() {
    let home = tempfile::tempdir().unwrap();
    for args in [vec!["--resume", "nope"], vec!["-c"], vec!["--resume", "-1"]] {
        let out = std::process::Command::new(mare_bin())
            .args(["-p", "--model", "faux/echo"])
            .args(&args)
            .arg("hi")
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains("session"), "{args:?}: {err}");
    }
    let sessions = home.path().join("state/sessions");
    let made: Vec<_> = walk(&sessions).into_iter().filter(|p| p.extension().is_some_and(|e| e == "jsonl")).collect();
    assert!(made.is_empty(), "no session was started: {made:?}");
}

fn walk(d: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(walk(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}
